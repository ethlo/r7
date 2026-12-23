package com.ethlo.r7.server;

import com.ethlo.r7.api.MutableGatewayHeaders;

/**
 * Removes the client headers that must not reach an upstream as the client wrote them.
 * <p>
 * A proxy copies every inbound request header to the upstream request, so without this step two
 * kinds of header pass straight through:
 * <ul>
 *   <li><b>Hop-by-hop headers</b> (RFC 9110 §7.6.1). They describe the client's connection to
 *   the gateway, not the gateway's to the upstream. Worse, any intermediary behind the gateway
 *   that honours {@code Connection: X-Forwarded-For, ...} deletes the headers the client names
 *   there, so a client could strip the forwarding headers the gateway itself set.</li>
 *   <li><b>Forwarding and client-identity headers</b> ({@code X-Real-IP}, {@code Forwarded},
 *   {@code X-Forwarded-*}, ...). {@link RemoteAddressResolver} already refuses to believe them
 *   from a peer that is not a trusted proxy, but the upstream never learns that and would
 *   believe them instead. {@code X-Forwarded-For} and {@code X-Forwarded-Proto} are kept
 *   from a trusted proxy, so the relay extends its chain; everything else in the family is
 *   removed whoever the peer is, because a trusted CDN passes the end client's copies through,
 *   and the relay writes its own.</li>
 * </ul>
 * Runs on the live request headers after the client-request snapshot is taken, so filters and
 * the journal still see what the client actually sent. The headers must match names ignoring
 * case, as every server's request header view does.
 */
public final class UpstreamHeaderSanitizer
{
    private static final String CONNECTION = "Connection";
    private static final String UPGRADE = "Upgrade";
    private static final String TE = "TE";

    /**
     * Every {@code X-Forwarded-*} header is a claim about an earlier hop, including extensions
     * such as {@code X-Forwarded-User} that some backends trust for identity, so the whole
     * family is matched by prefix rather than listed. The separators are checked individually
     * as {@code -} or {@code _} rather than as one literal string: CGI-derived environments
     * (classic CGI, FastCGI, and frameworks that read headers out of a CGI-style environment,
     * e.g. some PHP and WSGI/Rack stacks) fold a header name to an environment variable by
     * turning every non-alphanumeric character, {@code -} included, into {@code _}. Such a
     * backend reads {@code X_Forwarded_For} exactly as it would read {@code X-Forwarded-For}, so
     * a client sending the underscore (or mixed) form would otherwise sail past a check written
     * only against hyphens and have its forged claim believed downstream.
     */
    private static final String FORWARDED = "forwarded";

    /**
     * Length of {@code X-Forwarded-}: 1 ({@code x}) + 1 (separator) + 9 ({@code forwarded}) + 1
     * (separator), the shortest a name in the family can be before whatever it forwards.
     */
    private static final int X_FORWARDED_PREFIX_LENGTH = 1 + 1 + FORWARDED.length() + 1;

    private UpstreamHeaderSanitizer()
    {
    }

    public static void sanitize(final MutableGatewayHeaders headers, final boolean trustedPeer)
    {
        // One pass to see what is there, then removals for what is there and must go. Asking
        // the container to remove each of a dozen names an ordinary request never carries costs
        // a name conversion and a lookup apiece on every request, to remove nothing. The pass
        // screens each name by length first, so an ordinary header costs a switch and at most
        // two comparisons.
        final Scan scan = new Scan();
        headers.forEach(scan, Scan::accept);

        final boolean webSocket = "websocket".equalsIgnoreCase(scan.upgrade);

        // Names the client listed in Connection are hop-by-hop by declaration. Framing and Host
        // are never removed on its say-so: dropping Content-Length or Transfer-Encoding would
        // change how the body is delimited, which is a request-smuggling primitive of its own.
        for (int i = 0; i < scan.connectionLines; i++)
        {
            removeNamedIn(scan.connection[i], headers, webSocket);
        }

        // "TE: trailers" is how a client says it accepts trailers (gRPC depends on it); any other
        // transfer coding is a matter for this connection only.
        final boolean keepTe = scan.teLines == 1 && "trailers".equalsIgnoreCase(scan.te.strip());

        for (int i = 0; i < scan.candidateCount; i++)
        {
            final boolean remove = switch (scan.kinds[i])
            {
                case HOP_BY_HOP -> true;
                case KIND_TE -> !keepTe;
                case KIND_UPGRADE -> !webSocket;
                case PROXY_CHAIN -> !trustedPeer;
                case FORWARDING -> true;
                default -> false;
            };
            if (remove)
            {
                headers.remove(scan.candidates[i]);
            }
        }

        if (webSocket)
        {
            // The upstream needs to see the upgrade request to answer 101; Connection is
            // rebuilt with only the token that asks for it.
            headers.set(CONNECTION, UPGRADE);
        }
    }

    private static final int NONE = 0;
    /**
     * Connection, Keep-Alive, Proxy-Connection, and Proxy-Authorization: credentials for a proxy
     * are for this hop, and the gateway is that proxy.
     */
    private static final int HOP_BY_HOP = 1;
    private static final int KIND_TE = 2;
    private static final int KIND_UPGRADE = 3;
    /**
     * The two forwarding headers a trusted proxy in front of r7 legitimately sets, in their exact
     * hyphenated spelling: {@code X-Forwarded-For}, whose chain the relay extends, and
     * {@code X-Forwarded-Proto}, which a proxy terminating TLS must pass on. Kept from a trusted
     * peer, removed from anyone else.
     */
    private static final int PROXY_CHAIN = 4;

    /**
     * Every other client-address and original-request claim, removed whoever the peer is:
     * Forwarded, X-Real-IP, X-Client-IP, True-Client-IP, X-Cluster-Client-IP, every other
     * X-Forwarded-* (Host, Port, Server, Prefix, User, ...), and X-Original-URL and
     * X-Rewrite-URL, which IIS, Symfony and others route by in place of the request line. A
     * trusted CDN or tunnel appends to X-Forwarded-For but passes these through from the end
     * client untouched, so keeping them for a trusted peer handed every client on the internet a
     * way to forge them. The relay writes X-Forwarded-Host, -Port and -Server itself. Matched
     * with {@code _} and {@code -} alike, as CGI-style backends read both spellings as one.
     */
    private static final int FORWARDING = 5;

    /**
     * Which rule, if any, can remove a header of this name. Screened by length, so a name that
     * cannot be one of the few costs one switch.
     */
    private static int kindOf(final String name)
    {
        return switch (name.length())
        {
            case 2 -> name.equalsIgnoreCase(TE) ? KIND_TE : NONE;
            case 7 -> name.equalsIgnoreCase(UPGRADE) ? KIND_UPGRADE : NONE;
            case 9 -> isName(name, "forwarded") || isName(name, "x-real-ip") ? FORWARDING : NONE;
            case 10 -> name.equalsIgnoreCase(CONNECTION) || name.equalsIgnoreCase("Keep-Alive") ? HOP_BY_HOP : NONE;
            case 11 -> isName(name, "x-client-ip") ? FORWARDING : NONE;
            case 13 -> isName(name, "x-rewrite-url") || isForwardedFamilyName(name) ? FORWARDING : NONE;
            case 14 -> isName(name, "true-client-ip") || isName(name, "x-original-url") || isForwardedFamilyName(name) ? FORWARDING : NONE;
            case 15 -> name.equalsIgnoreCase("X-Forwarded-For") ? PROXY_CHAIN : isForwardedFamilyName(name) ? FORWARDING : NONE;
            case 16 -> name.equalsIgnoreCase("Proxy-Connection") ? HOP_BY_HOP
                    : isForwardedFamilyName(name) ? FORWARDING : NONE;
            case 17 -> name.equalsIgnoreCase("X-Forwarded-Proto") ? PROXY_CHAIN : isForwardedFamilyName(name) ? FORWARDING : NONE;
            case 19 -> name.equalsIgnoreCase("Proxy-Authorization") ? HOP_BY_HOP
                    : isName(name, "x-cluster-client-ip") || isForwardedFamilyName(name) ? FORWARDING : NONE;
            default -> isForwardedFamilyName(name) ? FORWARDING : NONE;
        };
    }

    /**
     * Whether {@code name} is {@code lowerHyphenated} ignoring ASCII case, with {@code _} read as
     * {@code -}: the name a CGI-style backend sees either way.
     */
    static boolean isName(final String name, final String lowerHyphenated)
    {
        if (name.length() != lowerHyphenated.length())
        {
            return false;
        }
        for (int i = 0; i < name.length(); i++)
        {
            final char expected = lowerHyphenated.charAt(i);
            final char c = name.charAt(i);
            if (expected == '-' ? !isSeparator(c) : !isCharIgnoreCase(c, expected) && c != expected)
            {
                return false;
            }
        }
        return true;
    }

    /**
     * Removes the headers a Connection field line names. Scans the comma-separated list in place:
     * this runs before every proxied request, and the usual tokens ({@code keep-alive},
     * {@code close}, {@code upgrade}) are handled without allocating - only a token naming some
     * other header costs the substring needed to remove it.
     */
    private static void removeNamedIn(final String line, final MutableGatewayHeaders headers, final boolean webSocket)
    {
        final int len = line.length();
        int start = 0;
        while (start < len)
        {
            int end = line.indexOf(',', start);
            if (end < 0)
            {
                end = len;
            }
            int from = start;
            int to = end;
            while (from < to && isOws(line.charAt(from)))
            {
                from++;
            }
            while (to > from && isOws(line.charAt(to - 1)))
            {
                to--;
            }
            if (to > from
                    && !regionIs(line, from, to, "keep-alive")
                    && !regionIs(line, from, to, "close")
                    && !isProtected(line, from, to, webSocket))
            {
                headers.remove(line.substring(from, to));
            }
            start = end + 1;
        }
    }

    /**
     * What one pass over the headers found: the values the rules depend on, and the few names a
     * rule may remove. Nothing is allocated for an ordinary request beyond this object.
     */
    private static final class Scan
    {
        private String upgrade;
        private String te;
        private int teLines;
        private String[] connection;
        private int connectionLines;
        private String[] candidates;
        private int[] kinds;
        private int candidateCount;

        void accept(final String name, final String value)
        {
            final int kind = kindOf(name);
            if (kind == NONE)
            {
                return;
            }
            if (kind == KIND_UPGRADE && upgrade == null)
            {
                upgrade = value;
            }
            else if (kind == KIND_TE && teLines++ == 0)
            {
                te = value;
            }
            else if (kind == HOP_BY_HOP && name.equalsIgnoreCase(CONNECTION))
            {
                if (connection == null)
                {
                    connection = new String[2];
                }
                else if (connectionLines == connection.length)
                {
                    connection = java.util.Arrays.copyOf(connection, connectionLines * 2);
                }
                connection[connectionLines++] = value;
            }

            // One entry per field-line is fine: removing a name twice removes nothing the second
            // time, and repeated names are rare enough that deduplicating would cost more.
            if (candidates == null)
            {
                candidates = new String[4];
                kinds = new int[4];
            }
            else if (candidateCount == candidates.length)
            {
                candidates = java.util.Arrays.copyOf(candidates, candidateCount * 2);
                kinds = java.util.Arrays.copyOf(kinds, candidateCount * 2);
            }
            candidates[candidateCount] = name;
            kinds[candidateCount++] = kind;
        }
    }

    /**
     * Whether {@code name} is {@code X-Forwarded-*} in any casing, with either {@code -} or
     * {@code _} (independently) at the two separator positions - see {@link #FORWARDED} for why
     * both must be accepted. A name that is not even long enough to be a candidate costs
     * nothing beyond the length check.
     */
    static boolean isForwardedFamilyName(final String name)
    {
        if (name.length() <= X_FORWARDED_PREFIX_LENGTH || !isCharIgnoreCase(name.charAt(0), 'x') || !isSeparator(name.charAt(1)))
        {
            return false;
        }
        for (int i = 0; i < FORWARDED.length(); i++)
        {
            if (!isCharIgnoreCase(name.charAt(2 + i), FORWARDED.charAt(i)))
            {
                return false;
            }
        }
        return isSeparator(name.charAt(X_FORWARDED_PREFIX_LENGTH - 1));
    }

    private static boolean isSeparator(final char c)
    {
        return c == '-' || c == '_';
    }

    /**
     * ASCII-only case-insensitive compare: header names are ASCII, and folding the 0x20 bit this
     * way is only valid for letters, which is all {@link #FORWARDED} and the leading {@code x}
     * ever are. A char above 0xFF can never match, so it is not folded into one that does.
     */
    private static boolean isCharIgnoreCase(final char c, final char lower)
    {
        return c <= 0xFF && (char) (c | 0x20) == lower;
    }

    private static boolean isOws(final char c)
    {
        return c == ' ' || c == '\t';
    }

    private static boolean regionIs(final String line, final int from, final int to, final String token)
    {
        return to - from == token.length() && line.regionMatches(true, from, token, 0, token.length());
    }

    private static boolean isProtected(final String line, final int from, final int to, final boolean webSocket)
    {
        return regionIs(line, from, to, "Host")
                || regionIs(line, from, to, "Content-Length")
                || regionIs(line, from, to, "Transfer-Encoding")
                || (webSocket && regionIs(line, from, to, UPGRADE));
    }
}
