package com.ethlo.r7.filters;

import static org.assertj.core.api.Assertions.assertThat;

import java.time.Duration;

import org.junit.jupiter.api.Test;

import com.ethlo.r7.api.UpstreamOutcome;

class CircuitBreakerOutcomeTest
{
    private static final Duration LONG = Duration.ofHours(1);

    private static CircuitBreakerKit.Breaker tripAfterOne()
    {
        return CircuitBreakerKit.breaker(1, LONG, null);
    }

    @Test
    void anUpstream5xxIsAFailure()
    {
        final CircuitBreakerKit.Breaker breaker = tripAfterOne();
        breaker.complete(CircuitBreakerKit.answered(503));
        assertThat(breaker.health()).isEqualTo("ERROR");
    }

    @Test
    void noResponseAndABrokenBodyAreFailures()
    {
        for (final UpstreamOutcome.Kind kind : new UpstreamOutcome.Kind[]{UpstreamOutcome.Kind.NO_RESPONSE, UpstreamOutcome.Kind.BODY_FAILED})
        {
            final CircuitBreakerKit.Breaker breaker = tripAfterOne();
            breaker.complete(CircuitBreakerKit.of(kind));
            assertThat(breaker.health()).as(kind.name()).isEqualTo("ERROR");
        }
    }

    @Test
    void aResponseR7MadeWithoutAskingTheUpstreamProvesNothing()
    {
        final CircuitBreakerKit.Breaker breaker = tripAfterOne();
        breaker.complete(CircuitBreakerKit.of(UpstreamOutcome.Kind.NOT_ASKED));
        assertThat(breaker.health()).isEqualTo("OK");
    }

    @Test
    void aClientThatLeavesIsNeitherAndDoesNotResetTheCount()
    {
        final CircuitBreakerKit.Breaker breaker = CircuitBreakerKit.breaker(2, LONG, null);
        breaker.complete(CircuitBreakerKit.answered(500));
        breaker.complete(CircuitBreakerKit.of(UpstreamOutcome.Kind.CLIENT_ABORTED));
        assertThat(breaker.reporting().status().values()).containsEntry("consecutive_failures", 1L);
        breaker.complete(CircuitBreakerKit.answered(500));
        assertThat(breaker.health()).isEqualTo("ERROR");
    }

    @Test
    void aSuccessResetsTheCount()
    {
        final CircuitBreakerKit.Breaker breaker = CircuitBreakerKit.breaker(2, LONG, null);
        breaker.complete(CircuitBreakerKit.answered(500));
        breaker.complete(CircuitBreakerKit.answered(200));
        assertThat(breaker.reporting().status().values()).containsEntry("consecutive_failures", 0L);
    }

    @Test
    void aFallbackIsAFailureCountedOnce()
    {
        final CircuitBreakerKit.Breaker breaker = CircuitBreakerKit.breaker(2, LONG, null);
        final CircuitBreakerKit.Exchange exchange = CircuitBreakerKit.answered(503);
        breaker.fallBack(exchange);
        breaker.complete(exchange);
        assertThat(breaker.reporting().status().values()).containsEntry("consecutive_failures", 1L);
    }

    @Test
    void aSlowAnswerIsAFailureEvenWhenItIsA200()
    {
        final CircuitBreakerKit.Breaker breaker = CircuitBreakerKit.breaker(1, LONG, Duration.ofMillis(100));
        breaker.complete(CircuitBreakerKit.answeredAfter(Duration.ofMillis(50), 200));
        assertThat(breaker.health()).isEqualTo("OK");
        breaker.complete(CircuitBreakerKit.answeredAfter(Duration.ofMillis(500), 200));
        assertThat(breaker.health()).isEqualTo("ERROR");
    }

    /**
     * A probe whose exchange never completes would leave the circuit half-open for good,
     * refusing everything with nothing left to probe. After a cool-down without its verdict, the
     * next request probes instead.
     */
    @Test
    void aProbeThatNeverCompletesIsReplacedAfterACooldown() throws InterruptedException
    {
        final CircuitBreakerKit.Breaker breaker = CircuitBreakerKit.breaker(1, Duration.ofMillis(200), null);
        breaker.complete(CircuitBreakerKit.answered(500));
        assertThat(breaker.health()).isEqualTo("ERROR");
        Thread.sleep(250);

        assertThat(breaker.through(CircuitBreakerKit.answered(200))).as("the first probe, never completed").isTrue();
        assertThat(breaker.through(CircuitBreakerKit.answered(200))).as("refused while the probe has time").isFalse();
        Thread.sleep(250);

        final CircuitBreakerKit.Exchange second = CircuitBreakerKit.answered(200);
        assertThat(breaker.through(second)).as("a new probe once a cool-down has passed").isTrue();
        breaker.complete(second);
        assertThat(breaker.health()).isEqualTo("OK");
    }

    /**
     * A probe replaced after its cool-down has no say any more: only the probe that holds the
     * half-open phase resolves it.
     */
    @Test
    void aReplacedProbeCannotResolveTheCircuit() throws InterruptedException
    {
        final CircuitBreakerKit.Breaker breaker = CircuitBreakerKit.breaker(1, Duration.ofMillis(200), null);
        breaker.complete(CircuitBreakerKit.answered(500));
        Thread.sleep(250);
        final CircuitBreakerKit.Exchange first = CircuitBreakerKit.answered(200);
        assertThat(breaker.through(first)).isTrue();
        Thread.sleep(250);
        final CircuitBreakerKit.Exchange second = CircuitBreakerKit.answered(500);
        assertThat(breaker.through(second)).as("the replacing probe").isTrue();

        breaker.complete(first);
        assertThat(breaker.health()).as("the replaced probe's success does not close it").isEqualTo("WARN");
        breaker.complete(second);
        assertThat(breaker.health()).as("the current probe's failure reopens it").isEqualTo("ERROR");
    }

    /**
     * The replacing probe closed the circuit first: the replaced one's late verdict counts for
     * nothing in the closed phase either, neither as a failure nor as a success clearing one.
     */
    @Test
    void aReplacedProbeFinishingAfterTheCircuitClosedHasNoSay() throws InterruptedException
    {
        final CircuitBreakerKit.Breaker breaker = CircuitBreakerKit.breaker(1, Duration.ofMillis(200), null);
        breaker.complete(CircuitBreakerKit.answered(500));
        Thread.sleep(250);
        final CircuitBreakerKit.Exchange first = CircuitBreakerKit.answered(500);
        assertThat(breaker.through(first)).isTrue();
        Thread.sleep(250);
        final CircuitBreakerKit.Exchange second = CircuitBreakerKit.answered(200);
        assertThat(breaker.through(second)).isTrue();
        breaker.complete(second);
        assertThat(breaker.health()).isEqualTo("OK");
        breaker.complete(first);
        assertThat(breaker.health()).as("the replaced probe's failure does not reopen it").isEqualTo("OK");

        final CircuitBreakerKit.Breaker two = CircuitBreakerKit.breaker(2, Duration.ofMillis(200), null);
        two.complete(CircuitBreakerKit.answered(500));
        two.complete(CircuitBreakerKit.answered(500));
        Thread.sleep(250);
        final CircuitBreakerKit.Exchange late = CircuitBreakerKit.answered(200);
        assertThat(two.through(late)).isTrue();
        Thread.sleep(250);
        final CircuitBreakerKit.Exchange current = CircuitBreakerKit.answered(200);
        assertThat(two.through(current)).isTrue();
        two.complete(current);
        two.complete(CircuitBreakerKit.answered(500));
        two.complete(late);
        assertThat(two.reporting().status().values())
                .as("the replaced probe's success does not clear the failure after recovery")
                .containsEntry("consecutive_failures", 1L);
    }

    /**
     * A probe's recovery closes the circuit and clears the streak that opened it in one step, so
     * the first failure after it counts from zero.
     */
    @Test
    void aRecoveredCircuitCountsFailuresFromZero()
    {
        final CircuitBreakerKit.Breaker breaker = CircuitBreakerKit.breaker(2, Duration.ZERO, null);
        breaker.complete(CircuitBreakerKit.answered(500));
        breaker.complete(CircuitBreakerKit.answered(500));
        assertThat(breaker.health()).isEqualTo("ERROR");

        final CircuitBreakerKit.Exchange probe = CircuitBreakerKit.answered(200);
        assertThat(breaker.through(probe)).isTrue();
        breaker.complete(probe);
        assertThat(breaker.health()).isEqualTo("OK");
        assertThat(breaker.reporting().status().values()).containsEntry("consecutive_failures", 0L);

        breaker.complete(CircuitBreakerKit.answered(500));
        assertThat(breaker.health()).as("one failure of two").isEqualTo("OK");
        assertThat(breaker.reporting().status().values()).containsEntry("consecutive_failures", 1L);
    }

    @Test
    void aRequestAdmittedBeforeTheProbeCannotResolveTheProbe()
    {
        final CircuitBreakerKit.Breaker breaker = CircuitBreakerKit.breaker(2, Duration.ZERO, null);
        final CircuitBreakerKit.Exchange stale = CircuitBreakerKit.answered(200);
        breaker.complete(CircuitBreakerKit.answered(500));
        breaker.complete(CircuitBreakerKit.answered(500));
        assertThat(breaker.health()).isEqualTo("ERROR");

        final CircuitBreakerKit.Exchange probe = CircuitBreakerKit.answered(500);
        assertThat(breaker.through(probe)).isTrue();
        assertThat(breaker.health()).isEqualTo("WARN");

        breaker.complete(stale);
        assertThat(breaker.health()).as("a stale success does not close it").isEqualTo("WARN");

        breaker.complete(probe);
        assertThat(breaker.health()).as("the failed probe reopens it").isEqualTo("ERROR");
    }

    @Test
    void aSlowCallTooLongForNanosIsAValidationErrorNotAnException()
    {
        final com.ethlo.r7.validation.ValidationResult result = new com.ethlo.r7.validation.ValidationResult();
        new CircuitBreakerFactory.Config(1, LONG, Duration.ofDays(200_000)).validate(result);
        assertThat(result.hasErrors()).isTrue();
    }
}
