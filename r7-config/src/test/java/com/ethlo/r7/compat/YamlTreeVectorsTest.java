package com.ethlo.r7.compat;

import static org.assertj.core.api.Assertions.assertThat;

import java.nio.file.Path;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;

import org.junit.jupiter.api.Test;

import com.ethlo.r7.config.ConfigurationException;
import com.ethlo.r7.config.YamlConfigSupport;
import com.ethlo.r7.config.YamlSourcePositions;
import tools.jackson.core.JsonParser;
import tools.jackson.core.JsonToken;
import tools.jackson.core.TokenStreamLocation;
import tools.jackson.databind.JsonNode;
import tools.jackson.databind.ObjectMapper;
import tools.jackson.databind.SerializationFeature;
import tools.jackson.databind.json.JsonMapper;
import tools.jackson.databind.node.ArrayNode;
import tools.jackson.databind.node.ObjectNode;

/**
 * How r7 reads YAML text into a tree before binding it, in {@code compat/vectors/yaml-trees.json}:
 * which scalars are numbers, booleans or null, what anchors, tags and duplicate keys do, where
 * each node was written, and which texts are refused and where. Another implementation must read
 * every input to the same tree, or refuse it at the same position.
 * <p>
 * Each node is written with its type: {@code {"int": "8080"}}, {@code {"str": "8080"}},
 * {@code {"map": {...}}}, {@code {"seq": [...]}}. Positions are {@code line:column}, by the
 * JSON Pointer of the node, for values and for the keys that hold them.
 */
class YamlTreeVectorsTest
{
    private static final ObjectMapper JSON = JsonMapper.builder().enable(SerializationFeature.INDENT_OUTPUT).build();
    private static final ObjectMapper YAML = YamlConfigSupport.baseMapperBuilder().build();

    static final List<String> INPUTS = List.of(
            // Plain scalars and what they resolve to
            "a: 1", "a: -1", "a: +1", "a: 0", "a: 007", "a: 0x1F", "a: 0o17", "a: 1_000", "a: 2147483648", "a: 9223372036854775808",
            "a: 1.5", "a: .5", "a: 1e3", "a: 1.0e+3", "a: -1.5E-3", "a: .inf", "a: -.inf", "a: +.inf", "a: -.Inf", "a: .Inf", "a: .nan", "a: .NaN", "a: 1:30",
            "a: 1.", "a: -0", "a: -0.0", "a: 0.0", "a: 1E3", "a: 1e400", "a: 01.5", "a: 1.5e", "a: 2147483647", "a: -2147483649", "a: -9223372036854775809",
            "a: true", "a: True", "a: TRUE", "a: false", "a: yes", "a: no", "a: on", "a: off", "a: y", "a: n", "a: tRUE",
            "a: null", "a: Null", "a: NULL", "a: ~", "a:", "a: ''", "a: \"\"",
            "a: 2001-12-14", "a: 12:30:00", "a: 1.2.3", "a: http://x:8080/y", "a: ${PORT:8080}", "a: '1'", "a: \"true\"", "a: !!str 1", "a: !!int \"1\"", "a: !!int 0x1F", "a: !!int 007", "a: !!int +1_000", "a: !!int 0b101", "a: !!int 0o17", "a: !!int x",
            "a: !!float 1", "a: !!float '1_0.5'", "a: !!bool True", "a: !!bool yes", "a: !!null x", "a: !!null ''", "a: !!str", "a: !!binary aGk=", "a: ! 1", "a: !<tag:yaml.org,2002:int> 5",
            "a: !!float x", "a: !!binary a", "a: !!map {b: 1}", "a: !!seq [1]", "a: !custom {b: 1}", "a: !<tag:yaml.org,2002:str> 5", "a: !!str [1]",
            "!custom a: 1", "!!str a: 1", "a: 1\n!!str b: 2", "a: 1\n!custom b: 2", "a:\n  !custom b: 1", "- !!int 5: x", "{!custom a: 1}", "!custom\na: 1", "! a: 1", "\uFEFFa: *missing", "a: 1\rb: *missing", "a: 1\n--- !custom\nb: 2\n", "a: 1\n--- *x\n",
            "a: &x\nb: 1\n", "- &x\n", "a: &x !!str\n", "? !!seq [a]\n: b\n", "a: 1\n---\n!custom b: 2\n", "? [a]\n: b\nc: !!int 1\n", "a: !!int 1\n" + "[".repeat(2000) + "\n", "a: " + "1".repeat(1001), "a: " + "1".repeat(1000), "a: -" + "1".repeat(1000), "a: -" + "1".repeat(999), "a: " + "1".repeat(1001) + "\nb: *missing\n", "a: " + "1".repeat(1001) + "\nb: [\n", "a: " + "1".repeat(1001) + "\nb: !!int 1\n", "a: !a%C3%A9 1\n", "a: !a%E2%82%AC 1\n", "a: !a%F0%9F%98%80 1\n", "a: !a%FF 1\n", "a: !!x%E2%82%AC 1\n", "a: [!a%E2%82%AC 1]\n", "a: {b: !a%E2%82%AC 1}\n", "a: !<tag:example.com,2026:a%E2%82%AC> 1\n", "a: !<tag:yaml.org,2002:x%E2%82%AC> 1\n", "a: &x !a%E2%82%AC 1\n", "%YAML 2.0\n---\na: 1\n", "%YAML 1.3\n---\na: 1\n", "# c\n\n%YAML 2.0\n---\na: 1\n", "%TAG !e! tag:example.com,2026:\n%YAML 2.0\n---\na: 1\n", "a: 1\n...\n%YAML 2.0\n---\nb: 2\n", "%YAML 2.0 # c\n---\na: 1\n", "%YAML 1.2\n---\n", "%YAML 0.9\n---\na: 1\n", "%YAML 1.1\n%YAML 1.2\n---\na: 1\n", "%FOO bar\n---\na: 1\n", "a: " + "[".repeat(99) + "0" + "]".repeat(99), "a: " + "[".repeat(100) + "0" + "]".repeat(100), "a: " + "[".repeat(300) + "0" + "]".repeat(300), "a: " + "{b: ".repeat(99) + "0" + "}".repeat(99), "a: " + "{b: ".repeat(100) + "0" + "}".repeat(100), blockNesting(99), blockNesting(100), blockNesting(600), "- " + "- ".repeat(100) + "0\n", "a: " + "[".repeat(150) + "\n", "a: *x\nb: " + "[".repeat(150) + "0" + "]".repeat(150), "a: " + "[".repeat(150) + "0" + "]".repeat(150) + "\nb: *x\n", "a: \"" + "\uD83D\uDE00".repeat(600) + "\"", "a: x" + "\uD83D\uDE00".repeat(600), "%YAML 99999999999.1\n---\na: 1\n", "%YAML 1.99999999999\n---\na: 1\n", "a: \"\\U0011FFFF\"", "a: *foo\u00A0bar", "a: &foo\u00A0bar 1\nb: *foo\u00A0bar\n",
            "a: \"line\\nbreak\\t\\u00e6\"", "a: 'it''s'", "a: |\n  one\n  two\n", "a: >\n  one\n  two\n", "a: |-\n  one\n", "a: >+\n  one\n\n",
            "a: x # comment", "a: x#y", "a:  spaced  ",
            // Structure
            "a:\n  b: 1\n  c: [1, two, {d: 3}]\n", "- \n- a\n", "a:\nb: 1\n", "a: {b: , c: 1}", "? x\n", "a:   # c\nb: 2\n", "a: [ , ]", "-\n  - x\n", "- 1\n- - 2\n  - 3\n", "a: {}", "a: []", "{a: 1, b: 2}", "[a, b]",
            "routes:\n  - id: api\n    match:\n      - PathPrefix:\n          prefix: /api\n",
            "a: 1\nb: 2\na: 3\n", "1: a\ntrue: b\nnull: c\n2.5: d\n", "? complex\n: value\n", "\"quoted key\": 1",
            "base: &b\n  x: 1\nuse: *b\n", "base: &b\n  x: 1\nuse:\n  <<: *b\n  y: 2\n", "a: &v 5\nb: *v\n",
            "a: !custom 1", "--- \na: 1\n", "a: 1\n...\n", "# only a comment\n", "", "\uFEFFa: 1", "a: 1\r\nb: 2\r\n",
            // Refused
            "routes:\n  - id: [unclosed\n", "a: 1\n b: 2\n", "a:\n\t- 1\n", "a: b: c", "a: 'unclosed", "a: *missing", "a: 1\n---\nb: 2\n",
            "a: [1, 2", "- a\nb: c\n", "a: \"\\q\"", "a: @x", "a: `x`", "key: value: other");

    private static String blockNesting(final int levels)
    {
        final StringBuilder yaml = new StringBuilder();
        for (int i = 0; i < levels; i++)
        {
            yaml.append(" ".repeat(i)).append("a:\n");
        }
        return yaml.append(" ".repeat(levels)).append("b: 1\n").toString();
    }

    @Test
    void yamlTrees()
    {
        final ObjectNode root = JSON.createObjectNode();
        final ArrayNode cases = root.putArray("cases");
        for (final String yaml : INPUTS)
        {
            final ObjectNode c = cases.addObject().put("yaml", yaml);
            try
            {
                final JsonNode tree = YamlConfigSupport.readTree(YAML, Path.of("t.yaml"), yaml);
                c.set("tree", typed(tree));
                final Map<String, String> values = new LinkedHashMap<>();
                final Map<String, String> keys = new LinkedHashMap<>();
                positions(yaml, values, keys);
                c.set("positions", JSON.valueToTree(values));
                c.set("key_positions", JSON.valueToTree(keys));
            }
            catch (final ConfigurationException e)
            {
                c.put("error", e.getMessage());
            }
            catch (final RuntimeException e)
            {
                c.put("error", e.getClass().getSimpleName() + ": " + e.getMessage());
            }
        }
        final String json = JSON.writeValueAsString(root) + "\n";
        assertThat(GoldenFiles.check(GoldenFiles.root().resolve("vectors").resolve("yaml-trees.json"), json)).isNull();
    }

    private static JsonNode typed(final JsonNode node)
    {
        final ObjectNode out = JSON.createObjectNode();
        if (node.isObject())
        {
            final ObjectNode map = out.putObject("map");
            node.properties().forEach(e -> map.set(e.getKey(), typed(e.getValue())));
        }
        else if (node.isArray())
        {
            final ArrayNode seq = out.putArray("seq");
            node.values().forEach(v -> seq.add(typed(v)));
        }
        else if (node.isNull())
        {
            out.putNull("null");
        }
        else if (node.isBoolean())
        {
            out.put("bool", node.booleanValue());
        }
        else if (node.isIntegralNumber())
        {
            out.put(node.isInt() ? "int" : node.isLong() ? "long" : "bigint", node.asString());
        }
        else if (node.isNumber())
        {
            out.put(node.isDouble() ? "double" : node.isFloat() ? "float" : "decimal", node.asString());
        }
        else if (node.isString())
        {
            out.put("str", node.stringValue());
        }
        else if (node.isBinary())
        {
            out.put("binary", node.asString());
        }
        else
        {
            out.put("other", node.getNodeType() + ": " + node.asString());
        }
        return out;
    }

    /**
     * The same walk {@link YamlSourcePositions} makes, written out for every node.
     */
    private static void positions(final String yaml, final Map<String, String> values, final Map<String, String> keys)
    {
        try (JsonParser parser = YAML.createParser(yaml))
        {
            JsonToken token;
            while ((token = parser.nextToken()) != null)
            {
                if (token == JsonToken.PROPERTY_NAME || token.isScalarValue() || token.isStructStart())
                {
                    final TokenStreamLocation location = parser.currentTokenLocation();
                    final String pointer = parser.streamReadContext().pathAsPointer().toString();
                    (token == JsonToken.PROPERTY_NAME ? keys : values).putIfAbsent(pointer, location.getLineNr() + ":" + location.getColumnNr());
                }
            }
        }
    }
}
