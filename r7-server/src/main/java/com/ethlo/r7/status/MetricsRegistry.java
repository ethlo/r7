package com.ethlo.r7.status;

import java.time.Duration;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ConcurrentMap;
import java.util.concurrent.ScheduledFuture;
import java.util.function.BiConsumer;
import java.util.stream.Collectors;

import org.slf4j.Logger;
import org.slf4j.LoggerFactory;

import com.ethlo.r7.GatewayScheduler;
import com.ethlo.r7.status.dto.ModelMapper;
import com.ethlo.r7.status.dto.RouteMetricsDto;

/**
 * Route metrics, read by the management snapshot and saved to the work directory every
 * {@link #FLUSH_INTERVAL} on the gateway's scheduler, so it owns no thread of its own: a gateway
 * that is closed, as a servlet container does on every redeploy, leaves nothing running.
 * {@link #close} saves once more, so a restart resumes from the counts at shutdown.
 */
public final class MetricsRegistry implements AutoCloseable
{
    static final Duration FLUSH_INTERVAL = Duration.ofSeconds(2);

    private static final Logger logger = LoggerFactory.getLogger(MetricsRegistry.class);

    private final ConcurrentMap<String, RouteMetricsBucket> persistentStore = new ConcurrentHashMap<>();

    /**
     * What an earlier process counted, by route: where the route's bucket continues from.
     */
    private final Map<String, RouteMetricsDto> earlier = new HashMap<>();

    private final GatewayScheduler scheduler;
    private final TelemetryRepository telemetryRepository;
    private final ScheduledFuture<?> flushing;

    public MetricsRegistry(final TelemetryRepository telemetryRepository, final GatewayScheduler scheduler)
    {
        this.scheduler = scheduler;
        this.telemetryRepository = telemetryRepository;

        // Do not instantiate buckets or schedule tasks yet. YAML is the boss.
        for (final RouteMetricsDto dto : telemetryRepository.load())
        {
            this.earlier.put(dto.id(), dto);
        }

        this.flushing = scheduler.scheduleEvery(FLUSH_INTERVAL, this::flush);
    }

    public RouteMetricsBucket getOrCreate(final String routeId, final int capacity, final Duration interval)
    {
        return this.persistentStore.computeIfAbsent(routeId, k ->
                {
                    // Create the bucket using the exact capacity and interval from the YAML config
                    final RouteMetricsBucket newBucket = new RouteMetricsBucket(capacity, interval);

                    final RouteMetricsDto history = this.earlier.get(routeId);
                    if (history != null)
                    {
                        newBucket.hydrateFromDto(history);
                    }

                    // Schedule the background tick exactly once
                    this.scheduler.scheduleEvery(interval, newBucket::triggerSparkline);

                    return newBucket;
                }
        );
    }

    /**
     * Every route's metrics as they are now.
     */
    public List<RouteMetricsDto> snapshot()
    {
        return this.persistentStore.entrySet()
                .stream()
                .map(ModelMapper::routeMetrics)
                .toList();
    }

    /**
     * Every route's live counters, by route id.
     */
    public void forEachBucket(final BiConsumer<String, RouteMetricsBucket> consumer)
    {
        this.persistentStore.forEach(consumer);
    }

    /**
     * Saves a snapshot, and with it what an earlier process counted for routes that have no bucket
     * yet: a route gets one with its first request, and until then the save would drop its
     * history. Synchronized so that the final save in {@link #close} cannot interleave
     * with a scheduled one still running.
     */
    synchronized void flush()
    {
        final List<RouteMetricsDto> routes = new ArrayList<>(snapshot());
        final Set<String> counted = routes.stream().map(RouteMetricsDto::id).collect(Collectors.toSet());
        this.earlier.values().stream().filter(route -> !counted.contains(route.id())).forEach(routes::add);
        this.telemetryRepository.save(routes);
    }

    /**
     * Stops the periodic flush and saves a last time.
     */
    @Override
    public void close()
    {
        this.flushing.cancel(false);
        try
        {
            flush();
        }
        catch (final RuntimeException e)
        {
            logger.warn("Could not save route metrics on shutdown", e);
        }
    }
}
