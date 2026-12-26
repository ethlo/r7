package com.ethlo.r7.config;

import java.time.Duration;

import com.ethlo.r7.config.model.DataSize;
import tools.jackson.core.JsonGenerator;
import tools.jackson.databind.SerializationContext;
import tools.jackson.databind.module.SimpleModule;
import tools.jackson.databind.ser.std.StdSerializer;

public final class HumanUnitsModule
{
    private HumanUnitsModule()
    {
    }

    /**
     * Durations and sizes as a config file writes them ({@code 30s}, {@code 8kb}), so the
     * management view, and any other JSON view of a config, shows what the YAML says rather than
     * Java's {@code PT30S} and {@code {"bytes": 8192}}. A duration finer than a millisecond, such as an
     * average latency, is written in {@code ns}. Writing only: nothing reads these views back.
     */
    public static SimpleModule create()
    {
        final SimpleModule module = new SimpleModule("r7-human-units");
        module.addSerializer(Duration.class, new StdSerializer<>(Duration.class)
        {
            @Override
            public void serialize(final Duration value, final JsonGenerator generator, final SerializationContext context)
            {
                generator.writeString(HumanUnits.format(value));
            }
        });
        module.addSerializer(DataSize.class, new StdSerializer<>(DataSize.class)
        {
            @Override
            public void serialize(final DataSize value, final JsonGenerator generator, final SerializationContext context)
            {
                generator.writeString(HumanUnits.format(value));
            }
        });
        return module;
    }
}
