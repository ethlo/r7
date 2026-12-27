package com.ethlo.r7.tailer.app;

import static org.assertj.core.api.Assertions.assertThat;

import java.io.IOException;
import java.net.InetAddress;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.time.Duration;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.regex.MatchResult;
import java.util.regex.Pattern;
import java.util.stream.Stream;
import java.util.zip.CRC32C;

import org.junit.jupiter.api.BeforeAll;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;
import org.netpreserve.jwarc.URIs;

import com.ethlo.r7.compat.GoldenFiles;
import com.ethlo.r7.util.FastGatewayAttributes;
import com.ethlo.r7.util.MutableFastGatewayHeaders;
import com.ethlo.r7.journal.api.BodyChecksum;
import com.ethlo.r7.api.IpSource;
import com.ethlo.r7.journal.api.JournalLevel;
import com.ethlo.r7.json.JsonLinesWriter;
import com.ethlo.r7.r7f.R7Tailer;
import com.ethlo.r7.r7f.R7fJournal;
import com.ethlo.r7.r7f.R7fJournalProvider;
import com.ethlo.r7.journal.api.ReassemblyOptions;
import com.ethlo.r7.tailer.json.BodyFiles;
import com.ethlo.r7.tailer.json.RollingFileOutputStream;
import com.ethlo.r7.warc.PayloadDedupIndex;
import com.ethlo.r7.warc.WarcExchangeWriter;
import com.ethlo.r7.warc.WarcFileWriter;
import com.github.luben.zstd.Zstd;
import tools.jackson.databind.SerializationFeature;
import tools.jackson.databind.json.JsonMapper;

/**
 * The files the tailer writes of one journal ({@code compat/outputs}, see
 * {@code compat/README.md}): WARC records with their index, JSON lines, and bodies stored beside
 * the lines. Another tailer must write the same, down to what differs from run to run: record
 * ids, file names, the time a file was opened, and how well a frame compressed.
 */
class OutputsCompatTest
{
    static final String GENERATE_PROPERTY = "r7.compat.outputs.generate";

    private static final Path ROOT = GoldenFiles.root().resolve("outputs");
    private static final long START_NANOS = 1_767_225_600_000_000_000L;
    private static final String TEXT = "<p>The same page, twice</p>";

    @TempDir
    Path tmp;

    @BeforeAll
    static void generate() throws IOException
    {
        if (Boolean.getBoolean(GENERATE_PROPERTY))
        {
            writeJournal(ROOT.resolve("segments"));
        }
    }

    /**
     * Every exchange archived with its bodies, and lines that point at the records.
     */
    @Test
    void archive() throws IOException
    {
        try (WarcFileWriter files = warc(true); RollingFileOutputStream lines = lines())
        {
            read(new ExchangeFanOut(new WarcExchangeWriter(files, new PayloadDedupIndex(100), true), WarcOutputConfig.Exchanges.ALL,
                    new JsonLinesWriter(lines, true)));
        }
        check("archive");
    }

    /**
     * Exchanges with a body archived without it, and the bodies in files of their own.
     */
    @Test
    void bodiesApart() throws IOException
    {
        try (WarcFileWriter files = warc(true); RollingFileOutputStream lines = lines();
             BodyFiles bodies = new BodyFiles(this.tmp.resolve("out"), "r7", 1 << 30, 3_600_000, 3, 100))
        {
            read(new ExchangeFanOut(new WarcExchangeWriter(files, new PayloadDedupIndex(100), false), WarcOutputConfig.Exchanges.WITH_BODY,
                    new JsonLinesWriter(lines, bodies)));
        }
        check("bodies-apart");
    }

    /**
     * The key an address has in the index ({@code vectors/url-keys.json}).
     */
    @Test
    void urlKeys()
    {
        final String session = "0123456789abcdefghijklmn";
        final String[] urls = {
                "http://api.example.com/", "http://api.example.com", "http://www.api.example.com/a", "http://www2.example.com:80/a", "https://example.com:443/",
                "http://example.com:443/", "http://EXAMPLE.com:8080/Path/To?B=2&a=1&a=0", "http://user:pw@example.com/", "http://[2001:db8::1]:8443/x",
                "http://[2001:db8::1]/x", "http://localhost/", "http://192.0.2.1/a", "http://example.com/a/../b/./c//d/", "http://example.com/../..",
                "http://example.com/%7Euser/%2525/%E2%82%AC", "http://example.com/%FF%c3%28", "http://example.com/%zz%4", "http://example.com/a%2Fb%3Fc%23d",
                "http://example.com/%25%36%31", "http://example.com/a%20b+c", "http://example.com/?", "http://example.com?q=1", "http://example.com/?a&&b=%26&c=%3D",
                "http://example.com/a?x=1#Frag%41", "http://example.com/a?b=http://example.org/?c=d",
                "http://example.com/a?jsessionid=0123456789abcdef0123456789ABCDEF&b=1", "http://example.com/a?b=1&sid=0123456789abcdef0123456789abcdef",
                "http://example.com/(S(" + session + "))/page.aspx", "http://example.com/(" + session + ")/dir/page.aspx",
                "urn:r7:request:Golden01", "http://example.com/a?__wb_method=DELETE", "http://ex%61mple.com/", "http://example.com:/a", "http://\u00c6.example.com/\u00d8?\u00c5",
                "http://example.com/a;v=1,2;w", "http://.example.com./", "http://wwwx.example.com/", "http://www.com/"};
        final Map<String, String> keys = new LinkedHashMap<>();
        for (final String url : urls)
        {
            keys.put(url, URIs.toNormalizedSurt(url));
        }
        final String json = JsonMapper.builder().enable(SerializationFeature.INDENT_OUTPUT).build().writeValueAsString(keys) + "\n";
        assertThat(GoldenFiles.check(GoldenFiles.root().resolve("vectors").resolve("url-keys.json"), json)).isNull();
    }

    private WarcFileWriter warc(final boolean index) throws IOException
    {
        return new WarcFileWriter(this.tmp.resolve("out"), "r7", 1 << 30, 3_600_000, 9, index);
    }

    private RollingFileOutputStream lines() throws IOException
    {
        return new RollingFileOutputStream(this.tmp.resolve("out"), "r7", 1 << 30, 3_600_000);
    }

    private void read(final ExchangeFanOut outputs) throws IOException
    {
        final Path journals = Files.createDirectories(this.tmp.resolve("journals"));
        for (final Path file : list(ROOT.resolve("segments")))
        {
            Files.copy(file, journals.resolve(file.getFileName()));
        }
        final R7Tailer tailer = new R7Tailer(journals, this.tmp.resolve("checkpoints"), outputs, null, ReassemblyOptions.DEFAULTS.withMaxAge(Duration.ofDays(3650)));
        tailer.runTick();
        tailer.shutdown();
    }

    /**
     * The files written, with what differs between runs replaced: record ids are numbered, each
     * file is called by its extension, and an offset and length in one are the first frame there
     * and how many.
     */
    private void check(final String name) throws IOException
    {
        final Map<String, String> texts = new LinkedHashMap<>();
        final Map<String, List<Long>> frames = new LinkedHashMap<>();
        final List<Path> files = list(this.tmp.resolve("out"));
        for (final Path file : files)
        {
            final String fileName = file.getFileName().toString();
            final String extension = fileName.substring(fileName.indexOf('.'));
            assertThat(texts).doesNotContainKey(extension);
            byte[] bytes = Files.readAllBytes(file);
            if (extension.endsWith(".zst"))
            {
                final List<byte[]> records = new ArrayList<>();
                final List<Long> starts = new ArrayList<>();
                int at = 0;
                while (at < bytes.length)
                {
                    final int length = (int) Zstd.findFrameCompressedSize(bytes, at, bytes.length - at);
                    final byte[] frame = Arrays.copyOfRange(bytes, at, at + length);
                    records.add(Zstd.decompress(frame, (int) Zstd.getFrameContentSize(frame)));
                    starts.add((long) at);
                    at += length;
                }
                starts.add((long) at);
                frames.put(fileName, starts);
                final boolean warc = extension.equals(".warc.zst");
                final StringBuilder text = new StringBuilder();
                for (final byte[] body : records)
                {
                    text.append(new String(body, StandardCharsets.ISO_8859_1)).append(warc ? "" : "\n--- end of frame\n");
                }
                texts.put(extension, text.toString());
            }
            else
            {
                texts.put(extension, new String(bytes, StandardCharsets.UTF_8));
            }
        }

        for (final Map.Entry<String, String> entry : texts.entrySet())
        {
            String text = entry.getValue();
            text = Pattern.compile("(\"file\":\"([^\"]+)\",)\"offset\":(\\d+),\"length\":(\\d+)").matcher(text)
                    .replaceAll(m -> m.group(1) + "\"frame\":" + framesOf(frames.get(m.group(2)), m.group(3), m.group(4)));
            text = Pattern.compile("\"length\": \"(\\d+)\", \"offset\": \"(\\d+)\"(, \"filename\": \"([^\"]+)\")").matcher(text)
                    .replaceAll(m -> "\"frame\": " + framesOf(frames.get(m.group(4)), m.group(2), m.group(1)) + m.group(3));
            for (final Path file : files)
            {
                final String fileName = file.getFileName().toString();
                text = text.replace(fileName, "{" + fileName.substring(fileName.indexOf('.') + 1) + "}");
            }
            final List<String> ids = new ArrayList<>();
            text = Pattern.compile("urn:uuid:[0-9a-f-]{36}").matcher(text).replaceAll((final MatchResult m) ->
            {
                if (!ids.contains(m.group()))
                {
                    ids.add(m.group());
                }
                return "urn:uuid:" + ids.indexOf(m.group());
            });
            text = text.replaceFirst("(WARC-Type: warcinfo\r\nWARC-Record-ID: <[^>]+>\r\nWARC-Date: )[0-9TZ:.-]+", "$1{now}");
            // The checked-in files have line feeds only; a carriage return is told by its name
            text = text.replace("\r\n", "{cr}\n");
            final String extension = entry.getKey().replaceFirst("\\.zst$", "");
            assertThat(GoldenFiles.check(ROOT.resolve(name + extension), text)).isNull();
        }
    }

    private static String framesOf(final List<Long> starts, final String offset, final String length)
    {
        final int first = starts.indexOf(Long.valueOf(offset));
        final int end = starts.indexOf(Long.parseLong(offset) + Long.parseLong(length));
        assertThat(first).isNotNegative();
        assertThat(end).isGreaterThan(first);
        return "[" + first + "," + (end - first) + "]";
    }

    private static List<Path> list(final Path directory) throws IOException
    {
        try (Stream<Path> files = Files.list(directory))
        {
            return files.sorted().toList();
        }
    }

    /**
     * One exchange as the gateway journals it.
     */
    private static final class Exchange
    {
        private final R7fJournal journal;
        private final String id;
        private final long start;
        private JournalLevel level = JournalLevel.FULL;
        private String request = "GET / HTTP/1.1";
        private String response = "HTTP/1.1 200 OK";
        private String[] requestHeaders = {"Host", "api.example.com"};
        private String[] responseHeaders = {"Content-Type", "text/plain"};
        private String upstreamRequest;
        private String upstreamResponse;
        private boolean relayed = true;
        private byte[][] requestBody = {};
        private byte[][] responseBody = {};
        private boolean requestCut;
        private boolean responseCut;
        private int wrongChecksum;

        private Exchange(final R7fJournal journal, final int number, final String what)
        {
            this.journal = journal;
            this.id = "%02d-%s".formatted(number, what);
            // Dates with a fraction of none, three, six and nine digits
            this.start = START_NANOS + number * 1_000_000_000L + new long[]{0, 250_000_000L, 250_500_000L, 250_500_001L}[number % 4];
        }

        private void write() throws IOException
        {
            final boolean bodies = level == JournalLevel.FULL;
            final MutableFastGatewayHeaders asked = headers(requestHeaders);
            final MutableFastGatewayHeaders answered = headers(responseHeaders);
            final int status = Integer.parseInt(response.split(" ")[1]);
            journal.clientRequest(level, id, latin1(request), asked, InetAddress.getByName("192.0.2.1"), IpSource.SOCKET);
            final CRC32C requestCrc = new CRC32C();
            long requestBytes = 0;
            for (final byte[] piece : requestBody)
            {
                if (bodies)
                {
                    journal.requestBody(id, ByteBuffer.wrap(piece));
                }
                requestCrc.update(piece);
                requestBytes += piece.length;
            }
            if (upstreamRequest != null)
            {
                final MutableFastGatewayHeaders forwarded = headers(requestHeaders);
                forwarded.set("Host", "backend:8080");
                journal.upstreamRequest(level, id, latin1(upstreamRequest), forwarded, asked);
            }
            if (upstreamResponse != null)
            {
                journal.upstreamResponse(level, id, Integer.parseInt(upstreamResponse.split(" ")[1]), latin1(upstreamResponse), answered, relayed);
            }
            journal.clientResponse(level, id, status, latin1(response), answered, upstreamResponse != null ? answered : null);
            final CRC32C responseCrc = new CRC32C();
            long responseBytes = 0;
            for (final byte[] piece : responseBody)
            {
                if (bodies)
                {
                    journal.responseBody(id, ByteBuffer.wrap(piece));
                }
                responseCrc.update(piece);
                responseBytes += piece.length;
            }
            for (int i = 0; i < wrongChecksum; i++)
            {
                responseCrc.update(i);
            }
            final FastGatewayAttributes attributes = new FastGatewayAttributes();
            attributes.add("gateway.route", "pages");
            final boolean proxied = upstreamRequest != null;
            journal.endExchange(id, attributes, start, start + 900_000, status, 180, requestBytes, 140, responseBytes,
                    proxied ? start + 100_000 : -1, proxied ? start + 400_000 : -1, proxied ? start + 800_000 : -1,
                    bodies && requestBytes > 0 ? BodyChecksum.of(requestCrc) : BodyChecksum.NOT_RECORDED,
                    bodies && responseBytes > 0 ? BodyChecksum.of(responseCrc) : BodyChecksum.NOT_RECORDED, requestCut, responseCut);
        }

        private Exchange proxied()
        {
            this.upstreamRequest = request.replace(" /", " /inner/");
            this.upstreamResponse = response;
            return this;
        }
    }

    private static void writeJournal(final Path segments) throws IOException
    {
        Files.createDirectories(segments);
        for (final Path file : list(segments))
        {
            Files.delete(file);
        }
        try (R7fJournal journal = new R7fJournal(new R7fJournalProvider(segments, 0, 128 * 1024, false, 0)))
        {
            final byte[] json = utf8("{\"name\":\"æøå\"}");
            int n = 0;

            Exchange e = new Exchange(journal, n++, "page");
            e.request = "GET /page?b=2&a=1 HTTP/1.1";
            e.requestHeaders = new String[]{"Host", "www.API.example.com:80"};
            e.responseHeaders = new String[]{"Content-Type", "text/html; charset=utf-8", "X-Name", "bl\u00e5b\u00e6r"};
            e.responseBody = new byte[][]{utf8(TEXT)};
            e.proxied().write();

            e = new Exchange(journal, n++, "page-again");
            e.request = "GET /page HTTP/1.1";
            e.responseHeaders = new String[]{"content-type", "Text/HTML;charset=x"};
            e.responseBody = new byte[][]{utf8(TEXT.substring(0, 5)), utf8(TEXT.substring(5))};
            e.proxied().write();

            e = new Exchange(journal, n++, "post");
            e.request = "POST /items HTTP/1.1";
            e.response = "HTTP/1.1 201 Created";
            e.requestBody = new byte[][]{json};
            e.responseHeaders = new String[]{"Location", "/items/1"};
            e.proxied().write();

            e = new Exchange(journal, n++, "post-again");
            e.request = "POST /items?draft HTTP/1.1";
            e.response = "HTTP/1.1 409";
            e.requestBody = new byte[][]{json};
            e.responseBody = new byte[][]{json};
            e.proxied().write();

            e = new Exchange(journal, n++, "echo");
            e.request = "PUT /echo HTTP/1.1";
            e.requestBody = new byte[][]{utf8("echoed")};
            e.responseBody = new byte[][]{utf8("echoed")};
            e.responseHeaders = new String[]{"Content-Type", ""};
            e.proxied().write();

            e = new Exchange(journal, n++, "delete");
            e.request = "DELETE /items/7 HTTP/1.1";
            e.response = "HTTP/1.1 204 No Content";
            e.responseHeaders = new String[]{};
            e.proxied().write();

            e = new Exchange(journal, n++, "headers-only");
            e.level = JournalLevel.HEADERS;
            e.request = "POST /headers HTTP/1.1";
            e.requestBody = new byte[][]{json};
            e.responseBody = new byte[][]{json};
            e.proxied().write();

            e = new Exchange(journal, n++, "metadata-only");
            e.level = JournalLevel.METADATA;
            e.requestHeaders = new String[]{};
            e.responseHeaders = new String[]{};
            e.responseBody = new byte[][]{json};
            e.proxied().write();

            e = new Exchange(journal, n++, "cut");
            e.request = "POST /cut HTTP/1.1";
            e.requestBody = new byte[][]{utf8("the first bytes")};
            e.responseBody = new byte[][]{utf8(TEXT)};
            e.requestCut = true;
            e.responseCut = true;
            e.proxied().write();

            e = new Exchange(journal, n++, "damaged");
            e.request = "GET /damaged HTTP/1.1";
            e.responseBody = new byte[][]{utf8("not what was sent")};
            e.wrongChecksum = 1;
            e.proxied().write();

            e = new Exchange(journal, n++, "refused-upstream");
            e.request = "GET /refused HTTP/1.1";
            e.responseBody = new byte[][]{utf8("Bad Gateway")};
            e.proxied();
            e.relayed = false;
            e.upstreamResponse = "HTTP/1.1 200 OK";
            e.response = "HTTP/1.1 502 Bad Gateway";
            e.write();

            e = new Exchange(journal, n++, "own-answer");
            e.request = "HEAD /%7Euser/../a//b/%2525/%FF/%E2%82%AC?sid=0123456789abcdef0123456789abcdef&z HTTP/1.1";
            e.requestHeaders = new String[]{"host", "[2001:db8::1]:8443"};
            e.response = "HTTP/1.1 401 Unauthorized";
            e.write();

            e = new Exchange(journal, n++, "no-host");
            e.request = "OPTIONS * HTTP/1.1";
            e.requestHeaders = new String[]{"Accept", "*/*"};
            e.responseBody = new byte[][]{utf8("no host")};
            e.write();

            e = new Exchange(journal, n++, "upstream-failed");
            e.request = "GET /down HTTP/1.1";
            e.upstreamRequest = "GET /inner/down HTTP/1.1";
            e.response = "HTTP/1.1 504 Gateway Timeout";
            e.responseBody = new byte[][]{utf8("Bad Gateway")};
            e.write();

            // Never whole: a line of what is known, and no records
            final String half = "%02d-no-start".formatted(n);
            journal.responseBody(half, ByteBuffer.wrap(json));
            journal.clientResponse(JournalLevel.FULL, half, 200, latin1("HTTP/1.1 200 OK"), headers("Content-Type", "application/json"), null);
            final CRC32C crc = new CRC32C();
            crc.update(json);
            journal.endExchange(half, new FastGatewayAttributes(), START_NANOS, START_NANOS + 1, 200, 1, 0, 1, json.length, -1, -1, -1,
                    BodyChecksum.NOT_RECORDED, BodyChecksum.of(crc), false, false);
        }
        for (final Path file : list(segments))
        {
            if (!file.getFileName().toString().endsWith(".r7f"))
            {
                Files.delete(file);
            }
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

    private static ByteBuffer latin1(final String text)
    {
        return ByteBuffer.wrap(text.getBytes(StandardCharsets.ISO_8859_1));
    }

    private static byte[] utf8(final String text)
    {
        return text.getBytes(StandardCharsets.UTF_8);
    }
}
