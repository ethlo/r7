package com.ethlo.r7.config;

import java.math.BigInteger;
import java.time.Duration;

import com.ethlo.r7.config.model.DataSize;
import tools.jackson.core.JsonGenerator;
import tools.jackson.core.JsonParser;
import tools.jackson.databind.DeserializationContext;
import tools.jackson.databind.SerializationContext;
import tools.jackson.databind.deser.std.StdDeserializer;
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
     * average latency, is written in {@code ns}. Reading accepts the ISO-8601 form too, which
     * telemetry files written before this change hold.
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
        module.addDeserializer(Duration.class, new StdDeserializer<>(Duration.class)
        {
            @Override
            public Duration deserialize(final JsonParser parser, final DeserializationContext context)
            {
                return parseDuration(parser.getValueAsString());
            }
        });
        module.addDeserializer(DataSize.class, new StdDeserializer<>(DataSize.class)
        {
            @Override
            public DataSize deserialize(final JsonParser parser, final DeserializationContext context)
            {
                return HumanUnits.parseDataSize(parser.getValueAsString());
            }
        });
        return module;
    }

    static Duration parseDuration(final String text)
    {
        if (text.startsWith("P") || text.startsWith("-P"))
        {
            return Duration.parse(text);
        }
        if (text.endsWith("ns"))
        {
            final BigInteger[] secondsAndNanos = new BigInteger(text.substring(0, text.length() - 2)).divideAndRemainder(BigInteger.valueOf(1_000_000_000L));
            return Duration.ofSeconds(secondsAndNanos[0].longValueExact(), secondsAndNanos[1].longValueExact());
        }
        return HumanUnits.parseDuration(text);
    }
}
