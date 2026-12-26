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
        return this.resolve(this.root, JsonPointer.empty(), segments(path), 0).pointer();
    }

    /**
     * How far a path reached: the pointer of the deepest node, and how many segments that took.
     */
    private record Reach(JsonPointer pointer, int consumed)
    {
    }

    private Reach resolve(final JsonNode start, final JsonPointer from, final List<Segment> segments, final int first)
    {
        JsonNode node = start;
        JsonPointer pointer = from;
        int i = first;
        while (i < segments.size() && node != null)
        {
            final Segment segment = segments.get(i);
            if (segment.kind() == Segment.Kind.INDEX && node.isArray())
            {
                // Bounded: a path is from an error, and looking it up must not fail in turn
                final int index = segment.text().length() > 9 ? Integer.MAX_VALUE : Integer.parseInt(segment.text());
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
                // An entry by its id or group, which may hold dots or brackets of its own. Of the
                // ids that spell the next segments (routes api and api.filters both start
                // api.filters[0]...), the one the rest of the path goes deepest from is meant.
                Reach best = null;
                for (int count = segments.size() - i; count >= 1; count--)
                {
                    final int index = this.entryIndex(node, joined(segments, i, count));
                    if (index >= 0)
                    {
                        final Reach reach = this.resolve(node.get(index), pointer.appendIndex(index), segments, i + count);
                        if (best == null || reach.consumed() > best.consumed())
                        {
                            best = reach;
                        }
                    }
                }
                return best != null ? best : new Reach(pointer, i);
            }
            else if (node.isObject() && node.has(segment.text()))
            {
                node = node.get(segment.text());
                pointer = pointer.appendProperty(segment.text());
                i++;
            }
            else
            {
                break;
            }
        }
        return new Reach(pointer, i);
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

    /**
     * @return the segments from {@code from} as the path spelled them, to compare with an id
     */
    private static String joined(final List<Segment> segments, final int from, final int count)
    {
        final StringBuilder sb = new StringBuilder();
        for (int i = from; i < from + count; i++)
        {
            final Segment segment = segments.get(i);
            if (i > from && segment.kind() == Segment.Kind.NAME)
            {
                sb.append('.');
            }
            sb.append(segment.raw());
        }
        return sb.toString();
    }

    /**
     * One step of a path: a name after a dot, a list index in brackets, or a mapping key in
     * brackets (one that holds a dot, or as validators name one: {@code forward_claims_as_headers[sub]}).
     */
    record Segment(String text, Kind kind)
    {
        enum Kind
        {
            NAME, INDEX, KEY
        }

        String raw()
        {
            return this.kind == Kind.NAME ? this.text : "[" + this.text + "]";
        }
    }

    /**
     * Splits {@code a.b[0].c[key]} into {@code a}, {@code b}, {@code [0]}, {@code c},
     * {@code [key]}.
     */
    static List<Segment> segments(final String path)
    {
        final List<Segment> segments = new ArrayList<>();
        final StringBuilder current = new StringBuilder();
        for (int i = 0; i < path.length(); i++)
        {
            final char c = path.charAt(i);
            // After a dot, a bracket starts a name, not an index or a key: a route id "[0]"
            final boolean startsName = i > 0 && path.charAt(i - 1) == '.';
            final int end = c == '[' && !startsName ? path.indexOf(']', i) : -1;
            if (c == '.')
            {
                flush(segments, current);
            }
            else if (end > i + 1)
            {
                flush(segments, current);
                final String inside = path.substring(i + 1, end);
                segments.add(new Segment(inside, inside.chars().allMatch(Character::isDigit) ? Segment.Kind.INDEX : Segment.Kind.KEY));
                i = end;
            }
            else
            {
                current.append(c);
            }
        }
        flush(segments, current);
        return segments;
    }

    private static void flush(final List<Segment> segments, final StringBuilder current)
    {
        if (!current.isEmpty())
        {
            segments.add(new Segment(current.toString(), Segment.Kind.NAME));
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
                if (property.indexOf('.') >= 0 || property.indexOf('[') >= 0)
                {
                    // A key that a dot would split: tenant.role in forward_claims_as_headers
                    sb.append('[').append(property).append(']');
                }
                else
                {
                    if (!sb.isEmpty())
                    {
                        sb.append('.');
                    }
                    sb.append(property);
                }
                node = node == null ? null : node.get(property);
                parentKey = property;
            }
            rest = rest.tail();
        }
        return sb.length() > 0 && sb.charAt(0) == '.' ? sb.substring(1) : sb.toString();
    }
}
