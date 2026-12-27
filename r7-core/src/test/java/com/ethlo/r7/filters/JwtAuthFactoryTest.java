package com.ethlo.r7.filters;

import static org.assertj.core.api.Assertions.assertThat;
import static org.mockito.ArgumentMatchers.any;
import static org.mockito.ArgumentMatchers.eq;
import static org.mockito.Mockito.doAnswer;
import static org.mockito.Mockito.mock;
import static org.mockito.Mockito.never;
import static org.mockito.Mockito.verify;
import static org.mockito.Mockito.when;

import java.io.IOException;
import java.security.KeyPair;
import java.security.KeyPairGenerator;
import java.security.SecureRandom;
import java.security.interfaces.RSAPrivateKey;
import java.security.interfaces.RSAPublicKey;
import java.time.Duration;
import java.time.Instant;
import java.util.Date;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.atomic.AtomicInteger;

import org.junit.jupiter.api.BeforeAll;
import org.junit.jupiter.api.Test;
import org.mockito.ArgumentCaptor;

import com.ethlo.r7.api.ClientRequestGatewayExchange;
import com.ethlo.r7.api.GatewayRequest;
import com.ethlo.r7.api.Identity;
import com.ethlo.r7.api.MutableGatewayAttributes;
import com.ethlo.r7.api.MutableGatewayHeaders;
import com.ethlo.r7.api.MutableGatewayRequest;
import com.ethlo.r7.api.StateKey;
import com.ethlo.r7.api.UpstreamRequestGatewayExchange;
import com.ethlo.r7.core.GatewayContextKeys;
import com.ethlo.r7.util.MutableFastGatewayHeaders;
import com.ethlo.r7.util.ShortCircuitGatewayResponse;
import com.ethlo.r7.util.constants.HttpHeaders;
import com.ethlo.r7.util.constants.HttpStatuses;
import com.ethlo.r7.validation.ValidationResult;
import com.nimbusds.jose.JOSEObjectType;
import com.nimbusds.jose.JWSAlgorithm;
import com.nimbusds.jose.JWSHeader;
import com.nimbusds.jose.RemoteKeySourceException;
import com.nimbusds.jose.crypto.MACSigner;
import com.nimbusds.jose.crypto.RSASSASigner;
import com.nimbusds.jose.jwk.JWKSet;
import com.nimbusds.jose.jwk.RSAKey;
import com.nimbusds.jose.jwk.source.ImmutableJWKSet;
import com.nimbusds.jose.jwk.source.RateLimitReachedException;
import com.nimbusds.jose.jwk.source.JWKSource;
import com.nimbusds.jose.proc.SecurityContext;
import com.nimbusds.jwt.JWTClaimsSet;
import com.nimbusds.jwt.PlainJWT;
import com.nimbusds.jwt.SignedJWT;

/**
 * The filter's own decisions, against an in-memory key set: Nimbus's fetching and caching of a
 * remote JWKS is Nimbus's to test. The processor is the factory's own, so the algorithm and type
 * rules under test are the ones the gateway runs.
 */
class JwtAuthFactoryTest
{
    private static final String ISSUER = "https://auth.example.com/realms/tenant-a";
    private static final String OTHER_ISSUER = "https://auth.example.com/realms/tenant-b";
    private static final String AUDIENCE = "billing";
    private static final String INVALID_TOKEN = "Bearer error=\"invalid_token\"";

    private static RSAPrivateKey privateKey;
    private static java.security.PublicKey publicKey;
    private static JWKSource<SecurityContext> keys;
    private static RSAPrivateKey otherPrivateKey;
    private static JWKSource<SecurityContext> otherKeys;

    @BeforeAll
    static void generateKeyPair() throws Exception
    {
        final KeyPairGenerator generator = KeyPairGenerator.getInstance("RSA");
        generator.initialize(2048);
        final KeyPair keyPair = generator.generateKeyPair();
        privateKey = (RSAPrivateKey) keyPair.getPrivate();
        publicKey = keyPair.getPublic();
        keys = new ImmutableJWKSet<>(new JWKSet(new RSAKey.Builder((RSAPublicKey) keyPair.getPublic()).keyID("k1").build()));
        // The same key id: a realm's keys are told apart by their issuer, never by a kid.
        final KeyPair otherKeyPair = generator.generateKeyPair();
        otherPrivateKey = (RSAPrivateKey) otherKeyPair.getPrivate();
        otherKeys = new ImmutableJWKSet<>(new JWKSet(new RSAKey.Builder((RSAPublicKey) otherKeyPair.getPublic()).keyID("k1").build()));
    }

    @Test
    void aValidTokenSetsTheIdentityInPlainText() throws Exception
    {
        final ClientRequestGatewayExchange exchange = exchange("Bearer " + token(claims().claim("preferred_username", "alice").build()));

        filter(config()).onClientRequest(exchange);

        verify(exchange, never()).shortCircuit(any());
        final Identity identity = exchange.getAttachment(Identity.KEY);
        assertThat(identity.scheme()).isEqualTo("jwt");
        assertThat(identity.issuer()).isEqualTo(ISSUER);
        assertThat(identity.subject()).isEqualTo("6f1c2d3e");
        assertThat(identity.username()).isEqualTo("alice");
        assertThat(identity.claims().string("preferred_username")).contains("alice");
    }

    @Test
    void theUsernameComesFromTheConfiguredClaim() throws Exception
    {
        final ClientRequestGatewayExchange exchange = exchange("Bearer " + token(claims().claim("email", "alice@example.com").build()));

        filter(config("email", Map.of(), false)).onClientRequest(exchange);

        assertThat(exchange.getAttachment(Identity.KEY).username()).isEqualTo("alice@example.com");
    }

    @Test
    void aTokenWithoutTheUsernameClaimStillHasItsSubject() throws Exception
    {
        final ClientRequestGatewayExchange exchange = exchange("Bearer " + token(claims().claim("preferred_username", List.of("a", "b")).build()));

        filter(config()).onClientRequest(exchange);

        assertThat(exchange.getAttachment(Identity.KEY).subject()).isEqualTo("6f1c2d3e");
        assertThat(exchange.getAttachment(Identity.KEY).username()).isNull();
    }

    @Test
    void claimsReadStringsAndStringArraysOnly() throws Exception
    {
        final ClientRequestGatewayExchange exchange = exchange("Bearer " + token(claims()
                .claim("roles", List.of("admin", "user")).claim("level", 3).claim("mixed", List.of("a", 1)).build()));

        filter(config()).onClientRequest(exchange);

        final var claims = exchange.getAttachment(Identity.KEY).claims();
        assertThat(claims.strings("roles")).containsExactly("admin", "user");
        assertThat(claims.strings("sub")).containsExactly("6f1c2d3e");
        assertThat(claims.string("level")).isEmpty();
        assertThat(claims.strings("mixed")).isEmpty();
        assertThat(claims.has("level")).isTrue();
        assertThat(claims.has("absent")).isFalse();
    }

    @Test
    void anExpiredTokenIsRefused() throws Exception
    {
        assertRefused(token(claims().expirationTime(Date.from(Instant.now().minusSeconds(600))).build()));
    }

    @Test
    void aTokenThatIsNotYetValidIsRefused() throws Exception
    {
        assertRefused(token(claims().notBeforeTime(Date.from(Instant.now().plusSeconds(600))).build()));
    }

    @Test
    void aTokenFromAnotherIssuerIsRefused() throws Exception
    {
        assertRefused(token(claims().issuer("https://auth.example.com/realms/tenant-c").build()));
    }

    @Test
    void aTokenForAnotherAudienceIsRefused() throws Exception
    {
        assertRefused(token(claims().audience("admin").build()));
    }

    @Test
    void aTokenWithoutASubjectIsRefused() throws Exception
    {
        assertRefused(token(claims().subject(null).build()));
    }

    @Test
    void anIdTokenIsRefused() throws Exception
    {
        assertRefused(token(claims().build(), new JOSEObjectType("id+jwt")));
    }

    @Test
    void anAccessTokenTypedByRfc9068IsAccepted() throws Exception
    {
        final ClientRequestGatewayExchange exchange = exchange("Bearer " + token(claims().build(), new JOSEObjectType("at+jwt")));

        filter(config()).onClientRequest(exchange);

        verify(exchange, never()).shortCircuit(any());
    }

    @Test
    void aTamperedTokenIsRefused() throws Exception
    {
        final String valid = token(claims().build());
        // Not the last character: the last of an unpadded base64url string may carry only padding bits.
        final int index = valid.length() - 10;
        assertRefused(valid.substring(0, index) + (valid.charAt(index) == 'A' ? 'B' : 'A') + valid.substring(index + 1));
    }

    @Test
    void anHmacTokenIsRefused() throws Exception
    {
        // Algorithm confusion: the JWKS is public, so an HS* key is one anybody could sign with.
        final byte[] secret = new byte[32];
        new SecureRandom().nextBytes(secret);
        final SignedJWT jwt = new SignedJWT(new JWSHeader.Builder(JWSAlgorithm.HS256).keyID("k1").build(), claims().build());
        jwt.sign(new MACSigner(secret));
        assertRefused(jwt.serialize());
    }

    @Test
    void aMissingOrNonBearerAuthorizationIsChallenged()
    {
        for (final String header : new String[]{null, "Basic YWxpY2U6c2VjcmV0"})
        {
            final ClientRequestGatewayExchange exchange = exchange(header);
            filter(config()).onClientRequest(exchange);
            assertUnauthorized(exchange, "Bearer");
        }
    }

    @Test
    void aSecondAuthorizationHeaderIsRefused() throws Exception
    {
        final MutableGatewayHeaders headers = new MutableFastGatewayHeaders();
        headers.add(HttpHeaders.AUTHORIZATION, "Bearer " + token(claims().build()));
        headers.add(HttpHeaders.AUTHORIZATION, "Bearer " + token(claims().subject("mallory").build()));
        final ClientRequestGatewayExchange exchange = exchange(headers);

        filter(config()).onClientRequest(exchange);

        assertUnauthorized(exchange, "Bearer");
    }

    @Test
    void unreachableKeysAre503Not401() throws Exception
    {
        final JWKSource<SecurityContext> failing = (selector, context) ->
        {
            throw new RemoteKeySourceException("Couldn't retrieve JWK set", new IOException("connect timed out"));
        };
        final ClientRequestGatewayExchange exchange = exchange("Bearer " + token(claims().build()));

        new JwtAuthFactory.GF(config(), JwtAuthFactory.buildJwtProcessors(config(), issuer -> failing)).onClientRequest(exchange);

        final ArgumentCaptor<ShortCircuitGatewayResponse> captor = ArgumentCaptor.forClass(ShortCircuitGatewayResponse.class);
        verify(exchange).shortCircuit(captor.capture());
        assertThat(captor.getValue().status()).isEqualTo(HttpStatuses.SERVICE_UNAVAILABLE);
        assertThat(exchange.getAttachment(Identity.KEY)).isNull();
    }

    @Test
    void theClientsTokenIsConsumedUnlessForwarded() throws Exception
    {
        final ClientRequestGatewayExchange consumed = exchange("Bearer " + token(claims().build()));
        filter(config()).onClientRequest(consumed);
        assertThat(consumed.getAttachment(GatewayContextKeys.CLIENT_AUTHORIZATION_CONSUMED)).isTrue();

        final ClientRequestGatewayExchange forwarded = exchange("Bearer " + token(claims().build()));
        filter(config(null, Map.of(), true)).onClientRequest(forwarded);
        assertThat(forwarded.getAttachment(GatewayContextKeys.CLIENT_AUTHORIZATION_CONSUMED)).isNull();
    }

    @Test
    void aStringClaimIsForwardedAndTheClientsOwnValueReplaced() throws Exception
    {
        final JwtAuthFactory.GF filter = filter(config(null, Map.of("role", "X-User-Role"), false));
        final ClientRequestGatewayExchange exchange = exchange("Bearer " + token(claims().claim("role", "admin").build()));
        filter.onClientRequest(exchange);

        final UpstreamRequestGatewayExchange upstream = upstream(exchange, "X-User-Role", "superuser");
        filter.onUpstreamRequest(upstream);

        assertThat(upstream.upstreamRequest().headers().getAll("X-User-Role")).containsExactly("admin");
    }

    @Test
    void theClientsOwnValueIsRemovedWhenTheClaimIsAbsentOrNotAString() throws Exception
    {
        final JwtAuthFactory.GF filter = filter(config(null, Map.of("role", "X-User-Role"), false));
        final ClientRequestGatewayExchange exchange = exchange("Bearer " + token(claims().claim("role", List.of("admin")).build()));
        filter.onClientRequest(exchange);

        final UpstreamRequestGatewayExchange upstream = upstream(exchange, "X-User-Role", "admin");
        filter.onUpstreamRequest(upstream);

        assertThat(upstream.upstreamRequest().headers().getFirst("X-User-Role")).isNull();
    }

    @Test
    void aClaimThatCannotBeAHeaderValueIsNotForwarded() throws Exception
    {
        final JwtAuthFactory.GF filter = filter(config(null, Map.of("name", "X-User-Name", "role", "X-User-Role"), false));
        final ClientRequestGatewayExchange exchange = exchange("Bearer " + token(claims().claim("name", "Łukasz").claim("role", "admin\r\nX-Admin: 1").build()));
        filter.onClientRequest(exchange);

        final UpstreamRequestGatewayExchange upstream = upstream(exchange, "X-User-Name", "mallory");
        filter.onUpstreamRequest(upstream);

        assertThat(upstream.upstreamRequest().headers().getFirst("X-User-Name")).isNull();
        assertThat(upstream.upstreamRequest().headers().getFirst("X-User-Role")).isNull();
    }

    /**
     * A left-out claim is logged by name, never by value, so an operator can tell why a user's
     * header is missing without the log holding the personal data the header would have.
     */
    @Test
    void aLeftOutClaimIsLoggedByNameNotValue() throws Exception
    {
        final ch.qos.logback.classic.Logger logger = (ch.qos.logback.classic.Logger) org.slf4j.LoggerFactory.getLogger(JwtAuthFactory.class);
        final ch.qos.logback.core.read.ListAppender<ch.qos.logback.classic.spi.ILoggingEvent> appender = new ch.qos.logback.core.read.ListAppender<>();
        appender.start();
        logger.addAppender(appender);
        try
        {
            final JwtAuthFactory.GF filter = filter(config(null, Map.of("name", "X-User-Name"), false));
            final ClientRequestGatewayExchange exchange = exchange("Bearer " + token(claims().claim("name", "Łukasz").build()));
            filter.onClientRequest(exchange);
            filter.onUpstreamRequest(upstream(exchange, "X-Other", "x"));

            assertThat(appender.list).singleElement().satisfies(event ->
            {
                assertThat(event.getLevel()).isEqualTo(ch.qos.logback.classic.Level.WARN);
                assertThat(event.getFormattedMessage()).contains("'name'").contains("X-User-Name").contains("1 claim value").doesNotContain("Łukasz").doesNotContain("ukasz");
            });
        }
        finally
        {
            logger.detachAppender(appender);
        }
    }

    @Test
    void leftOutClaimWarningsAreThrottledPerFilterAndCounted() throws Exception
    {
        final JwtAuthFactory.GF filter = filter(config(null, Map.of("name", "X-User-Name"), false));
        final long minute = java.util.concurrent.TimeUnit.MINUTES.toNanos(1);
        final long start = 1_000_000_000L;
        assertThat(filter.dropped("name", "X-User-Name", start)).as("the first").isTrue();
        assertThat(filter.dropped("name", "X-User-Name", start + 1)).as("within the minute").isFalse();
        assertThat(filter.dropped("role", "X-User-Role", start + minute - 1)).as("another claim, same filter").isFalse();
        assertThat(filter.dropped("name", "X-User-Name", start + minute)).as("a minute on").isTrue();

        final JwtAuthFactory.GF other = filter(config(null, Map.of("name", "X-User-Name"), false));
        assertThat(other.dropped("name", "X-User-Name", start + 1)).as("another filter has its own interval").isTrue();
    }

    @Test
    void anUnderscoreSpellingOfAForwardedHeaderIsRemovedToo() throws Exception
    {
        final JwtAuthFactory.GF filter = filter(config(null, Map.of("preferred_username", "X-User-Name"), false));
        final ClientRequestGatewayExchange exchange = exchange("Bearer " + token(claims().build()));
        filter.onClientRequest(exchange);

        final UpstreamRequestGatewayExchange upstream = upstream(exchange, "X_User_Name", "admin");
        upstream.upstreamRequest().headers().add("x-user_name", "admin");
        filter.onUpstreamRequest(upstream);

        assertThat(upstream.upstreamRequest().headers().getFirst("X_User_Name")).isNull();
        assertThat(upstream.upstreamRequest().headers().getFirst("x-user_name")).isNull();
        assertThat(upstream.upstreamRequest().headers().getFirst("X-User-Name")).isNull();
    }

    @Test
    void theClientsOwnValueIsRemovedWhenTheTokenWasRefused()
    {
        final JwtAuthFactory.GF filter = filter(config(null, Map.of("role", "X-User-Role"), false));
        final ClientRequestGatewayExchange exchange = exchange((String) null);
        filter.onClientRequest(exchange);

        final UpstreamRequestGatewayExchange upstream = upstream(exchange, "X-User-Role", "admin");
        filter.onUpstreamRequest(upstream);

        assertThat(upstream.upstreamRequest().headers().getFirst("X-User-Role")).isNull();
    }

    @Test
    void aWellFormedConfigValidates()
    {
        assertThat(errors(config(null, Map.of("sub", "X-User-Id"), false))).isEmpty();
    }

    @Test
    void theShortestValidCacheDurationBuildsTheKeySource()
    {
        final JwtAuthFactory.Config config = new JwtAuthFactory.Config("https://auth.example.com/keys", ISSUER, null, AUDIENCE, null, null,
                JwtAuthFactory.MIN_JWKS_CACHE_DURATION, null, null);
        assertThat(errors(config)).isEmpty();
        assertThat(new JwtAuthFactory().create(config, null)).isNotNull();
    }

    @Test
    void theIssuerAudienceAndJwksUrlAreRequired()
    {
        assertThat(errors(new JwtAuthFactory.Config(null, null, null, null, null, null, null, null, null)))
                .anyMatch(error -> error.contains("jwks_url"))
                .anyMatch(error -> error.contains("issuer"))
                .anyMatch(error -> error.contains("audience"));
    }

    @Test
    void badValuesAreRefused()
    {
        assertThat(errors(new JwtAuthFactory.Config("ftp://example.com/keys", ISSUER, null, AUDIENCE, null, null, null, null, null)))
                .singleElement().asString().contains("http or https");
        assertThat(errors(new JwtAuthFactory.Config("https://example.com/keys", ISSUER, null, AUDIENCE, null, 301, null, null, null)))
                .singleElement().asString().contains("between 0 and 300");
        assertThat(errors(new JwtAuthFactory.Config("https://example.com/keys", ISSUER, null, AUDIENCE, null, -1, null, null, null)))
                .singleElement().asString().contains("between 0 and 300");
        assertThat(errors(new JwtAuthFactory.Config("https://example.com/keys", ISSUER, null, AUDIENCE, null, null, Duration.ofSeconds(59), null, null)))
                .singleElement().asString().contains("at least");
        assertThat(errors(config(null, Map.of("sub", "Authorization"), false))).singleElement().asString().contains("forward_credentials");
        assertThat(errors(config(null, Map.of("sub", "X-User", "email", "x-user"), false))).singleElement().asString().contains("another claim");
        assertThat(errors(config(null, Map.of("sub", "X-User", "email", "x_user"), false))).singleElement().asString().contains("another claim");
        for (final String hostless : List.of("https:/keys", "https:keys"))
        {
            assertThat(errors(new JwtAuthFactory.Config(hostless, ISSUER, null, AUDIENCE, null, null, null, null, null)))
                    .singleElement().asString().contains("jwks_url");
        }
    }

    /**
     * The keys decide which tokens pass, so they are fetched over https; plain http only from a
     * loopback host, which never leaves the machine.
     */
    @Test
    void keysAreFetchedOverHttpsUnlessTheHostIsLoopback()
    {
        for (final String insecure : List.of("http://auth.example.com/keys", "http://10.0.0.5/keys", "http://keycloak:8080/realms/a/protocol/openid-connect/certs"))
        {
            assertThat(errors(new JwtAuthFactory.Config(insecure, ISSUER, null, AUDIENCE, null, null, null, null, null)))
                    .as(insecure).singleElement().asString().contains("Must be https");
        }
        for (final String loopback : List.of("http://localhost:8080/keys", "http://127.0.0.1/keys", "http://[::1]:8080/keys", "https://auth.example.com/keys"))
        {
            assertThat(errors(new JwtAuthFactory.Config(loopback, ISSUER, null, AUDIENCE, null, null, null, null, null))).as(loopback).isEmpty();
        }
        assertThat(errors(issuersConfig(List.of(new JwtAuthFactory.TrustedIssuer("http://auth.example.com/realms/tenant-a", null)))))
                .singleElement().asString().contains("issuers[0].issuer").contains("https");
        assertThat(errors(issuersConfig(List.of(new JwtAuthFactory.TrustedIssuer("http://localhost:8080/realms/tenant-a", null))))).isEmpty();
    }

    @Test
    void eachListedIssuerIsVerifiedWithItsOwnKeys() throws Exception
    {
        final JwtAuthFactory.GF filter = multiIssuerFilter(Map.of(ISSUER, keys, OTHER_ISSUER, otherKeys));

        final ClientRequestGatewayExchange first = exchange("Bearer " + token(claims().build()));
        filter.onClientRequest(first);
        final ClientRequestGatewayExchange second = exchange("Bearer " + token(claims().issuer(OTHER_ISSUER).build(), JOSEObjectType.JWT, otherPrivateKey));
        filter.onClientRequest(second);

        verify(first, never()).shortCircuit(any());
        verify(second, never()).shortCircuit(any());
        assertThat(first.getAttachment(Identity.KEY).issuer()).isEqualTo(ISSUER);
        assertThat(second.getAttachment(Identity.KEY).issuer()).isEqualTo(OTHER_ISSUER);
    }

    @Test
    void oneIssuersKeyCannotVerifyATokenNamingAnother() throws Exception
    {
        // Signed by the first issuer's key, claiming to come from the second.
        final ClientRequestGatewayExchange exchange = exchange("Bearer " + token(claims().issuer(OTHER_ISSUER).build()));

        multiIssuerFilter(Map.of(ISSUER, keys, OTHER_ISSUER, otherKeys)).onClientRequest(exchange);

        assertUnauthorized(exchange, INVALID_TOKEN);
    }

    @Test
    void anUnlistedIssuerIsRefusedWithoutLookingUpAnyKeys() throws Exception
    {
        final AtomicInteger lookups = new AtomicInteger();
        final JWKSource<SecurityContext> counting = (selector, context) ->
        {
            lookups.incrementAndGet();
            return keys.get(selector, context);
        };
        final JwtAuthFactory.GF filter = multiIssuerFilter(Map.of(ISSUER, counting, OTHER_ISSUER, counting));

        for (final String issuer : new String[]{"https://auth.example.com/realms/rogue", ISSUER + "/", null})
        {
            final ClientRequestGatewayExchange exchange = exchange("Bearer " + token(claims().issuer(issuer).build()));
            filter.onClientRequest(exchange);
            assertUnauthorized(exchange, INVALID_TOKEN);
        }
        assertThat(lookups).hasValue(0);
    }

    @Test
    void unreachableKeysOfOneIssuerFailOnlyThatIssuersTokens() throws Exception
    {
        final JWKSource<SecurityContext> failing = (selector, context) ->
        {
            throw new RemoteKeySourceException("Couldn't retrieve JWK set", new IOException("connect timed out"));
        };
        final JwtAuthFactory.GF filter = multiIssuerFilter(Map.of(ISSUER, keys, OTHER_ISSUER, failing));

        final ClientRequestGatewayExchange unaffected = exchange("Bearer " + token(claims().build()));
        filter.onClientRequest(unaffected);
        final ClientRequestGatewayExchange affected = exchange("Bearer " + token(claims().issuer(OTHER_ISSUER).build(), JOSEObjectType.JWT, otherPrivateKey));
        filter.onClientRequest(affected);

        verify(unaffected, never()).shortCircuit(any());
        final ArgumentCaptor<ShortCircuitGatewayResponse> captor = ArgumentCaptor.forClass(ShortCircuitGatewayResponse.class);
        verify(affected).shortCircuit(captor.capture());
        assertThat(captor.getValue().status()).isEqualTo(HttpStatuses.SERVICE_UNAVAILABLE);
    }

    @Test
    void aTokenThatIsNotASignedJwtIsRefused()
    {
        // An unsecured token (alg none) is built here rather than written out: gitleaks reads a
        // literal one as a leaked credential.
        for (final String token : new String[]{"not-a-token", new PlainJWT(claims().build()).serialize()})
        {
            final ClientRequestGatewayExchange exchange = exchange("Bearer " + token);
            filter(config()).onClientRequest(exchange);
            assertUnauthorized(exchange, INVALID_TOKEN);
        }
    }

    @Test
    void theIssuerCanBeForwardedBesideTheSubject() throws Exception
    {
        final JwtAuthFactory.GF filter = filter(config(null, Map.of("iss", "X-User-Issuer", "sub", "X-User-Id"), false));
        final ClientRequestGatewayExchange exchange = exchange("Bearer " + token(claims().build()));
        filter.onClientRequest(exchange);

        final UpstreamRequestGatewayExchange upstream = upstream(exchange, "X_User_Issuer", "https://auth.example.com/realms/rogue");
        filter.onUpstreamRequest(upstream);

        assertThat(upstream.upstreamRequest().headers().getFirst("X_User_Issuer")).isNull();
        assertThat(upstream.upstreamRequest().headers().getAll("X-User-Issuer")).containsExactly(ISSUER);
        assertThat(upstream.upstreamRequest().headers().getAll("X-User-Id")).containsExactly("6f1c2d3e");
    }

    @Test
    void theJwksUrlDefaultsToTheIssuersKeycloakCertsEndpoint()
    {
        assertThat(new JwtAuthFactory.TrustedIssuer(ISSUER, null).jwksUrl()).isEqualTo(ISSUER + "/protocol/openid-connect/certs");
        assertThat(new JwtAuthFactory.TrustedIssuer(ISSUER + "/", null).jwksUrl()).isEqualTo(ISSUER + "/protocol/openid-connect/certs");
        assertThat(new JwtAuthFactory.TrustedIssuer(ISSUER, "https://keys.example.com/jwks").jwksUrl()).isEqualTo("https://keys.example.com/jwks");
        assertThat(issuersConfig(List.of(new JwtAuthFactory.TrustedIssuer(ISSUER, null))).trustedIssuers())
                .extracting(JwtAuthFactory.TrustedIssuer::jwksUrl).containsExactly(ISSUER + "/protocol/openid-connect/certs");
    }

    @Test
    void aWellFormedIssuerListValidatesAndBuildsTheKeySources()
    {
        final JwtAuthFactory.Config config = issuersConfig(List.of(
                new JwtAuthFactory.TrustedIssuer(ISSUER, null),
                new JwtAuthFactory.TrustedIssuer("urn:example:issuer", "https://keys.example.com/jwks")));
        assertThat(errors(config)).isEmpty();
        assertThat(new JwtAuthFactory().create(config, null)).isNotNull();
    }

    @Test
    void badIssuerListsAreRefused()
    {
        assertThat(errors(issuersConfig(List.of()))).singleElement().asString().contains("'issuers' cannot be an empty list");
        assertThat(errors(issuersConfig(List.of(new JwtAuthFactory.TrustedIssuer(ISSUER, null), new JwtAuthFactory.TrustedIssuer(ISSUER, "https://keys.example.com/jwks")))))
                .singleElement().asString().contains("issuers[1].issuer").contains("listed already");
        assertThat(errors(issuersConfig(List.of(new JwtAuthFactory.TrustedIssuer(ISSUER, "ftp://example.com/keys")))))
                .singleElement().asString().contains("issuers[0].jwks_url").contains("http or https");
        assertThat(errors(issuersConfig(List.of(new JwtAuthFactory.TrustedIssuer(ISSUER, "https:/keys")))))
                .singleElement().asString().contains("issuers[0].jwks_url");
        assertThat(errors(issuersConfig(List.of(new JwtAuthFactory.TrustedIssuer(ISSUER, " ")))))
                .singleElement().asString().contains("issuers[0].jwks_url");
        assertThat(errors(issuersConfig(List.of(new JwtAuthFactory.TrustedIssuer("urn:example:issuer", null)))))
                .singleElement().asString().contains("issuers[0].issuer").contains("set jwks_url");
        assertThat(errors(issuersConfig(List.of(new JwtAuthFactory.TrustedIssuer(ISSUER + "?x=1", null)))))
                .singleElement().asString().contains("issuers[0].issuer").contains("set jwks_url");
        assertThat(errors(issuersConfig(List.of(new JwtAuthFactory.TrustedIssuer(" ", null)))))
                .singleElement().asString().contains("issuers[0].issuer");
        assertThat(errors(issuersConfig(java.util.Arrays.asList(new JwtAuthFactory.TrustedIssuer(ISSUER, null), null))))
                .singleElement().asString().contains("issuers[1]");
        assertThat(errors(new JwtAuthFactory.Config("https://auth.example.com/keys", ISSUER, List.of(new JwtAuthFactory.TrustedIssuer(OTHER_ISSUER, null)),
                AUDIENCE, null, null, null, null, null)))
                .singleElement().asString().contains("not both");
    }

    @Test
    void aTokenWhoseExpiryIsNullIsRefused() throws Exception
    {
        assertRefused(rawToken("{\"iss\":\"" + ISSUER + "\",\"aud\":\"" + AUDIENCE + "\",\"sub\":\"6f1c2d3e\",\"exp\":null}"));
    }

    @Test
    void aTokenWhoseSubjectIsNullIsRefused() throws Exception
    {
        assertRefused(rawToken("{\"iss\":\"" + ISSUER + "\",\"aud\":\"" + AUDIENCE + "\",\"sub\":null,\"exp\":" + (Instant.now().getEpochSecond() + 60) + "}"));
    }

    @Test
    void aTokenNamingAnUnknownKeyIsRefusedWhenTheKeysCannotBeFetchedAgain() throws Exception
    {
        // The held key is the signing key under another id; fetching again is refused (rate limited), as it is for
        // most of a stream of tokens naming made-up key ids. That is an invalid token, not an outage.
        final JWKSet held = new JWKSet(new RSAKey.Builder((RSAPublicKey) publicKey).keyID("k0").build());
        final JwtAuthFactory.KnownKeysFirst<SecurityContext> source = new JwtAuthFactory.KnownKeysFirst<>(new FakeKeys(held, new RateLimitReachedException()));
        final ClientRequestGatewayExchange exchange = exchange("Bearer " + token(claims().build()));

        new JwtAuthFactory.GF(config(), JwtAuthFactory.buildJwtProcessors(config(), issuer -> source)).onClientRequest(exchange);

        assertUnauthorized(exchange, INVALID_TOKEN);
    }

    @Test
    void theHeldKeysAreUsedWithoutFetchingAgain() throws Exception
    {
        final JWKSet held = new JWKSet(new RSAKey.Builder((RSAPublicKey) publicKey).keyID("k1").build());
        final FakeKeys keys = new FakeKeys(held, new RateLimitReachedException());
        final ClientRequestGatewayExchange exchange = exchange("Bearer " + token(claims().build()));

        new JwtAuthFactory.GF(config(), JwtAuthFactory.buildJwtProcessors(config(), issuer -> new JwtAuthFactory.KnownKeysFirst<>(keys))).onClientRequest(exchange);

        verify(exchange, never()).shortCircuit(any());
        assertThat(keys.refetches).isZero();
    }

    @Test
    void aRotatedKeyIsFoundByFetchingAgain() throws Exception
    {
        final JWKSet before = new JWKSet(new RSAKey.Builder((RSAPublicKey) publicKey).keyID("k0").build());
        final JWKSet after = new JWKSet(new RSAKey.Builder((RSAPublicKey) publicKey).keyID("k1").build());
        final FakeKeys keys = new FakeKeys(before, after);
        final ClientRequestGatewayExchange exchange = exchange("Bearer " + token(claims().build()));

        new JwtAuthFactory.GF(config(), JwtAuthFactory.buildJwtProcessors(config(), issuer -> new JwtAuthFactory.KnownKeysFirst<>(keys))).onClientRequest(exchange);

        verify(exchange, never()).shortCircuit(any());
        verify(exchange).setAttachment(eq(Identity.KEY), any());
        assertThat(keys.refetches).isEqualTo(1);
    }

    @Test
    void keysThatCannotBeHadAtAllAre503() throws Exception
    {
        final JwtAuthFactory.KnownKeysFirst<SecurityContext> source = new JwtAuthFactory.KnownKeysFirst<>(new FakeKeys(null, (JWKSet) null));
        final ClientRequestGatewayExchange exchange = exchange("Bearer " + token(claims().build()));

        new JwtAuthFactory.GF(config(), JwtAuthFactory.buildJwtProcessors(config(), issuer -> source)).onClientRequest(exchange);

        final ArgumentCaptor<ShortCircuitGatewayResponse> captor = ArgumentCaptor.forClass(ShortCircuitGatewayResponse.class);
        verify(exchange).shortCircuit(captor.capture());
        assertThat(captor.getValue().status()).isEqualTo(HttpStatuses.SERVICE_UNAVAILABLE);
    }

    /**
     * Holds the given keys (none: the first read fails) and answers a fetch for newer ones with
     * the given failure, or with the given newer keys.
     */
    private static final class FakeKeys implements com.nimbusds.jose.jwk.source.JWKSetSource<SecurityContext>
    {
        private JWKSet held;
        private final com.nimbusds.jose.KeySourceException refetchFailure;
        private final JWKSet newer;
        int refetches;

        FakeKeys(final JWKSet held, final com.nimbusds.jose.KeySourceException refetchFailure)
        {
            this.held = held;
            this.refetchFailure = refetchFailure;
            this.newer = null;
        }

        FakeKeys(final JWKSet held, final JWKSet newer)
        {
            this.held = held;
            this.refetchFailure = null;
            this.newer = newer;
        }

        @Override
        public JWKSet getJWKSet(final com.nimbusds.jose.jwk.source.JWKSetCacheRefreshEvaluator refreshEvaluator, final long currentTime, final SecurityContext context)
                throws com.nimbusds.jose.KeySourceException
        {
            if (this.held == null)
            {
                throw new com.nimbusds.jose.jwk.source.JWKSetUnavailableException("Unable to refresh cache");
            }
            if (refreshEvaluator.requiresRefresh(this.held))
            {
                this.refetches++;
                if (this.newer == null)
                {
                    throw this.refetchFailure;
                }
                this.held = this.newer;
            }
            return this.held;
        }

        @Override
        public void close()
        {
        }
    }

    private static String rawToken(final String payload) throws Exception
    {
        final com.nimbusds.jose.JWSObject jws = new com.nimbusds.jose.JWSObject(new JWSHeader.Builder(JWSAlgorithm.RS256).keyID("k1").type(JOSEObjectType.JWT).build(), new com.nimbusds.jose.Payload(payload));
        jws.sign(new RSASSASigner(privateKey));
        return jws.serialize();
    }

    private void assertRefused(final String token)
    {
        final ClientRequestGatewayExchange exchange = exchange("Bearer " + token);
        filter(config()).onClientRequest(exchange);
        assertUnauthorized(exchange, INVALID_TOKEN);
    }

    private static void assertUnauthorized(final ClientRequestGatewayExchange exchange, final String challenge)
    {
        final ArgumentCaptor<ShortCircuitGatewayResponse> captor = ArgumentCaptor.forClass(ShortCircuitGatewayResponse.class);
        verify(exchange).shortCircuit(captor.capture());
        assertThat(captor.getValue().status()).isEqualTo(HttpStatuses.UNAUTHORIZED);
        assertThat(captor.getValue().headers().getFirst(HttpHeaders.WWW_AUTHENTICATE)).isEqualTo(challenge);
        verify(exchange, never()).setAttachment(eq(Identity.KEY), any());
    }

    private static List<String> errors(final JwtAuthFactory.Config config)
    {
        final ValidationResult result = new ValidationResult();
        config.validate(result);
        return result.getErrors();
    }

    private static JwtAuthFactory.GF filter(final JwtAuthFactory.Config config)
    {
        return new JwtAuthFactory.GF(config, JwtAuthFactory.buildJwtProcessors(config, issuer -> keys));
    }

    private static JwtAuthFactory.GF multiIssuerFilter(final Map<String, JWKSource<SecurityContext>> keySources)
    {
        final JwtAuthFactory.Config config = issuersConfig(keySources.keySet().stream().map(issuer -> new JwtAuthFactory.TrustedIssuer(issuer, null)).toList());
        assertThat(errors(config)).isEmpty();
        return new JwtAuthFactory.GF(config, JwtAuthFactory.buildJwtProcessors(config, issuer -> keySources.get(issuer.issuer())));
    }

    private static JwtAuthFactory.Config issuersConfig(final List<JwtAuthFactory.TrustedIssuer> issuers)
    {
        return new JwtAuthFactory.Config(null, null, issuers, AUDIENCE, null, null, null, null, null);
    }

    private static JwtAuthFactory.Config config()
    {
        return config(null, Map.of(), false);
    }

    private static JwtAuthFactory.Config config(final String usernameClaim, final Map<String, String> forwardClaims, final boolean forwardCredentials)
    {
        return new JwtAuthFactory.Config("https://auth.example.com/keys", ISSUER, null, AUDIENCE, usernameClaim, null, null, forwardCredentials, forwardClaims);
    }

    private static JWTClaimsSet.Builder claims()
    {
        return new JWTClaimsSet.Builder()
                .issuer(ISSUER)
                .audience(AUDIENCE)
                .subject("6f1c2d3e")
                .expirationTime(Date.from(Instant.now().plusSeconds(60)));
    }

    private static String token(final JWTClaimsSet claims) throws Exception
    {
        return token(claims, JOSEObjectType.JWT);
    }

    private static String token(final JWTClaimsSet claims, final JOSEObjectType type) throws Exception
    {
        return token(claims, type, privateKey);
    }

    private static String token(final JWTClaimsSet claims, final JOSEObjectType type, final RSAPrivateKey signingKey) throws Exception
    {
        final SignedJWT jwt = new SignedJWT(new JWSHeader.Builder(JWSAlgorithm.RS256).keyID("k1").type(type).build(), claims);
        jwt.sign(new RSASSASigner(signingKey));
        return jwt.serialize();
    }

    private static ClientRequestGatewayExchange exchange(final String authorization)
    {
        final MutableGatewayHeaders headers = new MutableFastGatewayHeaders();
        if (authorization != null)
        {
            headers.set(HttpHeaders.AUTHORIZATION, authorization);
        }
        return exchange(headers);
    }

    private static ClientRequestGatewayExchange exchange(final MutableGatewayHeaders headers)
    {
        final GatewayRequest request = mock(GatewayRequest.class);
        when(request.headers()).thenReturn(headers);
        final ClientRequestGatewayExchange exchange = mock(ClientRequestGatewayExchange.class);
        when(exchange.clientRequest()).thenReturn(request);
        when(exchange.attributes()).thenReturn(mock(MutableGatewayAttributes.class));

        final Map<StateKey<?>, Object> attachments = new HashMap<>();
        doAnswer(invocation -> attachments.put(invocation.getArgument(0), invocation.getArgument(1)))
                .when(exchange).setAttachment(any(), any());
        when(exchange.getAttachment(any())).thenAnswer(invocation -> attachments.get(invocation.getArgument(0, StateKey.class)));
        return exchange;
    }

    /**
     * The upstream request starts as the client's own, so it carries whatever the client sent.
     */
    private static UpstreamRequestGatewayExchange upstream(final ClientRequestGatewayExchange client, final String header, final String clientValue)
    {
        final MutableGatewayHeaders headers = new MutableFastGatewayHeaders();
        headers.set(header, clientValue);
        final MutableGatewayRequest request = mock(MutableGatewayRequest.class);
        when(request.headers()).thenReturn(headers);
        final UpstreamRequestGatewayExchange exchange = mock(UpstreamRequestGatewayExchange.class);
        when(exchange.upstreamRequest()).thenReturn(request);
        when(exchange.getAttachment(any())).thenAnswer(invocation -> client.getAttachment(invocation.getArgument(0, StateKey.class)));
        return exchange;
    }
}
