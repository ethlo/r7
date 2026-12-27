package com.ethlo.r7.helidon;

import com.ethlo.r7.api.ClientRequestGatewayExchange;
import com.ethlo.r7.api.ClientRequestGatewayFilter;
import com.ethlo.r7.api.ClientResponseGatewayExchange;
import com.ethlo.r7.api.ClientResponseGatewayFilter;
import com.ethlo.r7.api.GatewayFilter;
import com.ethlo.r7.api.UpstreamRequestGatewayExchange;
import com.ethlo.r7.api.UpstreamRequestGatewayFilter;
import com.ethlo.r7.doc.Description;
import com.ethlo.r7.spi.FilterCreationContext;
import com.ethlo.r7.spi.GatewayFilterFactory;
import com.ethlo.r7.util.ValidatorUtils;
import com.ethlo.r7.validation.ValidatableConfig;
import com.ethlo.r7.validation.ValidationResult;

/**
 * A plugin with a bug: throws in the phase it is configured for.
 */
@Description("Throws in the configured phase.")
public final class FailingFilterFactory implements GatewayFilterFactory<FailingFilterFactory.Config>
{
    private static final String NAME = "Failing";

    public enum Phase
    {
        REQUEST, UPSTREAM, RESPONSE
    }

    public record Config(@Description("The phase to fail in.") Phase phase) implements ValidatableConfig
    {
        @Override
        public void validate(final ValidationResult result)
        {
            new ValidatorUtils(result).required("phase", this.phase());
        }
    }

    @Override
    public String name()
    {
        return NAME;
    }

    @Override
    public Class<Config> configClass()
    {
        return Config.class;
    }

    @Override
    public GatewayFilter create(final Config config, final FilterCreationContext context)
    {
        return switch (config.phase())
        {
            case REQUEST -> new OnRequest();
            case UPSTREAM -> new OnUpstream();
            case RESPONSE -> new OnResponse();
        };
    }

    private static final class OnRequest implements ClientRequestGatewayFilter
    {
        @Override
        public String name()
        {
            return NAME;
        }

        @Override
        public String summary()
        {
            return "always";
        }

        @Override
        public void onClientRequest(final ClientRequestGatewayExchange exchange)
        {
            throw new IllegalStateException("failing on purpose");
        }
    }

    private static final class OnUpstream implements UpstreamRequestGatewayFilter
    {
        @Override
        public String name()
        {
            return NAME;
        }

        @Override
        public String summary()
        {
            return "always";
        }

        @Override
        public void onUpstreamRequest(final UpstreamRequestGatewayExchange exchange)
        {
            throw new IllegalStateException("failing on purpose");
        }
    }

    private static final class OnResponse implements ClientResponseGatewayFilter
    {
        @Override
        public String name()
        {
            return NAME;
        }

        @Override
        public String summary()
        {
            return "always";
        }

        @Override
        public void onClientResponse(final ClientResponseGatewayExchange exchange)
        {
            throw new IllegalStateException("failing on purpose");
        }
    }
}
