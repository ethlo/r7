package com.ethlo.r7.compat;

import java.io.IOException;
import java.io.UncheckedIOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.TreeSet;
import java.util.stream.Stream;

import com.ethlo.r7.docs.DocSnippets;

/**
 * The files under {@code compat/}: inputs and the results the Java implementation produces for
 * them, which any other implementation of r7 must reproduce (see {@code compat/README.md}).
 * <p>
 * A normal test run compares what Java produces now with what is checked in, so a change in
 * behaviour fails the build until the files are regenerated and the change is reviewed as a
 * diff. {@code -Dr7.compat.write=true} writes them instead.
 */
public final class GoldenFiles
{
    public static final String WRITE_PROPERTY = "r7.compat.write";

    private GoldenFiles()
    {
    }

    public static boolean writing()
    {
        return Boolean.getBoolean(WRITE_PROPERTY);
    }

    public static Path root()
    {
        return DocSnippets.repositoryRoot().resolve("compat");
    }

    /**
     * Writes {@code content} to {@code file} when writing, and otherwise returns what differs
     * from the checked-in file, or {@code null} when nothing does.
     */
    public static String check(final Path file, final String content)
    {
        try
        {
            if (writing())
            {
                Files.createDirectories(file.getParent());
                Files.writeString(file, content, StandardCharsets.UTF_8);
                return null;
            }
            if (!Files.exists(file))
            {
                return file + " is missing; " + regenerate();
            }
            final String existing = Files.readString(file, StandardCharsets.UTF_8);
            return existing.equals(content) ? null : file + " differs from what the Java implementation produces now; " + regenerate()
                    + "\n--- checked in\n" + existing + "\n--- now\n" + content;
        }
        catch (IOException e)
        {
            throw new UncheckedIOException(e);
        }
    }

    /**
     * Keeps a directory of generated cases to exactly {@code names}: when writing, deletes the
     * case directories that are no longer generated; otherwise returns the stale and missing ones,
     * or {@code null} when there are none.
     */
    public static String checkCaseNames(final Path dir, final Set<String> names)
    {
        final Set<String> existing = new TreeSet<>();
        if (Files.isDirectory(dir))
        {
            try (Stream<Path> entries = Files.list(dir))
            {
                entries.filter(Files::isDirectory).forEach(path -> existing.add(path.getFileName().toString()));
            }
            catch (IOException e)
            {
                throw new UncheckedIOException(e);
            }
        }
        final Set<String> stale = new TreeSet<>(existing);
        stale.removeAll(names);
        if (writing())
        {
            stale.forEach(name -> deleteRecursively(dir.resolve(name)));
            return null;
        }
        final Set<String> missing = new TreeSet<>(names);
        missing.removeAll(existing);
        if (stale.isEmpty() && missing.isEmpty())
        {
            return null;
        }
        return dir + ": stale " + stale + ", missing " + missing + "; " + regenerate();
    }

    /**
     * The case directories directly under {@code dir}, sorted by name.
     */
    public static List<Path> caseDirectories(final Path dir)
    {
        if (!Files.isDirectory(dir))
        {
            return List.of();
        }
        try (Stream<Path> entries = Files.list(dir))
        {
            return entries.filter(Files::isDirectory).sorted().toList();
        }
        catch (IOException e)
        {
            throw new UncheckedIOException(e);
        }
    }

    /**
     * Writes or checks the input files of one generated case.
     */
    public static List<String> checkInputs(final Path caseDir, final Map<String, String> files)
    {
        final List<String> problems = new ArrayList<>();
        files.forEach((name, content) ->
        {
            final String problem = check(caseDir.resolve(name), content);
            if (problem != null)
            {
                problems.add(problem);
            }
        });
        return problems;
    }

    public static byte[] readBytes(final Path file)
    {
        try
        {
            return Files.readAllBytes(file);
        }
        catch (IOException e)
        {
            throw new UncheckedIOException(e);
        }
    }

    public static String readString(final Path file)
    {
        try
        {
            return Files.readString(file, StandardCharsets.UTF_8);
        }
        catch (IOException e)
        {
            throw new UncheckedIOException(e);
        }
    }

    private static String regenerate()
    {
        return "regenerate with ./mvnw test -D" + WRITE_PROPERTY + "=true and review the diff (compat/README.md)";
    }

    private static void deleteRecursively(final Path path)
    {
        try (Stream<Path> walk = Files.walk(path))
        {
            for (final Path p : walk.sorted((a, b) -> b.getNameCount() - a.getNameCount()).toList())
            {
                Files.delete(p);
            }
        }
        catch (IOException e)
        {
            throw new UncheckedIOException(e);
        }
    }

    /**
     * Replaces a path in serialised JSON with a token, in the form JSON writes it (backslashes
     * and quotes escaped) as well as raw, so that a checkout whose path holds either leaves no
     * trace of itself in an expected file.
     */
    public static String replacePath(final String json, final Path path, final String token)
    {
        final String raw = path.toString();
        final StringBuilder escaped = new StringBuilder();
        for (final char c : raw.toCharArray())
        {
            switch (c)
            {
                case '\\' -> escaped.append("\\\\");
                case '"' -> escaped.append("\\\"");
                default -> escaped.append(c);
            }
        }
        return json.replace(escaped.toString(), token).replace(raw, token);
    }
}
