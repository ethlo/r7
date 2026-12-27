package com.ethlo.r7.config;

import static org.assertj.core.api.Assertions.assertThat;
import static org.assertj.core.api.Assertions.assertThatThrownBy;

import java.io.IOException;
import java.nio.file.Files;
import java.nio.file.Path;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

class ConfigFilesTest
{
    @TempDir
    Path dir;

    @Test
    void theDefaultFileMayBeAbsent()
    {
        assertThat(optional(null)).isEqualTo(Path.of("reaper.yaml"));
        assertThat(optional(" ")).isEqualTo(Path.of("reaper.yaml"));
    }

    @Test
    void aNamedFileMustExist() throws IOException
    {
        final Path named = this.dir.resolve("own.yaml");
        assertThatThrownBy(() -> optional(named.toString()))
                .isInstanceOf(ConfigurationException.class)
                .hasMessage("REAPER_CONFIG names " + named + ", which is not a file. "
                        + "Create it, or leave REAPER_CONFIG unset to run on the built-in defaults.");
        Files.createFile(named);
        assertThat(optional(named.toString())).isEqualTo(named);
    }

    private static Path optional(final String configured)
    {
        return ConfigFiles.optional(configured, "REAPER_CONFIG", "reaper.yaml", "the built-in defaults");
    }
}
