package com.ethlo.r7.status;

import java.time.Duration;
import java.util.Optional;

import com.ethlo.r7.api.ClientRequestGatewayExchange;
import com.ethlo.r7.api.ClientRequestGatewayFilter;
import com.ethlo.r7.api.ClientResponseGatewayExchange;
import com.ethlo.r7.api.ClientResponseGatewayFilter;
import com.ethlo.r7.api.CompletedGatewayExchange;
import com.ethlo.r7.api.CompletedGatewayFilter;
import com.ethlo.r7.api.GatewayExchange;
import com.ethlo.r7.api.ShortInfo;
import com.ethlo.r7.api.StateKey;
import com.ethlo.r7.server.ServerExchange;
import com.ethlo.r7.spi.FilterCreationContext;
import com.ethlo.r7.spi.GatewayFilterFactory;
import com.ethlo.r7.config.ConfigMessages;
import com.ethlo.r7.util.ValidatorUtils;
import com.ethlo.r7.validation.ValidatableConfig;
import com.ethlo.r7.validation.ValidationResult;

public final class SimpleMetricsFactory implements GatewayFilterFactory<SimpleMetricsFactory.Config>
{
    private static final String FILTER_NAME = "SimpleMetrics";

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
    public ClientResponseGatewayFilter create(final Config config, final FilterCreationContext filterCreationContext)
    {
        final MetricsRegistry metricsRegistry = filterCreationContext.engine().getRequired(MetricsRegistry.class);
        return new GF(metricsRegistry, config);
    }

    public record Config(Duration period, Duration interval) implements ValidatableConfig
    {
        /**
         * The most ticks one window holds: an hour at the default one-second interval.
         */
        public static final int MAX_TICKS = 3600;

        /**
         * The longest tick, so that the longest window, {@link #MAX_TICKS} of them, stays well
         * within what the scheduler counts in milliseconds.
         */
        public static final Duration MAX_INTERVAL = Duration.ofDays(1);

        @Override
        public Duration period()
        {
            return Optional.ofNullable(period).orElse(Duration.ofMinutes(2));
        }

        @Override
        public Duration interval()
        {
            return Optional.ofNullable(interval).orElse(Duration.ofSeconds(1));
        }

        public int capacity()
        {
            return (int) period().dividedBy(interval());
        }

        /**
         * Keeps the window one the buckets can hold: a zero interval fails every request with
         * {@code ArithmeticException}, an interval longer than the period gives a window of no
         * ticks that fails every tick, a window of billions of ticks overflows {@code int} or
         * runs out of memory when the route's first request arrives, and an interval past
         * {@code long} milliseconds fails when the first request schedules its tick. Nothing
         * here divides, so no setting can make the check itself throw.
         */
        @Override
        public void validate(final ValidationResult result)
        {
            new ValidatorUtils(result).requirePositive("interval", interval(), MAX_INTERVAL);
            if (interval().isZero() || interval().isNegative() || interval().compareTo(MAX_INTERVAL) > 0)
            {
                return;
            }
            if (period().compareTo(interval()) < 0)
            {
                new ValidatorUtils(result).invalid("period", period(),
                        "must be at least one interval long (" + ConfigMessages.quote(interval()) + ")");
            }
            else if (period().compareTo(interval().multipliedBy(MAX_TICKS)) > 0)
            {
                new ValidatorUtils(result).invalid("period", period(),
                        "must be at most " + MAX_TICKS + " intervals long (" + ConfigMessages.quote(interval())
                                + " each), the most one window holds; use a longer interval or a shorter period");
            }
        }
    }

    /**
     * The instances that counted an exchange as active, last first.
     */
    private record Started(GF filter, Started before)
    {
        private static final StateKey<Started> KEY = new StateKey<>("simple_metrics.started");

        static boolean contains(final Started head, final GF filter)
        {
            for (Started started = head; started != null; started = started.before)
            {
                if (started.filter == filter)
                {
                    return true;
                }
            }
            return false;
        }
    }

    public static final class GF implements ClientRequestGatewayFilter, ClientResponseGatewayFilter, CompletedGatewayFilter, ShortInfo
    {
        private final MetricsRegistry metricsRegistry;
        private final Config config;

        public GF(final MetricsRegistry metricsRegistry, final Config config)
        {
            this.metricsRegistry = metricsRegistry;
            this.config = config;
        }

        /**
         * Resolved per exchange, by the route that actually matched it, rather than bound once
         * at construction time: when this filter is declared at the root of routes.yaml, one
         * instance is now shared by every route (see M5 in the filter-runtime review), so a
         * bucket fixed at creation would put every route's traffic into whichever single route
         * happened to be in scope when the shared instance was built - the fallback route's own
         * declaration is the one exception, since a fallback runs with the matched route's own
         * started instances (see DefaultGatewayRoute#asFallbackOfThis), not this method.
         * Route-scoped (non-global) declarations still get one instance per route, so this
         * always resolves to the same bucket for them; the lookup is a plain map access, not an
         * allocation.
         */
        private RouteMetricsBucket bucketFor(final GatewayExchange exchange)
        {
            return this.metricsRegistry.getOrCreate(exchange.route().id(), this.config.capacity(), this.config.interval());
        }

        @Override
        public void onClientRequest(final ClientRequestGatewayExchange exchange)
        {
            final RouteMetricsBucket bucket = this.bucketFor(exchange);
            bucket.incrementTotalRequests();
            bucket.incrementActiveRequests();
            exchange.setAttachment(Started.KEY, new Started(this, exchange.getAttachment(Started.KEY)));
        }

        @Override
        public void onClientResponse(final ClientResponseGatewayExchange exchange)
        {
            final ServerExchange serverExchange = (ServerExchange) exchange;
            final RouteMetricsBucket bucket = this.bucketFor(exchange);
            if (serverExchange.isWebsocketUpgraded())
            {
                serverExchange.onConnectionClose(bucket::decrementActiveWsRequests);
                bucket.incrementActiveWsRequests();
                bucket.incrementTotalWsRequests();
            }

            bucket.setLastActiveTime(System.currentTimeMillis());
        }

        @Override
        public void onCompleted(final CompletedGatewayExchange exchange)
        {
            final ServerExchange serverExchange = (ServerExchange) exchange;
            final RouteMetricsBucket bucket = this.bucketFor(exchange);
            // A filter before this one may have ended the request, by refusing it or by failing
            if (Started.contains(exchange.getAttachment(Started.KEY), this))
            {
                bucket.decrementActiveRequests();
            }

            final TrafficMetrics trafficMetrics = serverExchange.trafficMetrics();
            bucket.addTrafficMetrics(
                    trafficMetrics.requestHeaderBytes(),
                    trafficMetrics.requestBodyBytes(),
                    trafficMetrics.responseHeaderBytes(),
                    trafficMetrics.responseBodyBytes(),
                    serverExchange.getJournalBytes(),
                    serverExchange.getDurationNanos()
            );

            final int clientStatus = exchange.clientResponse() != null ? exchange.clientResponse().status() : 0;
            bucket.recordClientStatus(clientStatus);

            // Counted here, not when the upstream phase starts: this filter usually sits at the
            // root, ahead of every route's upstream-phase filters, and a route answered by one
            // of them (StaticContent, ReturnResponse, a refusal) never reaches an upstream.
            if (serverExchange.wasProxied())
            {
                bucket.incrementUpstreamRequests();
            }

            if (serverExchange.hasUpstreamResponse())
            {
                bucket.recordUpstreamStatus(exchange.upstreamResponse().status());
            }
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
    }
}