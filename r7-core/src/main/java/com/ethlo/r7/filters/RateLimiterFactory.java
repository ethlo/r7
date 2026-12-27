package com.ethlo.r7.filters;

import java.net.Inet6Address;
import java.net.InetAddress;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.time.Duration;
import java.util.HexFormat;
import java.util.LinkedHashMap;
import java.util.Map;
import java.util.Optional;
import java.util.StringJoiner;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.LongAdder;

import com.ethlo.r7.config.HumanUnits;
import com.ethlo.r7.api.ClientRequestGatewayExchange;
import com.ethlo.r7.api.ClientRequestGatewayFilter;
import com.ethlo.r7.api.ClientResponseGatewayExchange;
import com.ethlo.r7.api.ClientResponseGatewayFilter;
import com.ethlo.r7.api.ComponentStatus;
import com.ethlo.r7.api.MutableGatewayHeaders;
import com.ethlo.r7.api.ShortInfo;
import com.ethlo.r7.api.StateKey;
import com.ethlo.r7.api.StatusReporting;
import com.ethlo.r7.core.GatewayContextKeys;
import com.ethlo.r7.doc.DefaultValue;
import com.ethlo.r7.doc.Description;
import com.ethlo.r7.doc.Nullable;
import com.ethlo.r7.spi.FilterCreationContext;
import com.ethlo.r7.spi.GatewayFilterFactory;
import com.ethlo.r7.util.ShortCircuitGatewayResponse;
import com.ethlo.r7.util.MutableFastGatewayHeaders;
import com.ethlo.r7.util.ValidatorUtils;
import com.ethlo.r7.util.constants.HttpHeaders;
import com.ethlo.r7.util.constants.HttpStatuses;
import com.ethlo.r7.validation.ValidatableConfig;
import com.ethlo.r7.validation.ValidationResult;
import com.ethlo.r7.util.constants.MediaTypes;
import com.github.benmanes.caffeine.cache.Cache;
import com.github.benmanes.caffeine.cache.Caffeine;
import com.google.auto.service.AutoService;
import io.github.bucket4j.Bandwidth;
import io.github.bucket4j.Bucket;
import io.github.bucket4j.ConsumptionProbe;

@SuppressWarnings("rawtypes")
@AutoService(GatewayFilterFactory.class)
@Description("""
        Local rate-limiter useful for avoiding overload by demanding users""")
public final class RateLimiterFactory implements GatewayFilterFactory<RateLimiterFactory.Config>
{
    private static final byte[] REJECT_PAYLOAD = "Rate limit exceeded".getBytes(StandardCharsets.UTF_8);
    private static final String FILTER_NAME = "RateLimiter";
    private static final StateKey<Remaining> REMAINING_TOKENS_KEY = new StateKey<>("remaining_tokens");

    /**
     * What each limiter that ran on an exchange left in its bucket: a root limiter and a route
     * limiter each report their own capacity with their own remaining tokens.
     */
    private record Remaining(Object owner, long tokens, Remaining next)
    {
        static Long of(final Remaining head, final Object owner)
        {
            for (Remaining r = head; r != null; r = r.next)
            {
                if (r.owner == owner)
                {
                    return r.tokens;
                }
            }
            return null;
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
    public ClientRequestGatewayFilter create(final Config config, final FilterCreationContext filterCreationContext)
    {
        return new GF(config);
    }

    public record Config(@Description("The maximum number of tokens the bucket can hold. This defines the absolute burst limit.")
                         Long capacity,

                         @Description("The number of tokens added to the bucket at the end of every refill period.")
                         Long refillTokens,

                         @Description("The time interval between token refills (e.g., 1s, 500ms).")
                         Duration refillPeriod,

                         @Nullable
                         @Description("The maximum number of distinct client buckets to track in memory. Limits memory consumption under heavy load.")
                         @DefaultValue("10000")
                         Long maxBuckets,

                         @Nullable
                         @Description("How many leading bits of an IPv6 client address identify one client. "
                                 + "A single subscriber is typically assigned a whole /64 and can use any address in it, "
                                 + "so limiting per full address lets one client take as many buckets as it likes.")
                         @DefaultValue("64")
                         Integer ipv6PrefixLength) implements ValidatableConfig
    {
        private static final int DEFAULT_IPV6_PREFIX_LENGTH = 64;

        @Override
        public Integer ipv6PrefixLength()
        {
            return Optional.ofNullable(this.ipv6PrefixLength).orElse(DEFAULT_IPV6_PREFIX_LENGTH);
        }

        private static final long DEFAULT_MAX_BUCKETS = 10_000L;
        private static final long MINIMUM_EXPIRY_TIME_MILLIS = Duration.ofSeconds(30).toMillis();
        /**
         * The largest burst: a client allowed more than four billion requests at once is not rate
         * limited, and the Rust gateway's limiter counts a burst in 32 bits.
         */
        static final long MAX_CAPACITY = 0xFFFF_FFFFL;

        /**
         * How long a bucket stays after its last use: the time an empty bucket takes to refill to
         * capacity, and at least 30 seconds. Dropped sooner, a merely idle client would come back
         * to a fresh full bucket; kept longer, a full bucket is the same as a fresh one.
         */
        public Duration bucketTtl()
        {
            if (this.refillPeriod == null || this.capacity == null || this.refillTokens == null || this.refillTokens <= 0)
            {
                return null;
            }

            try
            {
                // A bucket evicted before it could refill from empty to full hands a returning,
                // merely idle client a brand-new full bucket: its consumed tokens are erased for
                // free. The TTL must therefore cover at least the full-refill time - a fixed
                // multiple of the refill period (the old rule) is only correct when capacity
                // happens to equal refillTokens, and undercounts by exactly that ratio otherwise.
                final long refillPeriods = -Math.floorDiv(-this.capacity, this.refillTokens); // ceil(capacity / refillTokens)
                final long fullRefillMillis = Math.multiplyExact(refillPeriods, this.refillPeriod.toMillis());
                return Duration.ofMillis(Math.max(fullRefillMillis, MINIMUM_EXPIRY_TIME_MILLIS));
            }
            catch (final ArithmeticException e)
            {
                return null;
            }
        }

        @Override
        public Long maxBuckets()
        {
            return Optional.ofNullable(maxBuckets).orElse(DEFAULT_MAX_BUCKETS);
        }

        @Override
        public void validate(final ValidationResult result)
        {
            if (this.ipv6PrefixLength() < 1 || this.ipv6PrefixLength() > 128)
            {
                result.addError("ipv6_prefix_length", "must be between 1 and 128");
            }
            new ValidatorUtils(result)
                    .requirePositive("capacity", capacity())
                    .requirePositive("refill_tokens", refillTokens())
                    .requirePositive("refill_period", refillPeriod())
                    .requirePositive("max_buckets", maxBuckets())
                    .ifValid(() ->
                    {
                        if (capacity() > MAX_CAPACITY)
                        {
                            result.addError("capacity", "must be at most " + MAX_CAPACITY);
                            return;
                        }
                        try
                        {
                            refillPeriod().toNanos();
                        }
                        catch (final ArithmeticException e)
                        {
                            result.addError(
                                    "refill_period",
                                    "must be at most 292 years, the longest period counted in nanoseconds"
                            );
                            return;
                        }
                        // Before the limiter is built: its bucket expiry is this time, and a time
                        // past what nanoseconds count has no expiry to build it with
                        if (fullRefillOverflows())
                        {
                            result.addError(
                                    "capacity",
                                    "capacity / refill_tokens refill periods must come to at most 292 years, the longest time counted in nanoseconds"
                            );
                            return;
                        }
                        try
                        {
                            new GF(this).createNewBucket("_config_test");
                        }
                        catch (final IllegalArgumentException e)
                        {
                            // Strictly catch Bucket4j's 1 token/ns physical limit.
                            // Rethrow anything else so we don't swallow unrelated bugs.
                            if (e.getMessage() != null && e.getMessage().contains("highest supported rate"))
                            {
                                result.addError(
                                        "refill_period",
                                        "refill_tokens per refill_period must be at most 1 token per nanosecond"
                                );
                            }
                            else
                            {
                                throw e;
                            }
                        }
                    });
        }

        /**
         * Whether an empty bucket's time to refill, ceil(capacity / refill_tokens) refill periods,
         * is past what nanoseconds count. The bucket's expiry is that time, so it must be a time.
         */
        private boolean fullRefillOverflows()
        {
            final long refillPeriods = -Math.floorDiv(-this.capacity, this.refillTokens);
            try
            {
                Math.multiplyExact(refillPeriods, this.refillPeriod.toNanos());
                return false;
            }
            catch (final ArithmeticException e)
            {
                return true;
            }
        }

        @Override
        public String toString()
        {
            return new StringJoiner(", ", Config.class.getSimpleName() + "[", "]")
                    .add("capacity=" + capacity())
                    .add("refillTokens=" + refillTokens())
                    .add("refillPeriod=" + refillPeriod())
                    .add("maxBuckets=" + maxBuckets())
                    .toString();
        }
    }

    /**
     * The bucket key for a client address: an IPv4 address as is, an IPv6 address by its
     * leading {@code ipv6PrefixLength} bits. A client with no known address shares one bucket
     * rather than failing the request.
     */
    static String clientKey(final InetAddress address, final int ipv6PrefixLength)
    {
        if (address == null)
        {
            return "unknown";
        }
        if (!(address instanceof Inet6Address))
        {
            return address.getHostAddress();
        }
        final byte[] bytes = address.getAddress();
        final int fullBytes = ipv6PrefixLength / 8;
        final int remainingBits = ipv6PrefixLength % 8;
        if (fullBytes < bytes.length)
        {
            bytes[fullBytes] &= (byte) (0xFF << (8 - remainingBits));
            for (int i = fullBytes + 1; i < bytes.length; i++)
            {
                bytes[i] = 0;
            }
        }
        return HexFormat.of().formatHex(bytes) + "/" + ipv6PrefixLength;
    }

    private static final class GF implements ClientRequestGatewayFilter, ClientResponseGatewayFilter, ShortInfo, StatusReporting
    {
        private final Bandwidth limit; // Calculate this once
        private final Cache<String, Bucket> buckets;
        private final Config config;
        private final String capacityString;
        private final LongAdder rejected = new LongAdder();

        public GF(final Config config)
        {
            this.config = config;
            this.capacityString = Long.toString(config.capacity());
            this.buckets = Caffeine.newBuilder()
                    .maximumSize(config.maxBuckets())
                    .expireAfterAccess(config.bucketTtl())
                    .build();

            this.limit = Bandwidth.builder()
                    .capacity(config.capacity())
                    .refillGreedy(config.refillTokens(), config.refillPeriod())
                    .build();
        }

        @Override
        public void onClientRequest(final ClientRequestGatewayExchange exchange)
        {
            final String customKey = exchange.getAttachment(GatewayContextKeys.RATE_LIMIT_KEY);
            final String key = (customKey != null) ? customKey : RateLimiterFactory.clientKey(exchange.clientRequest().remoteAddress(), this.config.ipv6PrefixLength());

            final Bucket bucket = this.buckets.get(key, this::createNewBucket);
            final ConsumptionProbe probe = bucket.tryConsumeAndReturnRemaining(1L);
            exchange.setAttachment(REMAINING_TOKENS_KEY, new Remaining(this, probe.getRemainingTokens(), exchange.getAttachment(REMAINING_TOKENS_KEY)));

            if (!probe.isConsumed())
            {
                this.rejected.increment();
                final long waitNanos = probe.getNanosToWaitForRefill();
                final long waitSeconds = TimeUnit.NANOSECONDS.toSeconds(waitNanos) + 1L;

                final MutableGatewayHeaders headers = new MutableFastGatewayHeaders(4)
                        .set(HttpHeaders.CONTENT_TYPE, MediaTypes.TEXT_PLAIN_UTF8)
                        .set(HttpHeaders.RETRY_AFTER, String.valueOf(waitSeconds))
                        .set(HttpHeaders.X_RATELIMIT_LIMIT, this.capacityString)
                        .set(HttpHeaders.X_RATELIMIT_REMAINING, "0");

                exchange.shortCircuit(new ShortCircuitGatewayResponse(headers, HttpStatuses.TOO_MANY_REQUESTS, ByteBuffer.wrap(REJECT_PAYLOAD)));
            }
        }

        private Bucket createNewBucket(final String key)
        {
            return Bucket.builder()
                    .addLimit(limit)
                    .build();
        }

        @Override
        public void onClientResponse(final ClientResponseGatewayExchange exchange)
        {
            final Long remainingTokens = Remaining.of(exchange.getAttachment(REMAINING_TOKENS_KEY), this);
            if (remainingTokens != null)
            {
                exchange.clientResponse().headers().set(HttpHeaders.X_RATELIMIT_LIMIT, this.capacityString);
                exchange.clientResponse().headers().set(HttpHeaders.X_RATELIMIT_REMAINING, String.valueOf(remainingTokens));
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
            return new StringJoiner(", ", FILTER_NAME + "[", "]")
                    .add("capacity=" + this.config.capacity())
                    .add("refill_tokens=" + this.config.refillTokens())
                    .add("refill_period=" + HumanUnits.format(this.config.refillPeriod()))
                    .toString();
        }

        /**
         * A warning once the limiter tracks as many clients as {@code max_buckets} allows: from
         * then on it evicts buckets early, and an evicted client returns with a full bucket, so
         * the limit holds less tightly than configured.
         */
        @Override
        public ComponentStatus status()
        {
            final long tracked = this.buckets.estimatedSize();
            final Map<String, Long> values = new LinkedHashMap<>();
            values.put("rejected_requests", this.rejected.sum());
            values.put("tracked_clients", tracked);
            if (tracked >= this.config.maxBuckets())
            {
                return new ComponentStatus(ComponentStatus.Health.WARN, "Tracking max_buckets (" + this.config.maxBuckets() + ") clients: idle ones are evicted early", values);
            }
            return new ComponentStatus(ComponentStatus.Health.OK, null, values);
        }
    }
}