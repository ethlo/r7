package com.ethlo.r7.config;

import java.util.HashMap;
import java.util.Map;
import java.util.Optional;

import tools.jackson.core.JsonParser;
import tools.jackson.core.JsonPointer;
import tools.jackson.core.JsonToken;
import tools.jackson.core.TokenStreamLocation;
import tools.jackson.databind.ObjectMapper;

/**
 * Where each node of a YAML document was written, by its {@link JsonPointer}. A bound config
 * tree has no locations left, so a check that runs on it looks its findings up here to tell the
 * operator which line to edit.
 * <p>
 * The index is built on the first lookup, from the raw text: a document that produces no
 * findings is never parsed a second time.
 */
public final class YamlSourcePositions
{
    public record Position(int line, int column)
    {
    }

    private final ObjectMapper mapper;
    private final String yaml;
    private Map<String, Position> index;
    private Map<String, Position> keys;

    public YamlSourcePositions(final ObjectMapper mapper, final String yaml)
    {
        this.mapper = mapper;
        this.yaml = yaml;
    }

    /**
     * @return the position of the node at {@code pointer}, or empty when there is none (the
     * text no longer parses)
     */
    public Optional<Position> of(final JsonPointer pointer)
    {
        if (this.index == null)
        {
            this.index = buildIndex();
        }
        return Optional.ofNullable(this.index.get(pointer.toString()));
    }

    /**
     * @return where the node at {@code pointer} was written as an operator would look for it: the
     * key, for a member of a mapping; the node itself, for an entry of a list or the root
     */
    public Optional<Position> keyOf(final JsonPointer pointer)
    {
        if (this.index == null)
        {
            this.index = buildIndex();
        }
        final Position key = this.keys.get(pointer.toString());
        return key != null ? Optional.of(key) : Optional.ofNullable(this.index.get(pointer.toString()));
    }

    private Map<String, Position> buildIndex()
    {
        final Map<String, Position> positions = new HashMap<>();
        this.keys = new HashMap<>();
        try (JsonParser parser = this.mapper.createParser(this.yaml))
        {
            JsonToken token;
            while ((token = parser.nextToken()) != null)
            {
                if (token == JsonToken.PROPERTY_NAME || token.isScalarValue() || token.isStructStart())
                {
                    final TokenStreamLocation location = parser.currentTokenLocation();
                    final String pointer = parser.streamReadContext().pathAsPointer().toString();
                    final Position position = new Position(location.getLineNr(), location.getColumnNr());
                    (token == JsonToken.PROPERTY_NAME ? this.keys : positions).putIfAbsent(pointer, position);
                }
            }
        }
        catch (final RuntimeException e)
        {
            // Positions are a courtesy on a finding, never a reason to fail: the same text
            // already parsed once to produce the tree being checked.
            return positions;
        }
        return positions;
    }
}
