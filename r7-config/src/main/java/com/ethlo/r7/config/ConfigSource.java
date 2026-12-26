package com.ethlo.r7.config;

import java.util.ArrayList;
import java.util.List;
import java.util.Optional;

import tools.jackson.core.JsonPointer;
import tools.jackson.databind.JsonNode;

/**
 * A configuration file's tree and where each of its nodes was written, so that a problem named
 * by its path ({@code routes.api.filters[0].AddQueryParameter.name}) can be shown at its line.
 * <p>
 * Paths name routes and groups by their id, as an operator reads them, so looking one up walks
 * the tree: in a {@code routes} list a segment is matched against each entry's {@code id} or
 * {@code group}, joining segments when an id itself holds a dot.
 */
public final class ConfigSource
{
    private final JsonNode root;
    private final YamlSourcePositions positions;

    public ConfigSource(final JsonNode root, final YamlSourcePositions positions)
    {
        this.root = root;
        this.positions = positions;
    }

    /**
     * @return where the node at {@code path} was written: for a member of a mapping its key, for
     * an entry of a list the entry. A path that goes past what the file holds (a required key
     * left out) gives the position of the deepest node that is there.
     */
    public Optional<YamlSourcePositions.Position> position(final String path)
    {
        if (this.root == null)
        {
            return Optional.empty();
        }
        return this.positions.keyOf(this.pointerOf(path));
    }

    /**
     * @return the pointer of the deepest node in the tree that {@code path} reaches
     */
    JsonPointer pointerOf(final String path)
    {
        final List<String> segments = segments(path);
        JsonNode node = this.root;
        JsonPointer pointer = JsonPointer.empty();
        int i = 0;
        while (i < segments.size() && node != null)
        {
            final String segment = segments.get(i);
            if (segment.startsWith("[") && node.isArray())
            {
                final int index = Integer.parseInt(segment.substring(1, segment.length() - 1));
                if (index >= node.size())
                {
                    break;
                }
                node = node.get(index);
                pointer = pointer.appendIndex(index);
                i++;
            }
            else if (node.isArray())
            {
                final int consumed = this.matchEntry(node, segments, i);
                if (consumed == 0)
                {
                    break;
                }
                final int index = this.entryIndex(node, joined(segments, i, consumed));
                node = node.get(index);
                pointer = pointer.appendIndex(index);
                i += consumed;
            }
            else if (node.isObject() && node.has(segment))
            {
                node = node.get(segment);
                pointer = pointer.appendProperty(segment);
                i++;
            }
            else
            {
                break;
            }
        }
        return pointer;
    }

    /**
     * @return how many segments, from {@code from}, spell the id or group of an entry of
     * {@code list}: the longest such run, or 0 when none does
     */
    private int matchEntry(final JsonNode list, final List<String> segments, final int from)
    {
        for (int count = segments.size() - from; count >= 1; count--)
        {
            if (this.entryIndex(list, joined(segments, from, count)) >= 0)
            {
                return count;
            }
        }
        return 0;
    }

    private int entryIndex(final JsonNode list, final String name)
    {
        for (int index = 0; index < list.size(); index++)
        {
            final JsonNode entry = list.get(index);
            if (entry.isObject() && (name.equals(text(entry, "id")) || name.equals(text(entry, "group"))))
            {
                return index;
            }
        }
        return -1;
    }

    private static String text(final JsonNode entry, final String key)
    {
        final JsonNode value = entry.get(key);
        return value != null && value.isValueNode() ? value.asString() : null;
    }

    private static String joined(final List<String> segments, final int from, final int count)
    {
        return String.join(".", segments.subList(from, from + count));
    }

    /**
     * Splits {@code a.b[0].c} into {@code a}, {@code b}, {@code [0]}, {@code c}, and
     * {@code a[key]} into {@code a}, {@code key}.
     */
    static List<String> segments(final String path)
    {
        final List<String> segments = new ArrayList<>();
        final StringBuilder current = new StringBuilder();
        for (int i = 0; i < path.length(); i++)
        {
            final char c = path.charAt(i);
            if (c == '.')
            {
                flush(segments, current);
            }
            else if (c == '[')
            {
                final int end = path.indexOf(']', i);
                if (end > i + 1 && path.substring(i + 1, end).chars().allMatch(Character::isDigit))
                {
                    flush(segments, current);
                    segments.add(path.substring(i, end + 1));
                    i = end;
                }
                else if (end > i + 1)
                {
                    // A key of a mapping, as validators name one: forward_claims_as_headers[sub]
                    flush(segments, current);
                    segments.add(path.substring(i + 1, end));
                    i = end;
                }
                else
                {
                    current.append(c);
                }
            }
            else
            {
                current.append(c);
            }
        }
        flush(segments, current);
        return segments;
    }

    private static void flush(final List<String> segments, final StringBuilder current)
    {
        if (!current.isEmpty())
        {
            segments.add(current.toString());
            current.setLength(0);
        }
    }

    /**
     * @return {@code pointer} as a path an operator reads, the inverse of the lookup above: an
     * entry of a {@code routes} list by its id or group, every other entry by its index
     */
    public String pathOf(final JsonPointer pointer)
    {
        final StringBuilder sb = new StringBuilder();
        JsonNode node = this.root;
        JsonPointer rest = pointer;
        String parentKey = null;
        while (rest != null && !rest.matches())
        {
            final String property = rest.getMatchingProperty();
            final int index = rest.getMatchingIndex();
            if (node != null && node.isArray() && index >= 0)
            {
                final JsonNode entry = node.get(index);
                final String name = "routes".equals(parentKey) && entry != null
                        ? Optional.ofNullable(text(entry, "id")).orElse(text(entry, "group"))
                        : null;
                if (name != null)
                {
                    sb.append('.').append(name);
                }
                else
                {
                    sb.append('[').append(index).append(']');
                }
                node = entry;
                parentKey = null;
            }
            else
            {
                if (!sb.isEmpty())
                {
                    sb.append('.');
                }
                sb.append(property);
                node = node == null ? null : node.get(property);
                parentKey = property;
            }
            rest = rest.tail();
        }
        return sb.length() > 0 && sb.charAt(0) == '.' ? sb.substring(1) : sb.toString();
    }
}
