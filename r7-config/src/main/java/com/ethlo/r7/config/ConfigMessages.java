package com.ethlo.r7.config;

import java.math.BigDecimal;

import java.time.Duration;
import java.util.Collection;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.Optional;

import com.ethlo.r7.config.model.DataSize;
import com.fasterxml.jackson.annotation.JsonProperty;
import tools.jackson.core.JacksonException;
import tools.jackson.core.JsonPointer;
import tools.jackson.databind.DatabindException;
import tools.jackson.databind.JsonNode;
import tools.jackson.databind.exc.MismatchedInputException;
import tools.jackson.databind.exc.UnrecognizedPropertyException;

/**
 * Turns what Jackson reports about a config file into {@link ConfigProblem}s worded for the
 * operator: YAML shapes (true or false, a number, text, a list, a mapping) and r7's own terms,
 * never a Java type or exception name.
 */
public final class ConfigMessages
{
    private ConfigMessages()
    {
    }

    /**
     * @param e       what binding {@code node} failed with
     * @param node    the tree that was being bound, to describe the value that did not fit
     * @param base    the pointer of {@code node} in its file
     * @param source  the file's tree, to name the path as an operator reads it; may be
     *                {@code null}, when the path is spelled from Jackson's references alone
     * @param prefix  the operator's path of {@code node}, put in front of the path when there is no
     *                {@code source}; may be {@code null}
     */
    public static ConfigProblem problemOf(final DatabindException e, final JsonNode node, final JsonPointer base, final ConfigSource source, final String prefix)
    {
        final JsonPointer relative = unwrapped(node, pointerOf(e.getPath()));
        final String path;
        if (source != null)
        {
            path = source.pathOf(base.append(relative));
        }
        else
        {
            path = join(prefix, node != null ? new ConfigSource(node, null).pathOf(relative) : YamlConfigSupport.formatPath(e.getPath()));
        }
        return ConfigProblem.of(path, messageOf(e, node == null ? null : node.at(relative)));
    }

    /**
     * @return {@code pointer} into {@code node} without the {@code [0]} that Jackson adds when it
     * reads a lone value as a one-entry list (ACCEPT_SINGLE_VALUE_AS_ARRAY): that entry is not
     * in the file, the value itself is
     */
    static JsonPointer unwrapped(final JsonNode node, final JsonPointer pointer)
    {
        JsonPointer result = JsonPointer.empty();
        JsonNode current = node;
        JsonPointer rest = pointer;
        while (rest != null && !rest.matches())
        {
            final String property = rest.getMatchingProperty();
            final int index = rest.getMatchingIndex();
            if (current != null && current.isArray() && index >= 0)
            {
                result = result.appendIndex(index);
                current = current.get(index);
            }
            else if (current != null && index == 0 && !current.isArray() && !current.has(property))
            {
                // The implicit entry: stay on the value
            }
            else
            {
                result = result.appendProperty(property);
                current = current == null ? null : current.get(property);
            }
            rest = rest.tail();
        }
        return result;
    }

    /**
     * As {@link #problemOf(DatabindException, JsonNode, JsonPointer, ConfigSource, String)}, for a
     * value bound on its own (a filter's or predicate's arguments), whose operator path is
     * {@code prefix}.
     */
    public static ConfigProblem problemOf(final DatabindException e, final JsonNode node, final String prefix)
    {
        return problemOf(e, node, JsonPointer.empty(), null, prefix);
    }

    static String messageOf(final DatabindException e, final JsonNode value)
    {
        if (e instanceof UnrecognizedPropertyException unknown)
        {
            return unknownOption(unknown.getPropertyName(), unknown.getKnownPropertyIds());
        }
        final Throwable cause = e.getCause();
        if (cause instanceof ConfigurationException configurationException)
        {
            return configurationException.problems().getFirst().message();
        }
        if (e instanceof MismatchedInputException mismatch && mismatch.getTargetType() != null)
        {
            return "expected " + expected(mismatch.getTargetType()) + ", got " + describe(value);
        }
        final String original = e.getOriginalMessage();
        return original == null ? "cannot be read" : original;
    }

    /**
     * @return the message for a key that is not an option where it was written, with the
     * closest option when one is near, otherwise every option there is
     */
    public static String unknownOption(final String name, final Collection<Object> known)
    {
        final List<String> options = known == null ? List.of() : known.stream().map(String::valueOf).sorted().toList();
        final String closest = closest(name, options);
        if (closest != null)
        {
            return "unknown option '" + name + "'; did you mean '" + closest + "'?";
        }
        if (options.isEmpty())
        {
            return "unknown option '" + name + "'; there are no options here";
        }
        return "unknown option '" + name + "'; the options here are " + String.join(", ", options);
    }

    /**
     * @return the candidate within edit distance 2 of {@code name} (case ignored), the nearest
     * one, or {@code null} when none is that close
     */
    public static String closest(final String name, final List<String> candidates)
    {
        String best = null;
        int bestDistance = Integer.MAX_VALUE;
        for (final String candidate : candidates)
        {
            final int distance = distance(name.toLowerCase(Locale.ROOT), candidate.toLowerCase(Locale.ROOT));
            if (distance < bestDistance)
            {
                bestDistance = distance;
                best = candidate;
            }
        }
        return bestDistance <= 2 ? best : null;
    }

    private static int distance(final String a, final String b)
    {
        final int[] previous = new int[b.length() + 1];
        final int[] current = new int[b.length() + 1];
        for (int j = 0; j <= b.length(); j++)
        {
            previous[j] = j;
        }
        for (int i = 1; i <= a.length(); i++)
        {
            current[0] = i;
            for (int j = 1; j <= b.length(); j++)
            {
                final int cost = a.charAt(i - 1) == b.charAt(j - 1) ? 0 : 1;
                current[j] = Math.min(Math.min(current[j - 1] + 1, previous[j] + 1), previous[j - 1] + cost);
            }
            System.arraycopy(current, 0, previous, 0, current.length);
        }
        return previous[b.length()];
    }

    /**
     * @return {@code constant} as a file must write it: its {@code @JsonProperty} name, or its own
     * name, case and all
     */
    private static String writtenName(final Enum<?> constant)
    {
        try
        {
            final JsonProperty property = constant.getDeclaringClass().getField(constant.name()).getAnnotation(JsonProperty.class);
            return property != null && !property.value().isEmpty() ? property.value() : constant.name();
        }
        catch (final NoSuchFieldException e)
        {
            return constant.name();
        }
    }

    /**
     * @return what a value of {@code type} is written as in YAML
     */
    static String expected(final Class<?> raw)
    {
        if (raw == Boolean.class || raw == boolean.class)
        {
            return "true or false";
        }
        if (raw == Integer.class || raw == int.class || raw == Long.class || raw == long.class || raw == Short.class || raw == short.class)
        {
            return "a whole number";
        }
        if (Number.class.isAssignableFrom(raw) || raw == double.class || raw == float.class)
        {
            return "a number";
        }
        if (raw == String.class || CharSequence.class.isAssignableFrom(raw) || raw == java.nio.file.Path.class)
        {
            return "text";
        }
        if (raw == Duration.class)
        {
            return "a duration such as 5s";
        }
        if (raw == DataSize.class)
        {
            return "a size such as 8kb";
        }
        if (raw.isEnum())
        {
            return "one of " + String.join(", ", java.util.Arrays.stream(raw.getEnumConstants()).map(c -> writtenName((Enum<?>) c)).toList());
        }
        if (Collection.class.isAssignableFrom(raw) || raw.isArray())
        {
            return "a list";
        }
        if (raw.getSimpleName().equals("HttpStatus"))
        {
            return "an HTTP status code";
        }
        return "a mapping";
    }

    /**
     * @return what {@code value} is, in the words {@link #expected} uses
     */
    public static String describe(final JsonNode value)
    {
        if (value == null || value.isMissingNode())
        {
            return "nothing";
        }
        if (value.isNull())
        {
            return "null";
        }
        if (value.isArray())
        {
            return "a list";
        }
        if (value.isObject())
        {
            return "a mapping";
        }
        if (value.isBoolean())
        {
            return value.asString();
        }
        if (value.isNumber())
        {
            return "the number " + value.asString();
        }
        return "'" + value.asString() + "'";
    }

    /**
     * @return what {@code value}, a value of a mapping read from YAML, is, in the words
     * {@link #describe(JsonNode)} uses: a list is "a list", never its {@code toString()}
     */
    public static String describe(final Object value)
    {
        return switch (value)
        {
            case null -> "null";
            case JsonNode node -> describe(node);
            case List<?> ignored -> "a list";
            case Map<?, ?> ignored -> "a mapping";
            case Boolean b -> b.toString();
            case Number n -> "the number " + n;
            default -> "'" + value + "'";
        };
    }

    /**
     * @return {@code value} as a config file writes it: {@code 1} and {@code 0.0000001}, never
     * Java's {@code 1.0} and {@code 1.0E-7}
     */
    public static String plainNumber(final double value)
    {
        // NaN and the infinities have no decimal form; no config file writes them
        return Double.isFinite(value) ? BigDecimal.valueOf(value).stripTrailingZeros().toPlainString() : Double.toString(value);
    }

    /**
     * @return {@code message} as the rest of a line after a path: its first word lower-case when
     * it is an ordinary capitalised word ({@code Unknown}, {@code A}), left as it is when it is a
     * name or an acronym ({@code RewritePath}, {@code HTTP})
     */
    public static String sentence(final String message)
    {
        if (message == null || message.isEmpty())
        {
            return message;
        }
        int end = 0;
        while (end < message.length() && (Character.isLetterOrDigit(message.charAt(end)) || message.charAt(end) == '_'))
        {
            end++;
        }
        if (end == 0 || !Character.isUpperCase(message.charAt(0)))
        {
            return message;
        }
        for (int i = 1; i < end; i++)
        {
            if (!Character.isLowerCase(message.charAt(i)))
            {
                return message;
            }
        }
        return Character.toLowerCase(message.charAt(0)) + message.substring(1);
    }

    private static JsonPointer pointerOf(final List<JacksonException.Reference> path)
    {
        JsonPointer pointer = JsonPointer.empty();
        for (final JacksonException.Reference ref : path)
        {
            if (ref.getPropertyName() != null)
            {
                pointer = pointer.appendProperty(ref.getPropertyName());
            }
            else if (ref.getIndex() >= 0)
            {
                pointer = pointer.appendIndex(ref.getIndex());
            }
        }
        return pointer;
    }

    private static String join(final String prefix, final String path)
    {
        if (prefix == null || prefix.isBlank())
        {
            return path;
        }
        return path.isEmpty() ? prefix : (path.startsWith("[") ? prefix + path : prefix + "." + path);
    }

    /**
     * @return {@code value} as a config file writes it, for a message that quotes a configured
     * value back: {@code 30s} rather than {@code PT30S}, {@code 8kb} rather than {@code DataSize[bytes=8192]}
     */
    public static String quote(final Object value)
    {
        return switch (value)
        {
            case null -> "nothing";
            case Duration duration -> HumanUnits.format(duration);
            case DataSize size -> HumanUnits.format(size);
            case Map<?, ?> map -> map.toString();
            case Optional<?> optional -> optional.map(ConfigMessages::quote).orElse("nothing");
            default -> String.valueOf(value);
        };
    }
}
