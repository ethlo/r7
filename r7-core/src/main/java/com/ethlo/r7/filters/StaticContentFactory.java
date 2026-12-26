package com.ethlo.r7.filters;

import java.io.IOException;
import java.nio.file.Files;
import java.nio.file.InvalidPathException;
import java.nio.file.Path;
import java.util.Arrays;
import java.util.HashSet;
import java.util.List;
import java.util.Optional;
import java.util.Set;

import com.ethlo.r7.api.ShortInfo;
import com.ethlo.r7.api.StateKey;
import com.ethlo.r7.api.UpstreamRequestGatewayExchange;
import com.ethlo.r7.api.UpstreamRequestGatewayFilter;
import com.ethlo.r7.doc.DefaultValue;
import com.ethlo.r7.doc.Description;
import com.ethlo.r7.doc.Nullable;
import com.ethlo.r7.spi.FilterCreationContext;
import com.ethlo.r7.spi.GatewayFilterFactory;
import com.ethlo.r7.util.ShortCircuitGatewayResponse;
import com.ethlo.r7.util.ValidatorUtils;
import com.ethlo.r7.util.constants.HttpStatuses;
import com.ethlo.r7.validation.ValidatableConfig;
import com.ethlo.r7.validation.ValidationResult;
import com.google.auto.service.AutoService;

@SuppressWarnings("rawtypes")
@AutoService(GatewayFilterFactory.class)
@Description("Serves static files from local directories, the first that has a file answering.")
public final class StaticContentFactory implements GatewayFilterFactory<StaticContentFactory.Config>
{
    /**
     * Functional handoff to the server, telling it which base directory (and options) to serve
     * the response from. Deliberately a {@link StateKey} attachment,
     * not an {@code attributes()} entry - this is routing state, not telemetry, and must not
     * leak the server's filesystem layout into the journal/log output.
     */
    public static final StateKey<StaticServeRequest> STATIC_SERVE_REQUEST_KEY = new StateKey<>("serve_static.request");
    private static final String FILTER_NAME = "StaticContent";

    /**
     * @param directories      the directories to serve files from, the first that has a file winning
     * @param followSymlinks   whether to follow symbolic links when resolving files
     * @param serveHiddenFiles whether a path segment starting with '.' may be served
     * @param fallback         the file, relative to the directories, served for a path none of them has; null for 404
     */
    public record StaticServeRequest(List<Path> directories, boolean followSymlinks, boolean serveHiddenFiles, String fallback)
    {
        /**
         * Whether {@code relativePath} names a hidden file or directory: any segment starting with
         * '.', such as {@code .env} or {@code .git/config}. {@code .well-known/} is not hidden -
         * RFC 8615 puts ACME challenges and security.txt there.
         */
        private static final String WELL_KNOWN = ".well-known";

        public static boolean isHidden(final String relativePath)
        {
            int segmentStart = 0;
            final int len = relativePath.length();
            for (int i = 0; i <= len; i++)
            {
                if (i == len || relativePath.charAt(i) == '/')
                {
                    final int length = i - segmentStart;
                    final boolean wellKnown = length == WELL_KNOWN.length() && relativePath.startsWith(WELL_KNOWN, segmentStart);
                    if (length > 0 && relativePath.charAt(segmentStart) == '.' && !wellKnown)
                    {
                        return true;
                    }
                    segmentStart = i + 1;
                }
            }
            return false;
        }
    }

    @Override
    public String name()
    {
        return FILTER_NAME;
    }

    @Override
    public Class<Config> configClass()
    {
        return Config.class;
    }

    @Override
    public UpstreamRequestGatewayFilter create(final Config config, final FilterCreationContext filterCreationContext)
    {
        return new GF(config);
    }

    public record Config(
            @Description("The directories to serve files from, in order: a request is answered by the first one that " +
                    "has the file, or a welcome file for the directory asked for, so a higher directory overrides a lower " +
                    "one file by file. One directory is a list of one.")
            List<Path> directories,

            @Nullable
            @Description("Whether to follow symbolic links found under the directories when resolving a file. " +
                    "A listed directory may itself be a symlink (e.g. an atomically swapped 'current' release) " +
                    "without this; enable it only to follow links to files or directories inside them.")
            @DefaultValue("false")
            Boolean followSymlinks,

            @Nullable
            @Description("Whether to serve files and directories whose name starts with '.' (e.g. .env, .git/). " +
                    "Disabled by default, in which case such a request is answered 404; .well-known/ is always served.")
            @DefaultValue("false")
            Boolean serveHiddenFiles,

            @Nullable
            @Description("A file, relative to the directories and looked up in their order, served with 200 for a path " +
                    "none of them has, instead of 404: index.html for a single-page app whose routes the browser handles.")
            String fallback) implements ValidatableConfig
    {
        @Override
        public Boolean serveHiddenFiles()
        {
            return Optional.ofNullable(this.serveHiddenFiles).orElse(false);
        }

        @Override
        public Boolean followSymlinks()
        {
            return Optional.ofNullable(this.followSymlinks).orElse(false);
        }

        @Override
        public void validate(final ValidationResult result)
        {
            final ValidatorUtils validator = new ValidatorUtils(result);
            validator.required("directories", this.directories).ifValid(() ->
            {
                if (this.directories.isEmpty())
                {
                    validator.invalid("directories", "[]", "List at least one directory");
                    return;
                }
                validator.noEmptyEntries("directories", this.directories, "a directory");
                final Set<Path> seen = new HashSet<>();
                for (final Path directory : this.directories)
                {
                    if (directory == null)
                    {
                        continue;
                    }
                    if (!Files.isDirectory(directory))
                    {
                        validator.invalid("directories", directory.toString(), "Directory " + directory.toAbsolutePath() + " not found");
                    }
                    else if (!seen.add(realPath(directory)))
                    {
                        validator.invalid("directories", directory.toString(), "Directory " + directory.toAbsolutePath() + " is listed more than once");
                    }
                }
                if (this.fallback != null && !result.hasErrors())
                {
                    validateFallback(this, validator);
                }
            });
        }
    }

    private static void validateFallback(final Config config, final ValidatorUtils validator)
    {
        final String file = config.fallback();
        final Path relative = relativeFile(file);
        if (relative == null)
        {
            validator.invalid("fallback", file, "Must name a file relative to the directories, such as index.html");
        }
        else if (!config.serveHiddenFiles() && StaticServeRequest.isHidden(file))
        {
            validator.invalid("fallback", file, "Names a hidden file, which this route does not serve");
        }
        else if (config.directories().stream().noneMatch(directory -> Files.isRegularFile(directory.resolve(relative))))
        {
            validator.invalid("fallback", file, "No directory has " + file);
        }
        else if (config.directories().stream().noneMatch(directory -> servable(directory, relative, config.followSymlinks())))
        {
            validator.invalid("fallback", file, "Reached only through a symlink, which this route does not follow");
        }
    }

    /**
     * {@code file} as a path under a directory, or null when it is empty, absolute, names a
     * directory, has an empty or {@code ..} segment, or is no valid path at all.
     */
    private static Path relativeFile(final String file)
    {
        if (file.isEmpty() || file.endsWith("/") || Arrays.stream(file.split("/")).anyMatch(segment -> segment.isEmpty() || segment.equals("..")))
        {
            return null;
        }
        try
        {
            final Path path = Path.of(file);
            return path.isAbsolute() || path.getRoot() != null || path.normalize().startsWith("..") ? null : path;
        }
        catch (InvalidPathException exc)
        {
            return null;
        }
    }

    /**
     * Whether {@code file} is a regular file under {@code directory} that the server would serve,
     * by the same symlink rule as its lookup.
     */
    private static boolean servable(final Path directory, final Path file, final boolean followSymlinks)
    {
        final Path resolved = directory.resolve(file);
        if (!followSymlinks)
        {
            Path current = directory;
            for (final Path segment : file)
            {
                current = current.resolve(segment);
                if (Files.isSymbolicLink(current))
                {
                    return false;
                }
            }
        }
        return Files.isRegularFile(resolved);
    }

    private static Path realPath(final Path directory)
    {
        try
        {
            return directory.toRealPath();
        }
        catch (IOException exc)
        {
            return directory.toAbsolutePath().normalize();
        }
    }

    private static final class GF implements UpstreamRequestGatewayFilter, ShortInfo
    {
        private final StaticServeRequest request;

        public GF(final Config config)
        {
            this.request = new StaticServeRequest(List.copyOf(config.directories()), config.followSymlinks(), config.serveHiddenFiles(), config.fallback());
        }

        @Override
        public String name()
        {
            return FILTER_NAME;
        }

        @Override
        public String summary()
        {
            return FILTER_NAME;
        }

        @Override
        public void onUpstreamRequest(final UpstreamRequestGatewayExchange exchange)
        {
            exchange.setAttachment(STATIC_SERVE_REQUEST_KEY, this.request);
            exchange.shortCircuit(new ShortCircuitGatewayResponse(HttpStatuses.OK, null, null));
        }
    }
}