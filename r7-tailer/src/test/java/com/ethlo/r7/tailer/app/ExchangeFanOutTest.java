package com.ethlo.r7.tailer.app;

import static org.assertj.core.api.Assertions.assertThat;
import static org.assertj.core.api.Assertions.assertThatThrownBy;

import java.io.ByteArrayInputStream;
import java.io.ByteArrayOutputStream;
import java.io.FilterOutputStream;
import java.io.IOException;
import java.io.OutputStream;
import java.net.InetAddress;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.Arrays;
import java.util.List;
import java.util.regex.Pattern;
import java.util.stream.Stream;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import com.ethlo.r7.api.IpSource;
import com.ethlo.r7.journal.api.BodyChecksum;
import com.ethlo.r7.journal.api.ExchangeCompletionListener;
import com.ethlo.r7.journal.api.JournalExchange;
import com.ethlo.r7.journal.api.JournalLevel;
import com.ethlo.r7.json.JsonLinesWriter;
import com.ethlo.r7.tailer.files.SealedFileWriter;
import com.ethlo.r7.tailer.json.BodyFiles;
import com.ethlo.r7.util.FastGatewayAttributes;
import com.ethlo.r7.util.MutableFastGatewayHeaders;
import com.ethlo.r7.warc.PayloadDedupIndex;
import com.ethlo.r7.warc.WarcExchangeWriter;
import com.ethlo.r7.warc.WarcFileWriter;
import com.github.luben.zstd.ZstdInputStream;
import tools.jackson.databind.JsonNode;
import tools.jackson.databind.json.JsonMapper;

class ExchangeFanOutTest
{
    private static final JsonMapper MAPPER = JsonMapper.builder().build();
    private static final long HOUR = 3_600_000L;

    @TempDir
    Path dir;

    /**
     * The JSON line carries the WARC location of its exchange, and the bytes there are exactly
     * that exchange's records.
     */
    @Test
    void theJsonLinePointsAtTheExchangesWarcRecords() throws IOException
    {
        final ByteArrayOutputStream json = new ByteArrayOutputStream();
        try (WarcFileWriter files = warcFiles())
        {
            final ExchangeFanOut fanOut = fanOut(files, WarcOutputConfig.Exchanges.ALL, json);
            fanOut.onComplete(exchange("req-1", "first body"));
            fanOut.onComplete(exchange("req-2", "second body"));
        }

        final JsonNode line = MAPPER.readTree(lines(json).get(1));
        assertThat(line.path("client_response").has("body")).as("the body is in the WARC file").isFalse();
        final JsonNode warc = line.path("warc");
        final byte[] file = Files.readAllBytes(dir.resolve(warc.path("file").asString()));
        final int offset = Math.toIntExact(warc.path("offset").asLong());
        final byte[] slice = Arrays.copyOfRange(file, offset, offset + Math.toIntExact(warc.path("length").asLong()));
        final String records = new String(new ZstdInputStream(new ByteArrayInputStream(slice)).readAllBytes(), StandardCharsets.UTF_8);
        assertThat(records).contains("req-2").contains("second body").doesNotContain("req-1");
    }

    /**
     * A JSON line that fails after the WARC records were written takes them back, so the retry
     * archives the exchange once, not twice. The dedup index learns nothing from the failed
     * attempt either: the retry stores the body rather than a revisit of records taken back.
     */
    @Test
    void aFailedJsonLineTakesBackTheExchangesWarcRecords() throws IOException
    {
        final ByteArrayOutputStream json = new ByteArrayOutputStream();
        try (WarcFileWriter files = warcFiles())
        {
            final ExchangeFanOut fanOut = fanOut(files, WarcOutputConfig.Exchanges.ALL, new FailOnce(json));
            final JournalExchange exchange = exchange("req-1", "the body");

            assertThatThrownBy(() -> fanOut.onComplete(exchange)).isInstanceOf(RuntimeException.class);
            fanOut.onComplete(exchange);
        }

        assertThat(lines(json)).hasSize(1);
        final String warc = warcText();
        assertThat(count(warc, "WARC-Type: response")).as("archived once").isEqualTo(1);
        assertThat(warc).doesNotContain("WARC-Type: revisit").contains("the body");
    }

    /**
     * Standard output can deliver a line and then fail. The records that line points at stay, and
     * every retry of the exchange points at them: nothing a delivered line names is overwritten,
     * and a stdout that stays broken does not archive the exchange over and over.
     */
    @Test
    void aLineThatMayHaveGotOutKeepsTheExchangesWarcRecords() throws IOException
    {
        final ByteArrayOutputStream json = new ByteArrayOutputStream();
        try (WarcFileWriter files = warcFiles())
        {
            final ExchangeFanOut fanOut = fanOut(files, WarcOutputConfig.Exchanges.ALL, new DeliverThenFail(json, 3));
            final JournalExchange exchange = exchange("req-1", "the body");

            for (int attempt = 0; attempt < 3; attempt++)
            {
                assertThatThrownBy(() -> fanOut.onComplete(exchange)).isInstanceOf(JsonLinesWriter.LineMayHaveGotOutException.class);
            }
            fanOut.onComplete(exchange);
            fanOut.onComplete(exchange("req-2", "another body"));
        }

        final List<String> lines = lines(json);
        assertThat(lines).hasSize(5);
        final JsonNode delivered = MAPPER.readTree(lines.getFirst()).path("warc");
        for (final String line : lines.subList(1, 4))
        {
            assertThat(MAPPER.readTree(line).path("warc")).isEqualTo(delivered);
        }
        assertThat(MAPPER.readTree(lines.get(4)).path("warc").path("offset").asLong())
                .isGreaterThan(delivered.path("offset").asLong());
        final String warc = warcText();
        assertThat(count(warc, "WARC-Type: response")).as("each exchange archived once").isEqualTo(2);
        assertThat(warc).contains("the body").contains("another body");
    }

    /**
     * The reader moves on to other shards after a refused entry, so retries interleave: each
     * exchange keeps its own records until its line is written.
     */
    @Test
    void interleavedRetriesEachKeepTheirRecords() throws IOException
    {
        final ByteArrayOutputStream json = new ByteArrayOutputStream();
        try (WarcFileWriter files = warcFiles())
        {
            final ExchangeFanOut fanOut = fanOut(files, WarcOutputConfig.Exchanges.ALL, new DeliverThenFail(json, 4));
            final JournalExchange a = exchange("req-a", "body a");
            final JournalExchange b = exchange("req-b", "body b");
            for (int round = 0; round < 2; round++)
            {
                assertThatThrownBy(() -> fanOut.onComplete(a)).isInstanceOf(JsonLinesWriter.LineMayHaveGotOutException.class);
                assertThatThrownBy(() -> fanOut.onComplete(b)).isInstanceOf(JsonLinesWriter.LineMayHaveGotOutException.class);
            }
            fanOut.onComplete(a);
            fanOut.onComplete(b);
        }

        final List<String> lines = lines(json);
        assertThat(lines).hasSize(6);
        assertThat(MAPPER.readTree(lines.get(4)).path("warc")).isEqualTo(MAPPER.readTree(lines.get(0)).path("warc"));
        assertThat(MAPPER.readTree(lines.get(5)).path("warc")).isEqualTo(MAPPER.readTree(lines.get(1)).path("warc"));
        assertThat(count(warcText(), "WARC-Type: response")).as("each exchange archived once").isEqualTo(2);
    }

    /**
     * With {@code exchanges: with_body}, only exchanges with a captured body get WARC records;
     * the others are in the JSON output alone, with no pointer.
     */
    @Test
    void withBodyArchivesOnlyExchangesThatHaveOne() throws IOException
    {
        final ByteArrayOutputStream json = new ByteArrayOutputStream();
        try (WarcFileWriter files = warcFiles())
        {
            final ExchangeFanOut fanOut = fanOut(files, WarcOutputConfig.Exchanges.WITH_BODY, json);
            fanOut.onComplete(exchange("req-empty", null));
            fanOut.onComplete(exchange("req-body", "a body"));
        }

        final List<String> lines = lines(json);
        assertThat(MAPPER.readTree(lines.get(0)).has("warc")).isFalse();
        assertThat(MAPPER.readTree(lines.get(1)).has("warc")).isTrue();
        assertThat(warcText()).contains("req-body").doesNotContain("req-empty");
    }

    /**
     * With {@code warc.bodies: false} the records keep headers and say which body there was
     * (truncated, with its digest), and the JSON line carries the body beside its pointer. A
     * repeated body is not a revisit: nothing was stored to refer to.
     */
    @Test
    void warcWithoutBodiesLeavesThemToTheJsonLine() throws IOException
    {
        final ByteArrayOutputStream json = new ByteArrayOutputStream();
        try (WarcFileWriter files = warcFiles())
        {
            final ExchangeFanOut fanOut = fanOut(files, false, new JsonLinesWriter(json, true));
            fanOut.onComplete(exchange("req-1", "same body"));
            fanOut.onComplete(exchange("req-2", "same body"));
        }

        for (final String text : lines(json))
        {
            final JsonNode line = MAPPER.readTree(text);
            assertThat(line.has("warc")).isTrue();
            assertThat(line.path("client_response").has("body")).as("the body is in the line").isTrue();
        }
        final String warc = warcText();
        assertThat(warc).doesNotContain("same body").doesNotContain("WARC-Type: revisit");
        assertThat(count(warc, "WARC-Truncated: unspecified")).isEqualTo(2);
        assertThat(count(warc, "WARC-Payload-Digest:")).isEqualTo(2);
    }

    /**
     * The WARC records are of the heads that were journaled, so a body whose head was lost is in
     * none of them.
     */
    @Test
    void aBodyWhoseHeadWasLostIsInTheJsonLine() throws IOException
    {
        final ByteArrayOutputStream json = new ByteArrayOutputStream();
        try (WarcFileWriter files = warcFiles())
        {
            final ExchangeFanOut fanOut = fanOut(files, true, new JsonLinesWriter(json, true));
            fanOut.onComplete(exchange("req-1", "stored in the archive"));
            final JournalExchange lost = exchange("req-2", "stored in the line");
            lost.appendRequestBody(ByteBuffer.wrap("uploaded, and archived".getBytes(StandardCharsets.UTF_8)));
            lost.setClientResponse(null, JournalLevel.FULL, null);
            fanOut.onComplete(lost);
        }

        final List<String> lines = lines(json);
        assertThat(MAPPER.readTree(lines.get(0)).path("client_response").has("body")).isFalse();
        assertThat(MAPPER.readTree(lines.get(1)).has("warc")).isTrue();
        assertThat(MAPPER.readTree(lines.get(1)).path("client_response").has("body")).isTrue();
        assertThat(MAPPER.readTree(lines.get(1)).path("client_request").has("body")).as("stored once").isFalse();
        assertThat(warcText()).contains("stored in the archive", "uploaded, and archived").doesNotContain("stored in the line");
    }

    /**
     * Damaged bytes are never archived, so they are in the line, beside the checksum they fail.
     */
    @Test
    void aDamagedBodyIsInTheJsonLine() throws IOException
    {
        final ByteArrayOutputStream json = new ByteArrayOutputStream();
        try (WarcFileWriter files = warcFiles())
        {
            final WarcExchangeWriter warc = new WarcExchangeWriter(files, new PayloadDedupIndex(16), true);
            final ExchangeFanOut fanOut = new ExchangeFanOut(warc, WarcOutputConfig.Exchanges.ALL, new JsonLinesWriter(json, true));
            final JournalExchange damaged = exchange("req-1", "not what was sent");
            final BodyChecksum journaled = BodyChecksum.ofUnsigned32(1);
            damaged.setJournalChecksums(BodyChecksum.NOT_RECORDED, journaled);
            fanOut.onChecksumMismatch(damaged, ExchangeCompletionListener.BodyKind.RESPONSE, journaled, damaged.getObservedResponseChecksum());
            fanOut.onComplete(damaged);
        }

        final JsonNode response = MAPPER.readTree(lines(json).getFirst()).path("client_response");
        assertThat(response.has("body")).isTrue();
        assertThat(response.has("observed_checksum")).isTrue();
        assertThat(warcText()).contains("WARC-R7-Checksum-Mismatch: true").doesNotContain("not what was sent");
    }

    /**
     * Bodies off on both outputs: no body is stored anywhere, and both still say there was one.
     */
    @Test
    void bodiesOffEverywhereStoresNone() throws IOException
    {
        final ByteArrayOutputStream json = new ByteArrayOutputStream();
        try (WarcFileWriter files = warcFiles())
        {
            fanOut(files, false, new JsonLinesWriter(json, false)).onComplete(exchange("req-1", "a body"));
        }

        final JsonNode line = MAPPER.readTree(lines(json).getFirst());
        assertThat(line.path("client_response").has("body")).isFalse();
        assertThat(line.path("client_response").path("body_bytes").asLong()).isEqualTo(6);
        assertThat(warcText()).doesNotContain("a body").contains("WARC-Payload-Digest:");
    }

    /**
     * Headers-only WARC beside body files: the line points at both, and the body is in the body
     * file only.
     */
    @Test
    void headersOnlyWarcBesideBodyFiles() throws IOException
    {
        final ByteArrayOutputStream json = new ByteArrayOutputStream();
        final Path bodies = Files.createDirectory(dir.resolve("bodies"));
        try (WarcFileWriter files = warcFiles(); BodyFiles bodyFiles = new BodyFiles(bodies, "r7", SealedFileWriter.MIN_ROLLOVER_SIZE, HOUR, 3, 16))
        {
            fanOut(files, false, new JsonLinesWriter(json, bodyFiles)).onComplete(exchange("req-1", "a body"));
        }

        final JsonNode line = MAPPER.readTree(lines(json).getFirst());
        assertThat(line.has("warc")).isTrue();
        assertThat(line.path("client_response").has("body")).isFalse();
        final JsonNode ref = line.path("client_response").path("body_ref");
        final byte[] file = Files.readAllBytes(bodies.resolve(ref.path("file").asString()));
        try (ZstdInputStream in = new ZstdInputStream(new ByteArrayInputStream(file, (int) ref.path("offset").asLong(), (int) ref.path("length").asLong())))
        {
            assertThat(new String(in.readAllBytes(), StandardCharsets.UTF_8)).isEqualTo("a body");
        }
        assertThat(warcText()).doesNotContain("a body");
    }

    @Test
    void warcAloneWritesNoJson() throws IOException
    {
        try (WarcFileWriter files = warcFiles())
        {
            new ExchangeFanOut(new WarcExchangeWriter(files, new PayloadDedupIndex(16)), WarcOutputConfig.Exchanges.ALL, null)
                    .onComplete(exchange("req-1", "a body"));
        }
        assertThat(warcText()).contains("req-1");
    }

    private WarcFileWriter warcFiles() throws IOException
    {
        return new WarcFileWriter(dir, "r7", SealedFileWriter.MIN_ROLLOVER_SIZE, HOUR, 3);
    }

    private static ExchangeFanOut fanOut(final WarcFileWriter files, final WarcOutputConfig.Exchanges exchanges, final OutputStream json)
    {
        return new ExchangeFanOut(new WarcExchangeWriter(files, new PayloadDedupIndex(16)), exchanges, new JsonLinesWriter(json));
    }

    private static ExchangeFanOut fanOut(final WarcFileWriter files, final boolean warcBodies, final JsonLinesWriter json)
    {
        return new ExchangeFanOut(new WarcExchangeWriter(files, new PayloadDedupIndex(16), warcBodies), WarcOutputConfig.Exchanges.ALL, json);
    }

    private static JournalExchange exchange(final String requestId, final String responseBody)
    {
        final JournalExchange exchange = new JournalExchange(requestId);
        exchange.setClientRequest("GET /" + requestId + " HTTP/1.1", JournalLevel.FULL,
                new MutableFastGatewayHeaders(), InetAddress.getLoopbackAddress(), IpSource.SOCKET);
        exchange.setClientResponse("HTTP/1.1 200 OK", JournalLevel.FULL, new MutableFastGatewayHeaders());
        final byte[] body = responseBody != null ? responseBody.getBytes(StandardCharsets.UTF_8) : new byte[0];
        if (body.length > 0)
        {
            exchange.appendResponseBody(ByteBuffer.wrap(body));
        }
        exchange.setTiming(1L, 2L, -1L, -1L, -1L);
        exchange.setTraffic(0L, 0L, 0L, body.length);
        exchange.setStatus(200);
        exchange.setAttributes(new FastGatewayAttributes());
        exchange.setJournalChecksums(BodyChecksum.NOT_RECORDED, BodyChecksum.NOT_RECORDED);
        return exchange;
    }

    private String warcText() throws IOException
    {
        final Path sealed;
        try (Stream<Path> files = Files.list(dir))
        {
            sealed = files.filter(p -> p.getFileName().toString().endsWith(".warc.zst")).findFirst().orElseThrow();
        }
        try (ZstdInputStream in = new ZstdInputStream(new ByteArrayInputStream(Files.readAllBytes(sealed))))
        {
            return new String(in.readAllBytes(), StandardCharsets.UTF_8);
        }
    }

    private static List<String> lines(final ByteArrayOutputStream out)
    {
        final String content = out.toString(StandardCharsets.UTF_8);
        return content.isEmpty() ? List.of() : List.of(content.strip().split("\n"));
    }

    private static int count(final String text, final String needle)
    {
        return (int) Pattern.compile(Pattern.quote(needle)).matcher(text).results().count();
    }

    /**
     * Fails the first write before any of it gets out, standing in for a briefly full disk under
     * {@code output: file}, which writes a line whole or not at all.
     */
    /**
     * Passes every line through and fails the first {@code failures} flushes after it, as standard
     * output can.
     */
    private static final class DeliverThenFail extends FilterOutputStream
    {
        private int failures;

        DeliverThenFail(final OutputStream out, final int failures)
        {
            super(out);
            this.failures = failures;
        }

        @Override
        public void write(final byte[] b, final int off, final int len) throws IOException
        {
            out.write(b, off, len);
        }

        @Override
        public void flush() throws IOException
        {
            if (failures-- > 0)
            {
                throw new IOException("failed after delivery (test double)");
            }
        }
    }

    private static final class FailOnce extends FilterOutputStream implements JsonLinesWriter.AtomicLines
    {
        private boolean failed;

        FailOnce(final OutputStream out)
        {
            super(out);
        }

        @Override
        public void write(final byte[] b, final int off, final int len) throws IOException
        {
            if (!failed)
            {
                failed = true;
                throw new IOException("disk full (test double)");
            }
            out.write(b, off, len);
        }
    }
}
