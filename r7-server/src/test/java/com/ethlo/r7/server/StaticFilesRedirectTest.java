package com.ethlo.r7.server;

import static org.assertj.core.api.Assertions.assertThat;

import org.junit.jupiter.api.Test;

class StaticFilesRedirectTest
{
    @Test
    void aDirectoryRedirectAddsTheSlashBeforeTheQuery()
    {
        assertThat(StaticFiles.withTrailingSlash("/docs")).isEqualTo("/docs/");
        assertThat(StaticFiles.withTrailingSlash("/docs?a=1")).isEqualTo("/docs/?a=1");
    }

    /**
     * Location: //docs/ would send a browser to the host "docs".
     */
    @Test
    void aDirectoryRedirectStaysOnThisOrigin()
    {
        assertThat(StaticFiles.withTrailingSlash("//docs")).isEqualTo("/docs/");
        assertThat(StaticFiles.withTrailingSlash("///evil.example/x?y")).isEqualTo("/evil.example/x/?y");
    }
}
