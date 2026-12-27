package com.ethlo.r7.helidon;

import java.io.FilterInputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.InetSocketAddress;
import java.net.SocketAddress;

import com.ethlo.r7.api.GatewayHeaders;
import com.ethlo.r7.server.GatewayPipeline;
import com.ethlo.r7.server.blocking.BlockingServerExchange;
import com.ethlo.r7.server.blocking.WireHeaders;
import com.ethlo.r7.upstream.RequestBodyTooLargeException;
import io.helidon.http.Header;
import io.helidon.http.HeaderNames;
import io.helidon.http.HeaderValues;
import io.helidon.http.Headers;
import io.helidon.http.HttpPrologue;
import io.helidon.http.RequestException;
import io.helidon.webserver.http.ServerRequest;
import io.helidon.webserver.http.ServerResponse;

/**
 * One request on Helidon's Níma web server: Helidon's request and response objects under
 * {@link BlockingServerExchange}, on the request's own virtual thread.
 */
final class HelidonGatewayExchange extends BlockingServerExchange
{
    private final ServerRequest req;
    private final ServerResponse res;

    HelidonGatewayExchange(final GatewayPipeline pipeline, final ServerRequest req, final ServerResponse res)
    {
        // Not UriPath.path(): Helidon resolves dot segments there, and the guard must see them.
        super(pipeline, protocolOf(req.prologue()), req.prologue().method().text(),
                req.prologue().uriPath().rawPath(), req.prologue().query().rawValue(), headersOf(req.headers()));
        this.req = req;
        this.res = res;
        // A proxy relays the upstream's encoding as it is. Left on, Helidon parses Accept-Encoding
        // for every response and adds Vary: Accept-Encoding the upstream never sent.
        res.automaticContentEncoding(false);
    }

    /**
     * "HTTP/1.1" or "HTTP/2.0", without building a string for the common case.
     */
    static String protocolOf(final HttpPrologue prologue)
    {
        final String version = prologue.protocolVersion();
        return "1.1".equals(version) ? "HTTP/1.1" : prologue.protocol() + '/' + version;
    }

    static WireHeaders headersOf(final Headers wire)
    {
        final WireHeaders headers = new WireHeaders();
        for (final Header header : wire)
        {
            final String name = header.name();
            // Nearly every header has one value: get() gives it without the list allValues()
            // builds for every header it is asked about.
            if (header.valueCount() == 1)
            {
                headers.addFromWire(name, header.get());
                continue;
            }
            for (final String value : header.allValues())
            {
                headers.addFromWire(name, value);
            }
        }
        return headers;
    }

    @Override
    protected InetSocketAddress peerAddress()
    {
        final SocketAddress address = this.req.remotePeer().address();
        return address instanceof InetSocketAddress inet ? inet : null;
    }

    @Override
    protected InputStream requestBody()
    {
        return new BodyStream(this.req.content().inputStream());
    }

    /**
     * Helidon fails a body read with unchecked exceptions where the relay expects an
     * {@link IOException} from a failed client body: its own {@link RequestException} (a body
     * past max_entity_size, maxPayloadSize), and whatever its chunk decoder throws on a chunked
     * body it cannot parse (a size that is not hex, a bare LF). Unmapped, they escaped as an
     * unexpected error and a 500.
     */
    private static final class BodyStream extends FilterInputStream
    {
        BodyStream(final InputStream in)
        {
            super(in);
        }

        @Override
        public int read() throws IOException
        {
            try
            {
                return super.read();
            }
            catch (final RuntimeException e)
            {
                throw translate(e);
            }
        }

        @Override
        public int read(final byte[] buffer, final int offset, final int length) throws IOException
        {
            try
            {
                return super.read(buffer, offset, length);
            }
            catch (final RuntimeException e)
            {
                throw translate(e);
            }
        }

        private static IOException translate(final RuntimeException e)
        {
            if (e instanceof RequestException request && request.status().code() == 413)
            {
                return new RequestBodyTooLargeException();
            }
            return new IOException(e.getMessage(), e);
        }
    }

    @Override
    protected void writeHead(final int status, final GatewayHeaders headers)
    {
        this.res.status(HelidonStatuses.of(status));
        // Added, not set: a name that repeats (Set-Cookie above all) must keep every line.
        headers.forEach(this.res.headers(), (h, name, value) -> h.add(HeaderNames.create(name), value));
    }

    @Override
    protected void send(final byte[] body)
    {
        this.res.send(body);
    }

    @Override
    protected void sendNoBody()
    {
        final int status = this.res.status().code();
        if ("HEAD".equalsIgnoreCase(method()) && parsedAsHttp1() && status != 204 && status != 205 && status != 304 && !this.res.headers().contains(HeaderNames.CONTENT_LENGTH))
        {
            // The upstream did not say how long the body would be. Helidon would say 0; this says
            // what a GET would be sent (RFC 9112 §6.1)
            this.res.header(HeaderValues.TRANSFER_ENCODING_CHUNKED);
        }
        this.res.send();
    }

    @Override
    protected OutputStream responseBody()
    {
        return this.res.outputStream();
    }

    @Override
    protected boolean isResponseStarted()
    {
        return this.res.isSent();
    }

    @Override
    protected void closeConnectionAfterResponse()
    {
        this.res.header("Connection", "close");
    }
}
