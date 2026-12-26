package com.ethlo.r7.config;

import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Comparator;
import java.util.List;
import java.util.Optional;

/**
 * A configuration that cannot be used, with every problem found in it.
 * <p>
 * Each problem prints on a line of its own, in the form compilers use, so that an editor or a
 * terminal can jump to it:
 * <pre>
 * routes.yaml:13:9: routes.api.filters[0].AddCorrelationId.trust_incoming: expected true or false, got a list
 * routes.yaml: 1 error
 * </pre>
 * The file and the position are there once the exception knows which file it came from (see
 * {@link #in}); before that, a line is the path and the message.
 */
public class ConfigurationException extends RuntimeException
{
    private final transient List<ConfigProblem> problems;
    private final transient Path file;
    private final transient ConfigSource source;

    public ConfigurationException(final String message)
    {
        this(List.of(ConfigProblem.of(null, message)), null, null);
    }

    public ConfigurationException(final String path, final String message)
    {
        this(List.of(ConfigProblem.of(path, message)), null, null);
    }

    public ConfigurationException(final List<ConfigProblem> problems)
    {
        this(problems, null, null);
    }

    private ConfigurationException(final List<ConfigProblem> problems, final Path file, final ConfigSource source)
    {
        super();
        if (problems.isEmpty())
        {
            throw new IllegalArgumentException("A configuration exception needs at least one problem");
        }
        this.problems = List.copyOf(problems);
        this.file = file;
        this.source = source;
    }

    public List<ConfigProblem> problems()
    {
        return this.problems;
    }

    public Optional<Path> file()
    {
        return Optional.ofNullable(this.file);
    }

    /**
     * @return the same problems, known to be in {@code file}, with positions looked up in
     * {@code source} (which may be {@code null} when the text is not at hand). An exception that
     * already names a file keeps it: the innermost file is the one the problems are in.
     */
    public ConfigurationException in(final Path file, final ConfigSource source)
    {
        if (this.file != null)
        {
            return this;
        }
        return new ConfigurationException(this.problems, file, source);
    }

    /**
     * @return the same problems, each one level deeper (see {@link ConfigProblem#under})
     */
    public ConfigurationException under(final String prefix)
    {
        return new ConfigurationException(this.problems.stream().map(p -> p.under(prefix)).toList(), this.file, this.source);
    }

    @Override
    public String getMessage()
    {
        return String.join("\n", this.lines());
    }

    /**
     * @return one line per problem, ordered by where they are in the file, then a line counting
     * them when the file is known
     */
    public List<String> lines()
    {
        final List<Located> located = new ArrayList<>(this.problems.size());
        for (final ConfigProblem problem : this.problems)
        {
            located.add(new Located(problem, this.positionOf(problem)));
        }
        located.sort(Comparator.comparingInt(Located::line).thenComparingInt(Located::column));

        final List<String> lines = new ArrayList<>(located.size() + 1);
        for (final Located l : located)
        {
            lines.add(l.format(this.file));
        }
        if (this.file != null)
        {
            lines.add(this.file + ": " + this.problems.size() + (this.problems.size() == 1 ? " error" : " errors"));
        }
        return lines;
    }

    private YamlSourcePositions.Position positionOf(final ConfigProblem problem)
    {
        if (problem.position() != null)
        {
            return problem.position();
        }
        if (this.source == null || problem.path() == null)
        {
            return null;
        }
        return this.source.position(problem.path()).orElse(null);
    }

    private record Located(ConfigProblem problem, YamlSourcePositions.Position position)
    {
        int line()
        {
            return this.position == null ? 0 : this.position.line();
        }

        int column()
        {
            return this.position == null ? 0 : this.position.column();
        }

        String format(final Path file)
        {
            final StringBuilder sb = new StringBuilder();
            if (file != null)
            {
                sb.append(file);
                if (this.position != null)
                {
                    sb.append(':').append(this.position.line()).append(':').append(this.position.column());
                }
                sb.append(": ");
            }
            if (this.problem.path() != null)
            {
                sb.append(this.problem.path()).append(": ");
            }
            // After a file or a path the message continues the line; on its own it is a sentence.
            sb.append(file != null || this.problem.path() != null ? ConfigMessages.sentence(this.problem.message()) : this.problem.message());
            // One problem, one line: a value quoted in the message (a block scalar) can hold
            // line breaks, which would leave its continuation without a file or a path.
            return sb.toString().replace("\r", "\\r").replace("\n", "\\n");
        }
    }
}
