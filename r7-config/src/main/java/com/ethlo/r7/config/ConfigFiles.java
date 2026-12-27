package com.ethlo.r7.config;

import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;

/**
 * Where a process finds a settings file it can also run without.
 */
public final class ConfigFiles
{
    private ConfigFiles()
    {
    }

    /**
     * {@code defaultFile} in the working directory when nothing names a file, and it may be absent.
     * A file that is named, by {@code source}, must exist: falling back to the defaults when an
     * operator mistyped the path would quietly drop their settings.
     *
     * @param configured the path as configured, or null when nothing names one
     * @param source     what named it, for the error
     * @param defaults   the settings without the file, for the error
     */
    public static Path optional(final String configured, final String source, final String defaultFile, final String defaults)
    {
        if (configured == null || configured.isBlank())
        {
            return Paths.get(defaultFile);
        }
        final Path path = Paths.get(configured.strip());
        if (!Files.isRegularFile(path))
        {
            throw new ConfigurationException(source + " names " + path.toAbsolutePath() + ", which is not a file. "
                    + "Create it, or leave " + source + " unset to run on " + defaults + ".");
        }
        return path;
    }
}
