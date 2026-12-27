package com.ethlo.r7.filters;

import static org.assertj.core.api.Assertions.assertThat;
import static org.assertj.core.api.Assertions.assertThatThrownBy;

import java.io.IOException;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.URI;
import java.nio.charset.StandardCharsets;

import org.junit.jupiter.api.Test;

import com.sun.net.httpserver.HttpServer;

class JwtAuthRedirectTest
{
    /**
     * A plain-http key URL (loopback only) follows no redirect, which could lead off the host in
     * cleartext.
     */
    @Test
    void aPlainHttpKeyUrlFollowsNoRedirect() throws Exception
    {
        final HttpServer server = HttpServer.create(new InetSocketAddress(InetAddress.getLoopbackAddress(), 0), 0);
        server.createContext("/certs", exchange ->
        {
            exchange.getResponseHeaders().add("Location", "/moved");
            exchange.sendResponseHeaders(302, -1);
            exchange.close();
        });
        server.createContext("/moved", exchange ->
        {
            final byte[] body = "{\"keys\":[]}".getBytes(StandardCharsets.UTF_8);
            exchange.sendResponseHeaders(200, body.length);
            exchange.getResponseBody().write(body);
            exchange.close();
        });
        server.start();
        try
        {
            final String base = "http://127.0.0.1:" + server.getAddress().getPort();
            final JwtAuthFactory.NoPlainRedirects retriever = new JwtAuthFactory.NoPlainRedirects();
            assertThat(retriever.retrieveResource(URI.create(base + "/moved").toURL()).getContent()).contains("keys");
            assertThatThrownBy(() -> retriever.retrieveResource(URI.create(base + "/certs").toURL()))
                    .isInstanceOf(IOException.class);
        }
        finally
        {
            server.stop(0);
        }
    }
}
