package com.ethlo.r7;

import static org.assertj.core.api.Assertions.assertThat;
import static org.assertj.core.api.Assertions.assertThatThrownBy;

import java.io.BufferedReader;
import java.io.File;
import java.io.IOException;
import java.net.MalformedURLException;
import java.net.URL;
import java.net.URLClassLoader;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.stream.Stream;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import com.ethlo.r7.r7f.JournalLock;

class JournalLockTest
{
    @TempDir
    Path dir;

    @Test
    void aDirectoryIsHeldForOneGatewayUntilItIsClosed() throws IOException
    {
        final JournalLock first = JournalLock.acquire(this.dir);
        assertInUse(this.dir);
        // By another name too
        final Path link = Files.createSymbolicLink(this.dir.resolveSibling(this.dir.getFileName() + "-link"), this.dir);
        try
        {
            assertInUse(link);
        }
        finally
        {
            Files.delete(link);
        }

        first.close();
        final JournalLock second = JournalLock.acquire(this.dir);
        // Closing the first again must not release what the second holds
        first.close();
        assertInUse(this.dir);
        second.close();
    }

    @Test
    void aGatewayInAnotherProcessHoldsItUntilItEnds() throws Exception
    {
        final Process other = new ProcessBuilder(
                Path.of(System.getProperty("java.home"), "bin", "java").toString(),
                "-cp", System.getProperty("java.class.path"), Holder.class.getName(), this.dir.toString())
                .redirectError(ProcessBuilder.Redirect.INHERIT)
                .start();
        try (BufferedReader output = other.inputReader())
        {
            assertThat(output.lines().anyMatch("held"::equals)).isTrue();
            assertInUse(this.dir);
        }
        finally
        {
            // Killed, so nothing of its own releases the lock
            other.destroyForcibly().waitFor();
        }
        JournalLock.acquire(this.dir).close();
    }

    /**
     * As two web applications of one servlet container have it. The refusal must not cost the first
     * its lock either.
     */
    @Test
    void anotherCopyOfTheClassIsRefusedToo() throws Exception
    {
        final URL[] classPath = Stream.of(System.getProperty("java.class.path").split(File.pathSeparator))
                .map(entry -> toUrl(Path.of(entry)))
                .toArray(URL[]::new);
        try (JournalLock ignored = JournalLock.acquire(this.dir);
             URLClassLoader other = new URLClassLoader(classPath, ClassLoader.getPlatformClassLoader()))
        {
            final Class<?> copy = other.loadClass(JournalLock.class.getName());
            assertThat(copy).isNotSameAs(JournalLock.class);
            assertThatThrownBy(() -> copy.getMethod("acquire", Path.class).invoke(null, this.dir))
                    .hasCauseInstanceOf(IllegalStateException.class);
            final Process process = new ProcessBuilder(
                    Path.of(System.getProperty("java.home"), "bin", "java").toString(),
                    "-cp", System.getProperty("java.class.path"), Holder.class.getName(), this.dir.toString())
                    .redirectErrorStream(true)
                    .start();
            try (BufferedReader output = process.inputReader())
            {
                assertThat(output.readAllAsString()).contains("another gateway is using the journal").doesNotContain("held");
            }
            finally
            {
                process.destroyForcibly().waitFor();
            }
        }
    }

    private static URL toUrl(final Path path)
    {
        try
        {
            return path.toUri().toURL();
        }
        catch (final MalformedURLException e)
        {
            throw new IllegalStateException(e);
        }
    }

    private static void assertInUse(final Path directory)
    {
        assertThatThrownBy(() -> JournalLock.acquire(directory))
                .isInstanceOf(IllegalStateException.class)
                .hasMessage("another gateway is using the journal in " + directory
                        + ": give each its own storage.work_dir");
    }

    static final class Holder
    {
        private Holder()
        {
        }

        public static void main(final String[] args) throws Exception
        {
            try (JournalLock ignored = JournalLock.acquire(Path.of(args[0])))
            {
                System.out.println("held");
                Thread.sleep(60_000);
            }
        }
    }
}
