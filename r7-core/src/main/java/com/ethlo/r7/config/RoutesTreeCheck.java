package com.ethlo.r7.config;

import java.util.List;

import com.ethlo.r7.validation.ValidationResult;
import tools.jackson.databind.JsonNode;

/**
 * Checks a routes file's tree before it is bound, for what binding cannot report well:
 * <ul>
 *   <li>an entry of {@code routes} that is neither a route nor a group, or both. Binding would
 *   pick one by the key it finds and then fail on the other with "unknown property";</li>
 *   <li>an explicit {@code null} for {@code upstream}, any of its keys, {@code filters} or
 *   {@code journal}. Written under a group it reads as "none here", but nothing can remove what an
 *   outer level declared, and a record cannot tell {@code null} from a key left out;</li>
 *   <li>an empty entry ({@code -} alone) in {@code routes}, {@code filters} or
 *   {@code upstream.targets}, which binds to {@code null} and would fail later on it, naming no
 *   field.</li>
 * </ul>
 * Paths name entries by their id, as validation does: {@code routes.tenant-a.routes.orders}.
 */
public final class RoutesTreeCheck
{
    private static final List<String> UPSTREAM_KEYS = List.of("strategy", "health_check", "timeouts", "targets", "fallback", "preserve_host");

    private RoutesTreeCheck()
    {
    }

    /**
     * @throws ConfigurationException naming every offending entry and key
     */
    public static void check(final JsonNode root)
    {
        if (root == null || !root.isObject())
        {
            return;
        }
        final ValidationResult result = new ValidationResult();
        checkInheritedKeys(root, result);

        final JsonNode routes = root.get("routes");
        if (routes != null && routes.isArray())
        {
            for (int i = 0; i < routes.size(); i++)
            {
                checkEntry(routes.get(i), result, "routes", i, false);
            }
        }
        result.throwIfInvalid();
    }

    private static void checkEntry(final JsonNode entry, final ValidationResult parent, final String listPath, final int index, final boolean inGroup)
    {
        if (entry != null && entry.isNull())
        {
            parent.addError(listPath + "[" + index + "]", "is empty: write a route with 'id' or a group of routes with 'group', or remove the entry");
            return;
        }
        if (entry == null || !entry.isObject())
        {
            return;
        }
        final String id = text(entry.get("id"));
        final String group = text(entry.get("group"));
        final String name = id != null ? id : group;
        final ValidationResult result = name != null ? parent.nested(listPath).nested(name) : parent.nested(listPath + "[" + index + "]");

        if (entry.has("id") && entry.has("group"))
        {
            result.addError(null, "has both 'id' and 'group': a route is written with 'id', a group of routes with 'group'");
            return;
        }
        if (!entry.has("id") && !entry.has("group"))
        {
            result.addError(null, "needs 'id' for a route, or 'group' for a group of routes");
            return;
        }
        if (entry.has("group") && inGroup)
        {
            result.addError(null, "is a group inside a group; groups nest one level, so a group holds routes only");
            return;
        }
        if (entry.has("id") && entry.has("routes"))
        {
            result.addError("routes", "a route cannot hold routes; write 'group: " + id + "' instead of 'id: " + id + "' for a group of routes");
            return;
        }

        checkInheritedKeys(entry, result);

        final JsonNode routes = entry.get("routes");
        if (entry.has("group") && routes != null && routes.isArray())
        {
            for (int i = 0; i < routes.size(); i++)
            {
                checkEntry(routes.get(i), result, "routes", i, true);
            }
        }
    }

    private static void checkInheritedKeys(final JsonNode level, final ValidationResult result)
    {
        final JsonNode upstream = level.get("upstream");
        if (upstream != null && upstream.isNull())
        {
            result.addError("upstream", "null cannot remove an inherited upstream; leave the key out to inherit it.");
        }
        else if (upstream != null && upstream.isObject())
        {
            checkEntries(upstream.get("targets"), result.nested("upstream"), "targets", "is empty: give the target's url, or remove the entry");
            for (final String key : UPSTREAM_KEYS)
            {
                final JsonNode value = upstream.get(key);
                if (value != null && value.isNull())
                {
                    result.nested("upstream").addError(key, "null cannot remove an inherited " + key + "; leave the key out to inherit it.");
                }
            }
        }
        checkEntries(level.get("filters"), result, "filters", "is empty: name a filter, or remove the entry");
        for (final String key : List.of("filters", "journal"))
        {
            final JsonNode value = level.get(key);
            if (value != null && value.isNull())
            {
                result.addError(key, "null cannot remove inherited " + key + "; leave the key out.");
            }
        }
    }

    private static void checkEntries(final JsonNode list, final ValidationResult result, final String key, final String message)
    {
        if (list == null || !list.isArray())
        {
            return;
        }
        for (int i = 0; i < list.size(); i++)
        {
            if (list.get(i).isNull())
            {
                result.addError(key + "[" + i + "]", message);
            }
        }
    }

    private static String text(final JsonNode node)
    {
        return node != null && node.isString() ? node.asString() : null;
    }
}
