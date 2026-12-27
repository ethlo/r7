package com.ethlo.r7.status;

import static org.assertj.core.api.Assertions.assertThat;

import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.time.Duration;
import java.util.List;
import java.util.Map;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import com.ethlo.r7.compat.GoldenFiles;
import com.ethlo.r7.status.dto.ModelMapper;
import com.ethlo.r7.status.dto.RouteMetricsDto;
import com.ethlo.r7.util.JsonUtil;
import tools.jackson.databind.JsonNode;
import tools.jackson.databind.SerializationFeature;
import tools.jackson.databind.json.JsonMapper;
import tools.jackson.databind.node.ArrayNode;
import tools.jackson.databind.node.ObjectNode;

/**
 * What a route's counters say after a given series of events, in each of the three forms they
 * leave r7 in: {@code telemetry.json}, the management view and the Prometheus histogram. The
 * second of two cases starts from the first's {@code telemetry.json}, as a restarted gateway does.
 */
class MetricsVectorsTest
{
    private static final JsonMapper JSON = JsonMapper.builder().enable(SerializationFeature.INDENT_OUTPUT).build();
    private static final String ROUTE = "orders";

    @TempDir
    Path dir;

    /**
     * @param upstream 0 when no upstream answered
     */
    private record Ended(int client, int upstream, boolean proxied, long requestHead, long requestBody, long responseHead, long responseBody, long journal, long nanos)
    {
    }

    private final ObjectNode root = JSON.createObjectNode();

    @Test
    void metrics() throws IOException
    {
        final ArrayNode cases = this.root.putArray("cases");

        final JsonNode first = addCase(cases, "traffic", 5, Duration.ofMillis(1500), null, List.of(
                "tick", "start", "start", 1_798_300_000_123L,
                new Ended(200, 200, true, 120, 10, 210, 4096, 700, 1_234_567),
                new Ended(200, 200, true, 121, 0, 211, 10, 0, 3_999),
                "tick", "start",
                new Ended(404, 0, false, 80, 0, 100, 9, 300, 250_000),
                "start",
                new Ended(502, 0, true, 80, 0, 100, 9, 300, 3_000_000_000L),
                "start",
                new Ended(503, 503, true, 80, 0, 100, 9, 300, 17_000_000_000L),
                "start",
                new Ended(999, 42, true, 1, 2, 3, 4, 5, 0),
                "start", "websocket",
                "tick", "start", "websocket", "websocket_closed"
        ));
        addCase(cases, "restarted", 5, Duration.ofMillis(1500), first, List.of(
                "tick", "start", 1_798_300_100_000L,
                new Ended(200, 200, true, 100, 100, 100, 100, 100, 512_000),
                "tick"));
        addCase(cases, "restarted_with_another_window", 3, Duration.ofSeconds(60), first, List.of("tick"));
        addCase(cases, "wraps", 2, Duration.ofSeconds(1), null, List.of(
                "tick", "start", new Ended(200, 200, true, 1, 1, 1, 1, 1, 100_000),
                "tick", "start", new Ended(301, 301, true, 1, 1, 1, 1, 1, 200_000),
                "start", new Ended(201, 201, true, 1, 1, 1, 1, 1, 800_000),
                "tick", "start", new Ended(400, 400, true, 1, 1, 1, 1, 1, 900_000),
                "tick"));
        addCase(cases, "unused", 1, Duration.ofDays(1), null, List.of());

        assertThat(GoldenFiles.check(GoldenFiles.root().resolve("vectors/metrics.json"), JSON.writeValueAsString(this.root) + "\n")).isNull();
    }

    private JsonNode addCase(final ArrayNode cases, final String name, final int capacity, final Duration interval, final JsonNode history, final List<Object> events) throws IOException
    {
        final ObjectNode out = cases.addObject().put("name", name).put("capacity", capacity).put("interval", interval.toString());
        out.set("history", history);
        final RouteMetricsBucket bucket = new RouteMetricsBucket(capacity, interval);
        if (history != null)
        {
            final Path file = this.dir.resolve("history.json");
            Files.writeString(file, JSON.writeValueAsString(List.of(history)));
            bucket.hydrateFromDto(JsonUtil.<RouteMetricsDto>readValue(file, JsonUtil.collectionType(List.class, RouteMetricsDto.class)).getFirst());
        }
        final ArrayNode told = out.putArray("events");
        for (final Object event : events)
        {
            apply(bucket, event);
            told.add(JSON.valueToTree(event instanceof Ended ? Map.of("ended", event) : event));
        }

        final RouteMetricsDto metrics = ModelMapper.routeMetrics(Map.entry(ROUTE, bucket));
        final Path file = this.dir.resolve("telemetry.json");
        JsonUtil.writeValue(file, List.of(metrics));
        final JsonNode telemetry = JSON.readTree(Files.readString(file)).get(0);
        out.set("telemetry", telemetry);
        out.set("view", JSON.readTree(JsonUtil.writeValueAsString(metrics)));
        final PrometheusText text = new PrometheusText();
        ManagementEndpoint.latencyHistogram(text, ROUTE, bucket.latencyWindow().cumulativeCounts(), bucket.latencyWindow().cumulativeNanos());
        final ArrayNode histogram = out.putArray("histogram");
        new String(text.toBytes(), StandardCharsets.UTF_8).lines().forEach(histogram::add);
        return telemetry;
    }

    private static void apply(final RouteMetricsBucket bucket, final Object event)
    {
        switch (event)
        {
            case Long millis -> bucket.setLastActiveTime(millis);
            case Ended e ->
            {
                bucket.decrementActiveRequests();
                bucket.addTrafficMetrics(e.requestHead, e.requestBody, e.responseHead, e.responseBody, e.journal, e.nanos);
                bucket.recordClientStatus(e.client);
                if (e.proxied)
                {
                    bucket.incrementUpstreamRequests();
                }
                if (e.upstream != 0)
                {
                    bucket.recordUpstreamStatus(e.upstream);
                }
            }
            case String s when "tick".equals(s) -> bucket.triggerSparkline();
            case String s when "start".equals(s) ->
            {
                bucket.incrementTotalRequests();
                bucket.incrementActiveRequests();
            }
            case String s when "websocket".equals(s) ->
            {
                bucket.incrementActiveWsRequests();
                bucket.incrementTotalWsRequests();
            }
            case String s when "websocket_closed".equals(s) -> bucket.decrementActiveWsRequests();
            default -> throw new IllegalArgumentException(String.valueOf(event));
        }
    }
}
