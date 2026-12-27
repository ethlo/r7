package com.ethlo.r7.helidon;

import java.nio.charset.StandardCharsets;
import java.util.List;
import java.util.Map;
import java.util.TreeMap;

import com.ethlo.r7.status.ManagementEndpoint;
import tools.jackson.databind.JsonNode;
import tools.jackson.databind.ObjectMapper;
import tools.jackson.databind.SerializationFeature;
import tools.jackson.databind.json.JsonMapper;

/**
 * What each script in {@code compat/http} adds to the counters of the management port's status:
 * every number that is not a time, by its path, where it changed.
 */
final class ScriptMetrics
{
    private static final ObjectMapper JSON = JsonMapper.builder().enable(SerializationFeature.INDENT_OUTPUT).build();
    /**
     * The listener's counters that are not times or peaks.
     */
    private static final List<String> LISTENER = List.of("request_count", "error_count", "bytes_sent", "bytes_received", "active_requests");

    private final ManagementEndpoint management;
    private Map<String, Long> before = Map.of();

    ScriptMetrics(final ManagementEndpoint management)
    {
        this.management = management;
        next();
    }

    /**
     * @return what was added since the last call, as JSON
     */
    String next()
    {
        this.management.render();
        final JsonNode status = JSON.readTree(new String(
                this.management.handle("GET", "/", null, "application/json").body(), StandardCharsets.UTF_8));
        final Map<String, Long> now = new TreeMap<>();
        now.put("unrouted_requests", status.get("unrouted_requests").asLong());
        LISTENER.forEach(name -> now.put("listener." + name, status.get("connector_statistics").get(name).asLong()));
        for (final JsonNode route : status.get("route_metrics"))
        {
            final String id = route.get("id").asString();
            collect(id, route.get("request_statistics"), now);
            for (final String way : List.of("ingress", "egress"))
            {
                collect(id + "." + way, route.get("traffic_flow").get(way), now);
            }
        }
        final Map<String, Long> added = new TreeMap<>();
        now.forEach((name, value) -> {
            final long difference = value - this.before.getOrDefault(name, 0L);
            if (difference != 0)
            {
                added.put(name, difference);
            }
        });
        this.before = now;
        return JSON.writeValueAsString(added) + "\n";
    }

    private static void collect(final String path, final JsonNode node, final Map<String, Long> into)
    {
        node.properties().forEach(entry -> {
            final String name = path + "." + entry.getKey();
            if (entry.getValue().isObject())
            {
                collect(name, entry.getValue(), into);
            }
            else if (entry.getValue().isNumber())
            {
                into.put(name, entry.getValue().asLong());
            }
        });
    }
}
