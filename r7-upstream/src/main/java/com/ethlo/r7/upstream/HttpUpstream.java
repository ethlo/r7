package com.ethlo.r7.upstream;

import java.io.BufferedOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.InetSocketAddress;
import java.net.Socket;
import java.net.SocketTimeoutException;
import java.net.URI;
import java.util.List;
import java.util.Set;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ConcurrentLinkedDeque;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.concurrent.Semaphore;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicLong;

import javax.net.ssl.SSLContext;
import javax.net.ssl.SSLParameters;
import javax.net.ssl.SSLSocket;

import org.slf4j.Logger;
import org.slf4j.LoggerFactory;

import com.ethlo.r7.server.UpstreamHandle;

/**
 * A route's upstream: the targets the health monitor reports up, picked round robin, and a pool
 * of idle keep-alive connections per target. Plain blocking sockets: {@link UpstreamRelay} runs
 * each exchange on a thread that may block, a virtual thread in practice, so a blocked read parks
 * that thread and nothing else.
 * <p>
 * HTTP/1.1, over TCP or TLS. Per target, at most {@link UpstreamOptions#maxConnectionsPerTarget}
 * requests are in flight and at most {@link UpstreamOptions#maxQueuePerTarget} wait for one;
 * every exchange's wait for a response head is bounded by {@link UpstreamOptions#maxRequestTime}. Names no server type, so
 * every server shares it.
 */
public final class HttpUpstream implements UpstreamHandle
{
    private static final Logger logger = LoggerFactory.getLogger(HttpUpstream.class);
    private static final int MAX_IDLE_PER_TARGET = 64;

    private final List<Target> up = new CopyOnWriteArrayList<>();
    private final AtomicInteger next = new AtomicInteger();
    private final UpstreamOptions options;
    private final int readTimeoutMillis;
    private final int connectTimeoutMillis;

    public HttpUpstream(final UpstreamOptions options)
    {
        this.options = options;
        // Socket timeouts are int milliseconds. Converted here so that a route whose timeout does
        // not fit fails while its generation is prepared - before any monitor starts or request
        // arrives - rather than on its first connection.
        this.readTimeoutMillis = Math.toIntExact(options.readTimeout().toMillis());
        this.connectTimeoutMillis = Math.toIntExact(options.connectTimeout().toMillis());
    }

    UpstreamOptions options()
    {
        return this.options;
    }

    private SSLContext sslContext() throws IOException
    {
        if (this.options.sslContext() != null)
        {
            return this.options.sslContext();
        }
        try
        {
            return SSLContext.getDefault();
        }
        catch (final java.security.NoSuchAlgorithmException e)
        {
            throw new IOException("No default TLS context", e);
        }
    }

    // --- Deadlines -----------------------------------------------------------------------------

    /**
     * Connections with an exchange in flight, for the sweeper. One registry and one thread for
     * every upstream, not a timer task per request: at 100k requests a second a scheduled task
     * each is an allocation and a contended heap operation each, and routes come and go on
     * hot reload without anything to stop a thread of theirs.
     */
    private static final Set<Connection> IN_FLIGHT = ConcurrentHashMap.newKeySet();
    private static final long SWEEP_MILLIS = 250;

    static
    {
        Thread.ofPlatform().daemon().name("r7-upstream-deadlines").start(() ->
        {
            while (true)
            {
                try
                {
                    Thread.sleep(SWEEP_MILLIS);
                    final long now = System.nanoTime();
                    for (final Connection c : IN_FLIGHT)
                    {
                        if (c.reader.claimTimeout(now, c.readTimeoutNanos))
                        {
                            // A socket read past read_timeout. Not SO_TIMEOUT: on a virtual thread
                            // that arms and cancels a timer for every read that waits, which cost
                            // about a fifth of the gateway's CPU per request. The claim makes
                            // that read fail even if its bytes arrive first, so a connection
                            // closed here is never one that went back to the pool.
                            c.close();
                            IN_FLIGHT.remove(c);
                        }
                        else if (now - c.deadline > 0)
                        {
                            // A read waits no longer than its timeout, but a write to an upstream
                            // that stopped reading has no timeout at all: closing the socket is
                            // what ends both.
                            c.expired = true;
                            c.close();
                            IN_FLIGHT.remove(c);
                        }
                    }
                }
                catch (final InterruptedException e)
                {
                    return;
                }
                catch (final RuntimeException e)
                {
                    logger.warn("Upstream deadline sweep failed", e);
                }
            }
        });
    }

    static void track(final Connection connection, final long deadline)
    {
        connection.deadline = deadline;
        IN_FLIGHT.add(connection);
    }

    /**
     * Ends the exchange's deadline but keeps the read timeout: once the response head is in,
     * max_request_time has done its job. The body may take as long as it keeps arriving, as a
     * large download over a slow link does; an upstream that stops sending is still ended by
     * read_timeout, and a client that stops reading by the server's own write timeout.
     */
    static void liftDeadline(final Connection connection)
    {
        // Far enough ahead that it never comes, near enough that now - deadline cannot overflow
        connection.deadline = System.nanoTime() + Long.MAX_VALUE / 2;
    }

    static void untrack(final Connection connection)
    {
        IN_FLIGHT.remove(connection);
    }

    @Override
    public void onTargetUp(final URI target)
    {
        for (final Target existing : up)
        {
            if (existing.uri.equals(target))
            {
                return;
            }
        }
        logger.info("Target {} is reported as available", target);
        up.add(new Target(target));
    }

    @Override
    public void onTargetDown(final URI target)
    {
        logger.info("Target {} is reported as unavailable", target);
        up.removeIf(t ->
        {
            if (t.uri.equals(target))
            {
                t.closeIdle();
                return true;
            }
            return false;
        });
    }

    /**
     * How many targets are up: the most a request is worth trying.
     */
    int targetCount()
    {
        return this.up.size();
    }

    /**
     * The next target, round robin; {@code null} if none is up.
     */
    Target pick()
    {
        final List<Target> targets = this.up;
        final int n = targets.size();
        if (n == 0)
        {
            return null;
        }
        try
        {
            return targets.get(Math.floorMod(next.getAndIncrement(), n));
        }
        catch (final IndexOutOfBoundsException e)
        {
            // A target went down between size() and get(); try once more with the new list.
            return targets.isEmpty() ? null : targets.getFirst();
        }
    }

    final class Target
    {
        final URI uri;
        final String host;
        final int port;
        /**
         * The target's path, prepended to every forwarded request target; empty for "/".
         */
        final String basePath;
        final String hostHeader;
        final boolean secure;
        private final ConcurrentLinkedDeque<Connection> idle = new ConcurrentLinkedDeque<>();
        /**
         * How many connections {@link #idle} holds, give or take the ones in passage: the deque's
         * own size() walks every node.
         */
        private final AtomicInteger idleCount = new AtomicInteger();
        private final Semaphore slots = new Semaphore(options.maxConnectionsPerTarget());
        private final AtomicInteger waiting = new AtomicInteger();

        private Target(final URI uri)
        {
            this.uri = uri;
            final TargetAddress address = TargetAddress.of(uri);
            this.host = address.host();
            this.secure = address.secure();
            this.port = address.port();
            this.basePath = address.basePath();
            this.hostHeader = address.hostHeader();
        }

        boolean preserveHost()
        {
            return options.preserveHost();
        }

        /**
         * Takes one of the target's in-flight slots, waiting for one until {@code deadline} if
         * all are taken and the queue has room.
         *
         * @throws PoolExhaustedException when the queue is full, or no slot came free in time
         */
        void acquireSlot(final long deadline) throws PoolExhaustedException
        {
            if (this.slots.tryAcquire())
            {
                return;
            }
            if (this.waiting.incrementAndGet() > options.maxQueuePerTarget())
            {
                this.waiting.decrementAndGet();
                throw new PoolExhaustedException("Connection pool full for: " + this.uri);
            }
            try
            {
                if (!this.slots.tryAcquire(Math.max(0, deadline - System.nanoTime()), TimeUnit.NANOSECONDS))
                {
                    throw new PoolExhaustedException("No connection to " + this.uri + " came free within max_request_time");
                }
            }
            catch (final InterruptedException e)
            {
                Thread.currentThread().interrupt();
                throw new PoolExhaustedException("Interrupted waiting for a connection to " + this.uri);
            }
            finally
            {
                this.waiting.decrementAndGet();
            }
        }

        void releaseSlot()
        {
            this.slots.release();
        }

        /**
         * An idle pooled connection, or a new one; {@link Connection#reused} tells which. Idle
         * connections past their TTL are closed on the way: the upstream is likely closing them.
         *
         * @param deadline {@link System#nanoTime()} by which the whole exchange must be done; a new
         *                 connection is not waited for past it
         */
        Connection acquire(final long deadline) throws IOException
        {
            final long now = System.nanoTime();
            final long ttl = options.idleTtl().toNanos();
            Connection c;
            while ((c = idle.pollFirst()) != null)
            {
                idleCount.decrementAndGet();
                if (!c.socket.isClosed() && now - c.idleSince < ttl && !c.hasUnread())
                {
                    c.reused = true;
                    return c;
                }
                c.close();
            }
            return connect(deadline);
        }

        /**
         * A new connection, never a pooled one.
         */
        Connection connect(final long deadline) throws IOException
        {
            // The connect timeout, cut short by what is left of max_request_time, so connecting
            // never runs past the deadline; 0 would mean no timeout, so nothing left fails here.
            final long remainingMillis = TimeUnit.NANOSECONDS.toMillis(deadline - System.nanoTime());
            if (remainingMillis < 1)
            {
                throw new SocketTimeoutException("No time left within max_request_time to connect to " + uri);
            }
            final int timeoutMillis = (int) Math.min(HttpUpstream.this.connectTimeoutMillis, remainingMillis);
            final long connectBy = System.nanoTime() + TimeUnit.MILLISECONDS.toNanos(timeoutMillis);
            final Socket socket = new Socket();
            try
            {
                socket.setTcpNoDelay(true);
                socket.connect(new InetSocketAddress(host, port), timeoutMillis);
                if (!secure)
                {
                    return new Connection(socket, socket, readTimeoutMillis);
                }
                // The handshake gets what the TCP connect left of the connect timeout, then reads
                // are bounded by the read timeout.
                final long handshakeMillis = TimeUnit.NANOSECONDS.toMillis(connectBy - System.nanoTime());
                if (handshakeMillis < 1)
                {
                    throw new SocketTimeoutException("Connect timeout used up before the TLS handshake with " + uri);
                }
                socket.setSoTimeout((int) handshakeMillis);
                final SSLSocket tls = (SSLSocket) sslContext().getSocketFactory().createSocket(socket, host, port, true);
                final SSLParameters parameters = tls.getSSLParameters();
                // Verify the certificate names the host we meant, not just that some CA signed it.
                parameters.setEndpointIdentificationAlgorithm("HTTPS");
                tls.setSSLParameters(parameters);
                tls.startHandshake();
                tls.setSoTimeout(0);
                return new Connection(tls, socket, readTimeoutMillis);
            }
            catch (final IOException e)
            {
                socket.close();
                throw e;
            }
        }

        /**
         * Takes back a connection whose response was read to its end. One that sent more than that
         * is closed: the rest would be read as the answer to the next request.
         */
        void release(final Connection c)
        {
            if (!c.reader.hasBuffered() && idleCount.get() < MAX_IDLE_PER_TARGET && up.contains(this))
            {
                c.idleSince = System.nanoTime();
                idleCount.incrementAndGet();
                idle.addFirst(c);
            }
            else
            {
                c.close();
            }
        }

        private void closeIdle()
        {
            Connection c;
            while ((c = idle.pollFirst()) != null)
            {
                idleCount.decrementAndGet();
                c.close();
            }
        }

        @Override
        public String toString()
        {
            return uri.toString();
        }
    }

    static final class Connection
    {
        final Socket socket;
        /**
         * What the bytes arrive on: {@link #socket} itself, or the one its TLS runs over.
         */
        private final Socket wire;
        final LineReader reader;
        final OutputStream out;
        boolean reused;
        long idleSince;
        volatile long deadline;
        /**
         * Closed by the sweeper because its exchange ran past max_request_time.
         */
        volatile boolean expired;

        /**
         * read_timeout, enforced by the deadline sweeper rather than by SO_TIMEOUT.
         */
        final long readTimeoutNanos;

        Connection(final Socket socket, final Socket wire, final int readTimeoutMillis) throws IOException
        {
            this.socket = socket;
            this.wire = wire;
            this.readTimeoutNanos = readTimeoutMillis == 0 ? Long.MAX_VALUE : TimeUnit.MILLISECONDS.toNanos(readTimeoutMillis);
            this.reader = new LineReader(socket.getInputStream());
            this.out = new BufferedOutputStream(socket.getOutputStream(), 8192);
        }

        /**
         * Whether anything has arrived that nobody has read. Between a response and the next
         * request there must not be. A TLS socket says nothing of a record it has yet to decrypt,
         * so the one under it is asked too; what is there can be a session ticket or a key
         * update, which costs a new connection.
         */
        boolean hasUnread()
        {
            try
            {
                return reader.hasBuffered() || socket.getInputStream().available() > 0
                        || (wire != socket && wire.getInputStream().available() > 0);
            }
            catch (final IOException e)
            {
                // Not a connection to use again
                return true;
            }
        }

        void close()
        {
            try
            {
                socket.close();
            }
            catch (final IOException ignored)
            {
                // Closing is best effort.
            }
        }
    }

    /**
     * A buffered reader over the upstream socket for a response head and body: lines are scanned
     * in the buffer, and body reads are served from it before going to the socket. Unsynchronised,
     * unlike BufferedInputStream, whose per-call lock showed in the profile when the head was read
     * a byte at a time; a connection is only ever used by one request at a time.
     */
    static final class LineReader
    {
        private final InputStream in;
        private final byte[] buffer = new byte[8192];
        private int pos;
        private int limit;
        /**
         * Where the bytes {@link #next} last handed out begin.
         */
        private int start;

        LineReader(final InputStream in)
        {
            this.in = in;
        }

        /**
         * {@link #blockedSince} once the sweeper has claimed the waiting read as timed out.
         */
        private static final long TIMED_OUT = Long.MIN_VALUE;
        /**
         * When the read now waiting on the socket started; 0 when none is; {@link #TIMED_OUT}
         * once the sweeper has claimed it. Each read has its own start, so a claim can only take
         * the read it saw, never a later one.
         */
        private final AtomicLong blockedSince = new AtomicLong();

        /**
         * Claims the read waiting on the socket as timed out, if it has waited longer than
         * {@code nanos}. The read then fails with a {@link SocketTimeoutException} however it
         * ends, so the caller may close the socket under it.
         */
        boolean claimTimeout(final long now, final long nanos)
        {
            final long since = blockedSince.get();
            return since != 0 && since != TIMED_OUT && now - since > nanos && blockedSince.compareAndSet(since, TIMED_OUT);
        }

        private int socketRead(final byte[] target, final int offset, final int length) throws IOException
        {
            final long now = System.nanoTime();
            blockedSince.set(now == 0 || now == TIMED_OUT ? 1 : now);
            final int n;
            try
            {
                n = in.read(target, offset, length);
            }
            catch (final IOException e)
            {
                if (blockedSince.getAndSet(0) == TIMED_OUT)
                {
                    throw new SocketTimeoutException("Read timed out");
                }
                throw e;
            }
            if (blockedSince.getAndSet(0) == TIMED_OUT)
            {
                // The bytes came, but after the sweeper claimed the read: it is closing the
                // socket, so this connection must not be used again.
                throw new SocketTimeoutException("Read timed out");
            }
            return n;
        }

        private boolean fill() throws IOException
        {
            final int n = socketRead(buffer, 0, buffer.length);
            if (n <= 0)
            {
                return false;
            }
            pos = 0;
            limit = n;
            return true;
        }

        /**
         * One CRLF- or LF-terminated line as ISO-8859-1, without the terminator; {@code null} at
         * end of stream before any byte of a line.
         *
         * @param maxLength longest line accepted, terminator excluded. An upstream that sends more
         *                  is broken or hostile, and buffering it all is how a heap runs out
         */
        String readLine(final int maxLength) throws IOException
        {
            StringBuilder spill = null;
            while (true)
            {
                if (pos == limit && !fill())
                {
                    if (spill == null || spill.isEmpty())
                    {
                        return null;
                    }
                    throw new UpstreamProtocolException("Upstream closed the connection inside a line");
                }
                for (int i = pos; i < limit; i++)
                {
                    if (buffer[i] == '\n')
                    {
                        int end = i;
                        final String line;
                        if (spill == null)
                        {
                            if (end > pos && buffer[end - 1] == '\r')
                            {
                                end--;
                            }
                            checkLength(end - pos, maxLength);
                            line = new String(buffer, 0, pos, end - pos);
                        }
                        else
                        {
                            spill.append(new String(buffer, 0, pos, end - pos));
                            final int length = spill.length();
                            if (length > 0 && spill.charAt(length - 1) == '\r')
                            {
                                spill.setLength(length - 1);
                            }
                            checkLength(spill.length(), maxLength);
                            line = spill.toString();
                        }
                        pos = i + 1;
                        return line;
                    }
                }
                if (spill == null)
                {
                    spill = new StringBuilder(128);
                }
                spill.append(new String(buffer, 0, pos, limit - pos));
                // One byte of slack for a CR whose LF is still to come.
                checkLength(spill.length() - 1, maxLength);
                pos = limit;
            }
        }

        private static void checkLength(final int length, final int maxLength) throws UpstreamProtocolException
        {
            if (length > maxLength)
            {
                throw new UpstreamProtocolException("Upstream sent a line longer than " + maxLength + " bytes");
            }
        }

        /**
         * Up to {@code max} bytes without copying them: they are in {@link #buffer()} from
         * {@link #start()}, valid until the next call. Reads from the socket into this reader's own
         * buffer when it is empty. -1 at end of stream.
         */
        int next(final int max) throws IOException
        {
            if (pos == limit && !fill())
            {
                return -1;
            }
            final int n = Math.min(max, limit - pos);
            start = pos;
            pos += n;
            return n;
        }

        /**
         * Whether bytes were read from the socket that nobody has taken.
         */
        boolean hasBuffered()
        {
            return pos < limit;
        }

        byte[] buffer()
        {
            return buffer;
        }

        int start()
        {
            return start;
        }

        int read(final byte[] target, final int offset, final int length) throws IOException
        {
            if (pos < limit)
            {
                final int n = Math.min(length, limit - pos);
                System.arraycopy(buffer, pos, target, offset, n);
                pos += n;
                return n;
            }
            return socketRead(target, offset, length);
        }
    }
}
