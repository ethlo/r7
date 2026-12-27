package com.ethlo.r7.helidon;

import static org.assertj.core.api.Assertions.assertThat;

import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.io.PushbackInputStream;
import java.net.InetAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.net.SocketTimeoutException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.HashSet;
import java.util.List;
import java.util.Locale;
import java.util.Set;
import java.util.regex.Matcher;
import java.util.regex.Pattern;

import org.junit.jupiter.api.AfterAll;
import org.junit.jupiter.api.BeforeAll;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;
import org.junit.jupiter.params.ParameterizedTest;
import org.junit.jupiter.params.provider.MethodSource;

import com.ethlo.r7.compat.GoldenFiles;

/**
 * HTTP scripts in {@code compat/http} (see {@code compat/README.md}): raw requests sent to the
 * gateway in front of a recording upstream, with what the upstream received and what the client
 * got back. Another gateway is compatible when it gives the same bytes, apart from the values
 * the README lists as normalised.
 * <p>
 * Every script runs against one gateway, started from {@code compat/http/routes.yaml} and
 * {@code server.yaml}, one after another: the upstream's answer is the current script's.
 */
class HttpCompatTest
{
    private static final Path DIR = GoldenFiles.root().resolve("http");
    private static final Path SCRIPTS = DIR.resolve("scripts");
    private static final List<String> PROPERTIES = List.of("COMPAT_GATEWAY_PORT", "COMPAT_MANAGEMENT_PORT", "COMPAT_UPSTREAM_PORT", "COMPAT_DEAD_PORT",
            "COMPAT_WORK_DIR", "COMPAT_STATIC_DIR");

    /**
     * Every file under {@code static/} is given this modification time, 2026-01-01T00:00:00Z, so
     * that the ETag and Last-Modified of static answers are the same on every checkout.
     */
    static final java.nio.file.attribute.FileTime STATIC_MTIME = java.nio.file.attribute.FileTime.fromMillis(1_767_225_600_000L);

    /**
     * The upstream's answer when a script has no {@code upstream.txt}.
     */
    static final String DEFAULT_UPSTREAM_RESPONSE = "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\n\r\nok";

    /**
     * How long the client waits for more of the response once data stops arriving, when the
     * gateway keeps the connection open, and how long the upstream waits for the rest of a request.
     */
    static final int CLIENT_IDLE_MILLIS = 1000;
    static final int UPSTREAM_IDLE_MILLIS = 500;

    /**
     * After the client is done, the upstream may still be receiving what the gateway relays.
     */
    static final int SETTLE_MILLIS = 200;

    @TempDir
    static Path workDir;

    private static RecordingUpstream upstream;
    private static R7Helidon gateway;
    private static ScriptJournal journal;
    private static ScriptMetrics metrics;
    private static int gatewayPort;
    private static int managementPort;

    @BeforeAll
    static void start() throws IOException
    {
        upstream = new RecordingUpstream();
        gatewayPort = freePort();
        managementPort = freePort();
        System.setProperty("COMPAT_GATEWAY_PORT", String.valueOf(gatewayPort));
        System.setProperty("COMPAT_MANAGEMENT_PORT", String.valueOf(managementPort));
        System.setProperty("COMPAT_UPSTREAM_PORT", String.valueOf(upstream.port()));
        // Nothing listens there: connections are refused
        System.setProperty("COMPAT_DEAD_PORT", String.valueOf(freePort()));
        System.setProperty("COMPAT_WORK_DIR", workDir.toString());
        System.setProperty("COMPAT_STATIC_DIR", copyStatic(DIR.resolve("static"), workDir.resolve("static")).toString());
        gateway = new R7Helidon(DIR.resolve("routes.yaml"), DIR.resolve("server.yaml"));
        journal = new ScriptJournal(workDir, workDir.resolve("checkpoints"));
        metrics = new ScriptMetrics(gateway.managementEndpoint());
    }

    /**
     * The checked-in static files, copied with a fixed modification time.
     */
    private static Path copyStatic(final Path from, final Path to) throws IOException
    {
        try (java.util.stream.Stream<Path> all = java.nio.file.Files.walk(from))
        {
            for (final Path source : all.sorted().toList())
            {
                final Path target = to.resolve(from.relativize(source).toString());
                if (java.nio.file.Files.isDirectory(source))
                {
                    java.nio.file.Files.createDirectories(target);
                }
                else
                {
                    java.nio.file.Files.copy(source, target);
                }
            }
        }
        try (java.util.stream.Stream<Path> all = java.nio.file.Files.walk(to))
        {
            for (final Path path : all.toList())
            {
                java.nio.file.Files.setLastModifiedTime(path, STATIC_MTIME);
            }
        }
        return to;
    }

    @AfterAll
    static void stop() throws IOException
    {
        if (gateway != null)
        {
            gateway.stop();
        }
        if (journal != null)
        {
            journal.close();
        }
        if (upstream != null)
        {
            upstream.close();
        }
        PROPERTIES.forEach(System::clearProperty);
    }

    static List<Path> scripts()
    {
        return GoldenFiles.caseDirectories(SCRIPTS);
    }

    @Test
    void thereAreScripts()
    {
        assertThat(scripts()).isNotEmpty();
    }

    @ParameterizedTest(name = "{0}")
    @MethodSource("scripts")
    void script(final Path dir) throws Exception
    {
        final byte[] request = Escapes.decode(Files.readString(dir.resolve("request.txt"), StandardCharsets.UTF_8));
        final Path upstreamFile = dir.resolve("upstream.txt");
        final byte[] answer = Files.exists(upstreamFile)
                ? Escapes.decode(Files.readString(upstreamFile, StandardCharsets.UTF_8))
                : DEFAULT_UPSTREAM_RESPONSE.getBytes(StandardCharsets.ISO_8859_1);

        upstream.expect(answer);
        final byte[] response = send(request);
        Thread.sleep(SETTLE_MILLIS);
        final List<byte[]> received = upstream.received(UPSTREAM_IDLE_MILLIS + 1000L);

        final StringBuilder upstreamText = new StringBuilder();
        for (final byte[] one : received)
        {
            upstreamText.append(Escapes.encode(normalise(one, false)));
        }
        final List<String> problems = new ArrayList<>();
        addIfNotNull(problems, GoldenFiles.check(dir.resolve("expected-upstream.txt"), upstreamText.toString()));
        addIfNotNull(problems, GoldenFiles.check(dir.resolve("expected-response.txt"), Escapes.encode(normalise(response, headRequest(request)))));
        addIfNotNull(problems, GoldenFiles.check(dir.resolve("expected-journal.json"), ScriptJournal.text(journal.next(), gatewayPort, upstream.port())));
        addIfNotNull(problems, GoldenFiles.check(dir.resolve("expected-metrics.json"), metrics.next()));
        assertThat(problems).isEmpty();
    }

    private static void addIfNotNull(final List<String> problems, final String problem)
    {
        if (problem != null)
        {
            problems.add(problem);
        }
    }

    /**
     * Sends the request as one write and reads until the gateway closes the connection or sends
     * nothing more for {@link #CLIENT_IDLE_MILLIS}.
     */
    private static byte[] send(final byte[] request) throws IOException
    {
        try (Socket socket = new Socket(InetAddress.getLoopbackAddress(), gatewayPort))
        {
            socket.setSoTimeout(CLIENT_IDLE_MILLIS);
            final OutputStream out = socket.getOutputStream();
            out.write(request);
            out.flush();
            return readUntilIdle(socket.getInputStream());
        }
    }

    private static byte[] readUntilIdle(final InputStream in) throws IOException
    {
        final ByteArrayOutputStream bytes = new ByteArrayOutputStream();
        final byte[] buffer = new byte[8192];
        try
        {
            int read;
            while ((read = in.read(buffer)) != -1)
            {
                bytes.write(buffer, 0, read);
            }
        }
        catch (final SocketTimeoutException ignored)
        {
            // Nothing more is coming
        }
        catch (final IOException e)
        {
            // A reset after the response: keep what arrived
            if (bytes.size() == 0 && !(e.getMessage() != null && e.getMessage().contains("reset")))
            {
                throw e;
            }
        }
        return bytes.toByteArray();
    }

    private static final Pattern DATE = Pattern.compile("(?im)^(Date: )[^\\r\\n]*");
    private static final Pattern REQUEST_ID = Pattern.compile("(?im)^(X-Request-Id: )[^\\r\\n]*");
    /** An {@code X-Correlation-Id} r7 made up: a request id, 16 base58 characters. */
    private static final Pattern CORRELATION_ID = Pattern.compile("(?im)^(X-Correlation-Id: )[1-9A-HJ-NP-Za-km-z]{16}(?=\\r?$)");
    private static final Pattern HEX_DIGITS = Pattern.compile("[0-9A-Fa-f]+");
    private static final Pattern CONTENT_LENGTH = Pattern.compile("(?im)^Content-Length:[ \\t]*([0-9]+)[ \\t]*\\r?$");
    private static final Pattern CHUNKED = Pattern.compile("(?im)^Transfer-Encoding:[^\\r\\n]*chunked");

    /**
     * The values that differ between runs: the date and the request id r7 makes up, in each
     * message's head only, and the ports. The stream is read message by message, each body
     * framed as HTTP frames it (Content-Length, chunked, none for a 1xx, 204, 304 or an answer to
     * HEAD, the rest of the stream for a response with neither, and after a 101), so a body's
     * bytes compare as they are, even one that holds lines like {@code Date: ...}.
     *
     * @param headRequest whether the request was HEAD, whose answers have no body
     */
    private static byte[] normalise(final byte[] bytes, final boolean headRequest)
    {
        final String text = new String(bytes, StandardCharsets.ISO_8859_1);
        final int len = text.length();
        final StringBuilder out = new StringBuilder(len);
        int pos = 0;
        while (pos < len)
        {
            final int crlf = text.indexOf("\r\n\r\n", pos);
            final int lf = text.indexOf("\n\n", pos);
            final int headEnd = crlf >= 0 && (lf < 0 || crlf < lf) ? crlf + 4 : lf >= 0 ? lf + 2 : len;
            final String head = text.substring(pos, headEnd);
            out.append(replaceAll(CORRELATION_ID, replaceAll(REQUEST_ID, replaceAll(DATE, head, "<date>"), "<request-id>"), "<request-id>"));
            pos = headEnd;

            final boolean response = head.startsWith("HTTP/");
            final int status = response && head.length() >= 12 ? parseStatus(head) : -1;
            final int bodyEnd;
            if (status == 101)
            {
                // What follows is another protocol's
                bodyEnd = len;
            }
            else if (response && (status / 100 == 1 || status == 204 || status == 304 || headRequest))
            {
                bodyEnd = pos;
            }
            else if (CHUNKED.matcher(head).find())
            {
                bodyEnd = chunkedEnd(text, pos);
            }
            else
            {
                final Matcher length = CONTENT_LENGTH.matcher(head);
                if (length.find())
                {
                    bodyEnd = pos + saturatedLength(length.group(1), len - pos);
                }
                else
                {
                    bodyEnd = response ? len : pos;
                }
            }
            out.append(text, pos, bodyEnd);
            pos = bodyEnd;
        }
        String result = out.toString();
        result = result.replaceAll("(?<![0-9])" + gatewayPort + "(?![0-9])", "<gateway-port>");
        result = result.replaceAll("(?<![0-9])" + upstream.port() + "(?![0-9])", "<upstream-port>");
        return result.getBytes(StandardCharsets.ISO_8859_1);
    }

    /**
     * The value of a run of digits, or {@code cap} if it is larger, whatever leading zeros it carries.
     */
    private static int saturatedLength(final String digits, final int cap)
    {
        long value = 0;
        for (int i = 0; i < digits.length(); i++)
        {
            value = value * 10 + (digits.charAt(i) - '0');
            if (value >= cap)
            {
                return cap;
            }
        }
        return (int) value;
    }

    private static boolean headRequest(final byte[] request)
    {
        return new String(request, 0, Math.min(5, request.length), StandardCharsets.ISO_8859_1).equalsIgnoreCase("HEAD ");
    }

    private static int parseStatus(final String head)
    {
        try
        {
            return Integer.parseInt(head.substring(9, 12));
        }
        catch (final NumberFormatException e)
        {
            return -1;
        }
    }

    /**
     * @return where a chunked body that starts at {@code from} ends, trailers included; the end
     * of the stream when it is cut short or malformed
     */
    /**
     * A chunk size without its leading zeros, which RFC 9112 allows in any number, or null when
     * it is not hex digits.
     */
    private static String significantHex(final String hex)
    {
        if (!HEX_DIGITS.matcher(hex).matches())
        {
            return null;
        }
        int start = 0;
        while (start < hex.length() - 1 && hex.charAt(start) == '0')
        {
            start++;
        }
        return hex.substring(start);
    }

    /**
     * Whether the connection ends after this answer: a {@code 101}, or a final head (after any
     * informational ones) whose {@code Connection} header lists {@code close}.
     */
    private static boolean closesAfter(final byte[] response)
    {
        final String text = new String(response, StandardCharsets.ISO_8859_1);
        int pos = 0;
        while (true)
        {
            final int headEnd = text.indexOf("\r\n\r\n", pos);
            final String head = text.substring(pos, headEnd < 0 ? text.length() : headEnd).toLowerCase(Locale.ROOT);
            if (head.startsWith("http/1.1 101"))
            {
                return true;
            }
            if (headEnd >= 0 && head.startsWith("http/1.1 1"))
            {
                pos = headEnd + 4;
                continue;
            }
            for (final String line : head.split("\r\n"))
            {
                if (line.startsWith("connection:"))
                {
                    for (final String token : line.substring("connection:".length()).split(","))
                    {
                        if (token.trim().equals("close"))
                        {
                            return true;
                        }
                    }
                }
            }
            return false;
        }
    }

    private static int chunkedEnd(final String text, final int from)
    {
        int pos = from;
        while (true)
        {
            final int lineEnd = text.indexOf("\r\n", pos);
            if (lineEnd < 0)
            {
                return text.length();
            }
            final String hex = significantHex(text.substring(pos, lineEnd).split(";", 2)[0].trim());
            if (hex == null || hex.length() > 7)
            {
                return text.length();
            }
            final int size = Integer.parseInt(hex, 16);
            pos = lineEnd + 2;
            if (size == 0)
            {
                // Trailers, up to the empty line
                while (true)
                {
                    final int end = text.indexOf("\r\n", pos);
                    if (end < 0)
                    {
                        return text.length();
                    }
                    final boolean empty = end == pos;
                    pos = end + 2;
                    if (empty)
                    {
                        return pos;
                    }
                }
            }
            pos += size + 2;
            if (pos > text.length())
            {
                return text.length();
            }
        }
    }

    private static String replaceAll(final Pattern pattern, final String text, final String token)
    {
        return pattern.matcher(text).replaceAll(match -> Matcher.quoteReplacement(match.group(1) + token));
    }

    private static int freePort() throws IOException
    {
        try (ServerSocket socket = new ServerSocket(0, 1, InetAddress.getLoopbackAddress()))
        {
            return socket.getLocalPort();
        }
    }

    /**
     * The byte format of the script files: every byte as itself, except {@code \r}, {@code \n},
     * {@code \t}, {@code \\} and {@code \xHH} for any other byte outside printable ASCII. Line
     * breaks in a file are only for reading and are dropped; written files break after each
     * {@code \n}.
     */
    static final class Escapes
    {
        private Escapes()
        {
        }

        static byte[] decode(final String text)
        {
            final ByteArrayOutputStream out = new ByteArrayOutputStream();
            for (int i = 0; i < text.length(); i++)
            {
                final char c = text.charAt(i);
                if (c == '\n' || c == '\r')
                {
                    continue;
                }
                if (c > 0x7e || (c < 0x20 && c != '\t'))
                {
                    throw new IllegalArgumentException("Byte " + (int) c + " at " + i + " must be written as an escape");
                }
                if (c != '\\')
                {
                    out.write(c);
                    continue;
                }
                if (i + 1 >= text.length())
                {
                    throw new IllegalArgumentException("Lone backslash at the end");
                }
                final char next = text.charAt(++i);
                switch (next)
                {
                    case 'r' -> out.write('\r');
                    case 'n' -> out.write('\n');
                    case 't' -> out.write('\t');
                    case '\\' -> out.write('\\');
                    case 'x' ->
                    {
                        if (i + 2 >= text.length())
                        {
                            throw new IllegalArgumentException("Short \\x escape at " + i);
                        }
                        out.write(Integer.parseInt(text.substring(i + 1, i + 3), 16));
                        i += 2;
                    }
                    default -> throw new IllegalArgumentException("Unknown escape \\" + next + " at " + i);
                }
            }
            return out.toByteArray();
        }

        static String encode(final byte[] bytes)
        {
            final StringBuilder text = new StringBuilder();
            for (final byte b : bytes)
            {
                final int c = b & 0xff;
                switch (c)
                {
                    case '\r' -> text.append("\\r");
                    case '\n' -> text.append("\\n\n");
                    case '\t' -> text.append("\\t");
                    case '\\' -> text.append("\\\\");
                    default ->
                    {
                        if (c < 0x20 || c > 0x7e)
                        {
                            text.append("\\x").append(String.format(Locale.ROOT, "%02X", c));
                        }
                        else
                        {
                            text.append((char) c);
                        }
                    }
                }
            }
            if (!text.isEmpty() && text.charAt(text.length() - 1) != '\n')
            {
                text.append('\n');
            }
            return text.toString();
        }
    }

    /**
     * The upstream: records every request on every connection, in the order they arrive, and
     * answers each with the current script's response. A request ends where its head says it
     * does (Content-Length, or the last chunk and trailers of a chunked body), or when nothing
     * more arrives for {@link #UPSTREAM_IDLE_MILLIS}. An empty response closes the connection
     * without an answer; a response that says {@code Connection: close}, or is a {@code 101},
     * closes it after the answer.
     */
    static final class RecordingUpstream implements AutoCloseable
    {
        private final ServerSocket server;
        private final List<byte[]> received = new ArrayList<>();
        private final Set<Socket> connections = new HashSet<>();
        private byte[] answer = DEFAULT_UPSTREAM_RESPONSE.getBytes(StandardCharsets.ISO_8859_1);
        private long script;
        private int reading;

        RecordingUpstream() throws IOException
        {
            this.server = new ServerSocket(0, 50, InetAddress.getLoopbackAddress());
            Thread.ofVirtual().name("compat-upstream").start(this::accept);
        }

        int port()
        {
            return server.getLocalPort();
        }

        synchronized void expect(final byte[] answer)
        {
            this.answer = answer;
            this.received.clear();
            this.script++;
        }

        /**
         * What the upstream received for the current script, once no request is still arriving
         * (each ends within {@link #UPSTREAM_IDLE_MILLIS} of its last byte), or after
         * {@code maxWaitMillis}.
         */
        synchronized List<byte[]> received(final long maxWaitMillis) throws InterruptedException
        {
            final long deadline = System.currentTimeMillis() + maxWaitMillis;
            while (this.reading > 0 && System.currentTimeMillis() < deadline)
            {
                wait(Math.max(1, deadline - System.currentTimeMillis()));
            }
            return List.copyOf(received);
        }

        /**
         * A request has begun to arrive; returns the script it belongs to.
         */
        private synchronized long begin()
        {
            this.reading++;
            return this.script;
        }

        private synchronized void end()
        {
            this.reading--;
            notifyAll();
        }

        /**
         * Records a request, unless it began under an earlier script: a late one must not show
         * up in the next script's results.
         */
        private synchronized void record(final long script, final byte[] request)
        {
            if (script == this.script && request.length > 0)
            {
                received.add(request);
            }
        }

        private synchronized byte[] answerFor(final long script)
        {
            return script == this.script ? this.answer : null;
        }

        private void accept()
        {
            while (!server.isClosed())
            {
                try
                {
                    final Socket socket = server.accept();
                    synchronized (connections)
                    {
                        connections.add(socket);
                    }
                    Thread.ofVirtual().start(() -> serve(socket));
                }
                catch (final IOException e)
                {
                    return;
                }
            }
        }

        private void serve(final Socket socket)
        {
            try (socket)
            {
                socket.setSoTimeout(UPSTREAM_IDLE_MILLIS);
                final PushbackInputStream in = new PushbackInputStream(socket.getInputStream());
                while (true)
                {
                    // Between requests a connection may sit idle in the gateway's pool for as
                    // long as it likes; the idle limit applies only once a request has begun.
                    final int first;
                    try
                    {
                        first = in.read();
                    }
                    catch (final SocketTimeoutException idle)
                    {
                        continue;
                    }
                    if (first == -1)
                    {
                        return;
                    }
                    in.unread(first);
                    final long script = begin();
                    final RequestReader.Result request;
                    try
                    {
                        request = RequestReader.read(in);
                        record(script, request.bytes());
                    }
                    finally
                    {
                        end();
                    }
                    if (!request.complete())
                    {
                        return;
                    }
                    final byte[] response = answerFor(script);
                    if (response == null)
                    {
                        // A request left over from an earlier script: nothing to answer it with
                        return;
                    }
                    if (response.length == 0)
                    {
                        return;
                    }
                    socket.getOutputStream().write(response);
                    socket.getOutputStream().flush();
                    if (closesAfter(response))
                    {
                        return;
                    }
                }
            }
            catch (final IOException ignored)
            {
                // The gateway closed or reset the connection
            }
            finally
            {
                synchronized (connections)
                {
                    connections.remove(socket);
                }
            }
        }

        @Override
        public void close() throws IOException
        {
            server.close();
            synchronized (connections)
            {
                for (final Socket socket : connections)
                {
                    socket.close();
                }
            }
        }
    }

    /**
     * Reads one HTTP/1.1 request as the upstream sees it.
     */
    static final class RequestReader
    {
        record Result(byte[] bytes, boolean complete)
        {
        }

        private RequestReader()
        {
        }

        static Result read(final InputStream in)
        {
            final ByteArrayOutputStream bytes = new ByteArrayOutputStream();
            try
            {
                final String head = readHead(in, bytes);
                if (head == null)
                {
                    return new Result(bytes.toByteArray(), false);
                }
                final String lower = head.toLowerCase(Locale.ROOT);
                // Any Content-Length line, so that one whose value is not digits (+5, -1) is
                // unreadable framing rather than no body
                final Matcher length = Pattern.compile("(?m)^content-length:[ \\t]*([^\\r\\n]*?)[ \\t]*\\r?$").matcher(lower);
                if (lower.matches("(?s).*\\r\\ntransfer-encoding:[^\\r]*chunked.*"))
                {
                    final boolean complete = readChunked(in, bytes);
                    return new Result(bytes.toByteArray(), complete);
                }
                if (length.find())
                {
                    if (!length.group(1).matches("[0-9]+") || length.group(1).replaceFirst("^0+(?=.)", "").length() > 18)
                    {
                        return new Result(bytes.toByteArray(), false);
                    }
                    final long n = Long.parseLong(length.group(1));
                    for (long i = 0; i < n; i++)
                    {
                        final int b = in.read();
                        if (b == -1)
                        {
                            return new Result(bytes.toByteArray(), false);
                        }
                        bytes.write(b);
                    }
                }
                return new Result(bytes.toByteArray(), true);
            }
            catch (final IOException | NumberFormatException e)
            {
                // Cut short, or framed so that it cannot be read on (a chunk size that is not
                // hex): what arrived is the record, and the request is incomplete.
                return new Result(bytes.toByteArray(), false);
            }
        }

        private static String readHead(final InputStream in, final ByteArrayOutputStream bytes) throws IOException
        {
            int matched = 0;
            final byte[] end = {'\r', '\n', '\r', '\n'};
            while (matched < end.length)
            {
                final int b = in.read();
                if (b == -1)
                {
                    return null;
                }
                bytes.write(b);
                matched = b == end[matched] ? matched + 1 : (b == '\r' ? 1 : 0);
            }
            return bytes.toString(StandardCharsets.ISO_8859_1);
        }


        private static boolean readChunked(final InputStream in, final ByteArrayOutputStream bytes) throws IOException
        {
            while (true)
            {
                final String sizeLine = readLine(in, bytes);
                if (sizeLine == null)
                {
                    return false;
                }
                final String hex = significantHex(sizeLine.split(";", 2)[0].trim());
                if (hex == null || hex.length() > 15)
                {
                    // A sign, a space inside, nothing at all, or more than a long holds: not a chunk size (RFC 9112 §7.1)
                    return false;
                }
                final long size = Long.parseLong(hex, 16);
                if (size == 0)
                {
                    // Trailers, up to the empty line
                    String trailer;
                    do
                    {
                        trailer = readLine(in, bytes);
                    }
                    while (trailer != null && !trailer.isEmpty());
                    return trailer != null;
                }
                for (long i = 0; i < size; i++)
                {
                    final int b = in.read();
                    if (b == -1)
                    {
                        return false;
                    }
                    bytes.write(b);
                }
                // The chunk's data ends with CRLF; anything else is framing the upstream must
                // not answer, so the request is recorded as incomplete.
                for (final int expected : new int[]{'\r', '\n'})
                {
                    final int b = in.read();
                    if (b == -1)
                    {
                        return false;
                    }
                    bytes.write(b);
                    if (b != expected)
                    {
                        return false;
                    }
                }
            }
        }

        private static String readLine(final InputStream in, final ByteArrayOutputStream bytes) throws IOException
        {
            final StringBuilder line = new StringBuilder();
            int previous = -1;
            while (true)
            {
                final int b = in.read();
                if (b == -1)
                {
                    return null;
                }
                bytes.write(b);
                if (previous == '\r' && b == '\n')
                {
                    line.setLength(line.length() - 1);
                    return line.toString();
                }
                line.append((char) b);
                previous = b;
            }
        }
    }
}
