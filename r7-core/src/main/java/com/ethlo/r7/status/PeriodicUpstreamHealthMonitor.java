package com.ethlo.r7.status;

import java.net.URI;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import java.net.http.HttpResponse;
import java.time.Duration;
import java.util.LinkedHashMap;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.TimeUnit;

import com.ethlo.r7.GatewayScheduler;
import com.ethlo.r7.config.HealthCheckConfig;
import com.ethlo.r7.config.HealthCheckConfig.TargetStateOverride;

public final class PeriodicUpstreamHealthMonitor implements UpstreamHealthMonitor
{
    private final Set<URI> allTargets;
    private final Set<URI> healthyTargets;
    // Built at the first probe, on the scheduler's thread rather than the one starting the
    // gateway: building one sets up TLS (the JDK's trust store included) even for plain-HTTP
    // targets.
    private HttpClient httpClient;
    private final UpstreamTargetObserver targetObserver;
    private final HealthCheckConfig config;
    private final Map<URI, Integer> consecutiveSuccesses;
    private final Map<URI, Integer> consecutiveFailures;
    private final Map<URI, TargetStateOverride> overrides;
    private java.util.concurrent.ScheduledFuture<?> scheduledTask;
    /**
     * Targets whose probe has not finished: a target that stalls is not probed again until it
     * answers or times out, so a short interval cannot pile up connections to it.
     */
    private static final Duration PROBE_TIMEOUT = Duration.ofSeconds(2);

    private final Set<URI> inFlight = ConcurrentHashMap.newKeySet();

    public PeriodicUpstreamHealthMonitor(final Set<URI> targets, final UpstreamTargetObserver targetObserver, final HealthCheckConfig config)
    {
        this.targetObserver = targetObserver;
        this.allTargets = java.util.Collections.unmodifiableSet(new java.util.LinkedHashSet<>(targets));
        this.config = config;
        this.healthyTargets = ConcurrentHashMap.newKeySet();

        this.consecutiveSuccesses = new ConcurrentHashMap<>();
        this.consecutiveFailures = new ConcurrentHashMap<>();
        this.overrides = new ConcurrentHashMap<>();

        for (final URI target : targets)
        {
            // Prime the counters assuming healthy, just in case there is no override
            this.consecutiveSuccesses.put(target, this.config.rise());
            this.consecutiveFailures.put(target, 0);
            this.overrides.put(target, this.config.override());

            // Let the state machine evaluate the initial state properly!
            // If FORCE_DOWN is set, shouldBeUp will evaluate to false,
            this.evaluateAndApplyState(target);
        }
    }

    public void start(final GatewayScheduler scheduler)
    {
        // The first probe goes out at once, not an interval later, so that a target that is down
        // is known to be down as soon after startup (or a reload) as it can be
        this.scheduledTask = scheduler.scheduleEvery(Duration.ZERO, this.config.interval(), this::pingAll);
    }

    @Override
    public void stop()
    {
        if (this.scheduledTask != null)
        {
            this.scheduledTask.cancel(false);
        }
    }

    public void setOverride(final URI target, final TargetStateOverride override)
    {
        if (this.allTargets.contains(target))
        {
            this.overrides.put(target, override);
            this.evaluateAndApplyState(target);
        }
    }

    private void pingAll()
    {
        if (this.httpClient == null)
        {
            // Only ever called from the one scheduled task, so never concurrently
            this.httpClient = HttpClient.newBuilder()
                    .connectTimeout(Duration.ofSeconds(2))
                    .build();
        }
        final String safePath = config.path();

        for (final URI target : this.allTargets)
        {
            if (this.overrides.get(target) != TargetStateOverride.NONE || !this.inFlight.add(target))
            {
                continue;
            }

            final HttpRequest request = HttpRequest.newBuilder()
                    .uri(target.resolve(safePath))
                    .timeout(PROBE_TIMEOUT)
                    .GET()
                    .build();

            // The request timeout covers the head only (on JDKs before 26), so the whole probe,
            // body included, gets its own deadline: a target that stalls its body is a failed
            // probe, not one that holds the target in flight for ever. The deadline runs on a
            // copy, so the exchange itself is still pending when it passes and cancelling it
            // closes its connection.
            final CompletableFuture<HttpResponse<Void>> probe = this.httpClient.sendAsync(request, HttpResponse.BodyHandlers.discarding());
            probe.copy()
                    .orTimeout(PROBE_TIMEOUT.toMillis(), TimeUnit.MILLISECONDS)
                    .whenComplete((res, ex) ->
                    {
                        if (ex != null)
                        {
                            probe.cancel(true);
                        }
                        try
                        {
                            this.processProbeResult(target, ex == null && res.statusCode() == 200);
                        }
                        finally
                        {
                            // Only once its result is recorded, so a newer probe's result never
                            // lands before an older one's
                            this.inFlight.remove(target);
                        }
                    });
        }
    }

    private void processProbeResult(final URI target, final boolean probeSuccessful)
    {
        if (probeSuccessful)
        {
            this.consecutiveFailures.put(target, 0);
            this.consecutiveSuccesses.merge(target, 1, Integer::sum);
        }
        else
        {
            this.consecutiveSuccesses.put(target, 0);
            this.consecutiveFailures.merge(target, 1, Integer::sum);
        }

        this.evaluateAndApplyState(target);
    }

    private synchronized void evaluateAndApplyState(final URI target)
    {
        final TargetStateOverride override = this.overrides.get(target);
        final boolean shouldBeUp;

        if (override == TargetStateOverride.FORCE_UP)
        {
            shouldBeUp = true;
        }
        else if (override == TargetStateOverride.FORCE_DOWN)
        {
            shouldBeUp = false;
        }
        else
        {
            final int successes = this.consecutiveSuccesses.getOrDefault(target, 0);
            final int failures = this.consecutiveFailures.getOrDefault(target, 0);

            if (successes >= this.config.rise())
            {
                shouldBeUp = true;
            }
            else if (failures >= this.config.fall())
            {
                shouldBeUp = false;
            }
            else
            {
                shouldBeUp = this.healthyTargets.contains(target);
            }
        }

        if (shouldBeUp && !this.healthyTargets.contains(target))
        {
            this.healthyTargets.add(target);
            this.targetObserver.onTargetUp(target);
        }
        else if (!shouldBeUp && this.healthyTargets.contains(target))
        {
            this.healthyTargets.remove(target);
            this.targetObserver.onTargetDown(target);
        }
    }

    @Override
    public boolean hasAvailableTargets()
    {
        return !this.healthyTargets.isEmpty();
    }

    @Override
    public Map<URI, Boolean> targetStates()
    {
        final Map<URI, Boolean> states = new LinkedHashMap<>();
        for (final URI target : this.allTargets)
        {
            states.put(target, this.healthyTargets.contains(target));
        }
        return states;
    }
}