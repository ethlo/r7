package com.ethlo.r7.r7f;

import java.io.IOException;
import java.nio.channels.FileChannel;
import java.nio.file.Path;
import java.nio.file.StandardOpenOption;
import java.util.Set;
import java.util.concurrent.ConcurrentHashMap;

import org.slf4j.Logger;
import org.slf4j.LoggerFactory;

/**
 * Holds a journal directory for one gateway. A second one on the same directory would, as it
 * starts, seal or delete the segments the first is writing ({@link R7fRecoveryManager}).
 * <p>
 * The lock is the operating system's, on {@link #FILE_NAME} in the directory, so a gateway that
 * was killed leaves nothing behind that has to be cleaned up. The file itself stays: deleting it
 * could take it from under a gateway that is just locking it. The Rust gateway locks the same
 * file.
 */
public final class JournalLock implements AutoCloseable
{
    public static final String FILE_NAME = "gateway.lock";

    private static final Logger log = LoggerFactory.getLogger(JournalLock.class);

    /**
     * Followed by a directory, the system property that says this JVM holds it. Asked before the
     * file is opened: POSIX locks belong to the process, and closing any channel on the file would
     * release the lock another one here holds. A system property, because two web applications each
     * have their own copy of this class.
     */
    private static final String HELD = "com.ethlo.r7.journal.held:";
    /**
     * Keeps a lock that is never closed from being garbage collected, which would release it.
     */
    private static final Set<JournalLock> OPEN = ConcurrentHashMap.newKeySet();

    private final Path directory;
    private final FileChannel channel;

    private JournalLock(final Path directory, final FileChannel channel)
    {
        this.directory = directory;
        this.channel = channel;
    }

    /**
     * @param directory the journal's directory, which must exist
     * @throws IllegalStateException if another gateway holds it
     */
    public static JournalLock acquire(final Path directory) throws IOException
    {
        final Path real = directory.toRealPath();
        if (System.getProperties().putIfAbsent(HELD + real, "") != null)
        {
            throw inUse(directory);
        }
        FileChannel channel = null;
        boolean acquired = false;
        try
        {
            channel = FileChannel.open(real.resolve(FILE_NAME),
                    Set.of(StandardOpenOption.CREATE, StandardOpenOption.WRITE), JournalFiles.fileAttributes(real));
            if (!lock(channel, directory))
            {
                throw inUse(directory);
            }
            acquired = true;
            final JournalLock lock = new JournalLock(real, channel);
            OPEN.add(lock);
            return lock;
        }
        finally
        {
            if (!acquired)
            {
                if (channel != null)
                {
                    channel.close();
                }
                System.clearProperty(HELD + real);
            }
        }
    }

    private static boolean lock(final FileChannel channel, final Path directory)
    {
        try
        {
            return channel.tryLock() != null;
        }
        catch (final IOException e)
        {
            // A file system without locks, as some network ones are
            log.error("The journal in {} cannot be locked ({}): make sure no other gateway uses it", directory, e.toString());
            return true;
        }
    }

    private static IllegalStateException inUse(final Path directory)
    {
        return new IllegalStateException("another gateway is using the journal in " + directory
                + ": give each its own storage.work_dir");
    }

    /**
     * Once only, also when called by several threads: the directory may have a new holder by then.
     */
    @Override
    public synchronized void close()
    {
        if (!this.channel.isOpen())
        {
            return;
        }
        try
        {
            this.channel.close();
        }
        catch (final IOException e)
        {
            log.warn("Could not close the lock on the journal in {}: {}", this.directory, e.toString());
        }
        finally
        {
            OPEN.remove(this);
            System.clearProperty(HELD + this.directory);
        }
    }
}
