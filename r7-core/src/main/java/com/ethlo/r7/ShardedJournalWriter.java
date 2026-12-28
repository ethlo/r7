package com.ethlo.r7;

import java.util.function.IntFunction;

import org.slf4j.Logger;
import org.slf4j.LoggerFactory;

import com.ethlo.r7.journal.api.Journal;
import com.ethlo.r7.journal.api.JournalNotStoppedException;

public final class ShardedJournalWriter<T extends Journal>
{
    private static final Logger logger = LoggerFactory.getLogger(ShardedJournalWriter.class);

    private final T[] shards;
    private final int mask;

    /**
     * @throws JournalNotStoppedException if a shard did not open and something of the journal is
     *                                    still running
     */
    @SuppressWarnings("unchecked")
    public ShardedJournalWriter(int shardCount, IntFunction<T> shardFactory)
    {
        if ((shardCount & (shardCount - 1)) != 0)
        {
            throw new IllegalArgumentException("shardCount must be a power of 2");
        }

        this.shards = (T[]) new Journal[shardCount];
        this.mask = shardCount - 1;

        try
        {
            for (int i = 0; i < shardCount; i++)
            {
                shards[i] = shardFactory.apply(i);
            }
        }
        catch (final RuntimeException | Error e)
        {
            // Nobody else knows of the ones that did open
            if (!shutdown())
            {
                throw new JournalNotStoppedException("A journal shard did not open, and one that did is still running", e);
            }
            throw e;
        }
    }

    public T getJournal(String reqId)
    {
        final int h = reqId.hashCode();
        final int shardIndex = (h ^ (h >>> 16)) & mask;
        return shards[shardIndex];
    }

    public int shardCount()
    {
        return shards.length;
    }

    public T shard(final int index)
    {
        return shards[index];
    }

    /**
     * Closes every shard.
     *
     * @return whether all of them closed. If not, something may still be writing to the journal.
     */
    public boolean shutdown()
    {
        logger.info("Shutting down ShardedJournalWriter, closing {} shards", shards.length);
        boolean stopped = true;
        for (T journal : shards)
        {
            if (journal == null)
            {
                // Opening stopped before it
                continue;
            }
            try
            {
                journal.close();
            }
            catch (Exception e)
            {
                logger.error("Error closing journal shard", e);
                stopped = false;
            }
        }
        return stopped;
    }
}