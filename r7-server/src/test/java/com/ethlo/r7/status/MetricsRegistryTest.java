package com.ethlo.r7.status;

import static org.assertj.core.api.Assertions.assertThat;

import java.nio.file.Path;
import java.time.Duration;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import com.ethlo.r7.GatewayScheduler;
import com.ethlo.r7.status.dto.RouteMetricsDto;

class MetricsRegistryTest
{
    @TempDir
    Path dir;

    /**
     * A route has no bucket until its first request: what is saved before then must still hold
     * what an earlier process counted for it.
     */
    @Test
    void aRouteWithoutRequestsSinceTheRestartKeepsItsHistory()
    {
        count("busy", 2);
        count("quiet", 3);
        // A process in which only one of them gets requests, and then another
        count("busy", 1);
        assertThat(count("quiet", 1)).isEqualTo(4);
        assertThat(count("busy", 1)).isEqualTo(4);
    }

    private long count(final String route, final int requests)
    {
        final GatewayScheduler scheduler = new GatewayScheduler(1);
        try (MetricsRegistry registry = new MetricsRegistry(new FileTelemetryRepository(this.dir), scheduler))
        {
            registry.flush();
            for (int i = 0; i < requests; i++)
            {
                registry.getOrCreate(route, 10, Duration.ofMinutes(1)).incrementTotalRequests();
            }
            final RouteMetricsDto counted = registry.snapshot().getFirst();
            return counted.requestStatistics().total();
        }
        finally
        {
            scheduler.shutdown();
        }
    }
}
