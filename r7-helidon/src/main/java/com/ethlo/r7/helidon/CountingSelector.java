package com.ethlo.r7.helidon;

import java.nio.charset.StandardCharsets;
import java.time.Duration;
import java.util.Set;

import com.ethlo.r7.server.blocking.ListenerStatistics;
import io.helidon.common.buffers.BufferData;
import io.helidon.common.concurrency.limits.Limit;
import io.helidon.common.task.InterruptableTask;
import io.helidon.webserver.ConnectionContext;
import io.helidon.webserver.spi.ServerConnection;
import io.helidon.webserver.spi.ServerConnectionSelector;

/**
 * One of Helidon's protocol selectors, with the connections it accepts counted for the
 * management port. Helidon keeps no connection counters it will share, but every connection runs
 * inside one call to {@link ServerConnection#handle(Limit)}, so that call brackets its lifetime.
 * Selectors a listener is given run before the ones it derives from its protocols, so a wrapped
 * selector takes every connection the unwrapped one would have.
 */
final class CountingSelector implements ServerConnectionSelector
{
    /**
     * The HTTP/2 connection preface (RFC 9113, section 3.4), which Helidon's HTTP/2 selector
     * claims a connection by.
     */
    private static final byte[] HTTP2_PREFACE = "PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".getBytes(StandardCharsets.US_ASCII);

    private final ServerConnectionSelector delegate;
    private final ListenerStatistics statistics;
    private final Fallback fallback;

    /**
     * Whether a selector takes the connections the others would refuse, as the HTTP/1 selector
     * must (see {@link #supports(BufferData)}).
     */
    enum Fallback
    {
        /**
         * Claims only what its delegate claims.
         */
        NONE,
        /**
         * Claims everything.
         */
        ALL,
        /**
         * Claims everything but an HTTP/2 preface, which the listener's HTTP/2 selector takes.
         */
        ALL_BUT_HTTP2
    }

    CountingSelector(final ServerConnectionSelector delegate, final ListenerStatistics statistics, final Fallback fallback)
    {
        this.delegate = delegate;
        this.statistics = statistics;
        this.fallback = fallback;
    }

    @Override
    public int bytesToIdentifyConnection()
    {
        return this.delegate.bytesToIdentifyConnection();
    }

    /**
     * Helidon's HTTP/1 selector claims a connection only when its first line ends in
     * {@code HTTP/1.1} and CRLF. With more than one selector - and a listener given selectors has
     * its own derived ones too - a connection no selector claims is closed without a word: an
     * HTTP/1.0 request, an unknown version, a request line ended by a bare LF. As the fallback,
     * the HTTP/1 selector takes those as well, so that its parser answers them (505 for HTTP/1.0,
     * 400 for the rest), as it does on a listener with one selector. With HTTP/2 configured, the
     * whole HTTP/2 preface stays HTTP/2's, and the start of one waits for the rest; anything
     * else that only begins like it is HTTP/1's to refuse.
     */
    @Override
    public Support supports(final BufferData data)
    {
        final Support support = this.delegate.supports(data);
        if (support != Support.UNSUPPORTED || this.fallback == Fallback.NONE)
        {
            return support;
        }
        if (this.fallback == Fallback.ALL)
        {
            return Support.SUPPORTED;
        }
        data.rewind();
        final int available = data.available();
        final int length = Math.min(available, HTTP2_PREFACE.length);
        for (int i = 0; i < length; i++)
        {
            if (data.read() != (HTTP2_PREFACE[i] & 0xff))
            {
                return Support.SUPPORTED;
            }
        }
        return available >= HTTP2_PREFACE.length ? Support.UNSUPPORTED : Support.UNKNOWN;
    }

    @Override
    public Set<String> supportedApplicationProtocols()
    {
        return this.delegate.supportedApplicationProtocols();
    }

    @Override
    public ServerConnection connection(final ConnectionContext ctx)
    {
        return new Counted(this.delegate.connection(ctx), this.statistics);
    }

    /**
     * Also an {@link InterruptableTask}, as Helidon's HTTP/1 connection is: graceful shutdown
     * interrupts only connections that say they are between requests, and asks by that type.
     */
    private record Counted(ServerConnection delegate, ListenerStatistics statistics) implements ServerConnection, InterruptableTask<Void>
    {
        @Override
        public void handle(final Limit limit) throws InterruptedException
        {
            this.statistics.connectionOpened();
            try
            {
                this.delegate.handle(limit);
            }
            finally
            {
                this.statistics.connectionClosed();
            }
        }

        @Override
        public Duration idleTime()
        {
            return this.delegate.idleTime();
        }

        @Override
        public void close(final boolean interrupt)
        {
            this.delegate.close(interrupt);
        }

        @Override
        public boolean canInterrupt()
        {
            return this.delegate instanceof InterruptableTask<?> task && task.canInterrupt();
        }
    }
}
