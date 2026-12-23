package com.ethlo.r7.config;

import java.io.IOException;
import java.io.UncheckedIOException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.attribute.FileTime;
import java.time.Duration;
import java.time.Instant;
import java.util.ArrayList;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.Set;
import java.util.zip.CRC32;

import org.slf4j.Logger;
import org.slf4j.LoggerFactory;

import com.ethlo.r7.GatewayScheduler;
import com.ethlo.r7.api.GatewayRoute;

public final class HotReloadService
{
    private static final Logger log = LoggerFactory.getLogger(HotReloadService.class);

    private final Path configFilePath;
    private final ConfigurationManager configManager;
    private final RouteRegistry routeRegistry;
    private final Set<RouteGenerationListener> listeners = new LinkedHashSet<>();
    private FileFingerprint lastKnownFingerprint;
    private FileFingerprint pendingFingerprint;
    private volatile Instant loadedAt;
    private volatile Instant rejectedAt;

    /**
     * The least time between the two polls that must agree before a change is loaded. The
     * scheduler runs polls at a fixed rate, so after a pause it runs the overdue ones back to
     * back, and those could both see the same half-written file.
     */
    static final Duration SETTLE_TIME = Duration.ofMillis(500);

    private final long settleNanos;
    private long pendingSince;

    public HotReloadService(final GatewayScheduler scheduler, final Path configFilePath, final ConfigurationManager configManager, final RouteRegistry routeRegistry)
    {
        this(scheduler, configFilePath, configManager, routeRegistry, SETTLE_TIME);
    }

    HotReloadService(final GatewayScheduler scheduler, final Path configFilePath, final ConfigurationManager configManager, final RouteRegistry routeRegistry,
                     final Duration settleTime)
    {
        this.settleNanos = settleTime.toNanos();
        this.configFilePath = configFilePath;
        this.configManager = configManager;
        this.routeRegistry = routeRegistry;
        final byte[] content = read(configFilePath);
        this.lastKnownFingerprint = FileFingerprint.of(modifiedTime(configFilePath), content);

        reloadPipeline(true, content);

        // Last, so the poller never sees a half-constructed service
        scheduler.scheduleEvery(Duration.ofSeconds(1), this::pollForChanges);
    }

    /**
     * Loads a changed file once two polls in a row have seen it the same.
     * <p>
     * An editor or {@code cp} that writes the file in place leaves it half-written for a moment,
     * and a poll in that moment would load whatever part of it parses: a truncated routes list
     * is valid YAML, and would go live as the gateway's whole config. Waiting for a later poll,
     * at least {@link #SETTLE_TIME} on, to see the same fingerprint costs a second and skips that. What is loaded is the content
     * fingerprinted, not a second read that could differ from it. A writer that pauses longer
     * than that mid-write can still be caught; only replacing the file by rename, which is
     * atomic, rules it out, and nothing makes people do that.
     */
    void pollForChanges()
    {
        final byte[] content;
        final FileFingerprint current;
        try
        {
            final FileTime modified = Files.getLastModifiedTime(configFilePath);
            content = Files.readAllBytes(configFilePath);
            current = FileFingerprint.of(modified, content);
        }
        catch (final IOException e)
        {
            // Between an unlink and the rename that replaces it, or deleted outright: keep the
            // running routes and look again on the next poll
            log.debug("Could not read configuration file {}: {}", configFilePath.toAbsolutePath(), e.toString());
            this.pendingFingerprint = null;
            return;
        }

        // A newer-mtime-only check misses a `cp -p` rollback, which restores an older file's
        // timestamp along with its content: the clock moves backwards, but it is still a change
        // that must be picked up. Comparing the full fingerprint - mtime, size and a content hash
        // - catches that, and any other edit a bare 'greater than' would miss (e.g. an editor that
        // preserves mtime, or a filesystem with second-granularity timestamps).
        if (current.equals(this.lastKnownFingerprint))
        {
            this.pendingFingerprint = null;
            return;
        }
        final long now = System.nanoTime();
        if (!current.equals(this.pendingFingerprint))
        {
            log.debug("Detected change in configuration file {}; loading it once it stops changing", configFilePath.toAbsolutePath());
            this.pendingFingerprint = current;
            this.pendingSince = now;
            return;
        }
        if (now - this.pendingSince < this.settleNanos)
        {
            return;
        }
        this.pendingFingerprint = null;
        this.lastKnownFingerprint = current;
        reloadPipeline(false, content);
    }

    private static byte[] read(final Path path)
    {
        try
        {
            return Files.readAllBytes(path);
        }
        catch (final IOException e)
        {
            throw new UncheckedIOException(e);
        }
    }

    private static FileTime modifiedTime(final Path path)
    {
        try
        {
            return Files.getLastModifiedTime(path);
        }
        catch (final IOException e)
        {
            throw new UncheckedIOException(e);
        }
    }

    /**
     * mtime, size and a checksum of the file's content, taken together, so a change is detected
     * regardless of which of the three an edit happens to leave alone.
     */
    private record FileFingerprint(FileTime modifiedTime, long size, long contentHash)
    {
        static FileFingerprint of(final FileTime modifiedTime, final byte[] content)
        {
            final CRC32 crc = new CRC32();
            crc.update(content);
            return new FileFingerprint(modifiedTime, content.length, crc.getValue());
        }
    }

    /** Reads the file again and loads it, for tests and callers that have not read it. */
    void reloadPipeline(final boolean initial)
    {
        reloadPipeline(initial, read(configFilePath));
    }

    /**
     * Synchronized with {@link #onReload}: a listener is either added before a reload starts,
     * and prepares with it, or after it ends, and prepares the routes it published. Otherwise a
     * listener added mid-reload misses the generation that goes live, which then runs without
     * what the listener attaches to it.
     */
    synchronized void reloadPipeline(final boolean initial, final byte[] content)
    {
        try
        {
            log.info("Loading routes from {}", configFilePath.toAbsolutePath());
            final RouteRegistry.Snapshot snapshot = this.configManager.buildFrom(this.configFilePath, content);
            this.prepare(snapshot.routes());
            final List<GatewayRoute> previous = this.routeRegistry.getRoutes();
            this.routeRegistry.publish(snapshot);
            this.loadedAt = Instant.now();
            this.rejectedAt = null;
            this.retire(previous);
            log.info("Configuration {} successfully loaded {} routes from version {}, source digest sha256:{}", this.configFilePath, snapshot.routes().size(), snapshot.version(), snapshot.sourceDigest());
        }
        catch (final RuntimeException e)
        {
            if (!initial)
            {
                this.rejectedAt = Instant.now();
                log.warn("Hot reload failed. Retaining current configuration: {}", e.getMessage());
            }
            else
            {
                throw e;
            }
        }
    }

    /**
     * What the gateway is running on, for display. A rejected edit leaves the previous routes in
     * place and says so only in the log; without this an operator looking at the dashboard sees
     * the old routes and no sign that the file on disk says otherwise.
     * <p>
     * Deliberately carries no error message: validation messages can quote configured values, and
     * this is shown on a page whose viewers are not necessarily the people who write the config.
     *
     * @param rejectedAt when the most recent change to the file failed to load, or null when the
     *                   file as last read is what is running
     */
    public record Status(String file, Instant loadedAt, Instant rejectedAt)
    {
    }

    public Status status()
    {
        return new Status(this.configFilePath.toAbsolutePath().toString(), this.loadedAt, this.rejectedAt);
    }

    /**
     * Prepares the generation with every listener before it is published; on a rejection, the
     * listeners that had prepared it retire it again, so nothing built for it outlives it.
     */
    private void prepare(final List<GatewayRoute> routes)
    {
        final List<RouteGenerationListener> prepared = new ArrayList<>();
        try
        {
            for (final RouteGenerationListener listener : this.listeners)
            {
                listener.prepare(routes);
                prepared.add(listener);
            }
        }
        catch (final RuntimeException e)
        {
            for (final RouteGenerationListener listener : prepared)
            {
                retire(listener, routes);
            }
            throw e;
        }
    }

    private void retire(final List<GatewayRoute> routes)
    {
        for (final RouteGenerationListener listener : this.listeners)
        {
            retire(listener, routes);
        }
    }

    /**
     * A failure to release an old generation is not a failure of the new one: by then it is
     * published, and reporting the reload as rejected would claim the old routes still run.
     */
    private static void retire(final RouteGenerationListener listener, final List<GatewayRoute> routes)
    {
        try
        {
            listener.retire(routes);
        }
        catch (final RuntimeException e)
        {
            log.warn("Releasing a route generation failed in {}", listener, e);
        }
    }

    /**
     * Adds the listener and prepares the routes currently in service with it, as one step with
     * respect to reloads. A listener that fails to prepare them is not added.
     */
    public synchronized void onReload(final RouteGenerationListener listener)
    {
        listener.prepare(this.routeRegistry.getRoutes());
        this.listeners.add(listener);
    }
}