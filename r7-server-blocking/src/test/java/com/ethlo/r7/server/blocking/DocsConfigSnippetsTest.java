package com.ethlo.r7.server.blocking;

import static org.assertj.core.api.Assertions.assertThat;
import static org.assertj.core.api.Assertions.fail;

import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;

import org.junit.jupiter.api.AfterAll;
import org.junit.jupiter.api.BeforeAll;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;
import org.junit.jupiter.params.ParameterizedTest;
import org.junit.jupiter.params.provider.MethodSource;

import com.ethlo.r7.docs.DocSnippet;
import com.ethlo.r7.docs.DocSnippets;
import tools.jackson.databind.JsonNode;
import tools.jackson.databind.node.ObjectNode;
import tools.jackson.dataformat.yaml.YAMLMapper;

/**
 * Every routes.yaml and server.yaml snippet in the docs starts a gateway, through the same
 * loading and validation as a real start. See {@link DocSnippets} for how a snippet says which
 * file it is.
 */
class DocsConfigSnippetsTest
{
    private static final YAMLMapper YAML = new YAMLMapper();

    @TempDir
    Path dir;

    @BeforeAll
    static void setVariables()
    {
        DocSnippets.setVariables();
    }

    @AfterAll
    static void clearVariables()
    {
        DocSnippets.clearVariables();
    }

    static List<DocSnippet> routes()
    {
        final List<DocSnippet> routes = new ArrayList<>(DocSnippets.of(DocSnippets.ROUTES));
        routes.addAll(DocSnippets.of(null));
        return routes;
    }

    static List<DocSnippet> servers()
    {
        return DocSnippets.of(DocSnippets.SERVER);
    }

    @ParameterizedTest(name = "{0}")
    @MethodSource("routes")
    void routesSnippetStartsTheGateway(final DocSnippet snippet) throws Exception
    {
        String routes = routesFile(snippet);
        for (final String directory : DocSnippets.HOST_DIRECTORIES)
        {
            routes = routes.replace(directory, Files.createDirectories(this.dir.resolve("host" + directory)) + "/");
        }
        start(snippet, Files.writeString(this.dir.resolve("routes.yaml"), routes), serverFile(YAML.createObjectNode()));
    }

    @ParameterizedTest(name = "{0}")
    @MethodSource("servers")
    void serverSnippetStartsTheGateway(final DocSnippet snippet) throws Exception
    {
        final JsonNode server = YAML.readTree(snippet.yaml());
        assertThat(server.isObject()).as(snippet + " is not a YAML mapping").isTrue();
        final Path routes = Files.writeString(this.dir.resolve("routes.yaml"), DocSnippets.placeholderRoutesFile());
        start(snippet, routes, serverFile((ObjectNode) server));
    }

    /**
     * The editor opens with this file, so it must be a config the gateway accepts.
     */
    @Test
    void editorExampleStartsTheGateway() throws Exception
    {
        final String example = Files.readString(DocSnippets.repositoryRoot().resolve("r7-editor/example-config.yaml"))
                .replace("/var/www/frontend/", Files.createDirectories(this.dir.resolve("frontend")) + "/");
        final Path routes = Files.writeString(this.dir.resolve("routes.yaml"), example);
        start(new DocSnippet("r7-editor/example-config.yaml", 1, null, example), routes, serverFile(YAML.createObjectNode()));
    }

    private static String routesFile(final DocSnippet snippet)
    {
        try
        {
            return DocSnippets.routesFile(snippet);
        }
        catch (final IllegalArgumentException e)
        {
            return fail(e.getMessage());
        }
    }

    /**
     * Journals go to the test's directory whatever the snippet says, so a snippet naming a path
     * like /journals still starts.
     */
    private Path serverFile(final ObjectNode server) throws Exception
    {
        final JsonNode storage = server.get("storage");
        final ObjectNode writableStorage = storage instanceof ObjectNode object ? object : server.putObject("storage");
        writableStorage.put("work_dir", this.dir.resolve("journals").toString());
        return Files.writeString(this.dir.resolve("server.yaml"), YAML.writeValueAsString(server));
    }

    private static void start(final DocSnippet snippet, final Path routes, final Path server) throws Exception
    {
        try (BlockingGateway gateway = new BlockingGateway(routes, server))
        {
            assertThat(gateway.serverConfig()).isNotNull();
        }
        catch (final RuntimeException e)
        {
            throw new AssertionError(snippet + " does not start the gateway: " + e.getMessage(), e);
        }
    }
}
