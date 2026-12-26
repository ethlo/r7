package com.ethlo.r7.config;

import java.time.Duration;
import java.util.regex.Matcher;
import java.util.regex.Pattern;

import com.ethlo.r7.config.model.DataSize;

/**
 * The single, canonical implementation of r7's human-readable duration/data-size grammar
 * ({@code 10ms, 5s, 2m, 1h, 3d} / {@code 1024, 8kb, 200mb, 1gb}), used by {@code
 * YamlConfigSupport}'s Jackson deserializers for every r7 YAML config file - the gateway's
 * {@code routes.yaml}/{@code server.yaml} and each tailer's {@code <name>-tailer.yaml} alike -
 * so all of them share one unit system and a bug fixed here is fixed everywhere at once.
 */
public final class HumanUnits
{
    private static final Pattern DURATION_PATTERN = Pattern.compile("^(\\d+)(ms|s|m|h|d)$");
    private static final Pattern DATA_SIZE_PATTERN = Pattern.compile("^(\\d+)(b|kb|mb|gb)?$", Pattern.CASE_INSENSITIVE);

    private HumanUnits()
    {
    }

    /**
     * @param text a duration such as {@code 10ms}, {@code 5s}, {@code 2m}, {@code 1h} or
     *             {@code 3d}; the unit is required - unlike an unbounded switch on an optional
     *             unit, a required unit can never resolve to a {@code null} switch selector.
     */
    public static Duration parseDuration(final String text)
    {
        final String trimmed = text.trim().toLowerCase();
        final Matcher matcher = DURATION_PATTERN.matcher(trimmed);
        if (!matcher.matches())
        {
            throw new ConfigurationException("'" + text + "' is not a duration; write it as 10ms, 5s, 2m, 1h or 3d");
        }

        final long amount = Long.parseLong(matcher.group(1));
        return switch (matcher.group(2))
        {
            case "ms" -> Duration.ofMillis(amount);
            case "s" -> Duration.ofSeconds(amount);
            case "m" -> Duration.ofMinutes(amount);
            case "h" -> Duration.ofHours(amount);
            case "d" -> Duration.ofDays(amount);
            default -> throw new ConfigurationException("Unknown duration unit in '" + text + "'");
        };
    }

    /**
     * @param text a data size such as {@code 1024}, {@code 8kb}, {@code 200mb} or {@code 1gb};
     *             a bare number is bytes
     */
    public static DataSize parseDataSize(final String text)
    {
        final String trimmed = text.trim();
        final Matcher matcher = DATA_SIZE_PATTERN.matcher(trimmed);
        if (!matcher.matches())
        {
            throw new ConfigurationException("'" + text + "' is not a size; write it as 1024, 8kb, 200mb or 1gb");
        }

        final String unit = matcher.group(2) != null ? matcher.group(2).toLowerCase() : "b";
        try
        {
            final long amount = Long.parseLong(matcher.group(1));
            return switch (unit)
            {
                case "b" -> DataSize.ofBytes(amount);
                case "kb" -> DataSize.ofKilobytes(amount);
                case "mb" -> DataSize.ofMegabytes(amount);
                case "gb" -> DataSize.ofGigabytes(amount);
                default -> throw new ConfigurationException("Unknown data size unit in '" + text + "'");
            };
        }
        catch (final ArithmeticException | NumberFormatException e)
        {
            throw new ConfigurationException("'" + text + "' is too large a size");
        }
    }

    /**
     * @return {@code duration} as a config file writes it, in the largest unit that holds it
     * exactly: {@code 30s}, {@code 1500ms}, {@code 2m}
     */
    public static String format(final Duration duration)
    {
        if (duration.isNegative() || duration.getNano() % 1_000_000 != 0)
        {
            return duration.toNanos() + "ns";
        }
        final long millis = duration.toMillis();
        if (millis != 0)
        {
            if (millis % 86_400_000L == 0)
            {
                return millis / 86_400_000L + "d";
            }
            if (millis % 3_600_000L == 0)
            {
                return millis / 3_600_000L + "h";
            }
            if (millis % 60_000L == 0)
            {
                return millis / 60_000L + "m";
            }
            if (millis % 1000L == 0)
            {
                return millis / 1000L + "s";
            }
        }
        return millis + "ms";
    }

    /**
     * @return {@code size} as a config file writes it, in the largest unit that holds it exactly:
     * {@code 8kb}, {@code 2mb}, {@code 1500b}
     */
    public static String format(final DataSize size)
    {
        final long bytes = size.bytes();
        if (bytes != 0)
        {
            if (bytes % (1L << 30) == 0)
            {
                return bytes / (1L << 30) + "gb";
            }
            if (bytes % (1L << 20) == 0)
            {
                return bytes / (1L << 20) + "mb";
            }
            if (bytes % 1024 == 0)
            {
                return bytes / 1024 + "kb";
            }
        }
        return bytes + "b";
    }
}
