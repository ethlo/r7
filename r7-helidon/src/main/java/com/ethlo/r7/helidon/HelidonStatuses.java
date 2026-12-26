package com.ethlo.r7.helidon;

import com.ethlo.r7.util.constants.HttpStatuses;
import io.helidon.http.Status;

/**
 * Helidon's {@link Status} for a code, with a reason phrase wherever r7 knows one. Helidon has
 * no phrase for some registered codes (431, 425, 451 and others) and writes the status line as
 * {@code 431 431}.
 */
final class HelidonStatuses
{
    private HelidonStatuses()
    {
    }

    static Status of(final int code)
    {
        final Status status = Status.create(code);
        if (!status.reasonPhrase().isEmpty())
        {
            return status;
        }
        final String reason = HttpStatuses.getReason(code);
        return reason == null || reason.isEmpty() ? status : Status.create(code, reason);
    }
}
