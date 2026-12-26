package com.ethlo.r7.server.blocking;

import static org.assertj.core.api.Assertions.assertThat;

import java.io.IOException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.time.Duration;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import com.ethlo.r7.compat.GoldenFiles;
import com.ethlo.r7.config.ConfigurationException;
import com.ethlo.r7.config.ConfigurationManager;
import com.ethlo.r7.config.HumanUnits;
import com.ethlo.r7.config.Strategy;
import com.ethlo.r7.config.model.DataSize;
import com.ethlo.r7.config.model.HttpStatus;
import com.ethlo.r7.journal.api.JournalLevel;
import tools.jackson.databind.JsonNode;
import tools.jackson.databind.ObjectMapper;
import tools.jackson.databind.SerializationFeature;
import tools.jackson.databind.json.JsonMapper;
import tools.jackson.databind.node.ArrayNode;
import tools.jackson.databind.node.ObjectNode;

/**
 * How a YAML value binds to each kind of setting r7's config records hold, in
 * {@code compat/vectors/yaml-binding.json}: for every type and every value, what the setting
 * becomes or the error line, as the real loader ({@link ConfigurationManager#load}) gives them.
 * This is where Jackson's coercions live (a quoted number for a whole number, a number for text,
 * a lone value for a list), which another implementation has to make the same.
 */
class YamlBindingVectorsTest
{
    private static final ObjectMapper JSON = JsonMapper.builder().enable(SerializationFeature.INDENT_OUTPUT).build();

    record BooleanSetting(Boolean v)
    {
    }

    record PrimitiveBooleanSetting(boolean v)
    {
    }

    record IntegerSetting(Integer v)
    {
    }

    record PrimitiveIntSetting(int v)
    {
    }

    record LongSetting(Long v)
    {
    }

    record DoubleSetting(Double v)
    {
    }

    record TextSetting(String v)
    {
    }

    record DurationSetting(Duration v)
    {
    }

    record SizeSetting(DataSize v)
    {
    }

    record LevelSetting(JournalLevel v)
    {
    }

    record StrategySetting(Strategy v)
    {
    }

    record StatusSetting(HttpStatus v)
    {
    }

    record TextListSetting(List<String> v)
    {
    }

    record IntegerListSetting(List<Integer> v)
    {
    }

    record TextMapSetting(Map<String, String> v)
    {
    }

    record Inner(String name, Integer count)
    {
    }

    record MappingSetting(Inner v)
    {
    }

    record MappingListSetting(List<Inner> v)
    {
    }

    static final Map<String, Class<? extends Record>> TYPES = new LinkedHashMap<>();

    static
    {
        TYPES.put("Boolean", BooleanSetting.class);
        TYPES.put("boolean", PrimitiveBooleanSetting.class);
        TYPES.put("Integer", IntegerSetting.class);
        TYPES.put("int", PrimitiveIntSetting.class);
        TYPES.put("Long", LongSetting.class);
        TYPES.put("Double", DoubleSetting.class);
        TYPES.put("String", TextSetting.class);
        TYPES.put("Duration", DurationSetting.class);
        TYPES.put("DataSize", SizeSetting.class);
        TYPES.put("JournalLevel", LevelSetting.class);
        TYPES.put("Strategy", StrategySetting.class);
        TYPES.put("HttpStatus", StatusSetting.class);
        TYPES.put("List<String>", TextListSetting.class);
        TYPES.put("List<Integer>", IntegerListSetting.class);
        TYPES.put("Map<String,String>", TextMapSetting.class);
        TYPES.put("Mapping", MappingSetting.class);
        TYPES.put("List<Mapping>", MappingListSetting.class);
    }

    static final List<String> VALUES = List.of(
            "true", "false", "'true'", "TRUE", "yes", "on", "1", "0", "-1", "'1'", "' 1'", "1.0", "1.5", "-1.5", "1e3", ".inf", ".nan",
            "2147483647", "2147483648", "9223372036854775808", "''", "' '", "null", "~", "", "abc", "'a b'",
            "5s", "'5s'", "5", "1500ms", "8kb", "8KB", "8192", "none", "NONE", "None", "metadata", "full", "round_robin", "ROUND_ROBIN", "random",
            "200", "'404'", "99", "600", "[]", "[a, b]", "[1, '2', x]", "{}", "{a: b}", "{a: 1, b: [c]}", "{name: x, count: '2'}", "{name: x, size: 2}",
            "[{name: x}, {count: 3}]", "' FULL '", "' metadata '", "'falſe'", "'TRUE '");

    @Test
    void yamlBinding(@TempDir final Path dir) throws IOException
    {
        final ObjectNode root = JSON.createObjectNode();
        final Path file = dir.resolve("t.yaml");
        for (final Map.Entry<String, Class<? extends Record>> type : TYPES.entrySet())
        {
            final ArrayNode cases = root.putArray(type.getKey());
            for (final String value : VALUES)
            {
                Files.writeString(file, "v: " + value + "\n");
                final ObjectNode c = cases.addObject().put("yaml", value);
                try
                {
                    final Record bound = ConfigurationManager.load(file, type.getValue());
                    c.set("value", rendered(bound.getClass().getRecordComponents()[0].getAccessor().invoke(bound)));
                }
                catch (final ConfigurationException e)
                {
                    c.put("error", e.getMessage().replace(file.toString(), "t.yaml"));
                }
                catch (final ReflectiveOperationException e)
                {
                    throw new IllegalStateException(e);
                }
                catch (final RuntimeException e)
                {
                    c.put("error", e.getClass().getSimpleName() + ": " + e.getMessage());
                }
            }
        }
        final String json = JSON.writeValueAsString(root) + "\n";
        assertThat(GoldenFiles.check(GoldenFiles.root().resolve("vectors").resolve("yaml-binding.json"), json)).isNull();
    }

    /**
     * A bound value as JSON: durations and sizes as a config file writes them, enums by name,
     * records by their components, the rest as Jackson writes them.
     */
    private static JsonNode rendered(final Object value)
    {
        return switch (value)
        {
            case Duration duration -> JSON.getNodeFactory().stringNode(HumanUnits.format(duration));
            case DataSize size -> JSON.getNodeFactory().stringNode(HumanUnits.format(size));
            case Enum<?> constant -> JSON.getNodeFactory().stringNode(constant.name());
            case HttpStatus status -> JSON.getNodeFactory().numberNode(status.code());
            case Double d when d.isNaN() || d.isInfinite() -> JSON.getNodeFactory().stringNode(d.toString());
            case null, default -> JSON.valueToTree(value);
        };
    }
}
