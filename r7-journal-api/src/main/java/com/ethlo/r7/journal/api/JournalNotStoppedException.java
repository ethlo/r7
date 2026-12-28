package com.ethlo.r7.journal.api;

/**
 * Something of a journal that was to be closed is still running, and may still write to its
 * directory. The directory must not be handed to anyone else in this process's lifetime.
 */
public final class JournalNotStoppedException extends IllegalStateException
{
    public JournalNotStoppedException(final String message)
    {
        super(message);
    }

    public JournalNotStoppedException(final String message, final Throwable cause)
    {
        super(message, cause);
    }
}
