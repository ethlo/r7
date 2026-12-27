package com.ethlo.r7.r7f;

import static org.assertj.core.api.Assertions.assertThat;

import java.time.Duration;
import java.util.concurrent.CountDownLatch;

import org.junit.jupiter.api.Test;

class ThreadEndTest
{
    @Test
    void aThreadThatGoesOnIsTold()
    {
        final CountDownLatch end = new CountDownLatch(1);
        final Thread thread = Thread.ofVirtual().start(() -> await(end));
        assertThat(R7fJournalProvider.ended(thread, Duration.ofMillis(50))).isFalse();
        end.countDown();
        assertThat(R7fJournalProvider.ended(thread, Duration.ofSeconds(10))).isTrue();
    }

    @Test
    void anInterruptIsKeptAndDoesNotCutTheWaitShort()
    {
        final Thread thread = Thread.ofVirtual().start(() -> {
            try
            {
                Thread.sleep(200);
            }
            catch (final InterruptedException e)
            {
                throw new IllegalStateException(e);
            }
        });
        Thread.currentThread().interrupt();
        final boolean ended = R7fJournalProvider.ended(thread, Duration.ofSeconds(10));
        // Cleared for the next test
        assertThat(Thread.interrupted()).isTrue();
        assertThat(ended).isTrue();
    }

    private static void await(final CountDownLatch latch)
    {
        try
        {
            latch.await();
        }
        catch (final InterruptedException e)
        {
            throw new IllegalStateException(e);
        }
    }
}
