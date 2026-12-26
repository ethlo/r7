package com.ethlo.r7.server;

import java.io.ByteArrayOutputStream;
import java.nio.ByteBuffer;
import java.nio.CharBuffer;
import java.nio.charset.CharsetDecoder;
import java.nio.charset.CoderResult;
import java.nio.charset.CodingErrorAction;
import java.nio.charset.StandardCharsets;

/**
 * Turns the raw request path into the decoded path that route predicates match and
 * {@link RequestPathGuard} checks.
 * <p>
 * Decoded, never normalised. A server that resolves {@code .} and {@code ..} segments before
 * r7 sees the path (Helidon's {@code UriPath.path()} does) hands the predicates {@code /kit/x}
 * for a request whose raw target, {@code /kit/./x}, is what the proxy forwards - so the route
 * matched and the path guard approved one resource while the upstream resolves another. Decoding
 * the raw path here keeps the dot segments in view, where the guard refuses them.
 * <p>
 * Percent-escapes are decoded as UTF-8, except an encoded {@code /}: it stays encoded, so the
 * guard sees it as
 * residual encoding rather than as a separator the upstream never received. A malformed escape is
 * kept as it was sent, and so are escapes that do not decode as UTF-8 ({@code %FF}), which
 * {@link RequestPathGuard} then refuses. A server whose decoded path already has these properties
 * need not use this.
 */
public final class RequestPaths
{
    private RequestPaths()
    {
    }

    /**
     * The path of a request target in absolute form (RFC 9112 §3.2.2, {@code GET http://host/p}),
     * which a server must accept; any other target is returned as it is. Servlet containers reduce
     * the absolute form themselves, Helidon hands it over whole - and a route
     * prefix never matches {@code http://...}. Only the scheme and authority are dropped: the
     * path after them is kept as sent, double slashes and escapes included.
     */
    public static String originForm(final String target)
    {
        if (target.isEmpty() || target.charAt(0) == '/')
        {
            return target;
        }
        final int scheme = target.indexOf("://");
        if (scheme <= 0)
        {
            return target;
        }
        final int path = target.indexOf('/', scheme + 3);
        return path < 0 ? "/" : target.substring(path);
    }

    public static String decode(final String rawPath)
    {
        if (rawPath.indexOf('%') < 0)
        {
            return rawPath;
        }
        final StringBuilder out = new StringBuilder(rawPath.length());
        final ByteArrayOutputStream bytes = new ByteArrayOutputStream();
        final int len = rawPath.length();
        int i = 0;
        while (i < len)
        {
            final char c = rawPath.charAt(i);
            if (c == '%' && i + 2 < len && hex(rawPath.charAt(i + 1)) >= 0 && hex(rawPath.charAt(i + 2)) >= 0)
            {
                final int b = hex(rawPath.charAt(i + 1)) << 4 | hex(rawPath.charAt(i + 2));
                if (b == '/')
                {
                    flush(bytes, out);
                    out.append(rawPath, i, i + 3);
                }
                else
                {
                    bytes.write(b);
                }
                i += 3;
            }
            else
            {
                flush(bytes, out);
                out.append(c);
                i++;
            }
        }
        flush(bytes, out);
        return out.toString();
    }

    private static void flush(final ByteArrayOutputStream bytes, final StringBuilder out)
    {
        if (bytes.size() == 0)
        {
            return;
        }
        final ByteBuffer in = ByteBuffer.wrap(bytes.toByteArray());
        bytes.reset();
        // Not toString(UTF_8): that puts U+FFFD in for bytes that are not UTF-8, and the
        // request is then matched, and forwarded once re-encoded, as a path no one sent.
        final CharsetDecoder decoder = StandardCharsets.UTF_8.newDecoder()
                .onMalformedInput(CodingErrorAction.REPORT)
                .onUnmappableCharacter(CodingErrorAction.REPORT);
        final CharBuffer chars = CharBuffer.allocate(in.remaining());
        while (true)
        {
            final CoderResult result = decoder.decode(in, chars, true);
            chars.flip();
            out.append(chars);
            chars.clear();
            if (!result.isError())
            {
                break;
            }
            for (int k = 0; k < result.length(); k++)
            {
                final int b = in.get() & 0xff;
                out.append('%').append(HEX[b >> 4]).append(HEX[b & 0xf]);
            }
        }
    }

    private static final char[] HEX = "0123456789ABCDEF".toCharArray();

    private static int hex(final char c)
    {
        if (c >= '0' && c <= '9')
        {
            return c - '0';
        }
        if (c >= 'a' && c <= 'f')
        {
            return c - 'a' + 10;
        }
        if (c >= 'A' && c <= 'F')
        {
            return c - 'A' + 10;
        }
        return -1;
    }
}
