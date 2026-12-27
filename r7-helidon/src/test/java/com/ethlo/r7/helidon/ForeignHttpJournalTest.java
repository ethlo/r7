package com.ethlo.r7.helidon;

import static org.assertj.core.api.Assertions.assertThat;

import java.io.IOException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.time.Duration;
import java.time.Instant;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.stream.Stream;

import org.junit.jupiter.api.DynamicTest;
import org.junit.jupiter.api.TestFactory;
import org.junit.jupiter.api.condition.EnabledIfSystemProperty;
import org.junit.jupiter.api.io.TempDir;

import com.ethlo.r7.compat.GoldenFiles;
import tools.jackson.databind.node.ObjectNode;

/**
 * What another gateway journaled of the scripts in {@code compat/http}, read by the Java tailer:
 * the exchanges {@link HttpCompatTest} found in the Java gateway's journal, down to the
 * differences {@link ScriptJournal#loosened} sets aside.
 * <p>
 * The Rust gateway's come from its own run of the scripts,
 * {@code R7_COMPAT_JOURNALS=<dir> cargo test -p r7-server --test http_compat}: its segments in
 * {@code <dir>/journals}, and in {@code <dir>/scripts.tsv} its ports, then every script with the
 * time it began (epoch nanoseconds) and whether its answers are compared at all.
 */
@EnabledIfSystemProperty(named = ForeignHttpJournalTest.PROPERTY, matches = ".+")
class ForeignHttpJournalTest
{
    static final String PROPERTY = "r7.compat.http.journals";

    @TempDir
    Path tmp;

    private record Script(String name, Instant began, boolean compared, List<ObjectNode> exchanges)
    {
    }

    @TestFactory
    Stream<DynamicTest> scripts() throws IOException
    {
        final Path dir = Path.of(System.getProperty(PROPERTY));
        final List<String[]> rows = Files.readAllLines(dir.resolve("scripts.tsv")).stream().map(line -> line.split("\t")).toList();
        final int gatewayPort = Integer.parseInt(rows.get(0)[1]);
        final int upstreamPort = Integer.parseInt(rows.get(1)[1]);
        final List<Script> scripts = new ArrayList<>();
        for (final String[] row : rows.subList(2, rows.size()))
        {
            final long nanos = Long.parseLong(row[1]);
            scripts.add(new Script(row[0], Instant.ofEpochSecond(nanos / 1_000_000_000, nanos % 1_000_000_000), Boolean.parseBoolean(row[2]), new ArrayList<>()));
        }
        final List<ObjectNode> unplaced = new ArrayList<>();
        try (ScriptJournal journal = new ScriptJournal(dir.resolve("journals"), this.tmp))
        {
            for (final ObjectNode exchange : journal.next())
            {
                if (exchange.has("start"))
                {
                    scriptAt(scripts, Instant.parse(exchange.get("start").asString())).exchanges.add(exchange);
                }
                else
                {
                    unplaced.add(exchange);
                }
            }
        }

        // Reads on from the first's checkpoint, which has it start at the oldest exchange without
        // an end, and gives up on every such exchange at once
        try (ScriptJournal journal = new ScriptJournal(dir.resolve("journals"), this.tmp, Duration.ofNanos(1)))
        {
            unplaced.addAll(journal.next());
        }

        final Map<String, DynamicTest> tests = new LinkedHashMap<>();
        tests.put("", DynamicTest.dynamicTest("nothing else is reported", () -> assertThat(unplaced).isEmpty()));
        for (final Script script : scripts)
        {
            if (script.compared)
            {
                tests.put(script.name, DynamicTest.dynamicTest(script.name, () -> compare(script, gatewayPort, upstreamPort)));
            }
        }
        return tests.values().stream();
    }

    private static void compare(final Script script, final int gatewayPort, final int upstreamPort) throws IOException
    {
        final String expected = Files.readString(GoldenFiles.root().resolve("http/scripts").resolve(script.name).resolve("expected-journal.json"));
        final String actual = ScriptJournal.text(script.exchanges, gatewayPort, upstreamPort);
        if (expected.equals(ScriptJournal.text(List.of(), gatewayPort, upstreamPort)))
        {
            // Helidon refused the request before the Java gateway saw it. One that hyper lets
            // through is refused by r7 itself, which has it on record.
            assertThat(script.exchanges).allSatisfy(exchange ->
            {
                assertThat(exchange.get("route_id").asString()).isEqualTo("<unrouted>");
                assertThat(exchange.get("client_response").get("status").asInt()).isGreaterThanOrEqualTo(400);
            });
            return;
        }
        assertThat(ScriptJournal.loosened(actual)).isEqualTo(ScriptJournal.loosened(expected));
    }

    /** The last script to begin by then: they run one after another. */
    private static Script scriptAt(final List<Script> scripts, final Instant start)
    {
        // The journal's times are in microseconds
        final List<Script> begun = scripts.stream().filter(s -> !s.began.minusNanos(1_000).isAfter(start)).toList();
        return begun.getLast();
    }
}
