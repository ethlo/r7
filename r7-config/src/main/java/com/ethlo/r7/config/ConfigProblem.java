package com.ethlo.r7.config;

/**
 * One thing wrong with a configuration file.
 *
 * @param path     where in the file, as an operator reads it: {@code routes.api.filters[0].AddQueryParameter.name},
 *                 routes and groups by their id, every other list by its index; {@code null} for a
 *                 problem with the file as a whole
 * @param position where in the text, when it is known without looking the path up (a YAML syntax
 *                 error has no path, only a position); {@code null} otherwise
 * @param message  what is wrong, in plain words, naming no Java type
 */
public record ConfigProblem(String path, YamlSourcePositions.Position position, String message)
{
    public static ConfigProblem of(final String path, final String message)
    {
        return new ConfigProblem(path == null || path.isBlank() ? null : path, null, message);
    }

    /**
     * @return this problem one level deeper: {@code prefix} put in front of its path
     */
    public ConfigProblem under(final String prefix)
    {
        if (prefix == null || prefix.isBlank())
        {
            return this;
        }
        return new ConfigProblem(this.path == null ? prefix : prefix + "." + this.path, this.position, this.message);
    }
}
