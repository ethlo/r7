package com.ethlo.r7.config;

import static org.assertj.core.api.Assertions.assertThat;

import java.nio.file.Path;
import java.time.Duration;
import java.util.List;

import org.junit.jupiter.api.Test;

import com.ethlo.r7.config.model.DataSize;
import tools.jackson.core.JsonPointer;
import tools.jackson.databind.ObjectMapper;

class ConfigErrorFormatTest
{
    private static final ObjectMapper MAPPER = YamlConfigSupport.baseMapperBuilder().build();

    private static final String ROUTES = """
            routes:
              - id: api.v1
                filters:
                  - AddQueryParameter: {}
              - group: tenants
                routes:
                  - id: a
                    match:
                      - Path:
                          path: /a
            """;

    private final ConfigSource source = new ConfigSource(MAPPER.readTree(ROUTES), new YamlSourcePositions(MAPPER, ROUTES));

    @Test
    void routesAndGroupsAreFoundByTheirIdEvenWithADotInIt()
    {
        assertThat(this.source.position("routes.api.v1.filters[0].AddQueryParameter")).contains(new YamlSourcePositions.Position(4, 9));
        assertThat(this.source.position("routes.tenants.routes.a.match[0].Path.path")).contains(new YamlSourcePositions.Position(10, 15));
    }

    @Test
    void aPathPastWhatTheFileHoldsStopsAtTheDeepestNodeThere()
    {
        assertThat(this.source.position("routes.api.v1.filters[0].AddQueryParameter.name")).contains(new YamlSourcePositions.Position(4, 9));
        assertThat(this.source.position("routes.nowhere")).contains(new YamlSourcePositions.Position(1, 1));
    }

    @Test
    void aPointerReadsAsTheOperatorsPath()
    {
        assertThat(this.source.pathOf(JsonPointer.compile("/routes/1/routes/0/match/0/Path/path"))).isEqualTo("routes.tenants.routes.a.match[0].Path.path");
        assertThat(this.source.pathOf(JsonPointer.compile("/routes/0/filters/0"))).isEqualTo("routes.api.v1.filters[0]");
    }

    @Test
    void problemsPrintOnePerLineInFileOrderWithACount()
    {
        final ConfigurationException e = new ConfigurationException(List.of(
                ConfigProblem.of("routes.tenants.routes.a.match[0].Path.path", "Must not be blank"),
                ConfigProblem.of("routes.api.v1.filters[0].AddQueryParameter.name", "'name' is required"),
                ConfigProblem.of(null, "No routes defined")));

        assertThat(e.in(Path.of("routes.yaml"), this.source).lines()).containsExactly(
                "routes.yaml: no routes defined",
                "routes.yaml:4:9: routes.api.v1.filters[0].AddQueryParameter.name: 'name' is required",
                "routes.yaml:10:15: routes.tenants.routes.a.match[0].Path.path: must not be blank",
                "routes.yaml: 3 errors");
    }

    @Test
    void withoutAFileALineIsThePathAndTheMessage()
    {
        assertThat(new ConfigurationException("a.b", "Must be positive").getMessage()).isEqualTo("a.b: must be positive");
        assertThat(new ConfigurationException("No routes file at /x").getMessage()).isEqualTo("No routes file at /x");
    }

    @Test
    void onlyAnOrdinaryCapitalisedFirstWordIsLowerCased()
    {
        assertThat(ConfigMessages.sentence("Unknown filter")).isEqualTo("unknown filter");
        assertThat(ConfigMessages.sentence("A RewritePath")).isEqualTo("a RewritePath");
        assertThat(ConfigMessages.sentence("RewritePath must")).isEqualTo("RewritePath must");
        assertThat(ConfigMessages.sentence("HTTP status")).isEqualTo("HTTP status");
        assertThat(ConfigMessages.sentence("R7_SERVER_CONFIG names")).isEqualTo("R7_SERVER_CONFIG names");
    }

    @Test
    void anUnknownOptionNamesTheClosestOrEveryOption()
    {
        assertThat(ConfigMessages.unknownOption("servr", List.of("server", "storage"))).isEqualTo("unknown option 'servr'; did you mean 'server'?");
        assertThat(ConfigMessages.unknownOption("zzz", List.of("server", "storage"))).isEqualTo("unknown option 'zzz'; the options here are server, storage");
    }

    @Test
    void configuredValuesAreQuotedAsAConfigFileWritesThem()
    {
        assertThat(ConfigMessages.quote(Duration.ofSeconds(30))).isEqualTo("30s");
        assertThat(ConfigMessages.quote(Duration.ofMillis(1500))).isEqualTo("1500ms");
        assertThat(ConfigMessages.quote(Duration.ZERO)).isEqualTo("0ms");
        assertThat(ConfigMessages.quote(Duration.ofDays(2))).isEqualTo("2d");
        assertThat(ConfigMessages.quote(DataSize.ofKilobytes(8))).isEqualTo("8kb");
        assertThat(ConfigMessages.quote(DataSize.ofBytes(1500))).isEqualTo("1500b");
        assertThat(ConfigMessages.quote(null)).isEqualTo("nothing");
    }

    @Test
    void aDurationTooLongForALongCountOfMillisecondsStillFormats()
    {
        assertThat(HumanUnits.format(Duration.ofSeconds(9_223_372_036_854_776L))).isEqualTo("9223372036854776s");
        assertThat(HumanUnits.format(Duration.ofSeconds(Long.MAX_VALUE / 1000, 1_000_000))).isEqualTo("9223372036854775001ms");
        assertThat(HumanUnits.format(Duration.ofSeconds(Long.MAX_VALUE, 1))).isEqualTo("9223372036854775807000000001ns");
    }

    @Test
    void aMappingKeyInBracketsIsFound()
    {
        final String yaml = """
                claims:
                  sub: Authorization
                """;
        final ConfigSource claims = new ConfigSource(MAPPER.readTree(yaml), new YamlSourcePositions(MAPPER, yaml));
        assertThat(claims.position("claims[sub]")).contains(new YamlSourcePositions.Position(2, 3));
    }

    @Test
    void aLineBreakInAMessageStaysOnItsLine()
    {
        assertThat(new ConfigurationException("a.b", "'1\n2' is not a duration").in(Path.of("server.yaml"), null).lines())
                .first().isEqualTo("server.yaml: a.b: '1\\n2' is not a duration");
    }

    @Test
    void theEntryJacksonAddsToReadALoneValueAsAListIsNotInThePath()
    {
        final String yaml = """
                directories: {path: /srv}
                """;
        assertThat(ConfigMessages.unwrapped(MAPPER.readTree(yaml), JsonPointer.compile("/directories/0"))).isEqualTo(JsonPointer.compile("/directories"));
        assertThat(ConfigMessages.unwrapped(MAPPER.readTree("list: [a, b]"), JsonPointer.compile("/list/1"))).isEqualTo(JsonPointer.compile("/list/1"));
    }

    @Test
    void ofIdsThatSpellTheSamePathTheOneTheRestGoesDeepestFromIsMeant()
    {
        final String yaml = """
                routes:
                  - id: api.filters
                  - id: api
                    filters:
                      - AddRequestHeader: {}
                  - id: v[1]
                    filters:
                      - AddRequestHeader: {}
                """;
        final ConfigSource routes = new ConfigSource(MAPPER.readTree(yaml), new YamlSourcePositions(MAPPER, yaml));
        assertThat(routes.position("routes.api.filters[0].AddRequestHeader.name")).contains(new YamlSourcePositions.Position(5, 9));
        assertThat(routes.position("routes.v[1].filters[0].AddRequestHeader")).contains(new YamlSourcePositions.Position(8, 9));
    }

    @Test
    void aKeyWithADotReadsInBracketsAndIsFoundAgain()
    {
        final String yaml = """
                claims:
                  tenant.role: []
                """;
        final ConfigSource claims = new ConfigSource(MAPPER.readTree(yaml), new YamlSourcePositions(MAPPER, yaml));
        final String path = claims.pathOf(JsonPointer.compile("/claims/tenant.role"));
        assertThat(path).isEqualTo("claims[tenant.role]");
        assertThat(claims.position(path)).contains(new YamlSourcePositions.Position(2, 3));
    }

    @Test
    void aBracketAfterADotIsARouteIdNotAnIndex()
    {
        final String yaml = """
                routes:
                  - id: a
                  - id: "[0]"
                    filters:
                      - AddRequestHeader: {}
                """;
        final ConfigSource routes = new ConfigSource(MAPPER.readTree(yaml), new YamlSourcePositions(MAPPER, yaml));
        assertThat(routes.position("routes.[0].filters[0].AddRequestHeader")).contains(new YamlSourcePositions.Position(5, 9));
        assertThat(routes.position("routes[2147483648].id")).contains(new YamlSourcePositions.Position(1, 1));
    }
}
