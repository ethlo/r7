package com.ethlo.r7.compat;

import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.TreeMap;
import java.util.TreeSet;
import java.util.function.Function;

import com.ethlo.r7.docs.DocSnippet;
import com.ethlo.r7.docs.DocSnippets;
import com.ethlo.r7.config.HumanUnitsModule;
import tools.jackson.databind.ObjectMapper;
import tools.jackson.databind.PropertyNamingStrategies;
import tools.jackson.databind.SerializationFeature;
import tools.jackson.databind.json.JsonMapper;
import tools.jackson.databind.node.ObjectNode;

/**
 * The configuration cases of a sidecar (tailer, reaper) in {@code compat/config/<sidecar>}: the
 * docs' snippets of its file under {@code docs/}, generated, and hand-written ones under
 * {@code cases/}. For each, whether the sidecar starts with it, the message it stops with when it
 * does not, and the configuration with its defaults filled in when it does.
 */
public final class SidecarConfigCases
{
    private static final ObjectMapper PRETTY = JsonMapper.builder()
            .propertyNamingStrategy(PropertyNamingStrategies.SNAKE_CASE)
            .enable(SerializationFeature.INDENT_OUTPUT)
            .addModule(HumanUnitsModule.create())
            .build();

    private final String file;
    private final Path root;

    /**
     * @param sidecar the directory under {@code compat/config}
     * @param file    the sidecar's config file name, as the docs title its snippets
     */
    public SidecarConfigCases(final String sidecar, final String file)
    {
        this.file = file;
        this.root = GoldenFiles.root().resolve("config").resolve(sidecar);
    }

    public record Case(Path dir, Map<String, String> inputs)
    {
        @Override
        public String toString()
        {
            return dir.getParent().getFileName() + "/" + dir.getFileName();
        }
    }

    public Path docsDir()
    {
        return this.root.resolve("docs");
    }

    public List<Case> docsCases()
    {
        final List<Case> result = new ArrayList<>();
        final Map<String, Integer> ordinals = new TreeMap<>();
        for (final DocSnippet snippet : DocSnippets.of(this.file))
        {
            final String source = snippet.source().replaceFirst("^docs/", "").replace('/', '-').replace('.', '-').replace('_', '-').toLowerCase();
            final int ordinal = ordinals.merge(source, 1, Integer::sum);
            result.add(new Case(docsDir().resolve("%s-%02d".formatted(source, ordinal)), Map.of(this.file, snippet.yaml())));
        }
        return result;
    }

    public List<Case> handWrittenCases()
    {
        final List<Case> result = new ArrayList<>();
        for (final Path dir : GoldenFiles.caseDirectories(this.root.resolve("cases")))
        {
            final Path input = dir.resolve(this.file);
            result.add(new Case(dir, Files.exists(input) ? Map.of(this.file, GoldenFiles.readString(input)) : Map.of()));
        }
        return result;
    }

    /**
     * What the sidecar does with the case's file, as {@code expected.json}: {@code valid}, and
     * either {@code error} or {@code effective}. A case without the file starts on the defaults.
     *
     * @param load loads and validates the file as the sidecar does at startup
     */
    public String expected(final Case c, final Function<Path, Object> load)
    {
        final Path caseDir = c.dir().toAbsolutePath();
        final ObjectNode result = PRETTY.createObjectNode();
        try
        {
            final Object config = load.apply(caseDir.resolve(this.file));
            result.put("valid", true);
            result.set("effective", PRETTY.valueToTree(config));
        }
        catch (final RuntimeException e)
        {
            result.put("valid", false);
            result.put("error", e.getMessage());
        }
        return GoldenFiles.replacePath(PRETTY.writeValueAsString(result) + "\n", caseDir, "<case>");
    }

    public String checkDocsCaseNames()
    {
        final Set<String> names = new TreeSet<>();
        docsCases().forEach(c -> names.add(c.dir().getFileName().toString()));
        return GoldenFiles.checkCaseNames(docsDir(), names);
    }
}
