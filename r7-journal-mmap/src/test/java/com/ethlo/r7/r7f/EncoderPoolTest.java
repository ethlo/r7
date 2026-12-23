package com.ethlo.r7.r7f;

import static org.assertj.core.api.Assertions.assertThat;

import java.net.InetAddress;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.nio.file.Path;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.Executors;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import com.ethlo.r7.api.IpSource;
import com.ethlo.r7.journal.api.JournalLevel;
import com.ethlo.r7.util.MutableFastGatewayHeaders;

/**
 * Encoders are borrowed per entry, so a server with a virtual thread per connection keeps a
 * bounded number of them however many connections have written an entry.
 */
class EncoderPoolTest
{
    @Test
    void keepsABoundedNumberOfEncodersAcrossManyThreads(@TempDir final Path dir) throws Exception
    {
        final int threads = 2_000;
        final R7fJournalProvider provider = new R7fJournalProvider(dir, 0, 64L * 1024 * 1024, false);
        try (R7fJournal journal = new R7fJournal(provider))
        {
            final InetAddress client = InetAddress.getByAddress(new byte[]{127, 0, 0, 1});
            final CountDownLatch done = new CountDownLatch(threads);
            try (var executor = Executors.newVirtualThreadPerTaskExecutor())
            {
                for (int i = 0; i < threads; i++)
                {
                    final String id = "req-" + i;
                    executor.submit(() ->
                    {
                        try
                        {
                            final MutableFastGatewayHeaders headers = new MutableFastGatewayHeaders();
                            headers.add("Host", "example.com");
                            final ByteBuffer line = ByteBuffer.wrap("GET / HTTP/1.1".getBytes(StandardCharsets.US_ASCII));
                            journal.clientRequest(JournalLevel.HEADERS, id, line, headers, client, IpSource.SOCKET);
                        }
                        finally
                        {
                            done.countDown();
                        }
                    });
                }
            }
            done.await();
            assertThat(journal.pooledEncoderCount()).isBetween(1, R7fJournal.MAX_POOLED_ENCODERS);
        }
    }
}
