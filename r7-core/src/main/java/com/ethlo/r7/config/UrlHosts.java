package com.ethlo.r7.config;

/**
 * Host forms {@link java.net.URI} reads as a host that r7 refuses in a URL it connects to.
 */
public final class UrlHosts
{
    /**
     * Four numbers from 0 to 255, each written without a leading zero.
     */
    private static final String DOTTED_QUAD = "(?:(?:25[0-5]|2[0-4][0-9]|1[0-9][0-9]|[1-9]?[0-9])\\.){3}(?:25[0-5]|2[0-4][0-9]|1[0-9][0-9]|[1-9]?[0-9])";

    private UrlHosts()
    {
    }

    /**
     * What is wrong with a host {@code URI.getHost()} returned, or null when nothing is.
     * <ul>
     * <li>An IPv6 zone, such as {@code [fe80::1%eth0]}: it names an interface on one machine.</li>
     * <li>A name whose only label starts with a digit, such as {@code 123} or {@code 0x7f}: the
     * system resolver reads those as an IPv4 address ({@code 0.0.0.123}). {@code URI} already refuses
     * a last label starting with a digit when there are several.</li>
     * <li>Four numbers that are not each 0 to 255 written without a leading zero, such as
     * {@code 010.0.0.1}: resolvers disagree on them (some read {@code 010} as octal 8). The same
     * holds for the IPv4 part of an IPv6 address, such as {@code [::ffff:192.168.001.1]}, which
     * {@code URI} takes with leading zeros.</li>
     * </ul>
     */
    public static String problem(final String host)
    {
        if (host.startsWith("["))
        {
            if (host.indexOf('%') >= 0)
            {
                return "must not name an IPv6 zone (such as %eth0)";
            }
            final String address = host.substring(1, host.length() - 1);
            final String tail = address.substring(address.lastIndexOf(':') + 1);
            return tail.indexOf('.') >= 0 && !tail.matches(DOTTED_QUAD) ? "must write the IPv4 part of an IPv6 address as four numbers from 0 to 255, without leading zeros" : null;
        }
        // A trailing dot is the DNS root, not a second label
        final String name = host.endsWith(".") ? host.substring(0, host.length() - 1) : host;
        final boolean ipv4 = name.matches(DOTTED_QUAD);
        final boolean numbers = name.matches("[0-9]+(\\.[0-9]+)*");
        if (!ipv4 && (numbers || (name.indexOf('.') < 0 && !name.isEmpty() && name.charAt(0) >= '0' && name.charAt(0) <= '9')))
        {
            return "must have a host that is a name starting with a letter, or an IPv4 address written as four numbers from 0 to 255";
        }
        return null;
    }

    /**
     * Whether the URL's authority holds user info: an {@code @} in it. Read as text, so a URL
     * {@link java.net.URI} refuses is covered too.
     */
    public static boolean hasUserInfo(final String url)
    {
        return userInfoEnd(url) >= 0;
    }

    /**
     * The URL with any user info in its authority shown as {@code ******}, read as text so that a
     * URL {@link java.net.URI} refuses is covered too. The last {@code @} before the path ends
     * it, so no part of a password containing {@code @} shows.
     */
    public static String redacted(final String url)
    {
        final int at = userInfoEnd(url);
        return at < 0 ? url : url.substring(0, authorityStart(url)) + "******" + url.substring(at);
    }

    /**
     * Where the authority starts: after a leading {@code //} (a scheme-relative URL), or after the
     * scheme's {@code ://}; -1 with none.
     */
    private static int authorityStart(final String url)
    {
        if (url.startsWith("//"))
        {
            return 2;
        }
        // The scheme's ://, not one in the path, query or fragment
        final int scheme = url.indexOf("://");
        for (int i = 0; i < scheme; i++)
        {
            if ("/?#".indexOf(url.charAt(i)) >= 0)
            {
                return -1;
            }
        }
        return scheme < 0 ? -1 : scheme + 3;
    }

    /**
     * The last {@code @} in the authority, or -1.
     */
    private static int userInfoEnd(final String url)
    {
        final int start = authorityStart(url);
        if (start < 0)
        {
            return -1;
        }
        int end = start;
        while (end < url.length() && "/?#".indexOf(url.charAt(end)) < 0)
        {
            end++;
        }
        final int at = url.lastIndexOf('@', end - 1);
        return at < start ? -1 : at;
    }
}
