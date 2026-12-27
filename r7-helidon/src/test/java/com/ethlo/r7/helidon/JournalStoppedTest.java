package com.ethlo.r7.helidon;

import static com.github.tomakehurst.wiremock.client.WireMock.aResponse;
import static com.github.tomakehurst.wiremock.client.WireMock.anyUrl;
import static com.github.tomakehurst.wiremock.client.WireMock.get;
import static com.github.tomakehurst.wiremock.client.WireMock.getRequestedFor;
import static com.github.tomakehurst.wiremock.client.WireMock.lessThan;
import static com.github.tomakehurst.wiremock.client.WireMock.urlPathEqualTo;
import static io.restassured.RestAssured.given;
import static org.assertj.core.api.Assertions.assertThat;

import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.lang.reflect.Field;
import java.net.InetAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.Map;
import java.util.concurrent.TimeUnit;

import org.junit.jupiter.api.AfterAll;
import org.junit.jupiter.api.Assumptions;
import org.junit.jupiter.api.BeforeAll;
import org.junit.jupiter.api.Test;

import com.ethlo.r7.ShardedJournalWriter;
import com.ethlo.r7.server.blocking.BlockingGateway;

import io.restassured.RestAssured;
import io.restassured.path.json.JsonPath;
import io.restassured.response.Response;

/**
 * Once a journal shard has stopped, as it does on a full disk, a request it would record is
 * refused before the upstream sees it: at every level, not only at FULL, whose first entry is
 * written before the request is forwarded.
 */
public class JournalStoppedTest extends AbstractR7IntegrationTest
{
    private static ServerSocket switchingUpstream;

    @BeforeAll
    public static void setupTopology() throws Exception
    {
        Assumptions.assumeTrue(System.getProperty("r7.test.mode", "in-process").equals("in-process"), "stops the gateway's journal by reflection");
        switchingUpstream = new ServerSocket(0, 50, InetAddress.getLoopbackAddress());
        Thread.ofVirtual().start(JournalStoppedTest::switchProtocols);
        System.setProperty("SWITCHING_PORT", Integer.toString(switchingUpstream.getLocalPort()));
        // The counts of an earlier run of this test, which the gateway would take up again
        Files.deleteIfExists(Path.of("journals", "telemetry.json"));
        startGateway("configs/journal-stopped/routes.yaml");
        final BlockingGateway gateway = (BlockingGateway) fieldOf(IN_PROCESS_SERVER, "gateway");
        final ShardedJournalWriter<?> writer = gateway.pipeline().journalWriter();
        for (int i = 0; i < writer.shardCount(); i++)
        {
            final Object batcher = fieldOf(writer.shard(i), "batcher");
            final Field failure = batcher.getClass().getDeclaredField("failure");
            failure.setAccessible(true);
            failure.set(batcher, new IOException("No space left on device"));
        }
    }

    @AfterAll
    public static void stopSwitchingUpstream() throws IOException
    {
        System.clearProperty("SWITCHING_PORT");
        if (switchingUpstream != null)
        {
            switchingUpstream.close();
        }
    }

    /**
     * An upstream that answers every request with a 101 and then waits for the connection to close.
     */
    private static void switchProtocols()
    {
        while (!switchingUpstream.isClosed())
        {
            try (Socket socket = switchingUpstream.accept())
            {
                final InputStream in = socket.getInputStream();
                readHead(in);
                socket.getOutputStream().write("HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nX-Upstream: yes\r\n\r\n".getBytes(StandardCharsets.ISO_8859_1));
                in.transferTo(OutputStream.nullOutputStream());
            }
            catch (final IOException e)
            {
                // The next connection, or the end of the test
            }
        }
    }

    private static String readHead(final InputStream in) throws IOException
    {
        final StringBuilder head = new StringBuilder();
        int b;
        while (head.indexOf("\r\n\r\n") < 0 && (b = in.read()) != -1)
        {
            head.append((char) b);
        }
        return head.toString();
    }

    private static Object fieldOf(final Object owner, final String name) throws ReflectiveOperationException
    {
        final Field field = owner.getClass().getDeclaredField(name);
        field.setAccessible(true);
        return field.get(owner);
    }

    @Test
    public void aRequestThatWouldBeJournaledIsRefusedBeforeTheUpstreamSeesIt()
    {
        UPSTREAM_SERVER.stubFor(get(anyUrl()).willReturn(aResponse().withStatus(200).withBody("ok")));
        for (final String path : new String[]{"/metadata/a", "/full/a"})
        {
            final String body = given().when().get(path).then().statusCode(503).extract().asString();
            assertThat(body).isEqualTo("Service Unavailable: the request cannot be recorded");
            UPSTREAM_SERVER.verify(0, getRequestedFor(urlPathEqualTo(path)));
        }
        given().when().get("/no-such-route").then().statusCode(503);
    }

    @Test
    public void aRequestThatIsNotJournaledIsServed()
    {
        UPSTREAM_SERVER.stubFor(get(anyUrl()).willReturn(aResponse().withStatus(200).withBody("ok")));
        given().when().get("/silent/a").then().statusCode(200);
        given().when().get("/errors/fine").then().statusCode(200);
    }

    @Test
    public void aResponseARuleWouldJournalDoesNotReachTheClient()
    {
        UPSTREAM_SERVER.stubFor(get(urlPathEqualTo("/errors/broken")).willReturn(aResponse().withStatus(502).withHeader("X-Upstream", "yes").withBody("secret")));
        final Response response = given().when().get("/errors/broken");
        assertThat(response.statusCode()).isEqualTo(500);
        assertThat(response.getHeader("X-Upstream")).isNull();
        assertThat(response.asString()).doesNotContain("secret");
    }

    @Test
    public void theUpstreamsFailureStillCountsAgainstIt() throws Exception
    {
        UPSTREAM_SERVER.stubFor(get(urlPathEqualTo("/guarded/broken")).willReturn(aResponse().withStatus(502).withBody("secret")));
        for (int i = 0; i < 10; i++)
        {
            given().when().get("/guarded/broken").then().statusCode(500);
        }
        // The first answer opens the circuit, once its body is read: that ends after the client's
        // answer, so the next request may still get through
        UPSTREAM_SERVER.verify(lessThan(5), getRequestedFor(urlPathEqualTo("/guarded/broken")));
        // What was read of the upstream's body was not sent to the client, nor counted as sent
        final int sent = 10 * "Internal Server Error: the response cannot be recorded".length();
        assertThat(metricsOf("guarded", 10).<Integer>get("traffic_flow.egress.body_bytes")).isEqualTo(sent);
    }

    @Test
    public void aSwitchThatCannotBeJournaledIsRefusedAndNotLeftOpen() throws Exception
    {
        try (Socket socket = new Socket("localhost", RestAssured.port))
        {
            socket.setSoTimeout(5_000);
            socket.getOutputStream().write(("GET /switching/a HTTP/1.1\r\n"
                    + "Host: localhost\r\n"
                    + "Connection: Upgrade\r\n"
                    + "Upgrade: websocket\r\n"
                    + "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n" // gitleaks:allow (RFC 6455 sample nonce)
                    + "Sec-WebSocket-Version: 13\r\n"
                    + "\r\n").getBytes(StandardCharsets.ISO_8859_1));
            final String answer = new String(socket.getInputStream().readAllBytes(), StandardCharsets.ISO_8859_1);
            assertThat(answer).startsWith("HTTP/1.1 500 ").endsWith("\r\n\r\nInternal Server Error: the response cannot be recorded");
            assertThat(answer).doesNotContainIgnoringCase("X-Upstream");
        }

        final JsonPath metrics = metricsOf("switching", 1);
        // The filter counted it as open, and then heard that it was over
        assertThat(metrics.<Integer>get("request_statistics.websocket_total")).isEqualTo(1);
        assertThat(metrics.<Integer>get("request_statistics.websocket_active")).isIn(null, 0);
        assertThat(metrics.<Map<String, Integer>>get("request_statistics.client_statuses")).isEqualTo(Map.of("500", 1));
        assertThat(metrics.<Map<String, Integer>>get("request_statistics.upstream_statuses")).isEqualTo(Map.of("101", 1));
    }

    /**
     * The route's metrics, once the 2 s snapshot has counted this many requests.
     */
    private static JsonPath metricsOf(final String route, final long requests) throws InterruptedException
    {
        final long deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(10);
        while (true)
        {
            final JsonPath status = given().accept("application/json").baseUri("http://localhost").port(18888).when().get("/").then().statusCode(200).extract().jsonPath();
            final String path = "route_metrics.find { it.id == '" + route + "' }";
            final Number total = status.get(path + ".request_statistics.total");
            if (total != null && total.longValue() >= requests)
            {
                return status.setRootPath(path);
            }
            assertThat(System.nanoTime()).as("the requests were not counted in time").isLessThan(deadline);
            Thread.sleep(250);
        }
    }
}
