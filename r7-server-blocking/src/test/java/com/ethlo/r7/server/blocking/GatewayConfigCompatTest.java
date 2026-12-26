package com.ethlo.r7.server.blocking;

import static org.assertj.core.api.Assertions.assertThat;

import java.io.ByteArrayOutputStream;
import java.io.PrintStream;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.TreeMap;
import java.util.TreeSet;

import org.junit.jupiter.api.AfterAll;
import org.junit.jupiter.api.BeforeAll;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.params.ParameterizedTest;
import org.junit.jupiter.params.provider.MethodSource;

import com.ethlo.r7.GatewayScheduler;
import com.ethlo.r7.api.GatewayRoute;
import com.ethlo.r7.compat.GoldenFiles;
import com.ethlo.r7.config.ConfigurationManager;
import com.ethlo.r7.config.DefaultGatewayRoute;
import com.ethlo.r7.config.RouteRegistry;
import com.ethlo.r7.docs.DocSnippet;
import com.ethlo.r7.docs.DocSnippets;
import com.ethlo.r7.journal.HeaderNameSet;
import com.ethlo.r7.journal.JournalSecurity;
import com.ethlo.r7.server.config.ServerConfig;
import com.ethlo.r7.status.MetricsRegistry;
import com.ethlo.r7.status.TelemetryRepository;
import com.ethlo.r7.status.dto.ModelMapper;
import com.ethlo.r7.status.dto.RouteConfigDto;
import com.ethlo.r7.status.dto.RouteMetricsDto;
import com.ethlo.r7.util.JsonUtil;
import tools.jackson.databind.JsonNode;
import tools.jackson.databind.ObjectMapper;
import tools.jackson.databind.SerializationFeature;
import tools.jackson.databind.json.JsonMapper;
import tools.jackson.databind.node.ArrayNode;
import tools.jackson.databind.node.JsonNodeFactory;
import tools.jackson.databind.node.ObjectNode;
import tools.jackson.dataformat.yaml.YAMLMapper;

/**
 * The gateway's half of the configuration compatibility corpus in {@code compat/config/gateway}
 * (see {@code compat/README.md}). For every case, what {@code --validate-only} prints and exits
 * with, and for a valid configuration the effective configuration as the management view shows
 * it. Another implementation of r7 must produce the same for the same files.
 * <p>
 * Three kinds of case: {@code docs/} holds every routes.yaml and server.yaml snippet of the docs,
 * {@code schema/} holds broken configurations generated from {@code docs/schemas/latest.yaml}
 * for every filter and predicate, and {@code cases/} holds hand-written ones. The inputs of the
 * first two are generated as well, so a doc or schema change shows up here.
 */
class GatewayConfigCompatTest
{
    /**
     * Stands for the case's own directory in its input files and in the results. A runner sets
     * it as an environment variable, so a configuration can name a directory the case carries.
     */
    static final String CASE_DIR_VARIABLE = "COMPAT_CASE_DIR";
    static final String CASE_DIR_TOKEN = "<case>";

    /**
     * Stands for {@code shard_count} where the files leave it to the CPU count.
     */
    static final String CPU_DEFAULT = "<default for the CPU count>";

    private static final Path ROOT = GoldenFiles.root().resolve("config").resolve("gateway");
    private static final Path DOCS = ROOT.resolve("docs");
    private static final Path SCHEMA = ROOT.resolve("schema");
    private static final Path CASES = ROOT.resolve("cases");

    private static final YAMLMapper YAML = YAMLMapper.builder().build();
    private static final ObjectMapper PRETTY = JsonMapper.builder().enable(SerializationFeature.INDENT_OUTPUT).build();
    private static final JsonNodeFactory NODES = JsonNodeFactory.instance;

    /**
     * Predicates that test a response: valid only under {@code on_response}.
     */
    private static final List<String> RESPONSE_ONLY = List.of("Status", "ResponseHeader", "HasResponseHeader", "MatchResponseHeader");

    /**
     * Variables the gateway reads from the environment ahead of anything a case sets: the
     * environment wins over the system properties the cases run with. Besides these, every
     * variable the case files name.
     */
    private static final List<String> GATEWAY_VARIABLES = List.of("R7_FINGERPRINT_KEY", "R7_MANAGEMENT_HOST", "R7_PLUGINS_DIR", "R7_ROUTES_CONFIG",
            "R7_SERVER_CONFIG", "R7_LOGBACK_CONFIG", CASE_DIR_VARIABLE, "COMPAT_UNSET_VARIABLE");

    @BeforeAll
    static void setVariables()
    {
        final Set<String> names = new TreeSet<>(GATEWAY_VARIABLES);
        names.addAll(DocSnippets.VARIABLES.keySet());
        final List<String> set = names.stream().filter(name -> System.getenv(name) != null).toList();
        assertThat(set).as("environment variables that would replace the corpus's values; unset them to run or regenerate the corpus").isEmpty();
        DocSnippets.setVariables();
    }

    @AfterAll
    static void clearVariables()
    {
        DocSnippets.clearVariables();
        System.clearProperty(CASE_DIR_VARIABLE);
    }

    record Case(Path dir, Map<String, String> inputs)
    {
        @Override
        public String toString()
        {
            return ROOT.relativize(this.dir).toString();
        }
    }

    static List<Case> docsCases()
    {
        final Map<String, Map<String, String>> cases = new TreeMap<>();
        final Map<String, Integer> ordinals = new HashMap<>();
        final List<DocSnippet> routes = new ArrayList<>(DocSnippets.of(DocSnippets.ROUTES));
        routes.addAll(DocSnippets.of(null));
        routes.sort((a, b) -> a.source().equals(b.source()) ? Integer.compare(a.line(), b.line()) : a.source().compareTo(b.source()));
        for (final DocSnippet snippet : routes)
        {
            String file = DocSnippets.routesFile(snippet);
            final Map<String, String> inputs = new TreeMap<>();
            for (final String directory : DocSnippets.HOST_DIRECTORIES)
            {
                if (file.contains(directory))
                {
                    file = inCaseDirectory(file, directory, "host" + directory);
                    inputs.put("host" + directory + ".keep", "");
                }
            }
            inputs.put("routes.yaml", file);
            cases.put(caseName(snippet, ordinals, "routes"), inputs);
        }
        for (final DocSnippet snippet : DocSnippets.of(DocSnippets.SERVER))
        {
            final Map<String, String> inputs = new TreeMap<>();
            inputs.put("routes.yaml", DocSnippets.placeholderRoutesFile());
            inputs.put("server.yaml", snippet.yaml());
            cases.put(caseName(snippet, ordinals, "server"), inputs);
        }
        final String example = GoldenFiles.readString(DocSnippets.repositoryRoot().resolve("r7-editor/example-config.yaml"));
        final String exampleInCase = inCaseDirectory(example, "/var/www/frontend/", "frontend/");
        cases.put("editor-example", Map.of("routes.yaml", exampleInCase, "frontend/.keep", ""));
        return toCases(DOCS, cases);
    }

    static List<Case> schemaCases()
    {
        final JsonNode schema = YAML.readTree(DocSnippets.repositoryRoot().resolve("docs/schemas/latest.yaml").toFile());
        final Map<String, Map<String, String>> cases = new TreeMap<>();
        for (final var entry : components(schema.path("$defs").path("filter")).entrySet())
        {
            for (final var mutation : mutations(entry.getKey(), entry.getValue()).entrySet())
            {
                final ObjectNode route = placeholderRoute();
                route.putArray("filters").add(mutation.getValue());
                cases.put("filter-" + mutation.getKey(), Map.of("routes.yaml", routesFile(route)));
            }
        }
        for (final var entry : components(schema.path("$defs").path("responsePredicate")).entrySet())
        {
            final boolean responseOnly = RESPONSE_ONLY.contains(entry.getKey());
            for (final var mutation : mutations(entry.getKey(), entry.getValue()).entrySet())
            {
                final ObjectNode route = placeholderRoute();
                if (responseOnly)
                {
                    final ObjectNode rule = route.putObject("journal").putArray("on_response").addObject();
                    rule.putArray("match").add(mutation.getValue());
                    rule.putObject("response").put("level", "HEADERS");
                }
                else
                {
                    ((ArrayNode) route.get("match")).add(mutation.getValue());
                }
                cases.put("predicate-" + mutation.getKey(), Map.of("routes.yaml", routesFile(route)));
            }
        }
        // Predicates only the unrouted section's rules take (UnroutedReason), tested there
        final Map<String, JsonNode> requestPredicates = components(schema.path("$defs").path("responsePredicate"));
        final Set<String> unroutedOnly = new TreeSet<>();
        for (final var entry : components(schema.path("$defs").path("unroutedPredicate")).entrySet())
        {
            if (requestPredicates.containsKey(entry.getKey()))
            {
                continue;
            }
            unroutedOnly.add(entry.getKey());
            for (final var mutation : mutations(entry.getKey(), entry.getValue()).entrySet())
            {
                final ObjectNode file = NODES.objectNode();
                final ObjectNode rule = file.putObject("unrouted").putObject("journal").putArray("on_request").addObject();
                rule.putArray("match").add(mutation.getValue());
                rule.putObject("request").put("level", "HEADERS");
                file.putArray("routes").add(placeholderRoute());
                cases.put("predicate-" + mutation.getKey(), Map.of("routes.yaml", YAML.writeValueAsString(file)));
            }
        }
        final Set<String> notInRouteMatch = new TreeSet<>(RESPONSE_ONLY);
        notInRouteMatch.addAll(unroutedOnly);
        for (final String name : notInRouteMatch)
        {
            final ObjectNode route = placeholderRoute();
            final ObjectNode predicate = NODES.objectNode();
            predicate.putObject(name);
            ((ArrayNode) route.get("match")).add(predicate);
            cases.put("predicate-" + name + "-in-route-match", Map.of("routes.yaml", routesFile(route)));
        }
        return toCases(SCHEMA, cases);
    }

    static List<Case> handWrittenCases()
    {
        final List<Case> cases = new ArrayList<>();
        for (final Path dir : GoldenFiles.caseDirectories(CASES))
        {
            final Map<String, String> inputs = new TreeMap<>();
            for (final String name : List.of("routes.yaml", "server.yaml"))
            {
                if (Files.exists(dir.resolve(name)))
                {
                    // Replacement characters, for a case of a file that is not UTF-8
                    inputs.put(name, new String(GoldenFiles.readBytes(dir.resolve(name)), StandardCharsets.UTF_8));
                }
            }
            cases.add(new Case(dir, inputs));
        }
        return cases;
    }

    @Test
    void generatedCaseDirectoriesAreCurrent()
    {
        assertThat(GoldenFiles.checkCaseNames(DOCS, names(docsCases()))).isNull();
        assertThat(GoldenFiles.checkCaseNames(SCHEMA, names(schemaCases()))).isNull();
    }

    /**
     * The variables every case runs with, as a runner must set them: the docs' placeholders.
     * Never what the process environment holds, which could be a real key.
     */
    @Test
    void environmentIsCurrent()
    {
        final ObjectNode environment = NODES.objectNode();
        new TreeMap<>(DocSnippets.VARIABLES).forEach(environment::put);
        assertThat(GoldenFiles.check(GoldenFiles.root().resolve("config/environment.json"), PRETTY.writeValueAsString(environment) + "\n")).isNull();
    }

    @Test
    void thereAreHandWrittenCases()
    {
        assertThat(handWrittenCases()).isNotEmpty();
    }

    @ParameterizedTest(name = "{0}")
    @MethodSource("docsCases")
    void docs(final Case c)
    {
        assertThat(GoldenFiles.checkInputs(c.dir(), c.inputs())).isEmpty();
        assertThat(GoldenFiles.check(c.dir().resolve("expected.json"), expected(c.dir()))).isNull();
    }

    @ParameterizedTest(name = "{0}")
    @MethodSource("schemaCases")
    void schema(final Case c)
    {
        assertThat(GoldenFiles.checkInputs(c.dir(), c.inputs())).isEmpty();
        assertThat(GoldenFiles.check(c.dir().resolve("expected.json"), expected(c.dir()))).isNull();
    }

    @ParameterizedTest(name = "{0}")
    @MethodSource("handWrittenCases")
    void handWritten(final Case c)
    {
        assertThat(GoldenFiles.check(c.dir().resolve("expected.json"), expected(c.dir()))).isNull();
    }

    /**
     * What the Java implementation does with the case's files, normalised so that it does not
     * depend on where the repository is checked out.
     */
    static String expected(final Path dir)
    {
        final Path caseDir = dir.toAbsolutePath();
        System.setProperty(CASE_DIR_VARIABLE, caseDir.toString());
        final Path routes = caseDir.resolve("routes.yaml");
        final Path server = caseDir.resolve("server.yaml");
        final Map<String, String> environment = new HashMap<>();
        environment.put(BlockingGateway.ROUTES_ENVIRONMENT_VARIABLE, routes.toString());
        if (Files.exists(server))
        {
            environment.put(BlockingGateway.SERVER_ENVIRONMENT_VARIABLE, server.toString());
        }

        final ByteArrayOutputStream out = new ByteArrayOutputStream();
        final ByteArrayOutputStream err = new ByteArrayOutputStream();
        final int exit = ConfigCheck.run(environment, new PrintStream(out, true, StandardCharsets.UTF_8), new PrintStream(err, true, StandardCharsets.UTF_8));

        final ObjectNode result = NODES.objectNode();
        result.put("exit", exit);
        result.put("stdout", out.toString(StandardCharsets.UTF_8));
        result.put("stderr", err.toString(StandardCharsets.UTF_8));
        if (exit == ConfigCheck.VALID)
        {
            final JsonNode effective = effective(routes, Files.exists(server) ? server : null);
            normaliseStorage((ObjectNode) effective.path("configuration").path("storage"), Files.exists(server) ? GoldenFiles.readString(server) : "");
            result.set("effective", effective);
        }
        return GoldenFiles.replacePath(PRETTY.writeValueAsString(result) + "\n", caseDir, CASE_DIR_TOKEN);
    }

    /**
     * Removes what depends on the machine rather than the files: the journal directory the build
     * sets in {@code R7_JOURNAL_DIR} (a case runs as if it were unset, so the default applies),
     * and a {@code shard_count} the files leave to the CPU count, written as {@value #CPU_DEFAULT}.
     */
    private static void normaliseStorage(final ObjectNode storage, final String serverYaml)
    {
        final String journalDirectory = System.getenv("R7_JOURNAL_DIR");
        if (journalDirectory != null && journalDirectory.equals(storage.path("work_dir").asString(null)))
        {
            storage.put("work_dir", "journals");
        }
        final JsonNode server = serverYaml.isBlank() ? NODES.missingNode() : YAML.readTree(serverYaml);
        if (storage.has("shard_count") && server.path("storage").path("shard_count").isMissingNode())
        {
            storage.put("shard_count", CPU_DEFAULT);
        }
    }

    /**
     * The configuration as the management view's JSON shows it: server.yaml with every default
     * filled in, and each route as {@link ModelMapper} maps it, sensitive values masked.
     */
    private static JsonNode effective(final Path routesFile, final Path serverFile)
    {
        final ServerConfig serverConfig = BlockingGateway.loadServerSettings(serverFile != null ? serverFile : Path.of("compat-no-server.yaml"));
        final GatewayScheduler scheduler = new GatewayScheduler(1);
        try
        {
            final MetricsRegistry metricsRegistry = new MetricsRegistry(new NoTelemetry(), scheduler);
            final RouteRegistry.Snapshot snapshot = new ConfigurationManager(BlockingGateway.engineContext(scheduler, metricsRegistry, serverConfig.storage()))
                    .buildFrom(routesFile);
            final ServerConfig.JournalSecurityConfig journalSecurity = serverConfig.storage().journalSecurity();
            final HeaderNameSet safeRequestHeaders = JournalSecurity.resolveSafeRequestHeaders(journalSecurity.additionalSafeRequestHeaders(), journalSecurity.safeRequestHeaders());
            final HeaderNameSet safeResponseHeaders = JournalSecurity.resolveSafeResponseHeaders(journalSecurity.additionalSafeResponseHeaders(), journalSecurity.safeResponseHeaders());

            final Map<String, Object> view = new LinkedHashMap<>();
            view.put("configuration", serverConfig);
            view.put("route_version", snapshot.version());
            view.put("route_source_digest", snapshot.sourceDigest());
            final GatewayRoute unrouted = snapshot.unrouted();
            view.put("unrouted_journal", unrouted != null ? ModelMapper.mapJournal(((DefaultGatewayRoute) unrouted).journal()) : null);
            final List<RouteConfigDto> routes = new ArrayList<>();
            for (int i = 0; i < snapshot.routes().size(); i++)
            {
                routes.add(ModelMapper.mapRouteConfig((DefaultGatewayRoute) snapshot.routes().get(i), i + 1, null, safeRequestHeaders, safeResponseHeaders));
            }
            view.put("route_configs", routes);
            return JsonUtil.MAPPER.readTree(JsonUtil.writeValueAsString(view));
        }
        finally
        {
            scheduler.shutdown();
        }
    }

    /**
     * Points every mention of a host directory at one inside the case, through
     * {@link #CASE_DIR_VARIABLE}. Quoted where the mention is not already in quotes, since
     * {@code {} would open a mapping in a flow sequence.
     */
    private static String inCaseDirectory(final String yaml, final String directory, final String inCase)
    {
        final String reference = "${" + CASE_DIR_VARIABLE + "}/" + inCase;
        final StringBuilder result = new StringBuilder();
        int from = 0;
        int at;
        while ((at = yaml.indexOf(directory, from)) >= 0)
        {
            final boolean quoted = at > 0 && (yaml.charAt(at - 1) == '"' || yaml.charAt(at - 1) == '\'');
            result.append(yaml, from, at).append(quoted ? reference : '"' + reference + '"');
            from = at + directory.length();
        }
        return result.append(yaml.substring(from)).toString();
    }

    private static Map<String, JsonNode> components(final JsonNode definition)
    {
        final Map<String, JsonNode> result = new TreeMap<>();
        for (final JsonNode alternative : definition.path("anyOf"))
        {
            alternative.path("properties").properties().forEach(e -> result.put(e.getKey(), e.getValue()));
        }
        return result;
    }

    /**
     * Configurations of one filter or predicate that its config cannot accept as written: empty,
     * with a property it does not have, and with each property it has given a value of the wrong
     * shape. Some of them are valid (an empty config where nothing is required); the expected
     * result says which.
     */
    private static Map<String, ObjectNode> mutations(final String name, final JsonNode componentSchema)
    {
        final Map<String, ObjectNode> result = new LinkedHashMap<>();
        final String type = componentSchema.path("type").asString("object");
        if ("array".equals(type))
        {
            result.put(name + "-empty-list", component(name, NODES.arrayNode()));
            result.put(name + "-mapping", component(name, NODES.objectNode()));
            return result;
        }
        result.put(name + "-empty", component(name, NODES.objectNode()));
        final ObjectNode unknown = NODES.objectNode();
        unknown.put("no_such_property", "x");
        result.put(name + "-unknown-property", component(name, unknown));
        componentSchema.path("properties").properties().forEach(property ->
        {
            final ObjectNode config = NODES.objectNode();
            config.set(property.getKey(), wrongShape(property.getValue()));
            result.put(name + "-" + property.getKey().replace('_', '-') + "-wrong-shape", component(name, config));
        });
        return result;
    }

    /**
     * A list where the property takes a scalar or a mapping, and a mapping where it takes a list.
     */
    private static JsonNode wrongShape(final JsonNode propertySchema)
    {
        final boolean takesList = "array".equals(propertySchema.path("type").asString(""))
                || propertySchema.path("anyOf").valueStream().anyMatch(alternative -> "array".equals(alternative.path("type").asString("")));
        if (takesList)
        {
            final ObjectNode mapping = NODES.objectNode();
            mapping.put("unexpected", "mapping");
            return mapping;
        }
        final ArrayNode list = NODES.arrayNode();
        list.add("unexpected").add("list");
        return list;
    }

    private static ObjectNode component(final String name, final JsonNode config)
    {
        final ObjectNode node = NODES.objectNode();
        node.set(name, config);
        return node;
    }

    private static ObjectNode placeholderRoute()
    {
        return (ObjectNode) YAML.readTree(DocSnippets.PLACEHOLDER_ROUTE);
    }

    private static String routesFile(final ObjectNode route)
    {
        final ObjectNode file = NODES.objectNode();
        file.putArray("routes").add(route);
        return YAML.writeValueAsString(file);
    }

    private static String caseName(final DocSnippet snippet, final Map<String, Integer> ordinals, final String kind)
    {
        final String source = snippet.source().replaceFirst("^docs/", "").replace('/', '-').replace('.', '-').replace('_', '-').toLowerCase();
        final String key = source + "-" + kind;
        final int ordinal = ordinals.merge(key, 1, Integer::sum);
        return "%s-%02d".formatted(key, ordinal);
    }

    private static List<Case> toCases(final Path dir, final Map<String, Map<String, String>> cases)
    {
        final List<Case> result = new ArrayList<>();
        cases.forEach((name, inputs) -> result.add(new Case(dir.resolve(name), inputs)));
        return result;
    }

    private static Set<String> names(final List<Case> cases)
    {
        final Set<String> names = new TreeSet<>();
        cases.forEach(c -> names.add(c.dir().getFileName().toString()));
        return names;
    }

    private static final class NoTelemetry implements TelemetryRepository
    {
        @Override
        public void save(final List<RouteMetricsDto> metrics)
        {
        }

        @Override
        public List<RouteMetricsDto> load()
        {
            return List.of();
        }
    }
}
