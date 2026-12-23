package com.ethlo.r7.core.helpers;

import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;

import com.ethlo.r7.api.GatewayRequest;
import com.ethlo.r7.api.GatewayResponse;
import com.ethlo.r7.util.constants.HttpStatuses;

public final class StartLineBuilder
{
    /*
     * Each line gets a heap buffer of its exact size. A line is short-lived and usually around a
     * hundred bytes, which a TLAB allocation hands out for next to nothing. A per-thread direct
     * buffer was used before, but on a server with a virtual thread per connection that pinned
     * 2 KB of native memory to every open connection, and two lines built in a row shared it.
     */

    private static final byte[] SPACE = " ".getBytes(StandardCharsets.US_ASCII);

    /**
     * Reconstructs the Request Start-Line: {METHOD} {URI}{?QUERY} {PROTOCOL}
     */
    public static ByteBuffer buildRequestLine(final GatewayRequest request)
    {
        final String method = request.method();
        final String uri = request.uri();
        final String queryString = request.queryParams().toQueryString();
        final String protocol = request.protocol();
        final boolean hasQuery = queryString != null && !queryString.isEmpty();

        // The request line is bounded by the listener's max_header_size (8KB by default), and a
        // rewritten path grows further once percent-encoded, so the size is counted, not assumed.
        final int required = length(method) + length(uri) + (hasQuery ? 1 + queryString.length() : 0) + length(protocol) + 2 * SPACE.length;
        final ByteBuffer buffer = ByteBuffer.allocate(required);

        // 1. Method
        putAscii(buffer, method);
        buffer.put(SPACE);

        // 2. URI and Query String
        putAscii(buffer, uri);

        if (hasQuery)
        {
            buffer.put((byte) '?');
            putAscii(buffer, queryString);
        }

        buffer.put(SPACE);

        // 3. Protocol
        putAscii(buffer, protocol);

        buffer.flip();
        return buffer;
    }

    /**
     * Reconstructs the Response Status-Line: {PROTOCOL} {CODE} {REASON}
     */
    public static ByteBuffer buildResponseLine(final String protocol, final GatewayResponse response)
    {
        final String code = Integer.toString(response.status());
        final String reason = HttpStatuses.getReason(response.status());
        final ByteBuffer buffer = ByteBuffer.allocate(length(protocol) + code.length() + length(reason) + 2 * SPACE.length);

        // 1. Protocol
        putAscii(buffer, protocol);
        buffer.put(SPACE);

        // 2. Status Code
        putAscii(buffer, code);
        buffer.put(SPACE);

        // 3. Reason Phrase
        putAscii(buffer, reason);

        buffer.flip();
        return buffer;
    }

    private static int length(final String s)
    {
        return s == null ? 0 : s.length();
    }

    /**
     * Efficiently puts a string into the buffer as ASCII/UTF-8 bytes
     */
    private static void putAscii(final ByteBuffer buffer, final String s)
    {
        if (s == null)
        {
            return;
        }

        final int len = s.length();
        for (int i = 0; i < len; i++)
        {
            buffer.put((byte) s.charAt(i));
        }
    }
}