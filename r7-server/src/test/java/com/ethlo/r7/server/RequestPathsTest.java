package com.ethlo.r7.server;

import static org.assertj.core.api.Assertions.assertThat;

import org.junit.jupiter.api.Test;

class RequestPathsTest
{
    @Test
    void reducesTheAbsoluteFormToItsPathAsSent()
    {
        assertThat(RequestPaths.originForm("http://localhost:8888/a//b/%2e%2e/c")).isEqualTo("/a//b/%2e%2e/c");
        assertThat(RequestPaths.originForm("https://example.com")).isEqualTo("/");
        assertThat(RequestPaths.originForm("/already/origin")).isEqualTo("/already/origin");
        assertThat(RequestPaths.originForm("*")).isEqualTo("*");
    }

    @Test
    void decodesWithoutNormalising()
    {
        assertThat(RequestPaths.decode("/kit/./x")).isEqualTo("/kit/./x");
        assertThat(RequestPaths.decode("/kit/%2e%2E/admin")).isEqualTo("/kit/../admin");
        assertThat(RequestPaths.decode("/caf%C3%A9")).isEqualTo("/café");
    }

    @Test
    void keepsAnEncodedSlashEncodedSoTheGuardSeesIt()
    {
        assertThat(RequestPaths.decode("/kit/a%2fb")).isEqualTo("/kit/a%2fb");
        assertThat(RequestPathGuard.check(RequestPaths.decode("/kit/a%2Fb"))).isEqualTo(RequestPathGuard.Violation.RESIDUAL_ENCODING);
    }

    @Test
    void decodesOnceSoDoubleEncodingStaysVisible()
    {
        assertThat(RequestPaths.decode("/kit/%252e%252e")).isEqualTo("/kit/%2e%2e");
        assertThat(RequestPathGuard.check(RequestPaths.decode("/kit/%252e%252e/x"))).isEqualTo(RequestPathGuard.Violation.RESIDUAL_ENCODING);
    }

    @Test
    void keepsMalformedEscapesAsSent()
    {
        assertThat(RequestPaths.decode("/a%zz/%4")).isEqualTo("/a%zz/%4");
        assertThat(RequestPaths.decode("/plain")).isEqualTo("/plain");
    }

    @Test
    void bytesThatAreNotUtf8StayEscapedAsTheGuardRefusesThem()
    {
        assertThat(RequestPaths.decode("/a%FF")).isEqualTo("/a%FF");
        assertThat(RequestPaths.decode("/caf%C3%A9%ff/x")).isEqualTo("/café%FF/x");
        // A sequence cut short is not UTF-8 either
        assertThat(RequestPaths.decode("/a%C3")).isEqualTo("/a%C3");
        assertThat(RequestPathGuard.check(RequestPaths.decode("/a%FF"))).isEqualTo(RequestPathGuard.Violation.INVALID_UTF8);
        assertThat(RequestPathGuard.check(RequestPaths.decode("/caf%C3%A9"))).isNull();
        // Double-encoded, a high byte is what an upstream that decodes again would see
        assertThat(RequestPathGuard.check(RequestPaths.decode("/a%2580"))).isEqualTo(RequestPathGuard.Violation.INVALID_UTF8);
        assertThat(RequestPathGuard.check(RequestPaths.decode("/a%25ff"))).isEqualTo(RequestPathGuard.Violation.INVALID_UTF8);
    }
}
