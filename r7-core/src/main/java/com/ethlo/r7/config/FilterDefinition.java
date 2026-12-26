package com.ethlo.r7.config;

import java.util.Collections;
import java.util.List;
import java.util.Map;
import java.util.stream.Collectors;

import com.fasterxml.jackson.annotation.JsonCreator;

/**
 * An entry of a {@code filters} list: a filter's name alone ({@code - CorrelationIdHeader}), or a
 * mapping of one filter's name to its settings ({@code - AddRequestHeader: {name: ..., value: ...}}).
 */
public record FilterDefinition(String name, Object args)
{
    private static final String EXPECTED = "expected a filter name, or a mapping of one filter name to its settings";

    @JsonCreator
    public static FilterDefinition create(Object raw)
    {
        if (raw instanceof String name)
        {
            return new FilterDefinition(name, Collections.emptyMap());
        }
        else if (raw instanceof Map<?, ?> map)
        {
            if (map.isEmpty())
            {
                throw new ConfigurationException(EXPECTED + ", got an empty mapping");
            }
            // A second key in one entry was a second filter, dropped without a word: an entry
            // indented one step too far reads as part of the one above it
            if (map.size() > 1)
            {
                throw new ConfigurationException("names " + map.size() + " filters in one entry ("
                        + map.keySet().stream().map(String::valueOf).collect(Collectors.joining(", "))
                        + "); write each filter as a list entry of its own");
            }
            final Map.Entry<?, ?> entry = map.entrySet().iterator().next();
            final String filterName = String.valueOf(entry.getKey());
            // If the user typed "- CorrelationIdHeader:" (with a trailing colon but no args),
            // Jackson sets the value to null. We coerce that to an empty map.
            final Object filterArgs = entry.getValue() == null ? Collections.emptyMap() : entry.getValue();
            return new FilterDefinition(filterName, filterArgs);
        }
        throw new ConfigurationException(EXPECTED + ", got " + describe(raw));
    }

    /**
     * @return {@code value} as {@link ConfigMessages} describes a value that has the wrong shape
     */
    private static String describe(final Object value)
    {
        return switch (value)
        {
            case null -> "null";
            case List<?> ignored -> "a list";
            case Boolean bool -> bool.toString();
            case Number number -> "the number " + number;
            default -> "'" + value + "'";
        };
    }
}
