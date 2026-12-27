package com.ethlo.r7.filters;

import static org.assertj.core.api.Assertions.assertThat;
import static org.mockito.ArgumentMatchers.any;
import static org.mockito.Mockito.mock;
import static org.mockito.Mockito.never;
import static org.mockito.Mockito.verify;
import static org.mockito.Mockito.when;

import java.net.InetAddress;
import java.time.Duration;

import org.junit.jupiter.api.Test;
import org.mockito.ArgumentCaptor;

import com.ethlo.r7.api.ClientRequestGatewayExchange;
import com.ethlo.r7.api.ClientRequestGatewayFilter;
import com.ethlo.r7.api.ComponentStatus;
import com.ethlo.r7.api.GatewayRequest;
import com.ethlo.r7.api.ShortCircuitGatewayResponse;
import com.ethlo.r7.api.StatusReporting;
import com.ethlo.r7.validation.ValidationResult;

class RateLimiterFactoryTest
{
    private static ClientRequestGatewayFilter limiter(final Integer ipv6PrefixLength)
    {
        return new RateLimiterFactory().create(new RateLimiterFactory.Config(1L, 1L, Duration.ofHours(1), null, ipv6PrefixLength), null);
    }

    private static String key(final String address, final int prefixLength)
    {
        return RateLimiterFactory.clientKey(address != null ? InetAddress.ofLiteral(address) : null, prefixLength);
    }

    private static ClientRequestGatewayExchange from(final String address) throws Exception
    {
        final GatewayRequest request = mock(GatewayRequest.class);
        when(request.remoteAddress()).thenReturn(address != null ? InetAddress.ofLiteral(address) : null);
        final ClientRequestGatewayExchange exchange = mock(ClientRequestGatewayExchange.class);
        when(exchange.clientRequest()).thenReturn(request);
        return exchange;
    }

    /**
     * One subscriber typically holds a whole /64: rotating the interface identifier must not buy
     * a fresh bucket.
     */
    @Test
    void addressesInOneIpv6Slash64ShareABucket() throws Exception
    {
        final ClientRequestGatewayFilter filter = limiter(null);
        final ClientRequestGatewayExchange first = from("2001:db8:1:2::1");
        final ClientRequestGatewayExchange rotated = from("2001:db8:1:2:ffff:ffff:ffff:ffff");

        filter.onClientRequest(first);
        filter.onClientRequest(rotated);

        verify(first, never()).shortCircuit(any());
        verify(rotated).shortCircuit(any());
    }

    @Test
    void differentIpv6Slash64sAndIpv4AddressesDoNot() throws Exception
    {
        final ClientRequestGatewayFilter filter = limiter(null);
        final ClientRequestGatewayExchange a = from("2001:db8:1:2::1");
        final ClientRequestGatewayExchange b = from("2001:db8:1:3::1");
        final ClientRequestGatewayExchange c = from("192.0.2.1");
        final ClientRequestGatewayExchange d = from("192.0.2.2");

        filter.onClientRequest(a);
        filter.onClientRequest(b);
        filter.onClientRequest(c);
        filter.onClientRequest(d);

        verify(a, never()).shortCircuit(any());
        verify(b, never()).shortCircuit(any());
        verify(c, never()).shortCircuit(any());
        verify(d, never()).shortCircuit(any());
    }

    /**
     * The configured prefix length must reach the filter, not just the key function: a /48
     * shares one bucket across what the default /64 keeps apart.
     */
    @Test
    void aConfiguredPrefixLengthIsWhatTheFilterBucketsBy() throws Exception
    {
        final ClientRequestGatewayFilter slash48 = limiter(48);
        final ClientRequestGatewayExchange a = from("2001:db8:1:2::1");
        final ClientRequestGatewayExchange b = from("2001:db8:1:3::1");
        slash48.onClientRequest(a);
        slash48.onClientRequest(b);
        verify(a, never()).shortCircuit(any());
        verify(b).shortCircuit(any());

        final ClientRequestGatewayFilter slash128 = limiter(128);
        final ClientRequestGatewayExchange c = from("2001:db8:1:2::1");
        final ClientRequestGatewayExchange d = from("2001:db8:1:2::2");
        slash128.onClientRequest(c);
        slash128.onClientRequest(d);
        verify(c, never()).shortCircuit(any());
        verify(d, never()).shortCircuit(any());
    }

    @Test
    void theKeyKeepsExactlyThePrefix() throws Exception
    {
        assertThat(key("2001:db8:1:2:3:4:5:6", 64)).isEqualTo("20010db8000100020000000000000000/64");
        assertThat(key("2001:db8:1:2:3:4:5:6", 56)).isEqualTo("20010db8000100000000000000000000/56");
        assertThat(key("2001:db8:1:2:3:4:5:6", 60)).isEqualTo("20010db8000100000000000000000000/60");
        assertThat(key("2001:db8:1:2:3:4:5:6", 128)).isEqualTo("20010db8000100020003000400050006/128");
        assertThat(key("192.0.2.7", 64)).isEqualTo("192.0.2.7");
        assertThat(key(null, 64)).isEqualTo("unknown");
    }

    @Test
    void aBurstPastFourBillionIsRejected()
    {
        final ValidationResult atMost = new ValidationResult();
        new RateLimiterFactory.Config(RateLimiterFactory.Config.MAX_CAPACITY, 1L, Duration.ofNanos(1), null, 64).validate(atMost);
        assertThat(atMost.getErrors()).isEmpty();

        final ValidationResult past = new ValidationResult();
        new RateLimiterFactory.Config(RateLimiterFactory.Config.MAX_CAPACITY + 1, 1L, Duration.ofSeconds(1), null, 64).validate(past);
        assertThat(past.getErrors()).singleElement().asString().contains("capacity").contains("must be at most 4294967295");
    }

    @Test
    void aBucketThatWouldTakePast292YearsToRefillIsAConfigErrorNotACrash()
    {
        final ValidationResult result = new ValidationResult();
        new RateLimiterFactory.Config(1_000_000_000L, 1L, Duration.ofDays(1), null, 64).validate(result);
        assertThat(result.getErrors()).singleElement().asString().contains("capacity").contains("292 years");
    }

    @Test
    void aPrefixLengthOutsideIpv6IsRejected()
    {
        final ValidationResult tooLong = new ValidationResult();
        new RateLimiterFactory.Config(1L, 1L, Duration.ofSeconds(1), null, 129).validate(tooLong);
        assertThat(tooLong.hasErrors()).isTrue();

        final ValidationResult zero = new ValidationResult();
        new RateLimiterFactory.Config(1L, 1L, Duration.ofSeconds(1), null, 0).validate(zero);
        assertThat(zero.hasErrors()).isTrue();
    }

    @Test
    void theRefusalIsTypedAsUtf8Text() throws Exception
    {
        final ClientRequestGatewayFilter filter = limiter(null);
        final ClientRequestGatewayExchange first = from("192.0.2.9");
        final ClientRequestGatewayExchange second = from("192.0.2.9");
        filter.onClientRequest(first);
        filter.onClientRequest(second);

        final ArgumentCaptor<ShortCircuitGatewayResponse> refusal = ArgumentCaptor.forClass(ShortCircuitGatewayResponse.class);
        verify(second).shortCircuit(refusal.capture());
        assertThat(refusal.getValue().headers().getFirst("Content-Type")).isEqualTo("text/plain; charset=utf-8");
    }

    /**
     * The buckets count milliseconds, so a client's second request often finds the whole hour
     * left: that is 3600 seconds and not one more.
     */
    @Test
    void theWaitIsNeverLongerThanTheRefillPeriod() throws Exception
    {
        final ClientRequestGatewayFilter filter = limiter(null);
        for (int i = 1; i < 200; i++)
        {
            final ClientRequestGatewayExchange first = from("192.0.2." + i);
            final ClientRequestGatewayExchange second = from("192.0.2." + i);
            filter.onClientRequest(first);
            filter.onClientRequest(second);

            final ArgumentCaptor<ShortCircuitGatewayResponse> refusal = ArgumentCaptor.forClass(ShortCircuitGatewayResponse.class);
            verify(second).shortCircuit(refusal.capture());
            assertThat(refusal.getValue().headers().getFirst("Retry-After")).isEqualTo("3600");
        }
    }

    /**
     * M6: a bucket evicted from the cache before it could refill from empty to full hands an
     * idle-but-returning client a brand-new full bucket, erasing whatever it had already
     * consumed. The bucket TTL must cover at least that full-refill time, not a
     * fixed multiple of the refill period - which only happens to be enough when capacity
     * equals refillTokens, and otherwise undercounts by exactly that ratio.
     */
    @Test
    void defaultTtlCoversTheFullRefillTimeWhenCapacityExceedsTheRefillRate()
    {
        // 100 tokens capacity, refilling 1 token/second: a fully-drained bucket needs 100s to
        // refill, but "10x the refill period" would evict it after 10s - 10x too early.
        final RateLimiterFactory.Config config = new RateLimiterFactory.Config(100L, 1L, Duration.ofSeconds(1), null, null);

        assertThat(config.bucketTtl()).isEqualTo(Duration.ofSeconds(100));
    }

    @Test
    void defaultTtlNeverDropsBelowTheThirtySecondFloor()
    {
        // Full refill takes only 1 second here, well under the 30s floor that keeps a
        // high-frequency, low-capacity limiter's cache from constant eviction/recreation churn.
        final RateLimiterFactory.Config config = new RateLimiterFactory.Config(10L, 10L, Duration.ofSeconds(1), null, null);

        assertThat(config.bucketTtl()).isEqualTo(Duration.ofSeconds(30));
    }


    @Test
    void aNonDivisibleCapacityRoundsTheRefillPeriodCountUp()
    {
        // 105 tokens at 10/period needs 11 whole periods (ceil(105/10)), not 10: the eleventh,
        // partial refill still leaves tokens outstanding that eviction would hand back for free.
        final RateLimiterFactory.Config config = new RateLimiterFactory.Config(105L, 10L, Duration.ofSeconds(10), null, null);

        assertThat(config.bucketTtl()).isEqualTo(Duration.ofSeconds(110));
    }

    /**
     * Once max_buckets clients are tracked, buckets are evicted early and an evicted client comes
     * back with a full one: the limit holds less tightly than configured, which is a warning.
     */
    @Test
    void trackingMaxBucketsClientsIsAWarning() throws Exception
    {
        final ClientRequestGatewayFilter filter = new RateLimiterFactory().create(new RateLimiterFactory.Config(1L, 1L, Duration.ofHours(1), 2L, null), null);
        final StatusReporting reporting = (StatusReporting) filter;

        filter.onClientRequest(from("192.0.2.1"));
        assertThat(reporting.status().health()).isEqualTo(ComponentStatus.Health.OK);
        assertThat(reporting.status().values()).containsEntry("tracked_clients", 1L).containsEntry("rejected_requests", 0L);

        filter.onClientRequest(from("192.0.2.1"));
        filter.onClientRequest(from("192.0.2.2"));
        final ComponentStatus full = reporting.status();
        assertThat(full.health()).isEqualTo(ComponentStatus.Health.WARN);
        assertThat(full.values()).containsEntry("rejected_requests", 1L);
    }
}
