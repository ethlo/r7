package com.ethlo.r7;

import static org.assertj.core.api.Assertions.assertThat;
import static org.assertj.core.api.Assertions.assertThatThrownBy;
import static org.mockito.Mockito.doThrow;
import static org.mockito.Mockito.mock;
import static org.mockito.Mockito.times;
import static org.mockito.Mockito.verify;

import java.io.IOException;

import org.junit.jupiter.api.Test;

import com.ethlo.r7.journal.api.Journal;
import com.ethlo.r7.journal.api.JournalNotStoppedException;

class ShardedJournalWriterTest
{
    @Test
    void aShardThatDoesNotCloseIsToldAndDoesNotKeepTheOthersOpen() throws Exception
    {
        final Journal[] shards = {mock(Journal.class), mock(Journal.class)};
        final ShardedJournalWriter<Journal> writer = new ShardedJournalWriter<>(2, i -> shards[i]);
        assertThat(writer.shutdown()).isTrue();

        doThrow(new IOException("still writing")).when(shards[0]).close();
        assertThat(writer.shutdown()).isFalse();
        verify(shards[1], times(2)).close();
    }

    @Test
    void whatOpenedIsClosedWhenAnotherShardDoesNotOpen() throws Exception
    {
        final Journal opened = mock(Journal.class);
        assertThatThrownBy(() -> new ShardedJournalWriter<>(2, i -> {
            if (i == 1)
            {
                throw new IllegalStateException("no room");
            }
            return opened;
        })).hasMessage("no room");
        verify(opened).close();
    }

    @Test
    void aShardThatGoesOnAfterAnotherDidNotOpenIsTold() throws Exception
    {
        final Journal opened = mock(Journal.class);
        doThrow(new IOException("still writing")).when(opened).close();
        assertThatThrownBy(() -> new ShardedJournalWriter<>(2, i -> {
            if (i == 1)
            {
                throw new IllegalStateException("no room");
            }
            return opened;
        })).isInstanceOf(JournalNotStoppedException.class).hasRootCauseMessage("no room");
    }
}
