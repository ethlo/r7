package com.ethlo.r7.helidon;

import static org.assertj.core.api.Assertions.assertThat;

import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.net.InetAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.net.SocketTimeoutException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;

import org.junit.jupiter.api.io.TempDir;
import org.junit.jupiter.params.ParameterizedTest;
import org.junit.jupiter.params.provider.ValueSource;

/**
 * A request whose first line no protocol selector claims - HTTP/1.0, an unknown version, a
 * request line ended by a bare LF - used to have its connection closed without a response,
 * because a listener given selectors has Helidon's derived ones as well, and with more than one
 * candidate Helidon drops what none claims. The HTTP/1 parser answers it instead, with HTTP/2
 * on or off.
 */
class UnclaimedConnectionTest
{
    @TempDir
    Path dir;

    @ParameterizedTest(name = "enable_http2: {0}")
    @ValueSource(booleans = {false, true})
    void aRequestNoSelectorClaimsIsAnswered(final boolean http2) throws Exception
    {
        final int port = freePort();
        Files.writeString(this.dir.resolve("routes.yaml"), """
                routes:
                  - id: answer
                    match:
                      - PathPrefix:
                          prefix: /
                    filters:
                      - ReturnResponse:
                          status: 200
                          body: hi
                """);
        Files.writeString(this.dir.resolve("server.yaml"), """
                server:
                  host: 127.0.0.1
                  port: %d
                management:
                  host: 127.0.0.1
                  port: %d
                http:
                  enable_http2: %s
                storage:
                  work_dir: %s
                """.formatted(port, freePort(), http2, this.dir.resolve("journals")));
        final R7Helidon gateway = new R7Helidon(this.dir.resolve("routes.yaml"), this.dir.resolve("server.yaml"));
        try
        {
            assertThat(statusLine(port, "GET / HTTP/1.0\r\nHost: x\r\n\r\n")).isEqualTo("HTTP/1.1 505 HTTP Version Not Supported");
            assertThat(statusLine(port, "GET / HTTP/1.2\r\nHost: x\r\n\r\n")).isEqualTo("HTTP/1.1 400 Bad Request");
            assertThat(statusLine(port, "GET /\r\n\r\n")).isEqualTo("HTTP/1.1 400 Bad Request");
            assertThat(statusLine(port, "GET / HTTP/1.1\nHost: x\n\n")).isEqualTo("HTTP/1.1 400 Bad Request");
            // Begins like the HTTP/2 preface and is not one
            assertThat(statusLine(port, "PRI * HTTP/2.0x\r\nHost: x\r\n\r\n")).isEqualTo("HTTP/1.1 400 Bad Request");
            assertThat(statusLine(port, "GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")).isEqualTo("HTTP/1.1 200 OK");
            if (http2)
            {
                assertThat(firstFrameType(port)).as("the server's first frame after an HTTP/2 preface is SETTINGS").isEqualTo(SETTINGS);
            }
            else
            {
                assertThat(statusLine(port, "PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n")).as("an HTTP/2 preface without HTTP/2").isEqualTo("HTTP/1.1 400 Bad Request");
            }
        }
        finally
        {
            gateway.stop();
        }
    }

    /**
     * The first line of the response, or what ended the read when there was none.
     */
    private static String statusLine(final int port, final String request) throws IOException
    {
        try (Socket socket = new Socket(InetAddress.getLoopbackAddress(), port))
        {
            socket.setSoTimeout(5_000);
            socket.getOutputStream().write(request.getBytes(StandardCharsets.ISO_8859_1));
            final InputStream in = socket.getInputStream();
            final ByteArrayOutputStream out = new ByteArrayOutputStream();
            try
            {
                in.transferTo(out);
            }
            catch (final SocketTimeoutException e)
            {
                // Whatever arrived is enough for the status line
            }
            final String response = out.toString(StandardCharsets.ISO_8859_1);
            return response.isEmpty() ? "<closed without a response>" : response.split("\r\n", 2)[0];
        }
    }

    private static final int SETTINGS = 0x4;

    /**
     * Opens with the HTTP/2 connection preface and an empty SETTINGS frame (prior knowledge),
     * which must still go to HTTP/2 rather than to the HTTP/1 fallback; returns the type of the
     * first frame the server sends.
     */
    private static int firstFrameType(final int port) throws IOException
    {
        try (Socket socket = new Socket(InetAddress.getLoopbackAddress(), port))
        {
            socket.setSoTimeout(5_000);
            final ByteArrayOutputStream preface = new ByteArrayOutputStream();
            preface.write("PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".getBytes(StandardCharsets.US_ASCII));
            preface.write(new byte[]{0, 0, 0, SETTINGS, 0, 0, 0, 0, 0});
            socket.getOutputStream().write(preface.toByteArray());
            final byte[] header = socket.getInputStream().readNBytes(9);
            assertThat(header).as("a frame header").hasSize(9);
            return header[3];
        }
    }

    private static int freePort() throws IOException
    {
        try (ServerSocket socket = new ServerSocket(0, 1, InetAddress.getLoopbackAddress()))
        {
            return socket.getLocalPort();
        }
    }
}
