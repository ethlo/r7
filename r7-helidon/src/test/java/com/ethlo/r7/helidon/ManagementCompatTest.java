package com.ethlo.r7.helidon;

import static org.assertj.core.api.Assertions.assertThat;

import java.io.IOException;
import java.net.InetAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.time.Duration;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.Objects;
import java.util.Set;
import java.util.TreeMap;
import java.util.regex.Pattern;
import java.util.stream.Stream;

import org.junit.jupiter.api.AfterAll;
import org.junit.jupiter.api.BeforeAll;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import com.ethlo.r7.compat.GoldenFiles;
import com.ethlo.r7.status.ManagementEndpoint;
import tools.jackson.databind.JsonNode;
import tools.jackson.databind.ObjectMapper;
import tools.jackson.databind.SerializationFeature;
import tools.jackson.databind.json.JsonMapper;
import tools.jackson.databind.node.ArrayNode;
import tools.jackson.databind.node.ObjectNode;
import tools.jackson.databind.node.StringNode;

/**
 * The management port in {@code compat/management} (see {@code compat/README.md}): the status
 * JSON and the metrics after the requests of {@code requests.txt}, and the port's own answers.
 */
class ManagementCompatTest
{
    private static final Path DIR = GoldenFiles.root().resolve("management");
    private static final ObjectMapper JSON = JsonMapper.builder().enable(SerializationFeature.INDENT_OUTPUT).build();
    private static final List<String> PROPERTIES = List.of("COMPAT_GATEWAY_PORT", "COMPAT_MANAGEMENT_PORT", "COMPAT_UPSTREAM_PORT", "COMPAT_DEAD_PORT",
            "COMPAT_WORK_DIR");

    /**
     * Fields whose values differ between runs, or between gateways, by name: a token stands for
     * any value that is not null.
     */
    private static final Map<String, String> TOKENS = Map.ofEntries(
            Map.entry("rendered_at", "<time>"), Map.entry("started_at", "<time>"), Map.entry("loaded_at", "<time>"),
            Map.entry("last_active", "<time>"), Map.entry("uptime", "<duration>"), Map.entry("average_latency", "<duration>"),
            Map.entry("processing_time_nanos", "<number>"), Map.entry("max_processing_time_nanos", "<number>"),
            Map.entry("available_space", "<number>"), Map.entry("bytes_placed", "<number>"), Map.entry("journal_storage_bytes", "<number>"),
            Map.entry("latency", "<latencies>"), Map.entry("memory", "<memory>"));
    /**
     * Series whose values differ the same way.
     */
    private static final Set<String> VALUES_DIFFER = Set.of("r7_info", "r7_start_time_seconds", "r7_journal_available_bytes",
            "r7_journal_bytes_total", "r7_route_journal_plain_bytes_total", "r7_route_request_duration_seconds_bucket",
            "r7_route_request_duration_seconds_sum", "r7_process_open_fds", "r7_process_max_fds");
    private static final Pattern INSTANT = Pattern.compile("\\d{4}-\\d\\d-\\d\\dT\\d\\d:\\d\\d:\\d\\d(\\.\\d+)?Z");

    @TempDir
    static Path workDir;

    private static HttpCompatTest.RecordingUpstream upstream;
    private static R7Helidon gateway;
    private static ManagementEndpoint management;
    private static int gatewayPort;
    private static int managementPort;
    private static int deadPort;

    @BeforeAll
    static void start() throws IOException
    {
        upstream = new HttpCompatTest.RecordingUpstream();
        gatewayPort = freePort();
        managementPort = freePort();
        deadPort = freePort();
        System.setProperty("COMPAT_GATEWAY_PORT", String.valueOf(gatewayPort));
        System.setProperty("COMPAT_MANAGEMENT_PORT", String.valueOf(managementPort));
        System.setProperty("COMPAT_UPSTREAM_PORT", String.valueOf(upstream.port()));
        System.setProperty("COMPAT_DEAD_PORT", String.valueOf(deadPort));
        System.setProperty("COMPAT_WORK_DIR", workDir.toString());
        gateway = new R7Helidon(DIR.resolve("routes.yaml"), DIR.resolve("server.yaml"));
        management = gateway.managementEndpoint();
    }

    @AfterAll
    static void stop() throws IOException
    {
        if (gateway != null)
        {
            gateway.stop();
        }
        if (upstream != null)
        {
            upstream.close();
        }
        PROPERTIES.forEach(System::clearProperty);
    }

    private static int freePort() throws IOException
    {
        try (ServerSocket socket = new ServerSocket(0, 1, InetAddress.getLoopbackAddress()))
        {
            return socket.getLocalPort();
        }
    }

    @Test
    void statusAndMetricsAfterTheRequests() throws Exception
    {
        awaitDeadTargetsDown();
        for (final String request : Files.readAllLines(DIR.resolve("requests.txt")))
        {
            send(request);
        }
        // The last exchange completes after its answer has gone out
        Thread.sleep(200);
        management.render();
        final ObjectNode status = status();
        final String metrics = new String(ask("GET", "/metrics", null, null).body(), StandardCharsets.UTF_8);
        final List<String> problems = Stream.of(
                GoldenFiles.check(DIR.resolve("expected-status.json"), ports(JSON.writeValueAsString(normalised(status)) + "\n")),
                GoldenFiles.check(DIR.resolve("expected-metrics.txt"), normalisedMetrics(metrics))
        ).filter(Objects::nonNull).toList();
        assertThat(problems).isEmpty();
    }

    /**
     * What the port answers to each ask in {@code asks.json}: the status, the headers, and the
     * body where it is not the page, the status or the metrics.
     */
    @Test
    void answers()
    {
        management.render();
        final ArrayNode answered = JSON.createArrayNode();
        for (final JsonNode ask : JSON.readTree(DIR.resolve("asks.json").toFile()))
        {
            final ManagementEndpoint.Response response = ask(text(ask, "method"), text(ask, "path"), text(ask, "host"), text(ask, "accept"));
            final ObjectNode answer = answered.addObject();
            answer.set("ask", ask);
            answer.put("status", response.status());
            final ObjectNode headers = answer.putObject("headers");
            // The page's hash, which ManagementEndpointCspTest covers: a change to the page is no change here
            new TreeMap<>(response.headers()).forEach((name, value) -> headers.put(name, value.replaceAll("'sha256-[^']*'", "<script>")));
            answer.put("body", response.body().length > 0);
        }
        assertThat(GoldenFiles.check(DIR.resolve("expected-answers.json"), JSON.writeValueAsString(answered) + "\n")).isNull();
    }

    private static String text(final JsonNode ask, final String field)
    {
        return ask.has(field) ? ask.get(field).asString() : null;
    }

    private static ManagementEndpoint.Response ask(final String method, final String path, final String host, final String accept)
    {
        return management.handle(method, path, host, accept);
    }

    private static ObjectNode status()
    {
        return (ObjectNode) JSON.readTree(new String(ask("GET", "/", null, "application/json").body(), StandardCharsets.UTF_8));
    }

    private static void awaitDeadTargetsDown() throws InterruptedException
    {
        final long deadline = System.nanoTime() + Duration.ofSeconds(10).toNanos();
        while (true)
        {
            management.render();
            final JsonNode health = status().get("upstream_health");
            final String dead = "http://127.0.0.1:" + deadPort;
            if (!health.get("all-down").get(dead).asBoolean() && !health.get("half-down").get(dead).asBoolean())
            {
                return;
            }
            assertThat(System.nanoTime()).as("the dead targets are found: %s", health).isLessThan(deadline);
            Thread.sleep(50);
        }
    }

    private static void send(final String request) throws IOException
    {
        try (Socket socket = new Socket(InetAddress.getLoopbackAddress(), gatewayPort))
        {
            socket.setSoTimeout(5000);
            socket.getOutputStream().write((request + " HTTP/1.1\r\nHost: api.example.com\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .getBytes(StandardCharsets.US_ASCII));
            socket.getInputStream().readAllBytes();
        }
    }

    private static JsonNode normalised(final ObjectNode status)
    {
        ((ObjectNode) status.get("system")).put("version", "<version>");
        // By the machine's processors
        ((ObjectNode) status.get("system").get("configuration_defaults").get("storage")).put("shard_count", "<processors>");
        for (final JsonNode route : status.get("route_metrics"))
        {
            // When each request fell in the window differs
            final ObjectNode sparkline = (ObjectNode) route.get("sparkline_data");
            for (final String field : new ArrayList<>(sparkline.propertyNames()))
            {
                if (!field.equals("metadata"))
                {
                    sparkline.put(field, sparkline.get(field).size());
                }
            }
        }
        return tokens(status);
    }

    private static JsonNode tokens(final JsonNode node)
    {
        if (node instanceof ObjectNode object)
        {
            for (final String name : new ArrayList<>(object.propertyNames()))
            {
                final JsonNode value = object.get(name);
                final String token = TOKENS.get(name);
                object.set(name, token != null && !value.isNull() ? StringNode.valueOf(token) : tokens(value));
            }
        }
        else if (node instanceof ArrayNode array)
        {
            for (int i = 0; i < array.size(); i++)
            {
                array.set(i, tokens(array.get(i)));
            }
        }
        else if (node.isString())
        {
            return StringNode.valueOf(INSTANT.matcher(node.asString()).replaceAll("<time>"));
        }
        return node;
    }

    private static String ports(final String text)
    {
        return text.replace(DIR.toAbsolutePath().toString(), "<directory>")
                .replace(workDir.toString(), "<work-dir>")
                .replaceAll("(?<![0-9])" + gatewayPort + "(?![0-9])", "\"<gateway-port>\"")
                .replaceAll("(?<![0-9])" + managementPort + "(?![0-9])", "\"<management-port>\"")
                .replaceAll("(?<![0-9])" + upstream.port() + "(?![0-9])", "<upstream-port>")
                .replaceAll("(?<![0-9])" + deadPort + "(?![0-9])", "<dead-port>");
    }

    private static String normalisedMetrics(final String metrics)
    {
        final StringBuilder out = new StringBuilder();
        for (final String line : metrics.split("\n"))
        {
            final String name = line.split("[{ ]", 2)[0];
            if (name.equals("r7_info"))
            {
                out.append("r7_info{version=\"<version>\"} 1");
            }
            else if (VALUES_DIFFER.contains(name) || name.startsWith("r7_jvm_"))
            {
                out.append(line, 0, line.lastIndexOf(' ')).append(" <number>");
            }
            else
            {
                out.append(line);
            }
            out.append('\n');
        }
        return out.toString();
    }
}
