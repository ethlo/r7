package com.ethlo.r7.upstream;

import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.ConnectException;
import java.net.SocketTimeoutException;
import java.nio.charset.StandardCharsets;
import java.util.concurrent.TimeUnit;

import com.ethlo.r7.api.MutableGatewayResponse;
import com.ethlo.r7.core.proxy.NoAvailableTargetException;
import com.ethlo.r7.core.proxy.ProxyConnectionException;
import com.ethlo.r7.core.proxy.ProxyPoolExhaustedException;

/**
 * Runs one proxied exchange on the calling thread, which must be allowed to block: pick a target,
 * send the request head and body, read the response head, commit the client's response and relay
 * the body. The client side is whatever the server's {@link ProxiedExchange} gives it.
 */
public final class UpstreamRelay
{
    private UpstreamRelay()
    {
    }

    /**
     * @throws ProxyFailure when the exchange did not complete; the server answers the client with
     *                      its status unless the response has already started
     */
    public static void relay(final HttpUpstream upstream, final ProxiedExchange exchange, final String routeId) throws ProxyFailure
    {
        HttpUpstream.Target target = upstream.pick();
        if (target == null)
        {
            throw new ProxyFailure(503, "No upstream available", new NoAvailableTargetException("No target is up for " + routeId));
        }

        final UpstreamOptions options = upstream.options();
        final long deadline = System.nanoTime() + options.maxRequestTime().toNanos();
        final long declaredLength;
        try
        {
            declaredLength = exchange.forwardHeaders().getFirst("Content-Length") != null ? Http1.requestContentLength(exchange.forwardHeaders()) : -1;
        }
        catch (final ClientProtocolException e)
        {
            throw new ProxyFailure(400, "Bad request", null);
        }
        final Http1.Framing framing = Http1.Framing.ofRequest(exchange.forwardHeaders());

        // A target that refuses the connection gets nothing, so the next one may be tried: once
        // per target that is up, as Undertow's load balancer does.
        for (int triesLeft = Math.max(1, upstream.targetCount()); ; )
        {
            exchange.attemptedTarget(target.uri);
            try
            {
                exchangeWith(target, exchange, framing, declaredLength, deadline, options);
                return;
            }
            catch (final ConnectFailedException e)
            {
                // Under a millisecond left counts as none: socket timeouts are whole milliseconds
                if (deadline - System.nanoTime() < TimeUnit.MILLISECONDS.toNanos(1))
                {
                    throw new ProxyFailure(504, "Upstream timed out", new SocketTimeoutException("Connecting to " + target.uri + " used up max_request_time"));
                }
                final HttpUpstream.Target next = --triesLeft > 0 ? upstream.pick() : null;
                if (next == null)
                {
                    throw new ProxyFailure(503, "Upstream connection failed", new ProxyConnectionException("TCP Connection failed to: " + target.uri));
                }
                target = next;
            }
        }
    }

    /**
     * A connection to a target could not be made; nothing was sent, so another target may be tried.
     */
    private static final class ConnectFailedException extends Exception
    {
        ConnectFailedException()
        {
            super(null, null, false, false);
        }
    }

    private static void exchangeWith(final HttpUpstream.Target target, final ProxiedExchange exchange, final Http1.Framing framing, final long declaredLength,
                                     final long deadline, final UpstreamOptions options) throws ProxyFailure, ConnectFailedException
    {
        final byte[] head;
        try
        {
            head = Http1.requestHead(target, exchange);
        }
        catch (final ClientProtocolException e)
        {
            throw new ProxyFailure(400, "Bad request", null);
        }
        exchange.onUpstreamRequestHead(head);
        try
        {
            target.acquireSlot(deadline);
        }
        catch (final PoolExhaustedException e)
        {
            throw new ProxyFailure(503, "Upstream busy", new ProxyPoolExhaustedException(e.getMessage()));
        }

        final Attempt attempt = new Attempt(declaredLength);
        HttpUpstream.Connection connection = null;
        try
        {
            try
            {
                connection = target.acquire(deadline);
            }
            catch (final ConnectException | SocketTimeoutException e)
            {
                // Refused, or no answer within the connect timeout: nothing was sent.
                throw new ConnectFailedException();
            }
            HttpUpstream.track(connection, deadline);
            Http1.ResponseHead response;
            try
            {
                response = exchangeHead(connection, exchange, head, framing, options, attempt);
            }
            catch (final IOException e)
            {
                if (!mayRetry(connection, exchange, framing, attempt, e))
                {
                    throw e;
                }
                HttpUpstream.untrack(connection);
                connection.close();
                connection = target.connect(deadline);
                HttpUpstream.track(connection, deadline);
                attempt.requestFlushed = false;
                response = exchangeHead(connection, exchange, head, framing, options, attempt);
            }
            exchange.onUpstreamResponseHead(response.status, response.relayed);
            if (response.status == 101)
            {
                // The connection is the tunnel's from here: no longer bounded by max_request_time,
                // never pooled, and closed by the tunnel or by switchProtocols on failure.
                HttpUpstream.untrack(connection);
                final HttpUpstream.Connection upgraded = connection;
                connection = null;
                switchProtocols(upgraded, exchange, response);
                return;
            }
            // max_request_time bounds getting an answer, not how long the answer takes to relay
            HttpUpstream.liftDeadline(connection);
            final boolean reusable = relayResponse(connection, exchange, response, options);
            HttpUpstream.untrack(connection);
            if (reusable && !connection.expired)
            {
                target.release(connection);
            }
            else
            {
                connection.close();
            }
            connection = null;
        }
        catch (final SocketTimeoutException e)
        {
            throw new ProxyFailure(504, "Upstream timed out", e);
        }
        catch (final RequestBodyTooLargeException e)
        {
            throw new ProxyFailure(413, "Request body too large", null);
        }
        catch (final ClientProtocolException | ClientBodyException e)
        {
            // The client's doing, not the upstream's; nothing to report.
            throw new ProxyFailure(400, "Bad request", null);
        }
        catch (final ClientWriteException e)
        {
            exchange.onClientAborted();
            // No cause: the client left, which StandardErrorHandler would otherwise log as an upstream error.
            throw new ProxyFailure(502, "Upstream failed", null);
        }
        catch (final IOException e)
        {
            if (connection != null && connection.expired)
            {
                throw new ProxyFailure(504, "Upstream timed out", new SocketTimeoutException("The exchange with " + target.uri + " exceeded max_request_time"));
            }
            throw new ProxyFailure(502, "Upstream failed", new ProxyConnectionException("Upstream exchange failed with " + target.uri + ": " + e.getMessage()));
        }
        finally
        {
            if (connection != null)
            {
                HttpUpstream.untrack(connection);
                connection.close();
            }
            target.releaseSlot();
        }
    }

    /**
     * What the first try got as far as, which decides whether a second is safe.
     */
    private static final class Attempt
    {
        final long declaredLength;
        boolean requestFlushed;

        Attempt(final long declaredLength)
        {
            this.declaredLength = declaredLength;
        }
    }

    /**
     * Whether a failure on a pooled connection may be retried on a fresh one. The usual cause is
     * benign - the upstream closed the connection while it sat idle - but from here that cannot be
     * told apart from an upstream that received the request, acted on it, and then failed. So a
     * request is sent twice only when doing so is harmless (RFC 9110 §9.2.2), or when it never
     * left the gateway. A request with a body is never retried: the body has been consumed.
     */
    private static boolean mayRetry(final HttpUpstream.Connection connection, final ProxiedExchange exchange, final Http1.Framing framing, final Attempt attempt, final IOException failure)
    {
        if (!connection.reused || framing != Http1.Framing.NONE || failure instanceof UpstreamProtocolException)
        {
            return false;
        }
        return !attempt.requestFlushed || Http1.isIdempotent(exchange.forwardMethod());
    }

    /**
     * Sends the request head and body and reads the upstream's final response head.
     */
    private static Http1.ResponseHead exchangeHead(final HttpUpstream.Connection connection, final ProxiedExchange exchange, final byte[] head,
                                                   final Http1.Framing framing, final UpstreamOptions options, final Attempt attempt) throws IOException
    {
        final OutputStream out = connection.out;
        try
        {
            out.write(head);
            if (framing != Http1.Framing.NONE)
            {
                copyRequestBody(out, exchange, framing, attempt.declaredLength);
            }
            out.flush();
            attempt.requestFlushed = true;
        }
        catch (final ClientBodyException | ClientProtocolException | RequestBodyTooLargeException e)
        {
            throw e;
        }
        catch (final IOException e)
        {
            if (framing == Http1.Framing.NONE)
            {
                throw e;
            }
            // The upstream stopped reading the body. It may have answered first - 413 is the
            // usual reason to stop - and then its answer is what the client should get, not 502.
            final Http1.ResponseHead early = earlyResponse(connection, options);
            if (early == null)
            {
                throw e;
            }
            return early;
        }

        final Http1.ResponseHead response = Http1.readResponseHead(connection.reader, options.maxHeadBytes(), options.maxHeaderCount());
        if (response == null)
        {
            throw new IOException("Upstream closed the connection before responding");
        }
        return response;
    }

    private static Http1.ResponseHead earlyResponse(final HttpUpstream.Connection connection, final UpstreamOptions options)
    {
        try
        {
            final Http1.ResponseHead early = Http1.readResponseHead(connection.reader, options.maxHeadBytes(), options.maxHeaderCount());
            if (early != null)
            {
                // The request was not fully sent, so nothing after this response can be trusted.
                early.close = true;
            }
            return early;
        }
        catch (final IOException ignored)
        {
            return null;
        }
    }

    /**
     * A write to the client failed while relaying the response: the client's doing, not the
     * upstream's.
     */
    private static final class ClientWriteException extends IOException
    {
        ClientWriteException(final IOException cause)
        {
            super(cause.getMessage(), cause);
        }
    }

    /**
     * A read of the client's request body failed: the client went away or sent a broken body. Kept
     * apart from a failed write upstream, which may mean the upstream has already answered.
     */
    private static final class ClientBodyException extends IOException
    {
        ClientBodyException(final IOException cause)
        {
            super("Reading the client's request body failed: " + cause.getMessage(), cause);
        }
    }

    /**
     * @param declaredLength the Content-Length a LENGTH-framed body must match exactly: a server
     *                       that hands over more or fewer bytes (HTTP/2 lets a client send a
     *                       DATA stream of any length) must not have that forwarded as a
     *                       fixed-length HTTP/1.1 body, where the difference becomes the start
     *                       of another request, or holds the upstream waiting
     */
    private static void copyRequestBody(final OutputStream out, final ProxiedExchange exchange, final Http1.Framing framing, final long declaredLength) throws IOException
    {
        final InputStream in = exchange.openRequestBody();
        final byte[] buffer = new byte[8192];
        long copied = 0;
        while (true)
        {
            final int n;
            try
            {
                n = in.read(buffer);
            }
            catch (final RequestBodyTooLargeException e)
            {
                // A server that enforces max_entity_size in its own reader (Helidon): 413, as
                // when onRequestBody finds the body too large.
                throw e;
            }
            catch (final IOException e)
            {
                throw new ClientBodyException(e);
            }
            if (n == -1)
            {
                break;
            }
            copied += n;
            if (framing == Http1.Framing.LENGTH && copied > declaredLength)
            {
                throw new ClientProtocolException("The request body is longer than its Content-Length");
            }
            exchange.onRequestBody(buffer, 0, n);
            if (framing == Http1.Framing.CHUNKED)
            {
                out.write(Integer.toHexString(n).getBytes(StandardCharsets.ISO_8859_1));
                out.write(Http1.CRLF);
                out.write(buffer, 0, n);
                out.write(Http1.CRLF);
            }
            else
            {
                out.write(buffer, 0, n);
            }
        }
        if (framing == Http1.Framing.LENGTH && copied != declaredLength)
        {
            throw new ClientProtocolException("The request body is shorter than its Content-Length");
        }
        // Only reached when the whole body was read: a failure above leaves a chunked body
        // without its terminating chunk, and the socket is then closed, so the upstream sees a
        // truncated request rather than a complete one.
        if (framing == Http1.Framing.CHUNKED)
        {
            out.write('0');
            out.write(Http1.CRLF);
            out.write(Http1.CRLF);
        }
    }

    /**
     * Relays the upstream's response to the client. Returns whether the upstream connection can
     * be reused: the body was framed and read to its end, and nothing obliges a close.
     */
    private static boolean relayResponse(final HttpUpstream.Connection connection, final ProxiedExchange exchange, final Http1.ResponseHead head, final UpstreamOptions options) throws IOException, ProxyFailure
    {
        final MutableGatewayResponse response = exchange.clientResponse();
        response.status(head.status);
        for (int i = 0; i < head.relayed.size(); i += 2)
        {
            response.headers().add(head.relayed.get(i), head.relayed.get(i + 1));
        }

        final boolean headRequest = "HEAD".equalsIgnoreCase(exchange.forwardMethod());
        final boolean noBody = headRequest || head.status == 204 || head.status == 304;
        if (noBody)
        {
            if (headRequest && head.status != 204 && head.status != 304 && head.contentLength >= 0)
            {
                // What a GET would have sent, which is often what a HEAD is asked for
                response.headers().set("Content-Length", Long.toString(head.contentLength));
            }
            exchange.onUpstreamResponseEnd();
            commitToClient(exchange, false);
            return !head.close;
        }
        if (head.status == 205)
        {
            // It has no content (RFC 9110 §15.3.6). Its framing is read as any other's, so what an
            // upstream sent with it all the same is left on the connection, which ends here.
            response.headers().set("Content-Length", "0");
            exchange.onUpstreamResponseEnd();
            commitToClient(exchange, false);
            return !head.close && head.contentLength == 0;
        }
        if (!head.chunked && head.contentLength >= 0)
        {
            response.headers().set("Content-Length", Long.toString(head.contentLength));
        }

        final HttpUpstream.LineReader in = connection.reader;
        final OutputStream out = commitToClient(exchange, true);
        final boolean reusable;
        try
        {
            if (head.chunked)
            {
                relayChunked(in, out, exchange, options);
                reusable = !head.close;
            }
            else if (head.contentLength >= 0)
            {
                relayExactly(in, out, exchange, head.contentLength);
                reusable = !head.close;
            }
            else
            {
                // Neither length nor chunked: the body runs to the close (RFC 9112 §6.3, item 8).
                relayExactly(in, out, exchange, Long.MAX_VALUE);
                reusable = false;
            }
        }
        catch (final IOException | RuntimeException e)
        {
            // Not out.close(): that would complete the client's message around a partial body.
            // A flush, though: the head and what was relayed must be on the wire before the
            // server drops the connection, so that the client sees the head it was promised
            // and then the truncation. Left in the server's buffer, they are lost with it.
            flushQuietly(out);
            exchange.abortResponse();
            // Only an IOException from the upstream side: a RuntimeException here is r7's own
            // (the tee, the journal, the output stream) and says nothing about the upstream.
            if (e instanceof IOException && !(e instanceof ClientWriteException))
            {
                exchange.onUpstreamBodyFailed();
            }
            throw e;
        }
        exchange.onUpstreamResponseEnd();
        try
        {
            out.close();
        }
        catch (final IOException e)
        {
            throw new ClientWriteException(e);
        }
        return reusable;
    }

    private static OutputStream commitToClient(final ProxiedExchange exchange, final boolean body) throws IOException
    {
        try
        {
            return exchange.commit(body);
        }
        catch (final IOException e)
        {
            throw new ClientWriteException(e);
        }
    }

    /**
     * The upstream answered 101: relay the switch to the client and hand both connections to a
     * {@link Tunnel}. Closes the upstream connection on every path that does not hand it over.
     */
    private static void switchProtocols(final HttpUpstream.Connection connection, final ProxiedExchange exchange, final Http1.ResponseHead head) throws IOException, ProxyFailure
    {
        final Tunnel tunnel = new Tunnel(connection);
        boolean handedOver = false;
        try
        {
            // The sanitiser forwards Upgrade only for a WebSocket handshake. A 101 to anything
            // else is an upstream speaking a protocol the client never asked for, on a
            // connection that would carry it to the client unchecked.
            final String upgrade = exchange.forwardHeaders().getFirst("Upgrade");
            if (upgrade == null)
            {
                throw new UpstreamProtocolException("Upstream switched protocols on a request that did not ask to upgrade");
            }
            if (!exchange.canUpgrade())
            {
                throw new ProxyFailure(502, "WebSocket tunnelling is not supported by this server", null);
            }
            final MutableGatewayResponse response = exchange.clientResponse();
            response.status(101);
            for (int i = 0; i < head.relayed.size(); i += 2)
            {
                response.headers().add(head.relayed.get(i), head.relayed.get(i + 1));
            }
            // Upgrade and Connection are hop-by-hop and were not relayed; the switch has to be
            // announced on the client's hop too. The handshake headers (Sec-WebSocket-*) were.
            response.headers().set("Upgrade", upgrade);
            response.headers().set("Connection", "Upgrade");
            exchange.upgrade(tunnel);
            handedOver = true;
        }
        finally
        {
            if (!handedOver)
            {
                tunnel.close();
            }
        }
    }

    private static void flushQuietly(final OutputStream out)
    {
        try
        {
            out.flush();
        }
        catch (final IOException | RuntimeException e)
        {
            // The client connection is being dropped anyway.
        }
    }

    private static void relayExactly(final HttpUpstream.LineReader in, final OutputStream out, final ProxiedExchange exchange, final long length) throws IOException
    {
        // Written from the reader's own buffer: a copy buffer per response was an 8 KB
        // allocation and a copy for every body.
        long remaining = length;
        while (remaining > 0)
        {
            final int n = in.next((int) Math.min(Integer.MAX_VALUE, remaining));
            if (n == -1)
            {
                if (length == Long.MAX_VALUE)
                {
                    return;
                }
                throw new IOException("Upstream closed the connection " + remaining + " bytes short of its Content-Length");
            }
            writeResponseBody(out, exchange, in.buffer(), in.start(), n);
            remaining -= n;
        }
    }

    private static void relayChunked(final HttpUpstream.LineReader in, final OutputStream out, final ProxiedExchange exchange, final UpstreamOptions options) throws IOException
    {
        while (true)
        {
            final String sizeLine = in.readLine(Http1.MAX_CHUNK_LINE);
            if (sizeLine == null)
            {
                throw new UpstreamProtocolException("Upstream closed the connection inside a chunked body");
            }
            final long size = Http1.parseChunkSize(sizeLine);
            if (size == 0)
            {
                skipTrailers(in, options);
                return;
            }
            long remaining = size;
            while (remaining > 0)
            {
                final int n = in.next((int) Math.min(Integer.MAX_VALUE, remaining));
                if (n == -1)
                {
                    throw new UpstreamProtocolException("Upstream closed the connection inside a chunk");
                }
                writeResponseBody(out, exchange, in.buffer(), in.start(), n);
                remaining -= n;
            }
            // Exactly CRLF after the data: anything else means the chunk was longer than its
            // size said, and the excess would be read as the next chunk's size.
            final String end = in.readLine(0);
            if (end == null)
            {
                throw new UpstreamProtocolException("Upstream closed the connection inside a chunked body");
            }
        }
    }

    /**
     * Trailers are not relayed yet, but they are read to the end so the connection can be reused,
     * under the same bounds as a response head.
     */
    private static void skipTrailers(final HttpUpstream.LineReader in, final UpstreamOptions options) throws IOException
    {
        int budget = options.maxHeadBytes();
        for (int count = 0; ; count++)
        {
            final String trailer = in.readLine(Math.max(0, budget));
            if (trailer == null)
            {
                throw new UpstreamProtocolException("Upstream closed the connection inside chunked trailers");
            }
            if (trailer.isEmpty())
            {
                return;
            }
            if (count >= options.maxHeaderCount())
            {
                throw new UpstreamProtocolException("Upstream sent more than " + options.maxHeaderCount() + " trailers");
            }
            budget -= trailer.length() + 2;
        }
    }

    private static void writeResponseBody(final OutputStream out, final ProxiedExchange exchange, final byte[] buffer, final int offset, final int n) throws IOException
    {
        exchange.onResponseBody(buffer, offset, n);
        try
        {
            out.write(buffer, offset, n);
        }
        catch (final IOException e)
        {
            throw new ClientWriteException(e);
        }
    }
}
