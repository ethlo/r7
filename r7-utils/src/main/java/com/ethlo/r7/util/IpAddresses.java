package com.ethlo.r7.util;

import java.net.Inet6Address;
import java.net.InetAddress;

/**
 * Addresses as r7 writes them, in the journal's outputs and in the headers it sends upstream.
 */
public final class IpAddresses
{
    private IpAddresses()
    {
    }

    /**
     * @return {@code address} as text: IPv4 dotted, IPv6 in the canonical form of RFC 5952
     * ({@code 2001:db8::1}: lowercase, leading zeros left out, the longest run of two or more zero
     * groups as {@code ::}, the first of equal runs), a zone kept as {@code %zone}.
     * {@link InetAddress#getHostAddress()} writes every group in full ({@code 2001:db8:0:0:0:0:0:1}),
     * which no other tool does, so the same client reads as two in a join or a search.
     */
    public static String format(final InetAddress address)
    {
        if (!(address instanceof Inet6Address))
        {
            return address.getHostAddress();
        }
        final byte[] bytes = address.getAddress();
        final int[] groups = new int[8];
        for (int i = 0; i < 8; i++)
        {
            groups[i] = ((bytes[2 * i] & 0xff) << 8) | (bytes[2 * i + 1] & 0xff);
        }

        int bestStart = -1;
        int bestLength = 1;
        for (int i = 0; i < 8; )
        {
            if (groups[i] != 0)
            {
                i++;
                continue;
            }
            int end = i;
            while (end < 8 && groups[end] == 0)
            {
                end++;
            }
            if (end - i > bestLength)
            {
                bestStart = i;
                bestLength = end - i;
            }
            i = end;
        }

        final StringBuilder sb = new StringBuilder(39);
        for (int i = 0; i < 8; i++)
        {
            if (i == bestStart)
            {
                sb.append("::");
                i += bestLength - 1;
                continue;
            }
            if (!sb.isEmpty() && sb.charAt(sb.length() - 1) != ':')
            {
                sb.append(':');
            }
            sb.append(Integer.toHexString(groups[i]));
        }

        final String full = address.getHostAddress();
        final int zone = full.indexOf('%');
        if (zone >= 0)
        {
            sb.append(full, zone, full.length());
        }
        return sb.toString();
    }
}
