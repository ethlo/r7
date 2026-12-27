package com.ethlo.r7.server.blocking;

import static org.assertj.core.api.Assertions.assertThat;
import static org.assertj.core.api.Assertions.assertThatThrownBy;

import java.io.IOException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.Set;
import java.util.concurrent.ForkJoinWorkerThread;
import java.util.concurrent.FutureTask;
import java.util.concurrent.TimeUnit;
import java.util.stream.Collectors;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import com.ethlo.r7.ShardedJournalWriter;
import com.ethlo.r7.config.ConfigurationException;
import com.ethlo.r7.journal.api.JournalNotStoppedException;
import com.ethlo.r7.r7f.R7fJournal;
import com.ethlo.r7.r7f.R7fJournalProvider;

/**
 * A servlet container creates a gateway on every deploy and closes it on every undeploy, in a
 * JVM that lives on, so a closed gateway must leave no thread of its own behind - nor must one
 * that failed to start.
 */
class BlockingGatewayThreadLeakTest
{
    private static final String ROUTES = """
            routes:
              - id: echo
                upstream:
                  targets:
                    - url: http://127.0.0.1:9
                match:
                  - PathPrefix:
                      prefix: /
            """;

    @TempDir
    Path dir;

    @Test
    void startingAndClosingGatewaysLeavesNoThreadsBehind() throws IOException
    {
        final Path routes = Files.writeString(this.dir.resolve("routes.yaml"), ROUTES);
        final Path server = serverFile();

        // The first gateway starts what is shared by every gateway in the JVM, once
        new BlockingGateway(routes, server).close();
        final Set<Thread> before = liveThreads();

        for (int i = 0; i < 5; i++)
        {
            new BlockingGateway(routes, server).close();
        }

        assertNoThreadsBeyond(before);
    }

    /**
     * It would seal or delete the segments the first is writing.
     */
    @Test
    void aSecondGatewayOnTheSameWorkDirIsRefused() throws IOException
    {
        final Path routes = Files.writeString(this.dir.resolve("routes.yaml"), ROUTES);
        final Path server = serverFile();
        final BlockingGateway first = new BlockingGateway(routes, server);
        assertThatThrownBy(() -> new BlockingGateway(routes, server))
                .hasMessageStartingWith("another gateway is using the journal in ");
        first.close();
        new BlockingGateway(routes, server).close();
    }

    @Test
    void aGatewayThatFailsToStartLeavesNoThreadsBehind() throws IOException
    {
        final Path routes = Files.writeString(this.dir.resolve("routes.yaml"), ROUTES);
        final Path broken = Files.writeString(this.dir.resolve("broken.yaml"), "routes:\n  - id: echo\n    upstrem: {}\n");
        final Path server = serverFile();

        new BlockingGateway(routes, server).close();
        final Set<Thread> before = liveThreads();

        for (int i = 0; i < 5; i++)
        {
            assertThatThrownBy(() -> new BlockingGateway(broken, server)).isInstanceOf(ConfigurationException.class);
        }

        assertNoThreadsBeyond(before);
    }

    @Test
    void anInterruptedStartStillWaitsForTheJournalToOpenAndClose()
    {
        final FutureTask<ShardedJournalWriter<R7fJournal>> opening = new FutureTask<>(() -> {
            Thread.sleep(200);
            return new ShardedJournalWriter<>(1, _ -> new R7fJournal(new R7fJournalProvider(this.dir, 0, 1 << 20, false)));
        });
        Thread.ofPlatform().daemon().start(opening);
        Thread.currentThread().interrupt();
        final boolean stopped = BlockingGateway.abandon(opening);
        // Kept for the caller, and cleared for the next test
        assertThat(Thread.interrupted()).isTrue();
        assertThat(stopped).isTrue();
        assertThat(this.dir.toFile().list((_, name) -> name.endsWith(".flux"))).isEmpty();
    }

    @Test
    void aJournalThatDidNotOpenSaysWhetherAnyOfItGoesOn()
    {
        assertThat(BlockingGateway.abandon(failed(new IllegalStateException("no room")))).isTrue();
        assertThat(BlockingGateway.abandon(failed(new JournalNotStoppedException("still writing")))).isFalse();
    }

    private static FutureTask<ShardedJournalWriter<R7fJournal>> failed(final RuntimeException failure)
    {
        final FutureTask<ShardedJournalWriter<R7fJournal>> opening = new FutureTask<>(() -> {
            throw failure;
        });
        opening.run();
        return opening;
    }

    private Path serverFile() throws IOException
    {
        return Files.writeString(this.dir.resolve("server.yaml"), """
                storage:
                  work_dir: %s
                """.formatted(this.dir.resolve("journals")));
    }

    private static Set<Thread> liveThreads()
    {
        // Fork/join workers, the virtual-thread carriers among them, belong to JDK-wide pools that
        // grow and shrink on their own; a carrier started while a gateway ran is not its leak
        return Thread.getAllStackTraces().keySet().stream()
                .filter(Thread::isAlive)
                .filter(thread -> !(thread instanceof ForkJoinWorkerThread))
                .collect(Collectors.toSet());
    }

    private static void assertNoThreadsBeyond(final Set<Thread> before)
    {
        // A thread that has been told to stop may take a moment to finish
        final long deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(5);
        Set<String> extra;
        do
        {
            extra = liveThreads().stream()
                    .filter(thread -> !before.contains(thread))
                    .map(Thread::getName)
                    .collect(Collectors.toSet());
        }
        while (!extra.isEmpty() && System.nanoTime() < deadline && pause());
        assertThat(extra).as("threads left running by closed gateways").isEmpty();
    }

    private static boolean pause()
    {
        try
        {
            Thread.sleep(50);
            return true;
        }
        catch (final InterruptedException e)
        {
            Thread.currentThread().interrupt();
            return false;
        }
    }
}
