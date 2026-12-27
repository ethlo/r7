package com.ethlo.r7.helidon;

import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Path;
import java.time.Duration;
import java.util.ArrayList;
import java.util.Iterator;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.TreeMap;
import java.util.regex.Pattern;

import com.ethlo.r7.journal.api.BodyChecksum;
import com.ethlo.r7.journal.api.ExchangeCompletionListener;
import com.ethlo.r7.journal.api.JournalExchange;
import com.ethlo.r7.journal.api.JournalIntegrityListener;
import com.ethlo.r7.journal.api.ReassemblyOptions;
import com.ethlo.r7.json.JsonLinesWriter;
import com.ethlo.r7.r7f.R7Tailer;
import tools.jackson.databind.JsonNode;
import tools.jackson.databind.ObjectMapper;
import tools.jackson.databind.SerializationFeature;
import tools.jackson.databind.json.JsonMapper;
import tools.jackson.databind.node.ArrayNode;
import tools.jackson.databind.node.ObjectNode;

/**
 * What a gateway journaled of the scripts in {@code compat/http}, as the tailer reads it: its
 * JSON lines with bodies, and whatever it reports besides, with the values that differ between
 * runs replaced.
 */
final class ScriptJournal implements AutoCloseable
{
    private static final ObjectMapper JSON = JsonMapper.builder().enable(SerializationFeature.INDENT_OUTPUT).build();
    private static final Pattern REQUEST_ID = Pattern.compile("[1-9A-HJ-NP-Za-km-z]{16}");

    private final ByteArrayOutputStream lines = new ByteArrayOutputStream();
    private final List<ObjectNode> reports = new ArrayList<>();
    private final R7Tailer tailer;

    ScriptJournal(final Path journals, final Path checkpoints) throws IOException
    {
        this(journals, checkpoints, Duration.ofDays(1));
    }

    /**
     * @param maxAge how long an exchange may be without its end before a tick reports it abandoned
     */
    ScriptJournal(final Path journals, final Path checkpoints, final Duration maxAge) throws IOException
    {
        final JsonLinesWriter json = new JsonLinesWriter(this.lines, true);
        final ExchangeCompletionListener exchanges = new ExchangeCompletionListener()
        {
            @Override
            public void onComplete(final JournalExchange exchange)
            {
                json.onComplete(exchange);
            }

            @Override
            public void onIncompleteEnd(final JournalExchange exchange, final IncompleteReason reason)
            {
                report("incomplete_end " + reason);
            }

            @Override
            public void onAbandoned(final JournalExchange exchange, final IncompleteReason reason)
            {
                report("abandoned " + reason);
            }

            @Override
            public void onOrphanedEnd(final String requestId)
            {
                report("orphaned_end");
            }

            @Override
            public void onOrphanedBody(final String requestId, final BodyKind kind)
            {
                report("orphaned_body " + kind);
            }

            @Override
            public void onChecksumMismatch(final JournalExchange exchange, final BodyKind kind, final BodyChecksum journaled, final BodyChecksum observed)
            {
                report("checksum_mismatch " + kind);
            }
        };
        final JournalIntegrityListener integrity = new JournalIntegrityListener()
        {
            @Override
            public void onEntriesMissing(final String segment, final long offset, final int expectedSequence, final int foundSequence, final int missingCount)
            {
                report("entries_missing " + missingCount);
            }

            @Override
            public void onCorruptRegion(final String segment, final long offset, final long bytesSkipped, final String reason)
            {
                report("corrupt_region " + reason);
            }

            @Override
            public void onSequenceRegression(final String segment, final long offset, final int expectedSequence, final int foundSequence)
            {
                report("sequence_regression");
            }

            @Override
            public void onSegmentQuarantined(final String segment, final String reason)
            {
                report("segment_quarantined " + reason);
            }
        };
        this.tailer = new R7Tailer(journals, checkpoints, exchanges, integrity, ReassemblyOptions.DEFAULTS.withMaxAge(maxAge));
    }

    private void report(final String event)
    {
        this.reports.add(JSON.createObjectNode().put("reported", event));
    }

    /**
     * The exchanges completed since the last call, oldest first, then what else was reported.
     */
    List<ObjectNode> next() throws IOException
    {
        this.tailer.runTick();
        final List<ObjectNode> result = new ArrayList<>();
        for (final String line : this.lines.toString(StandardCharsets.UTF_8).split("\n"))
        {
            if (!line.isEmpty())
            {
                result.add((ObjectNode) JSON.readTree(line));
            }
        }
        this.lines.reset();
        result.addAll(this.reports);
        this.reports.clear();
        return result;
    }

    @Override
    public void close()
    {
        this.tailer.shutdown();
    }

    /**
     * The exchanges as {@code expected-journal.json} holds them: request ids, times and ports
     * replaced by tokens.
     */
    static String text(final List<ObjectNode> exchanges, final int gatewayPort, final int upstreamPort)
    {
        final ArrayNode all = JSON.createArrayNode();
        for (final ObjectNode exchange : exchanges)
        {
            all.add(normalise(null, exchange));
        }
        return JSON.writeValueAsString(all)
                .replaceAll("(?<![0-9])" + gatewayPort + "(?![0-9])", "<gateway-port>")
                .replaceAll("(?<![0-9])" + upstreamPort + "(?![0-9])", "<upstream-port>")
                // The dead target's
                .replaceAll("127\\.0\\.0\\.1:[0-9]+", "127.0.0.1:<port>") + "\n";
    }

    private static JsonNode normalise(final String name, final JsonNode node)
    {
        switch (node)
        {
            case final ObjectNode object ->
            {
                final ObjectNode copy = JSON.createObjectNode();
                object.properties().forEach(e -> copy.set(e.getKey(), normalise(e.getKey(), e.getValue())));
                return copy;
            }
            case final ArrayNode array ->
            {
                final ArrayNode copy = JSON.createArrayNode();
                array.forEach(e -> copy.add(normalise(name, e)));
                return copy;
            }
            default ->
            {
                final String token = switch (name == null ? "" : name.toLowerCase(Locale.ROOT))
                {
                    case "start", "end", "first_byte" -> "<time>";
                    case "duration" -> "<duration>";
                    case "request_id" -> "<request-id>";
                    case "date" -> "<date>";
                    case "x-correlation-id", "x-request-id" -> REQUEST_ID.matcher(node.asString()).matches() ? "<request-id>" : null;
                    default -> null;
                };
                return token == null ? node : JSON.getNodeFactory().stringNode(token);
            }
        }
    }

    /**
     * An {@code expected-journal.json} with what another gateway may record differently set
     * aside: header names in lower case, the values of a repeated name together, and no order
     * among names.
     */
    static String loosened(final String text)
    {
        return JSON.writeValueAsString(loosened(null, JSON.readTree(text)));
    }

    private static JsonNode loosened(final String name, final JsonNode node)
    {
        if (node instanceof final ArrayNode array)
        {
            final ArrayNode copy = JSON.createArrayNode();
            array.forEach(e -> copy.add(loosened(null, e)));
            return copy;
        }
        if (!(node instanceof final ObjectNode object))
        {
            return node;
        }
        final ObjectNode copy = JSON.createObjectNode();
        if (name != null && name.startsWith("headers"))
        {
            final Map<String, ArrayNode> values = new TreeMap<>();
            object.properties().forEach(e -> e.getValue().forEach(v -> values.computeIfAbsent(e.getKey().toLowerCase(Locale.ROOT), k -> JSON.createArrayNode()).add(v)));
            values.forEach(copy::set);
            return copy;
        }
        for (final Iterator<Map.Entry<String, JsonNode>> it = object.properties().iterator(); it.hasNext(); )
        {
            final Map.Entry<String, JsonNode> e = it.next();
            copy.set(e.getKey(), loosened(e.getKey(), e.getValue()));
        }
        return copy;
    }
}
