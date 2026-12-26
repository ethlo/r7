package com.ethlo.r7.util;

import static org.assertj.core.api.Assertions.assertThat;

import java.time.Duration;
import java.util.LinkedHashMap;
import java.util.Map;

import org.junit.jupiter.api.Test;

import com.ethlo.r7.config.model.DataSize;

/**
 * The management view writes durations and sizes as a config file does, and reads back the
 * ISO-8601 form older telemetry files hold.
 */
class JsonUtilTest
{
    @Test
    void durationsAndSizesAreWrittenAsAConfigFileWritesThem()
    {
        final Map<String, Object> view = new LinkedHashMap<>();
        view.put("timeout", Duration.ofSeconds(30));
        view.put("interval", Duration.ofMillis(1500));
        view.put("latency", Duration.ofNanos(1_234_567));
        view.put("uptime", Duration.ofHours(49));
        view.put("max_header_size", new DataSize(16384));
        view.put("max_entity_size", new DataSize(10 * 1024 * 1024 + 1));
        assertThat(JsonUtil.writeValueAsString(view))
                .isEqualTo("{\"timeout\":\"30s\",\"interval\":\"1500ms\",\"latency\":\"1234567ns\",\"uptime\":\"49h\","
                        + "\"max_header_size\":\"16kb\",\"max_entity_size\":\"10485761b\"}");
    }

    @Test
    void durationsAndSizesAreReadBackInEitherForm()
    {
        assertThat(JsonUtil.MAPPER.readValue("\"30s\"", Duration.class)).isEqualTo(Duration.ofSeconds(30));
        assertThat(JsonUtil.MAPPER.readValue("\"1234567ns\"", Duration.class)).isEqualTo(Duration.ofNanos(1_234_567));
        assertThat(JsonUtil.MAPPER.readValue("\"PT0.001234567S\"", Duration.class)).isEqualTo(Duration.ofNanos(1_234_567));
        assertThat(JsonUtil.MAPPER.readValue("\"16kb\"", DataSize.class)).isEqualTo(new DataSize(16384));
    }
}
