package com.ethlo.r7.util;

import static org.assertj.core.api.Assertions.assertThat;

import java.net.Inet6Address;
import java.net.InetAddress;

import org.junit.jupiter.params.ParameterizedTest;
import org.junit.jupiter.params.provider.CsvSource;
import org.junit.jupiter.api.Test;

class IpAddressesTest
{
    @ParameterizedTest
    @CsvSource({
            "2001:db8:0:0:0:0:0:1, 2001:db8::1",
            "0:0:0:0:0:0:0:1, ::1",
            "0:0:0:0:0:0:0:0, ::",
            "2001:db8:0:0:1:0:0:1, 2001:db8::1:0:0:1",
            "2001:0:0:1:0:0:0:1, 2001:0:0:1::1",
            "2001:db8:0:1:1:1:1:1, 2001:db8:0:1:1:1:1:1",
            "2001:DB8:AA:0:0:0:0:0, 2001:db8:aa::",
            "fe80:0:0:0:0:0:0:0, fe80::",
            "10.0.0.1, 10.0.0.1",
            "::ffff:10.0.0.1, 10.0.0.1"
    })
    void writesTheCanonicalForm(final String literal, final String expected) throws Exception
    {
        assertThat(IpAddresses.format(InetAddress.getByName(literal))).isEqualTo(expected);
    }

    @Test
    void keepsAZone() throws Exception
    {
        final Inet6Address scoped = Inet6Address.getByAddress(null, InetAddress.getByName("fe80::1").getAddress(), 3);
        assertThat(IpAddresses.format(scoped)).isEqualTo("fe80::1%3");
    }
}
