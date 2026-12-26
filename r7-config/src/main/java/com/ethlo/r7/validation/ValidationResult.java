package com.ethlo.r7.validation;

import java.util.ArrayList;
import java.util.List;

import com.ethlo.r7.config.ConfigProblem;
import com.ethlo.r7.config.ConfigurationException;

public final class ValidationResult
{
    private final List<ConfigProblem> errors;
    private final String pathPrefix;

    // Root constructor used at the start of validation
    public ValidationResult()
    {
        this.errors = new ArrayList<>();
        this.pathPrefix = "";
    }

    // Private constructor for nested contexts.
    // Crucially, it shares the exact same ArrayList reference.
    private ValidationResult(final List<ConfigProblem> errors, final String pathPrefix)
    {
        this.errors = errors;
        this.pathPrefix = pathPrefix;
    }

    /**
     * Creates a scoped view of this result. All errors reported to the returned
     * instance will automatically be prefixed with the combined path.
     */
    public ValidationResult nested(final String segment)
    {
        final String newPrefix = this.pathPrefix.isEmpty() ? segment : this.pathPrefix + "." + segment;
        return new ValidationResult(this.errors, newPrefix);
    }

    /**
     * @return the path this result reports under, or {@code null} at the root
     */
    public String path()
    {
        return this.pathPrefix.isEmpty() ? null : this.pathPrefix;
    }

    public void addError(final String field, final String message)
    {
        final String fullPath;

        if (field == null || field.isBlank())
        {
            fullPath = this.pathPrefix.isEmpty() ? null : this.pathPrefix;
        }
        else if (this.pathPrefix.isEmpty())
        {
            fullPath = field;
        }
        else
        {
            fullPath = this.pathPrefix + "." + field;
        }

        this.errors.add(ConfigProblem.of(fullPath, message));
    }

    /**
     * Reports every problem of {@code e} here, each under this result's path.
     */
    public void addAll(final ConfigurationException e)
    {
        for (final ConfigProblem problem : e.problems())
        {
            this.errors.add(problem.under(this.pathPrefix));
        }
    }

    /**
     * Reports {@code problem} as it is, its path already whole.
     */
    public void add(final ConfigProblem problem)
    {
        this.errors.add(problem);
    }

    /**
     * @return how many problems have been reported so far, here or anywhere in the result this
     * one is nested in: compared before and after a step, whether that step reported any
     */
    public int count()
    {
        return this.errors.size();
    }

    public boolean hasErrors()
    {
        return !this.errors.isEmpty();
    }

    public void throwIfInvalid()
    {
        if (this.hasErrors())
        {
            throw new ConfigurationException(this.errors);
        }
    }

    /**
     * @return every problem reported so far, through this result or any nested in it
     */
    public List<ConfigProblem> problems()
    {
        return List.copyOf(this.errors);
    }

    /**
     * @return each problem as {@code [path] message}
     */
    public List<String> getErrors()
    {
        return this.errors.stream().map(p -> "[" + (p.path() == null ? "root" : p.path()) + "] " + p.message()).toList();
    }
}
