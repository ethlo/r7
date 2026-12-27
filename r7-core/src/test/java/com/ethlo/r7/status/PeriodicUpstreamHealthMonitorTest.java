package com.ethlo.r7.status;

import static org.assertj.core.api.Assertions.assertThat;

import java.net.InetAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.net.URI;
import java.time.Duration;
import java.util.List;
import java.util.Set;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.concurrent.atomic.AtomicInteger;

import org.junit.jupiter.api.Test;

import com.ethlo.r7.GatewayScheduler;
import com.ethlo.r7.config.HealthCheckConfig;

class PeriodicUpstreamHealthMonitorTest
{
    /**
     * A target that accepts and never answers is not probed again while its probe is out: a
     * short interval must not pile up connections to it.
     */
    @Test
    void aStalledTargetIsNotProbedAgainWhileItsProbeIsOut() throws Exception
    {
        final AtomicInteger accepted = new AtomicInteger();
        final List<Socket> held = new CopyOnWriteArrayList<>();
        try (ServerSocket server = new ServerSocket(0, 50, InetAddress.getLoopbackAddress()))
        {
            final Thread acceptor = Thread.ofVirtual().start(() ->
            {
                try
                {
                    while (true)
                    {
                        held.add(server.accept());
                        accepted.incrementAndGet();
                    }
                }
                catch (final Exception ignored)
                {
                    // closed
                }
            });
            final URI target = URI.create("http://127.0.0.1:" + server.getLocalPort());
            final UpstreamTargetObserver observer = new UpstreamTargetObserver()
            {
                @Override
                public void onTargetUp(final URI uri)
                {
                }

                @Override
                public void onTargetDown(final URI uri)
                {
                }
            };
            final PeriodicUpstreamHealthMonitor monitor = new PeriodicUpstreamHealthMonitor(Set.of(target), observer,
                    new HealthCheckConfig("/health", Duration.ofMillis(10), 3, 2, null));
            monitor.start(new GatewayScheduler(1));
            Thread.sleep(500);
            monitor.stop();
            assertThat(accepted.get()).as("connections while one probe stalls").isEqualTo(1);
            acceptor.interrupt();
        }
        finally
        {
            for (final Socket socket : held)
            {
                socket.close();
            }
        }
    }

    /**
     * A target that sends its head and then stalls its body fails its probe at the probe's
     * deadline, and is probed again after that: it is not held in flight for ever.
     */
    @Test
    void aTargetThatStallsItsBodyIsProbedAgainAfterTheDeadline() throws Exception
    {
        final AtomicInteger accepted = new AtomicInteger();
        final List<Socket> held = new CopyOnWriteArrayList<>();
        try (ServerSocket server = new ServerSocket(0, 50, InetAddress.getLoopbackAddress()))
        {
            final Thread acceptor = Thread.ofVirtual().start(() ->
            {
                try
                {
                    while (true)
                    {
                        final Socket socket = server.accept();
                        held.add(socket);
                        accepted.incrementAndGet();
                        socket.getOutputStream().write("HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nok".getBytes(java.nio.charset.StandardCharsets.US_ASCII));
                        socket.getOutputStream().flush();
                    }
                }
                catch (final Exception ignored)
                {
                    // closed
                }
            });
            final URI target = URI.create("http://127.0.0.1:" + server.getLocalPort());
            final UpstreamTargetObserver observer = new UpstreamTargetObserver()
            {
                @Override
                public void onTargetUp(final URI uri)
                {
                }

                @Override
                public void onTargetDown(final URI uri)
                {
                }
            };
            final PeriodicUpstreamHealthMonitor monitor = new PeriodicUpstreamHealthMonitor(Set.of(target), observer,
                    new HealthCheckConfig("/health", Duration.ofMillis(10), 3, 2, null));
            monitor.start(new GatewayScheduler(1));
            Thread.sleep(3_000);
            monitor.stop();
            assertThat(accepted.get()).as("one probe per deadline").isEqualTo(2);
            assertThat(closedByPeer(held.getFirst())).as("the timed-out probe's connection is closed").isTrue();
            acceptor.interrupt();
        }
        finally
        {
            for (final Socket socket : held)
            {
                socket.close();
            }
        }
    }

    private static boolean closedByPeer(final Socket socket)
    {
        try
        {
            // The probe's request is still unread: read past it to the end
            socket.setSoTimeout(200);
            final byte[] buffer = new byte[1024];
            while (socket.getInputStream().read(buffer) != -1)
            {
                // the request
            }
            return true;
        }
        catch (final java.net.SocketTimeoutException e)
        {
            return false;
        }
        catch (final java.io.IOException e)
        {
            // Reset: closed too
            return true;
        }
    }
}
