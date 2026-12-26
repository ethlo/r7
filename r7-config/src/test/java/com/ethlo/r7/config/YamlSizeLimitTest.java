package com.ethlo.r7.config;

import static org.assertj.core.api.Assertions.assertThatThrownBy;

import java.nio.file.Path;

import org.junit.jupiter.api.Test;
import tools.jackson.databind.ObjectMapper;

/**
 * The size limit is checked here rather than in compat/vectors, whose golden file would hold
 * the 3 MiB input; the Rust loader's test asserts the same line.
 */
class YamlSizeLimitTest
{
    private static final ObjectMapper YAML = YamlConfigSupport.baseMapperBuilder().build();
    private static final Path FILE = Path.of("t.yaml");

    @Test
    void aFileOverTheLimitIsRefusedInR7sWords()
    {
        final String yaml = "a: " + "x".repeat(YamlConfigSupport.MAX_CHARACTERS - 2);
        assertThatThrownBy(() -> YamlConfigSupport.readTree(YAML, FILE, yaml))
                .isInstanceOf(ConfigurationException.class)
                .hasMessage("t.yaml: a config file holds at most 3145728 characters; this one has 3145729\nt.yaml: 1 error");
    }
}
