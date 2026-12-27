package com.ethlo.r7.helidon;

import com.ethlo.r7.util.constants.HttpStatuses;
import io.helidon.http.Status;

/**
 * Helidon's {@link Status} for a code, with r7's reason phrase, RFC 9110's, wherever it knows one:
 * the journal records it. Helidon's own differ for some codes (413 is "Request Entity Too Large"),
 * and others have none (431, 425, 451), so that the status line says {@code 431 431}.
 */
final class HelidonStatuses
{
    private HelidonStatuses()
    {
    }

    static Status of(final int code)
    {
        final String reason = HttpStatuses.getReason(code);
        return reason == null || reason.isEmpty() ? Status.create(code) : Status.create(code, reason);
    }
}
