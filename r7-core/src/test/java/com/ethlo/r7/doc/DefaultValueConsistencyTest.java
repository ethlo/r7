package com.ethlo.r7.doc;

import static org.assertj.core.api.Assertions.assertThat;

import java.lang.reflect.Constructor;
import java.lang.reflect.RecordComponent;
import java.time.Duration;
import java.util.ArrayList;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.ServiceLoader;
import java.util.Set;

import org.junit.jupiter.api.Test;

import com.ethlo.r7.spi.GatewayFilterFactory;
import com.ethlo.r7.config.HealthCheckConfig;
import com.ethlo.r7.config.HumanUnits;
import com.ethlo.r7.config.TimeoutConfig;
import com.ethlo.r7.config.UpstreamConfig;
import com.ethlo.r7.config.model.HttpStatus;

/**
 * {@link DefaultValue} is read only by the schema and the editor; the default the gateway uses
 * is whatever the accessor returns for an unset value. This keeps the two from drifting apart:
 * for every config record, an unset component's accessor must return what its annotation
 * claims.
 */
class DefaultValueConsistencyTest
{
    @Test
    void everyDocumentedDefaultIsTheOneTheGatewayUses() throws Exception
    {
        final Set<Class<?>> configs = new LinkedHashSet<>(List.of(UpstreamConfig.class, HealthCheckConfig.class, TimeoutConfig.class));
        ServiceLoader.load(GatewayFilterFactory.class).forEach(factory -> configs.add(factory.configClass()));

        final List<String> mismatches = new ArrayList<>();
        int checked = 0;
        for (final Class<?> config : configs)
        {
            if (!config.isRecord())
            {
                continue;
            }
            final RecordComponent[] components = config.getRecordComponents();
            final Object unset = allUnset(config, components);
            for (final RecordComponent component : components)
            {
                final DefaultValue annotation = component.getAnnotation(DefaultValue.class);
                if (annotation == null)
                {
                    continue;
                }
                checked++;
                final Object actual = component.getAccessor().invoke(unset);
                if (!matches(annotation.value(), actual))
                {
                    mismatches.add(config.getName() + "." + component.getName() + ": @DefaultValue(\"" + annotation.value() + "\") but the accessor returns " + actual);
                }
            }
        }
        assertThat(checked).as("documented defaults found").isGreaterThan(20);
        assertThat(mismatches).isEmpty();
    }

    private static Object allUnset(final Class<?> config, final RecordComponent[] components) throws Exception
    {
        final Class<?>[] types = new Class<?>[components.length];
        final Object[] values = new Object[components.length];
        for (int i = 0; i < components.length; i++)
        {
            types[i] = components[i].getType();
            values[i] = zero(types[i]);
        }
        final Constructor<?> constructor = config.getDeclaredConstructor(types);
        constructor.setAccessible(true);
        return constructor.newInstance(values);
    }

    private static Object zero(final Class<?> type)
    {
        if (!type.isPrimitive())
        {
            return null;
        }
        if (type == boolean.class)
        {
            return false;
        }
        if (type == char.class)
        {
            return (char) 0;
        }
        if (type == long.class)
        {
            return 0L;
        }
        if (type == double.class)
        {
            return 0d;
        }
        if (type == float.class)
        {
            return 0f;
        }
        if (type == byte.class)
        {
            return (byte) 0;
        }
        if (type == short.class)
        {
            return (short) 0;
        }
        return 0;
    }

    private static boolean matches(final String documented, final Object actual)
    {
        if (actual == null)
        {
            return false;
        }
        if ("{}".equals(documented))
        {
            // An empty block: the accessor gives a block that reads like one with nothing set
            return actual.getClass().isRecord() && sameAsUnset(actual);
        }
        if (actual instanceof Duration duration)
        {
            return HumanUnits.parseDuration(documented).equals(duration);
        }
        if (actual instanceof HttpStatus status)
        {
            return documented.equals(String.valueOf(status.code()));
        }
        if (actual instanceof Enum<?> e)
        {
            return e.name().equals(documented);
        }
        if (actual instanceof Boolean)
        {
            return documented.equalsIgnoreCase(actual.toString());
        }
        // Exact: a claim name, a path or a header value is matched as written
        return documented.equals(actual.toString());
    }

    private static boolean sameAsUnset(final Object block)
    {
        try
        {
            final RecordComponent[] components = block.getClass().getRecordComponents();
            final Object unset = allUnset(block.getClass(), components);
            for (final RecordComponent component : components)
            {
                if (!java.util.Objects.equals(component.getAccessor().invoke(block), component.getAccessor().invoke(unset)))
                {
                    return false;
                }
            }
            return true;
        }
        catch (final Exception e)
        {
            throw new IllegalStateException(e);
        }
    }
}
