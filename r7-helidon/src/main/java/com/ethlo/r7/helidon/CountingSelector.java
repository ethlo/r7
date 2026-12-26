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
    private static final byte[] HTTP2_PREFACE_START = "PRI * HTTP/2.0".getBytes(StandardCharsets.US_ASCII);

    private final ServerConnectionSelector delegate;
    private final ListenerStatistics statistics;
    private final boolean fallback;

    /**
     * @param fallback whether this selector takes every connection the others would refuse, as
     *                 the HTTP/1 selector must (see {@link #supports(BufferData)})
     */
    CountingSelector(final ServerConnectionSelector delegate, final ListenerStatistics statistics, final boolean fallback)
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
     * 400 for the rest), as it does on a listener with one selector. An HTTP/2 preface stays
     * HTTP/2's.
     */
    @Override
    public Support supports(final BufferData data)
    {
        final Support support = this.delegate.supports(data);
        if (support != Support.UNSUPPORTED || !this.fallback)
        {
            return support;
        }
        data.rewind();
        return startsWith(data, HTTP2_PREFACE_START) ? Support.UNSUPPORTED : Support.SUPPORTED;
    }

    private static boolean startsWith(final BufferData data, final byte[] prefix)
    {
        if (data.available() < prefix.length)
        {
            return false;
        }
        for (final byte b : prefix)
        {
            if (data.read() != (b & 0xff))
            {
                return false;
            }
        }
        return true;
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
