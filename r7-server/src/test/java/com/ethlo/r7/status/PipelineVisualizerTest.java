package com.ethlo.r7.status;

import static org.assertj.core.api.Assertions.assertThat;

import java.util.List;

import org.junit.jupiter.api.Test;

import com.ethlo.r7.config.TargetConfig;
import com.ethlo.r7.config.UpstreamConfig;

class PipelineVisualizerTest
{
    @Test
    void theUpstreamNodeListsItsTargetsAsRoutesYamlDoes()
    {
        final UpstreamConfig upstream = new UpstreamConfig(null, null, null,
                List.of(new TargetConfig("http://a.example.com:8080"), new TargetConfig("https://b.example.com")), null, null);
        assertThat(PipelineVisualizer.upstreamSummary(upstream)).isEqualTo("http://a.example.com:8080, https://b.example.com");
    }

    @Test
    void noUpstreamIsShownAsNone()
    {
        assertThat(PipelineVisualizer.upstreamSummary(null)).isEqualTo("None");
        assertThat(PipelineVisualizer.upstreamSummary(new UpstreamConfig(null, null, null, List.of(), null, null))).isEqualTo("None");
    }
}
