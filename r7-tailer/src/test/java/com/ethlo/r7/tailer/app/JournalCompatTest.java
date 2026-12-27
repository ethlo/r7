package com.ethlo.r7.tailer.app;

import static org.assertj.core.api.Assertions.assertThat;

import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.UncheckedIOException;
import java.net.InetAddress;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.nio.channels.FileChannel;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.StandardOpenOption;
import java.time.Duration;
import java.util.Arrays;
import java.util.List;
import java.util.stream.Stream;
import java.util.zip.CRC32C;

import org.junit.jupiter.api.BeforeAll;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.condition.EnabledIfSystemProperty;
import org.junit.jupiter.api.io.TempDir;
import org.junit.jupiter.params.ParameterizedTest;
import org.junit.jupiter.params.provider.MethodSource;

import com.ethlo.r7.api.IpSource;
import com.ethlo.r7.compat.GoldenFiles;
import com.ethlo.r7.journal.api.BodyChecksum;
import com.ethlo.r7.journal.api.ExchangeCompletionListener;
import com.ethlo.r7.journal.api.JournalExchange;
import com.ethlo.r7.journal.api.JournalIntegrityListener;
import com.ethlo.r7.journal.api.JournalLevel;
import com.ethlo.r7.journal.api.ReassemblyOptions;
import com.ethlo.r7.json.JsonLinesWriter;
import com.ethlo.r7.r7f.R7Tailer;
import com.ethlo.r7.r7f.R7fConstants;
import com.ethlo.r7.r7f.R7fJournal;
import com.ethlo.r7.r7f.R7fJournalProvider;
import com.ethlo.r7.util.FastGatewayAttributes;
import com.ethlo.r7.util.MutableFastGatewayHeaders;
import tools.jackson.databind.ObjectMapper;
import tools.jackson.databind.SerializationFeature;
import tools.jackson.databind.json.JsonMapper;
import tools.jackson.databind.node.ArrayNode;
import tools.jackson.databind.node.ObjectNode;

/**
 * Golden journals in {@code compat/journal} (see {@code compat/README.md}): segments the Java
 * writer produced, some of them damaged on purpose, and what the Java tailer makes of them. The
 * JSON lines it writes, with and without bodies, the exchanges it gives up on, and the damage it
 * reports. Another reader of the r7f format must report the same.
 * <p>
 * The segments themselves carry the wall-clock time they were created at, so they are inputs,
 * not generated on every run: {@code -Dr7.compat.journal.generate=true} writes them anew. The
 * expected results are checked, or written with {@code -Dr7.compat.write=true}, as usual.
 */
class JournalCompatTest
{
    static final String GENERATE_PROPERTY = "r7.compat.journal.generate";

    /**
     * A directory of journals another writer made of the same entries, one per case it holds
     * ({@code <dir>/codec0/segments}, {@code <dir>/codec2/segments}): the Rust writer's, from
     * {@code cargo run -p r7-journal --example rewrite_corpus}. Each must read exactly as the
     * Java-written case of its name.
     */
    static final String FOREIGN_PROPERTY = "r7.compat.journal.foreign";

    private static final Path ROOT = GoldenFiles.root().resolve("journal");
    private static final ObjectMapper JSON = JsonMapper.builder().enable(SerializationFeature.INDENT_OUTPUT).build();

    /**
     * 256 KB: eight 32 KB blocks, so that a damaged block leaves intact ones on either side.
     */
    private static final long SEGMENT_SIZE = 8 * 32 * 1024;

    /**
     * Every exchange starts at this time (epoch nanoseconds, 2026-01-01T00:00:00Z), one
     * millisecond apart.
     */
    private static final long START_NANOS = 1_767_225_600_000_000_000L;

    /**
     * Stands in for the fingerprint the gateway writes in place of a value it redacts. The
     * reader never checks one, so its value is arbitrary.
     */
    private static final String FINGERPRINT = "fp:R5XU2m_VAik";

    @TempDir
    Path tmp;

    static List<Path> cases()
    {
        return GoldenFiles.caseDirectories(ROOT);
    }

    @Test
    void thereAreGoldenJournals()
    {
        assertThat(cases()).as("golden journals; generate them with -D" + GENERATE_PROPERTY + "=true").isNotEmpty();
    }

    /**
     * Before any case is read, so that a run with both this and {@code r7.compat.write} writes
     * the expected results from the new segments.
     */
    @BeforeAll
    static void generate() throws IOException
    {
        if (!Boolean.getBoolean(GENERATE_PROPERTY))
        {
            return;
        }
        final Path plain = writeJournal("codec0", 0);
        writeJournal("codec2", 1);

        damaged(plain, "damaged-crc", segment ->
        {
            // A byte inside the first fragment's payload: its CRC no longer matches
            flip(segment, R7fConstants.PREAMBLE_SIZE + 64);
        });
        damaged(plain, "damaged-zeroed-block", segment -> zero(segment, 32 * 1024, 32 * 1024));
        damaged(plain, "damaged-no-seal", segment -> zero(segment, 22, 4));
        damaged(plain, "damaged-truncated", segment -> truncate(segment, 40 * 1024));
    }

    @ParameterizedTest(name = "{0}")
    @MethodSource("cases")
    void tailer(final Path caseDir) throws IOException
    {
        assertThat(GoldenFiles.check(caseDir.resolve("expected.jsonl"), read(caseDir, false).lines)).isNull();
        final Reading withBodies = read(caseDir, true);
        assertThat(GoldenFiles.check(caseDir.resolve("expected-with-bodies.jsonl"), withBodies.lines)).isNull();
        assertThat(GoldenFiles.check(caseDir.resolve("expected-report.json"), JSON.writeValueAsString(withBodies.report) + "\n")).isNull();
    }

    static List<Path> foreignCases() throws IOException
    {
        try (Stream<Path> cases = Files.list(Path.of(System.getProperty(FOREIGN_PROPERTY))))
        {
            return cases.filter(Files::isDirectory).sorted().toList();
        }
    }

    /**
     * Journals written by another implementation from the golden entries: the same lines, the
     * same bodies and nothing reported, whatever segments and batches the writer chose.
     */
    @ParameterizedTest(name = "{0}")
    @MethodSource("foreignCases")
    @EnabledIfSystemProperty(named = FOREIGN_PROPERTY, matches = ".+")
    void foreignWriter(final Path foreignCase) throws IOException
    {
        final Path golden = ROOT.resolve(foreignCase.getFileName().toString());
        assertThat(read(foreignCase, false).lines).isEqualTo(Files.readString(golden.resolve("expected.jsonl")));
        final Reading withBodies = read(foreignCase, true);
        assertThat(withBodies.lines).isEqualTo(Files.readString(golden.resolve("expected-with-bodies.jsonl")));
        assertThat(JSON.writeValueAsString(withBodies.report) + "\n").isEqualTo(Files.readString(golden.resolve("expected-report.json")));
    }

    private record Reading(String lines, ObjectNode report)
    {
    }

    /**
     * One tick of a fresh tailer over a copy of the case's segments, as the tailer reads a
     * directory it has not seen before.
     */
    private Reading read(final Path caseDir, final boolean bodies) throws IOException
    {
        final Path journals = Files.createDirectories(this.tmp.resolve(caseDir.getFileName() + (bodies ? "-bodies" : "")));
        try (Stream<Path> files = Files.list(caseDir.resolve("segments")))
        {
            for (final Path file : files.sorted().toList())
            {
                Files.copy(file, journals.resolve(file.getFileName()));
            }
        }
        final ByteArrayOutputStream out = new ByteArrayOutputStream();
        final JsonLinesWriter json = new JsonLinesWriter(out, bodies);
        final ObjectNode report = JSON.createObjectNode();
        final ArrayNode incomplete = report.putArray("incomplete");
        final ArrayNode integrity = report.putArray("integrity");
        final ExchangeCompletionListener listener = new ExchangeCompletionListener()
        {
            @Override
            public void onComplete(final JournalExchange exchange)
            {
                json.onComplete(exchange);
            }

            @Override
            public void onIncompleteEnd(final JournalExchange exchange, final ExchangeCompletionListener.IncompleteReason reason)
            {
                incomplete.addObject().put("event", "incomplete_end").put("request_id", exchange.getRequestId()).put("reason", reason.name());
            }

            @Override
            public void onAbandoned(final JournalExchange exchange, final ExchangeCompletionListener.IncompleteReason reason)
            {
                incomplete.addObject().put("event", "abandoned").put("request_id", exchange.getRequestId()).put("reason", reason.name());
            }

            @Override
            public void onOrphanedEnd(final String requestId)
            {
                incomplete.addObject().put("event", "orphaned_end").put("request_id", requestId);
            }

            @Override
            public void onOrphanedBody(final String requestId, final ExchangeCompletionListener.BodyKind kind)
            {
                incomplete.addObject().put("event", "orphaned_body").put("request_id", requestId).put("kind", kind.name());
            }

            @Override
            public void onChecksumMismatch(final JournalExchange exchange, final ExchangeCompletionListener.BodyKind kind, final BodyChecksum journaled, final BodyChecksum observed)
            {
                incomplete.addObject().put("event", "checksum_mismatch").put("request_id", exchange.getRequestId()).put("kind", kind.name())
                        .put("journaled", journaled.toString()).put("observed", observed.toString());
            }
        };
        final JournalIntegrityListener recorder = new JournalIntegrityListener()
        {
            @Override
            public void onEntriesMissing(final String segment, final long offset, final int expectedSequence, final int foundSequence, final int missingCount)
            {
                integrity.addObject().put("event", "entries_missing").put("segment", segment).put("offset", offset)
                        .put("expected_sequence", expectedSequence).put("found_sequence", foundSequence).put("missing", missingCount);
            }

            @Override
            public void onCorruptRegion(final String segment, final long offset, final long bytesSkipped, final String reason)
            {
                integrity.addObject().put("event", "corrupt_region").put("segment", segment).put("offset", offset)
                        .put("bytes_skipped", bytesSkipped).put("reason", reason);
            }

            @Override
            public void onSequenceRegression(final String segment, final long offset, final int expectedSequence, final int foundSequence)
            {
                integrity.addObject().put("event", "sequence_regression").put("segment", segment).put("offset", offset)
                        .put("expected_sequence", expectedSequence).put("found_sequence", foundSequence);
            }

            @Override
            public void onSegmentQuarantined(final String segment, final String reason)
            {
                integrity.addObject().put("event", "segment_quarantined").put("segment", segment).put("reason", reason);
            }
        };
        final R7Tailer tailer = new R7Tailer(journals, this.tmp.resolve("checkpoints-" + journals.getFileName()), listener, recorder,
                ReassemblyOptions.DEFAULTS.withMaxAge(Duration.ofDays(3650)));
        tailer.runTick();
        tailer.shutdown();
        return new Reading(out.toString(StandardCharsets.UTF_8), report);
    }

    /**
     * Writes a journal with every kind of event the gateway writes, as the gateway gates and
     * redacts them: METADATA without headers or bodies, HEADERS without bodies, FULL with both,
     * unsafe header and query values fingerprinted. Bodies in
     * one chunk and in several, a body larger than a block, header deltas, a refused upstream
     * head, attributes, truncation flags and an exchange that never ends. Enough of them that the
     * shard rotates, so there are sealed segments, and closed, so the last is sealed too.
     */
    private static Path writeJournal(final String name, final int compressionLevel) throws IOException
    {
        final Path caseDir = ROOT.resolve(name);
        final Path segments = caseDir.resolve("segments");
        deleteRecursively(segments);
        Files.createDirectories(segments);
        final R7fJournal journal = new R7fJournal(new R7fJournalProvider(segments, 0, SEGMENT_SIZE, false, compressionLevel));
        try
        {
            final JournalLevel[] levels = {JournalLevel.METADATA, JournalLevel.HEADERS, JournalLevel.FULL};
            for (int i = 0; i < 48; i++)
            {
                exchange(journal, i, levels[i % levels.length]);
            }
            // Started and never ended: a reader keeps it open, and reports nothing for it
            final String unfinished = "unfinished000001";
            journal.clientRequest(JournalLevel.HEADERS, unfinished, ascii("GET /never-ends HTTP/1.1"), headers("Host", "api.example.com"),
                    InetAddress.getByName("192.0.2.9"), IpSource.SOCKET);
        }
        finally
        {
            journal.close();
        }
        try (Stream<Path> files = Files.list(segments))
        {
            // The writer's own bookkeeping (shard-0.seq, shard-0.ctl) is not part of the format
            for (final Path file : files.filter(f -> !f.getFileName().toString().endsWith(".r7f")).toList())
            {
                Files.delete(file);
            }
        }
        return caseDir;
    }

    private static void exchange(final R7fJournal journal, final int i, final JournalLevel level) throws IOException
    {
        final String id = "golden%010d".formatted(i);
        final boolean headers = level != JournalLevel.METADATA;
        final boolean bodies = level == JournalLevel.FULL;
        final boolean post = i % 3 == 2 || i % 5 == 1;
        final String path = "/api/items/" + i + (i % 4 == 0 ? "?page=2&token=" + FINGERPRINT : "");
        final MutableFastGatewayHeaders request = headers ? headers("Host", "api.example.com", "User-Agent", "compat/1.0", "Accept", "application/json",
                "Authorization", FINGERPRINT, "Cookie", FINGERPRINT) : new MutableFastGatewayHeaders();
        if (post && headers)
        {
            request.add("Content-Type", "application/json");
        }
        journal.clientRequest(level, id, ascii((post ? "POST " : "GET ") + path + " HTTP/1.1"), request,
                InetAddress.getByName(i % 5 == 0 ? "2001:db8::" + (i + 1) : "192.0.2." + (i + 1)), i % 5 == 0 ? IpSource.X_FORWARDED_FOR : IpSource.SOCKET);

        final CRC32C requestCrc = new CRC32C();
        long requestBodyBytes = 0;
        if (post)
        {
            final byte[] body = ("{\"item\":" + i + ",\"name\":\"æøå\"}").getBytes(StandardCharsets.UTF_8);
            if (bodies)
            {
                journal.requestBody(id, ByteBuffer.wrap(body));
            }
            requestCrc.update(body);
            requestBodyBytes = body.length;
        }

        final MutableFastGatewayHeaders upstream = headers ? headers("Host", "backend:8080", "User-Agent", "compat/1.0", "Accept", "application/json",
                "Authorization", FINGERPRINT, "Cookie", FINGERPRINT, "X-Forwarded-For", "192.0.2." + (i + 1), "X-Forwarded-Proto", "http") : new MutableFastGatewayHeaders();
        if (post && headers)
        {
            upstream.add("Content-Type", "application/json");
        }
        journal.upstreamRequest(level, id, ascii((post ? "POST " : "GET ") + path.replace("/api", "") + " HTTP/1.1"), upstream, request);

        // One upstream head r7 refused to relay, answered with a 502 of its own
        final boolean refused = i == 8;
        final int upstreamStatus = post ? 201 : (i % 11 == 0 ? 404 : 200);
        final int status = refused ? 502 : upstreamStatus;
        final MutableFastGatewayHeaders upstreamResponse = headers
                ? headers("Content-Type", "application/json", "Set-Cookie", FINGERPRINT, "ETag", "\"v" + i + "\"") : new MutableFastGatewayHeaders();
        journal.upstreamResponse(level, id, upstreamStatus, ascii("HTTP/1.1 " + upstreamStatus + " " + reason(upstreamStatus)), upstreamResponse, !refused);
        final MutableFastGatewayHeaders clientResponse = headers ? headers("Content-Type", "application/json", "Set-Cookie", FINGERPRINT, "ETag", "\"v" + i + "\"",
                "X-Request-Id", id) : new MutableFastGatewayHeaders();
        journal.clientResponse(level, id, status, ascii("HTTP/1.1 " + status + " " + reason(status)), clientResponse, upstreamResponse);

        // Every sixth body spans more than a block, so its entry is split into fragments
        final int size = i % 6 == 5 ? 40_000 : 200 + i * 37;
        final byte[] body = new byte[size];
        for (int b = 0; b < size; b++)
        {
            body[b] = (byte) ('a' + (b + i) % 26);
        }
        final CRC32C responseCrc = new CRC32C();
        final int chunks = i % 2 == 0 ? 1 : 3;
        for (int c = 0; c < chunks; c++)
        {
            final byte[] chunk = Arrays.copyOfRange(body, c * size / chunks, (c + 1) * size / chunks);
            if (bodies)
            {
                journal.responseBody(id, ByteBuffer.wrap(chunk));
            }
            responseCrc.update(chunk);
        }

        final FastGatewayAttributes attributes = new FastGatewayAttributes();
        attributes.add("gateway.route", "items");
        if (i % 4 == 0)
        {
            attributes.add("gateway.journal.rule", "routes.items.journal.on_response[0]");
        }
        final long start = START_NANOS + i * 1_000_000L;
        journal.endExchange(id, attributes, start, start + 900_000, status, 180, requestBodyBytes, 140, size, start + 100_000, start + 400_000, start + 800_000,
                post && bodies ? BodyChecksum.of(requestCrc) : BodyChecksum.NOT_RECORDED, bodies ? BodyChecksum.of(responseCrc) : BodyChecksum.NOT_RECORDED,
                false, bodies && i == 23);
    }

    private static String reason(final int status)
    {
        return switch (status)
        {
            case 200 -> "OK";
            case 201 -> "Created";
            case 404 -> "Not Found";
            case 502 -> "Bad Gateway";
            default -> "Unknown";
        };
    }

    private interface Damage
    {
        void apply(Path segment) throws IOException;
    }

    /**
     * A copy of {@code source}'s segments with damage done to its first segment.
     */
    private static void damaged(final Path source, final String name, final Damage damage) throws IOException
    {
        final Path segments = ROOT.resolve(name).resolve("segments");
        deleteRecursively(segments);
        Files.createDirectories(segments);
        final List<Path> files;
        try (Stream<Path> list = Files.list(source.resolve("segments")))
        {
            files = list.sorted().toList();
        }
        for (final Path file : files)
        {
            Files.copy(file, segments.resolve(file.getFileName()));
        }
        damage.apply(segments.resolve(files.getFirst().getFileName()));
    }

    private static void flip(final Path file, final long offset) throws IOException
    {
        try (FileChannel channel = FileChannel.open(file, StandardOpenOption.READ, StandardOpenOption.WRITE))
        {
            final ByteBuffer one = ByteBuffer.allocate(1);
            channel.read(one, offset);
            one.put(0, (byte) (one.get(0) ^ 0x55)).rewind();
            channel.write(one, offset);
        }
    }

    private static void zero(final Path file, final long offset, final int length) throws IOException
    {
        try (FileChannel channel = FileChannel.open(file, StandardOpenOption.WRITE))
        {
            channel.write(ByteBuffer.allocate(length).order(ByteOrder.BIG_ENDIAN), offset);
        }
    }

    private static void truncate(final Path file, final long size) throws IOException
    {
        try (FileChannel channel = FileChannel.open(file, StandardOpenOption.WRITE))
        {
            channel.truncate(size);
        }
    }

    private static MutableFastGatewayHeaders headers(final String... namesAndValues)
    {
        final MutableFastGatewayHeaders headers = new MutableFastGatewayHeaders();
        for (int i = 0; i < namesAndValues.length; i += 2)
        {
            headers.add(namesAndValues[i], namesAndValues[i + 1]);
        }
        return headers;
    }

    private static ByteBuffer ascii(final String text)
    {
        return ByteBuffer.wrap(text.getBytes(StandardCharsets.ISO_8859_1));
    }

    private static void deleteRecursively(final Path dir)
    {
        if (!Files.exists(dir))
        {
            return;
        }
        try (Stream<Path> walk = Files.walk(dir))
        {
            for (final Path p : walk.sorted((a, b) -> b.getNameCount() - a.getNameCount()).toList())
            {
                Files.delete(p);
            }
        }
        catch (IOException e)
        {
            throw new UncheckedIOException(e);
        }
    }
}
