package com.ethlo.r7.config;

import java.io.IOException;
import java.io.UncheckedIOException;
import java.nio.charset.CharacterCodingException;
import java.math.BigInteger;
import java.nio.file.Files;
import java.nio.file.Path;
import java.time.Duration;
import java.util.List;
import java.util.Locale;
import java.util.Optional;
import java.util.function.Function;
import java.util.regex.Pattern;

import com.ethlo.r7.config.model.DataSize;
import com.ethlo.r7.validation.ValidatableConfig;
import com.ethlo.r7.validation.ValidationResult;
import org.snakeyaml.engine.v2.api.LoadSettings;
import org.snakeyaml.engine.v2.api.lowlevel.Parse;
import org.snakeyaml.engine.v2.events.CollectionStartEvent;
import org.snakeyaml.engine.v2.events.Event;
import org.snakeyaml.engine.v2.events.ScalarEvent;
import org.snakeyaml.engine.v2.exceptions.MarkedYamlEngineException;
import org.snakeyaml.engine.v2.exceptions.YamlEngineException;
import org.snakeyaml.engine.v2.exceptions.YamlVersionException;
import org.snakeyaml.engine.v2.scanner.ScannerImpl;
import org.snakeyaml.engine.v2.scanner.StreamReader;
import org.snakeyaml.engine.v2.tokens.DirectiveToken;
import org.snakeyaml.engine.v2.tokens.Token;
import tools.jackson.core.JacksonException;
import tools.jackson.core.JsonParser;
import tools.jackson.core.JsonPointer;
import tools.jackson.core.JsonToken;
import tools.jackson.core.exc.StreamConstraintsException;
import tools.jackson.core.exc.StreamReadException;
import tools.jackson.core.TokenStreamLocation;
import tools.jackson.databind.BeanDescription;
import tools.jackson.databind.DeserializationConfig;
import tools.jackson.databind.DeserializationContext;
import tools.jackson.databind.DatabindException;
import tools.jackson.databind.DeserializationFeature;
import tools.jackson.databind.JavaType;
import tools.jackson.databind.JsonNode;
import tools.jackson.databind.ObjectMapper;
import tools.jackson.databind.PropertyNamingStrategies;
import tools.jackson.databind.ValueDeserializer;
import tools.jackson.databind.cfg.EnumFeature;
import tools.jackson.databind.deser.ValueDeserializerModifier;
import tools.jackson.databind.deser.jdk.NumberDeserializers;
import tools.jackson.databind.deser.std.DelegatingDeserializer;
import tools.jackson.databind.deser.std.StdDeserializer;
import tools.jackson.databind.module.SimpleModule;
import tools.jackson.databind.node.ArrayNode;
import tools.jackson.databind.node.JsonNodeFactory;
import tools.jackson.databind.node.ObjectNode;
import tools.jackson.databind.node.StringNode;
import tools.jackson.databind.type.LogicalType;
import tools.jackson.databind.util.AccessPattern;
import tools.jackson.dataformat.yaml.JacksonYAMLParseException;
import tools.jackson.dataformat.yaml.YAMLMapper;
import tools.jackson.dataformat.yaml.YAMLParser;

/**
 * The generic, engine-agnostic half of what used to be {@code ConfigurationManager}: the YAML
 * mapper conventions (snake_case naming, unknown-property/single-value-as-array handling, the
 * {@code Duration}/{@code DataSize} deserializers) and the readable-error formatting around
 * Jackson's exceptions.
 * <p>
 * Anything that needs to know about routes, filters, or predicates stays in {@code r7-core}'s
 * {@code ConfigurationManager}, which layers its own deserializers (e.g. {@code HttpStatus}) on
 * top of {@link #baseMapperBuilder()}.
 */
public final class YamlConfigSupport
{
    private YamlConfigSupport()
    {
    }

    /**
     * A {@link YAMLMapper} builder with r7's shared config conventions already applied - snake
     * case property names, single-value-as-array, fail-on-unknown-properties, and the
     * {@code Duration}/{@code DataSize} human-unit deserializers. Callers add their own
     * deserializers/modules on top before calling {@code build()}.
     */
    public static YAMLMapper.Builder baseMapperBuilder()
    {
        final SimpleModule module = new SimpleModule();
        module.addDeserializer(Duration.class, new HumanDurationDeserializer());
        module.addDeserializer(DataSize.class, new HumanDataSizeDeserializer());
        addWholeNumber(module, Integer.class, Integer.MIN_VALUE, Integer.MAX_VALUE, Long::intValue);
        addWholeNumber(module, int.class, Integer.MIN_VALUE, Integer.MAX_VALUE, Long::intValue);
        addWholeNumber(module, Long.class, Long.MIN_VALUE, Long.MAX_VALUE, Long::longValue);
        addWholeNumber(module, long.class, Long.MIN_VALUE, Long.MAX_VALUE, Long::longValue);
        addStrict(module, Boolean.class, YamlConfigSupport::readBoolean);
        addStrict(module, boolean.class, YamlConfigSupport::readBoolean);
        addStrict(module, Double.class, YamlConfigSupport::readDecimal);
        addStrict(module, double.class, YamlConfigSupport::readDecimal);
        module.setDeserializerModifier(new ValueDeserializerModifier()
        {
            @Override
            public ValueDeserializer<?> modifyEnumDeserializer(final DeserializationConfig config, final JavaType type, final BeanDescription.Supplier beanDescRef, final ValueDeserializer<?> deserializer)
            {
                return new NoNumbersForEnums(deserializer);
            }
        });

        return YAMLMapper.builder()
                .propertyNamingStrategy(PropertyNamingStrategies.SNAKE_CASE)
                .enable(DeserializationFeature.ACCEPT_SINGLE_VALUE_AS_ARRAY)
                .enable(DeserializationFeature.FAIL_ON_UNKNOWN_PROPERTIES)
                // 0 or '1' would otherwise pick an enum constant by its place in the declaration
                .enable(EnumFeature.FAIL_ON_NUMBERS_FOR_ENUMS)
                .addModule(module);
    }

    /**
     * Reads a YAML file, parses it, interpolates ({@code ${VAR:default}}) each scalar value in
     * the resulting tree, then binds it to {@code type} using {@code mapper}, converting
     * Jackson's exceptions into the same readable, field-naming {@link ConfigurationException}
     * messages regardless of caller.
     * <p>
     * Interpolation deliberately happens on the parsed tree rather than the raw text: a single
     * regex pass over the whole file would let an environment value that contains YAML
     * metacharacters (a colon, a newline) add or rewrite nodes the author never wrote, instead of
     * only filling in the scalar it was substituted into. Interpolating per scalar value confines
     * a substituted value to being text, wherever in the tree it lands.
     */
    public static <T> T load(final ObjectMapper mapper, final Path yamlFile, final Class<T> type)
    {
        return load(mapper, yamlFile, type, (root, positions) ->
        {
        });
    }

    /**
     * Looks at a config file's tree after it has bound without error, for findings that are not
     * errors (a value that is valid but probably not what was meant).
     */
    @FunctionalInterface
    public interface TreeInspector
    {
        /**
         * @param root      the interpolated tree, as it was bound
         * @param positions where each scalar of {@code root} was written
         */
        void inspect(JsonNode root, YamlSourcePositions positions);
    }

    /**
     * As {@link #load(ObjectMapper, Path, Class)}, then hands the bound tree to {@code inspector}.
     */
    public static <T> T load(final ObjectMapper mapper, final Path yamlFile, final Class<T> type, final TreeInspector inspector)
    {
        final String contents;
        try
        {
            contents = Files.readString(yamlFile);
        }
        catch (final CharacterCodingException e)
        {
            // As the routes file: a malformed file is refused as a problem in it, not a stack trace
            throw new ConfigurationException("is not valid UTF-8").in(yamlFile, null);
        }
        catch (IOException e)
        {
            throw new UncheckedIOException(e);
        }
        return load(mapper, yamlFile, contents, type, (root, positions) ->
        {
        }, inspector);
    }

    /**
     * As {@link #load(ObjectMapper, Path, Class, TreeInspector)}, from {@code contents} already
     * read from {@code yamlFile}, and with {@code beforeBinding} run on the interpolated tree
     * before it is bound. That is the one place to refuse what binding cannot see: a record
     * cannot tell a key written as {@code null} from one left out, and an unknown key fails with
     * Jackson's generic message where a removed one deserves its replacement's name.
     * {@code beforeBinding} refuses by throwing {@link ConfigurationException}.
     */
    public static <T> T load(final ObjectMapper mapper, final Path yamlFile, final String contents, final Class<T> type, final TreeInspector beforeBinding, final TreeInspector inspector)
    {
        final JsonNode root = readTree(mapper, yamlFile, contents);
        final YamlSourcePositions positions = new YamlSourcePositions(mapper, contents);
        final ConfigSource source = new ConfigSource(root, positions);
        try
        {
            interpolateTree(root, JsonPointer.empty(), source);
            beforeBinding.inspect(root, positions);
            final T value = mapper.treeToValue(root, type);
            inspector.inspect(root, positions);
            return value;
        }
        catch (final ConfigurationException e)
        {
            throw e.in(yamlFile, source);
        }
        catch (final DatabindException e)
        {
            throw new ConfigurationException(List.of(ConfigMessages.problemOf(e, root, JsonPointer.empty(), source, null))).in(yamlFile, source);
        }
    }

    /**
     * Validates {@code config}, loaded from {@code file} with {@code mapper}, and refuses it with
     * every problem shown at its line in the file.
     */
    public static void validate(final ObjectMapper mapper, final Path file, final ValidatableConfig config)
    {
        final ValidationResult result = new ValidationResult();
        config.validate(result);
        try
        {
            result.throwIfInvalid();
        }
        catch (final ConfigurationException e)
        {
            throw inFile(mapper, e, file);
        }
    }

    /**
     * @return {@code e} as problems in {@code file}, each shown at its line in it, for a check
     * that runs on a file's bound value after loading succeeded. The file is read again only
     * then: a file that is valid is parsed once.
     */
    public static ConfigurationException inFile(final ObjectMapper mapper, final ConfigurationException e, final Path file)
    {
        if (e.file().isPresent())
        {
            return e;
        }
        try
        {
            final String contents = Files.readString(file);
            return e.in(file, new ConfigSource(treeAsWritten(mapper, contents), new YamlSourcePositions(mapper, contents)));
        }
        catch (final IOException | RuntimeException readFailure)
        {
            return e.in(file, null);
        }
    }

    /**
     * @return the tree of {@code contents}, refused with the YAML parser's own explanation and
     * the position it stopped at when the text is not YAML
     */
    public static JsonNode readTree(final ObjectMapper mapper, final Path yamlFile, final String contents)
    {
        final long length = contents.codePoints().count();
        if (length > MAX_CHARACTERS)
        {
            // The YAML parser's own limit, refused in r7's words before the parser names it
            throw new ConfigurationException(List.of(new ConfigProblem(null, null, "a config file holds at most " + MAX_CHARACTERS
                    + " characters; this one has " + length))).in(yamlFile, null);
        }
        try
        {
            final ConfigProblem shape = shapeProblem(mapper, contents);
            if (shape != null)
            {
                throw new ConfigurationException(List.of(shape)).in(yamlFile, null);
            }
            return treeAsWritten(mapper, contents);
        }
        catch (final NumberTooLong e)
        {
            throw new ConfigurationException(List.of(e.problem)).in(yamlFile, null);
        }
        catch (final JacksonYAMLParseException e)
        {
            throw new ConfigurationException(List.of(syntaxProblem(e))).in(yamlFile, null);
        }
        catch (final StreamReadException | StreamConstraintsException e)
        {
            // A limit checked only as a value is read, such as a number with too many digits
            throw new ConfigurationException(List.of(limitProblem(e))).in(yamlFile, null);
        }
    }

    /**
     * @return the tree of {@code contents} as Jackson reads it, except that a float stays the
     * text it was written as. No setting is a float that text would not serve: a {@code Double}
     * reads the text, and a text setting keeps {@code 1.10} and {@code 1e3} as written where a
     * {@code double} made them {@code 1.1} and {@code 1000.0}. Without {@link #readTree}'s
     * refusals: for reading a file again that has already been read, to place its problems.
     */
    public static JsonNode treeAsWritten(final ObjectMapper mapper, final String contents)
    {
        try (JsonParser parser = mapper.createParser(contents))
        {
            if (parser.nextToken() == null)
            {
                return mapper.readTree(contents);
            }
            return node(parser, mapper.getNodeFactory());
        }
    }

    /**
     * A whole number longer than the parser reads, at its place: Jackson's own refusal names its
     * constraint class and has no position.
     */
    private static final class NumberTooLong extends RuntimeException
    {
        private final transient ConfigProblem problem;

        private NumberTooLong(final ConfigProblem problem)
        {
            super(problem.message(), null, false, false);
            this.problem = problem;
        }
    }

    private static JsonNode node(final JsonParser parser, final JsonNodeFactory nodes)
    {
        return switch (parser.currentToken())
        {
            case START_OBJECT ->
            {
                final ObjectNode object = nodes.objectNode();
                while (parser.nextToken() == JsonToken.PROPERTY_NAME)
                {
                    final String name = parser.currentName();
                    parser.nextToken();
                    object.set(name, node(parser, nodes));
                }
                yield object;
            }
            case START_ARRAY ->
            {
                final ArrayNode array = nodes.arrayNode();
                while (parser.nextToken() != JsonToken.END_ARRAY)
                {
                    array.add(node(parser, nodes));
                }
                yield array;
            }
            case VALUE_STRING, VALUE_NUMBER_FLOAT -> nodes.stringNode(parser.getString());
            case VALUE_NUMBER_INT ->
            {
                final int max = parser.streamReadConstraints().getMaxNumberLength();
                if (parser.getString().length() > max)
                {
                    throw new NumberTooLong(new ConfigProblem(null, positionOf(parser), "invalid YAML: a number longer than " + max + " characters"));
                }
                yield switch (parser.getNumberType())
                {
                    case INT -> nodes.numberNode(parser.getIntValue());
                    case LONG -> nodes.numberNode(parser.getLongValue());
                    default -> nodes.numberNode(parser.getBigIntegerValue());
                };
            }
            case VALUE_TRUE -> nodes.booleanNode(true);
            case VALUE_FALSE -> nodes.booleanNode(false);
            case VALUE_NULL -> nodes.nullNode();
            default -> nodes.pojoNode(parser.getEmbeddedObject());
        };
    }

    /**
     * @return what valid YAML holds that a config file cannot, at its position, or null.
     * <ul>
     *     <li>An alias: Jackson reads {@code *name} as the text {@code "name"}, so
     *     {@code use: *base} would bind the anchor's name where its value was meant, and
     *     {@code <<: *base} would merge nothing, both without a word.</li>
     *     <li>A second document: one file is one config, and Jackson would refuse it with its own
     *     exception, naming its own types.</li>
     *     <li>A tag other than {@code !!str}: {@code !!binary}, {@code !!float x} or a malformed
     *     {@code !!int} escaped as Jackson's exceptions, the others changed a value's type in ways
     *     no setting needs. Plain YAML already says {@code 8080}, {@code true} and {@code null}.</li>
     * </ul>
     */
    private static ConfigProblem shapeProblem(final ObjectMapper mapper, final String contents)
    {
        final ConfigProblem tag = tagProblem(contents);
        final ConfigProblem token;
        try
        {
            token = tokenProblem(mapper, contents);
        }
        catch (final JacksonYAMLParseException e)
        {
            // The tag came before the text stopped being YAML: the events that found it were read
            if (tag != null)
            {
                return tag;
            }
            throw e;
        }
        return earlier(tag, token);
    }

    private static ConfigProblem earlier(final ConfigProblem a, final ConfigProblem b)
    {
        if (a == null || b == null)
        {
            return a == null ? b : a;
        }
        final YamlSourcePositions.Position pa = a.position();
        final YamlSourcePositions.Position pb = b.position();
        if (pa == null || pb == null)
        {
            return pa == null ? b : a;
        }
        final boolean bFirst = pb.line() < pa.line() || (pb.line() == pa.line() && pb.column() < pa.column());
        return bFirst ? b : a;
    }

    /**
     * @return the first tag other than {@code !!str} on a scalar or {@code !} anywhere, read
     * from the YAML events themselves: Jackson's tokens give a mapping's first key the mapping's
     * tag and none of its own, so {@code !custom a: 1} would pass where {@code !custom b} on a
     * later key is refused, and a key's legal {@code !!str} looked like a tag on a collection
     */
    private static ConfigProblem tagProblem(final String contents)
    {
        try
        {
            for (final Event event : new Parse(LoadSettings.builder().build()).parseString(contents))
            {
                final Optional<String> tag;
                final boolean scalar;
                if (event instanceof ScalarEvent scalarEvent)
                {
                    tag = scalarEvent.getTag();
                    scalar = true;
                }
                else if (event instanceof CollectionStartEvent collection)
                {
                    tag = collection.getTag();
                    scalar = false;
                }
                else
                {
                    continue;
                }
                if (tag.isPresent() && !tag.get().equals("!") && !(scalar && tag.get().equals(STR_TAG)))
                {
                    final YamlSourcePositions.Position position = event.getStartMark()
                            .map(mark -> new YamlSourcePositions.Position(mark.getLine() + 1, mark.getColumn() + 1))
                            .orElse(null);
                    return new ConfigProblem(null, position, shorthand(tag.get()) + " is a YAML tag, which r7 does not read; write the value without it");
                }
            }
            return null;
        }
        catch (final YamlEngineException | IllegalArgumentException e)
        {
            // Not YAML from here on (a malformed number in a directive or an escape is a
            // NumberFormatException): the token pass reports it in the parser's words
            return null;
        }
    }

    /**
     * How deep mappings and lists may nest. No config comes near it, and Jackson's own limit
     * (500) is refused in its own words with no position.
     */
    static final int MAX_NESTING = 100;

    /**
     * How many characters (code points) a config file may hold: the YAML parser's default
     * document limit, 3 MiB, which it reports as "The incoming YAML document exceeds the limit"
     * at wherever it had read to.
     */
    static final int MAX_CHARACTERS = 3 * 1024 * 1024;

    private static ConfigProblem tokenProblem(final ObjectMapper mapper, final String contents)
    {
        try (JsonParser parser = mapper.createParser(contents))
        {
            int depth = 0;
            boolean root = false;
            JsonToken token;
            while ((token = parser.nextToken()) != null)
            {
                if (depth == 0)
                {
                    if (root)
                    {
                        return new ConfigProblem(null, positionOf(parser), "a second YAML document starts here; a config file holds one");
                    }
                    root = true;
                }
                if (parser instanceof YAMLParser yaml)
                {
                    if (yaml.isCurrentAlias())
                    {
                        return new ConfigProblem(null, positionOf(parser), "*" + parser.getString()
                                + " is an alias, which r7 does not read; write the value out in full");
                    }
                }
                if (token.isStructStart())
                {
                    depth++;
                    if (depth > MAX_NESTING)
                    {
                        return new ConfigProblem(null, positionOf(parser), "invalid YAML: nested more than " + MAX_NESTING + " levels deep");
                    }
                }
                else if (token.isStructEnd())
                {
                    depth--;
                }
            }
            return null;
        }
        catch (final JacksonYAMLParseException e)
        {
            if (e.getCause() instanceof YamlVersionException)
            {
                // The parser names the version as its toString(), Version{major=2, minor=0},
                // at whatever it read last
                final ConfigProblem version = versionProblem(contents);
                if (version != null)
                {
                    return version;
                }
            }
            throw e;
        }
        catch (final StreamReadException | StreamConstraintsException e)
        {
            // A limit the parser enforces as it reads, such as nesting deeper than it allows
            return limitProblem(e);
        }
    }

    /**
     * @return the first {@code %YAML} directive naming a major version other than 1, at the
     * directive, or null
     */
    private static ConfigProblem versionProblem(final String contents)
    {
        final LoadSettings settings = LoadSettings.builder().build();
        try
        {
            final ScannerImpl scanner = new ScannerImpl(settings, new StreamReader(settings, contents));
            while (scanner.hasNext())
            {
                final Token token = scanner.next();
                if (token instanceof DirectiveToken<?> directive && DirectiveToken.YAML_DIRECTIVE.equals(directive.getName()))
                {
                    final List<?> version = directive.getValue().orElse(List.of());
                    if (version.size() == 2 && !Integer.valueOf(1).equals(version.get(0)))
                    {
                        final YamlSourcePositions.Position position = token.getStartMark()
                                .map(mark -> new YamlSourcePositions.Position(mark.getLine() + 1, mark.getColumn() + 1))
                                .orElse(null);
                        return new ConfigProblem(null, position, "invalid YAML: %YAML " + version.get(0) + "." + version.get(1)
                                + " is a version r7 does not read; write a 1.x version or leave the directive out");
                    }
                }
            }
            return null;
        }
        catch (final YamlEngineException | IllegalArgumentException e)
        {
            return null;
        }
    }

    private static ConfigProblem limitProblem(final JacksonException e)
    {
        final TokenStreamLocation location = e.getLocation();
        return new ConfigProblem(null, location == null ? null : new YamlSourcePositions.Position(location.getLineNr(), location.getColumnNr()),
                "invalid YAML: " + e.getOriginalMessage());
    }

    private static final String CORE_TAGS = "tag:yaml.org,2002:";
    private static final String STR_TAG = CORE_TAGS + "str";

    /**
     * @return {@code tag} as an author writes it: {@code !!int} for the core schema's
     */
    private static String shorthand(final String tag)
    {
        return tag.startsWith(CORE_TAGS) ? "!!" + tag.substring(CORE_TAGS.length()) : tag;
    }

    private static YamlSourcePositions.Position positionOf(final JsonParser parser)
    {
        final TokenStreamLocation location = parser.currentTokenLocation();
        return new YamlSourcePositions.Position(location.getLineNr(), location.getColumnNr());
    }

    /**
     * @return the YAML parser's explanation of {@code e}, at the position where it found the
     * problem, and with where the construct it was reading began
     */
    public static ConfigProblem syntaxProblem(final JacksonYAMLParseException e)
    {
        if (e.getCause() instanceof MarkedYamlEngineException marked)
        {
            final StringBuilder message = new StringBuilder("invalid YAML: ");
            if (marked.getContext() != null)
            {
                message.append(marked.getContext());
                marked.getContextMark().ifPresent(mark -> message.append(" started at line ").append(mark.getLine() + 1)
                        .append(", column ").append(mark.getColumn() + 1));
                message.append(", ");
            }
            message.append(marked.getProblem());
            final YamlSourcePositions.Position position = marked.getProblemMark()
                    .map(mark -> new YamlSourcePositions.Position(mark.getLine() + 1, mark.getColumn() + 1))
                    .orElse(null);
            return new ConfigProblem(null, position, message.toString());
        }
        final TokenStreamLocation location = e.getLocation();
        return new ConfigProblem(null, location == null ? null : new YamlSourcePositions.Position(location.getLineNr(), location.getColumnNr()),
                "invalid YAML: " + e.getOriginalMessage());
    }

    /**
     * Interpolates {@code root} in place, as loading does: for a tree read again to show
     * problems found after loading at their lines, whose paths name routes by their ids as
     * interpolated.
     *
     * @throws ConfigurationException for a reference that cannot be resolved
     */
    public static void interpolate(final JsonNode root)
    {
        interpolateTree(root, JsonPointer.empty(), new ConfigSource(root, null));
    }

    /**
     * Interpolates every textual scalar in the tree in place. Object keys are left untouched -
     * only values carry operator-supplied content that env interpolation is for.
     */
    private static void interpolateTree(final JsonNode node, final JsonPointer pointer, final ConfigSource source)
    {
        if (node instanceof ObjectNode objectNode)
        {
            for (final var entry : objectNode.properties())
            {
                final JsonPointer child = pointer.appendProperty(entry.getKey());
                interpolateChild(objectNode::set, entry.getKey(), entry.getValue(), child, source);
            }
        }
        else if (node instanceof ArrayNode arrayNode)
        {
            for (int i = 0; i < arrayNode.size(); i++)
            {
                final int index = i;
                interpolateChild((key, value) -> arrayNode.set(index, value), null, arrayNode.get(i), pointer.appendIndex(i), source);
            }
        }
    }

    private interface NodeSetter
    {
        void set(String key, JsonNode value);
    }

    private static void interpolateChild(final NodeSetter setter, final String key, final JsonNode value, final JsonPointer pointer, final ConfigSource source)
    {
        if (value.isString())
        {
            final String interpolated;
            try
            {
                interpolated = EnvInterpolator.interpolate(value.asString());
            }
            catch (final ConfigurationException e)
            {
                throw e.under(source.pathOf(pointer));
            }
            setter.set(key, StringNode.valueOf(interpolated));
        }
        else
        {
            interpolateTree(value, pointer, source);
        }
    }

    /**
     * Renders a Jackson reference path the way the YAML is navigated: {@code routes[0].upstream.targets[1].url}.
     * A property after a list index still needs its dot; leaving it out ({@code routes[0]upstrem})
     * made the very errors meant to point at a typo look like one themselves.
     */
    public static String formatPath(final List<JacksonException.Reference> path)
    {
        final StringBuilder sb = new StringBuilder();
        for (final JacksonException.Reference ref : path)
        {
            if (ref.getPropertyName() != null)
            {
                if (!sb.isEmpty())
                {
                    sb.append('.');
                }
                sb.append(ref.getPropertyName());
            }
            else if (ref.getIndex() >= 0)
            {
                sb.append('[').append(ref.getIndex()).append(']');
            }
        }
        return sb.toString();
    }

    public static final class HumanDurationDeserializer extends StdDeserializer<Duration>
    {
        public HumanDurationDeserializer()
        {
            super(Duration.class);
        }

        @Override
        public Duration deserialize(final JsonParser p, final DeserializationContext ctxt)
        {
            if (!p.currentToken().isScalarValue())
            {
                return (Duration) ctxt.handleUnexpectedToken(Duration.class, p);
            }
            return HumanUnits.parseDuration(p.getString());
        }
    }

    public static final class HumanDataSizeDeserializer extends StdDeserializer<DataSize>
    {
        public HumanDataSizeDeserializer()
        {
            super(DataSize.class);
        }

        @Override
        public DataSize deserialize(final JsonParser p, final DeserializationContext ctxt)
        {
            if (!p.currentToken().isScalarValue())
            {
                return (DataSize) ctxt.handleUnexpectedToken(DataSize.class, p);
            }
            return HumanUnits.parseDataSize(p.getString());
        }
    }

    private static final Pattern WHOLE = Pattern.compile("[-+]?[0-9]+");
    private static final Pattern DECIMAL = Pattern.compile("[-+]?([0-9]+(\\.[0-9]*)?|\\.[0-9]+)([eE][-+]?[0-9]+)?");

    @FunctionalInterface
    private interface ScalarReader<T>
    {
        /**
         * @return the value of the scalar at {@code parser}, or null when it is not one
         */
        T read(JsonParser parser);
    }

    private static <T> void addWholeNumber(final SimpleModule module, final Class<T> type, final long min, final long max, final Function<Long, ?> narrow)
    {
        addStrict(module, type, parser -> wholeNumber(parser, min, max, narrow));
    }

    @SuppressWarnings("unchecked")
    private static <T> void addStrict(final SimpleModule module, final Class<T> type, final ScalarReader<?> reader)
    {
        module.addDeserializer(type, (ValueDeserializer<T>) new StrictScalarDeserializer<>(type, reader));
    }

    /**
     * A whole number written as one, or as text holding one (an interpolated {@code ${PORT:8080}}
     * is text). Jackson read {@code 1.5} as 1, {@code ''} as no value at all, and a number out of
     * range as an exception naming its own types.
     */
    private static Object wholeNumber(final JsonParser parser, final long min, final long max, final Function<Long, ?> narrow)
    {
        final String written;
        if (parser.currentToken() == JsonToken.VALUE_NUMBER_INT)
        {
            written = parser.getBigIntegerValue().toString();
        }
        else if (parser.currentToken() == JsonToken.VALUE_STRING && WHOLE.matcher(parser.getString().strip()).matches())
        {
            written = parser.getString().strip();
        }
        else
        {
            return null;
        }
        final BigInteger value = new BigInteger(written);
        if (value.compareTo(BigInteger.valueOf(max)) > 0)
        {
            throw new ConfigurationException(written + " is too large; the largest allowed is " + max);
        }
        if (value.compareTo(BigInteger.valueOf(min)) < 0)
        {
            throw new ConfigurationException(written + " is too small; the smallest allowed is " + min);
        }
        return narrow.apply(value.longValue());
    }

    /**
     * {@code true} or {@code false}, or text that says one of them in any case. Jackson read any
     * number as a boolean (0 is false, every other number true) and {@code ''} as no value.
     */
    private static Boolean readBoolean(final JsonParser parser)
    {
        return switch (parser.currentToken())
        {
            case VALUE_TRUE -> Boolean.TRUE;
            case VALUE_FALSE -> Boolean.FALSE;
            case VALUE_STRING ->
            {
                // In ASCII: equalsIgnoreCase also folds U+017F (long s), so 'falſe' was false
                final String text = parser.getString().strip().toLowerCase(Locale.ROOT);
                yield text.equals("true") ? Boolean.TRUE : text.equals("false") ? Boolean.FALSE : null;
            }
            default -> null;
        };
    }

    /**
     * A number with or without a fraction, written as one or as text: never {@code NaN} or an
     * infinity, which Java's own parsing would take from text such as {@code Infinity}.
     */
    private static Double readDecimal(final JsonParser parser)
    {
        final String written = switch (parser.currentToken())
        {
            case VALUE_NUMBER_INT, VALUE_NUMBER_FLOAT -> parser.getString();
            case VALUE_STRING -> parser.getString().strip();
            default -> null;
        };
        if (written == null || !DECIMAL.matcher(written).matches())
        {
            return null;
        }
        final double value = Double.parseDouble(written);
        if (Double.isInfinite(value))
        {
            throw new ConfigurationException(written + " is too large a number");
        }
        return value;
    }

    /**
     * Reads a scalar with {@code reader} and refuses anything else as Jackson refuses a value of
     * the wrong shape. A null, a missing value and an empty one are Jackson's own: for a
     * primitive, null is refused and a missing value is the default.
     */
    private static final class StrictScalarDeserializer<T> extends StdDeserializer<T>
    {
        private final ScalarReader<?> reader;
        private final ValueDeserializer<?> standard;

        private StrictScalarDeserializer(final Class<T> type, final ScalarReader<?> reader)
        {
            super(type);
            this.reader = reader;
            this.standard = NumberDeserializers.find(type);
        }

        @Override
        @SuppressWarnings("unchecked")
        public T deserialize(final JsonParser p, final DeserializationContext ctxt)
        {
            final Object value = reader.read(p);
            if (value == null)
            {
                return (T) ctxt.handleUnexpectedToken(handledType(), p);
            }
            return (T) value;
        }

        @Override
        public Object getNullValue(final DeserializationContext ctxt)
        {
            return standard.getNullValue(ctxt);
        }

        @Override
        public AccessPattern getNullAccessPattern()
        {
            return standard.getNullAccessPattern();
        }

        @Override
        public Object getAbsentValue(final DeserializationContext ctxt)
        {
            return standard.getAbsentValue(ctxt);
        }

        @Override
        public Object getEmptyValue(final DeserializationContext ctxt)
        {
            return standard.getEmptyValue(ctxt);
        }

        @Override
        public LogicalType logicalType()
        {
            return standard.logicalType();
        }
    }

    /**
     * Refuses a number for an enum before Jackson reads it as a constant's place in the
     * declaration: {@link EnumFeature#FAIL_ON_NUMBERS_FOR_ENUMS} refuses it only once read, and
     * a number past an {@code int} escaped as an exception naming Jackson's own types.
     */
    private static final class NoNumbersForEnums extends DelegatingDeserializer
    {
        private NoNumbersForEnums(final ValueDeserializer<?> delegate)
        {
            super(delegate);
        }

        @Override
        protected ValueDeserializer<?> newDelegatingInstance(final ValueDeserializer<?> delegate)
        {
            return new NoNumbersForEnums(delegate);
        }

        @Override
        public Object deserialize(final JsonParser p, final DeserializationContext ctxt)
        {
            if (p.currentToken() == JsonToken.VALUE_NUMBER_INT || p.currentToken() == JsonToken.VALUE_NUMBER_FLOAT)
            {
                return ctxt.handleUnexpectedToken(_delegatee.handledType(), p);
            }
            return _delegatee.deserialize(p, ctxt);
        }
    }
}
