package com.ethlo.r7.helidon;

import static com.github.tomakehurst.wiremock.client.WireMock.aResponse;
import static com.github.tomakehurst.wiremock.client.WireMock.anyUrl;
import static com.github.tomakehurst.wiremock.client.WireMock.get;
import static com.github.tomakehurst.wiremock.client.WireMock.getRequestedFor;
import static com.github.tomakehurst.wiremock.client.WireMock.urlPathEqualTo;
import static io.restassured.RestAssured.given;
import static org.assertj.core.api.Assertions.assertThat;

import java.io.IOException;
import java.lang.reflect.Field;

import org.junit.jupiter.api.Assumptions;
import org.junit.jupiter.api.BeforeAll;
import org.junit.jupiter.api.Test;

import com.ethlo.r7.ShardedJournalWriter;
import com.ethlo.r7.server.blocking.BlockingGateway;

import io.restassured.response.Response;

/**
 * Once a journal shard has stopped, as it does on a full disk, a request it would record is
 * refused before the upstream sees it: at every level, not only at FULL, whose first entry is
 * written before the request is forwarded.
 */
public class JournalStoppedTest extends AbstractR7IntegrationTest
{
    @BeforeAll
    public static void setupTopology() throws Exception
    {
        Assumptions.assumeTrue(System.getProperty("r7.test.mode", "in-process").equals("in-process"), "stops the gateway's journal by reflection");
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
}
