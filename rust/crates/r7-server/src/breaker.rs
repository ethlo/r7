//! `CircuitBreakerFactory`: stops forwarding to a failing upstream until it recovers, judging
//! each exchange by how its upstream fared once the exchange is over.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use crate::report::{ComponentStatus, Health, instant};

/// How an exchange fared with its upstream (`UpstreamOutcome.Kind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutcomeKind {
    /// No upstream was asked, or the request was refused as the client's doing.
    NotAsked,
    /// A response head, and its body read to the end.
    Answered,
    /// Asked, and no valid response head came.
    NoResponse,
    /// A head, then the body timed out or broke.
    BodyFailed,
    /// A head, and the client went away before the response was delivered.
    ClientAborted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Outcome {
    pub kind: OutcomeKind,
    /// From the start of the upstream exchange to the response head; `None` without one
    pub head: Option<Duration>,
    /// The upstream's status, when it answered
    pub status: Option<u16>,
}

/// What this breaker did with one exchange.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Mark {
    pub rejected: bool,
    /// The probe this exchange was let through as; its verdict counts only while that probe
    /// still holds the half-open phase, not after a later one replaced it
    pub probe: Option<u64>,
    pub fell_back: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Closed,
    Open,
    HalfOpen,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Phase {
    state: State,
    opened_at: u64,
    probe_started_at: u64,
    failures: i32,
    /// Which probe holds the half-open phase
    probe: u64,
}

const CLOSED: Phase = Phase {
    state: State::Closed,
    opened_at: 0,
    probe_started_at: 0,
    failures: 0,
    probe: 0,
};

enum Verdict {
    Failure,
    Success,
    Neither,
}

/// What a request meets at the breaker.
#[derive(Debug, PartialEq, Eq)]
pub enum Admit {
    Pass,
    Probe(u64),
    Reject,
}

fn now_millis() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    u64::try_from(START.get_or_init(Instant::now).elapsed().as_millis()).unwrap_or(u64::MAX)
}

pub struct CircuitBreaker {
    failure_threshold: i32,
    cooldown_millis: u64,
    slow_call: Option<Duration>,
    phase: Mutex<Phase>,
    rejected: AtomicU64,
    probes: AtomicU64,
}

impl CircuitBreaker {
    pub fn new(failure_threshold: i32, cooldown: Duration, slow_call: Option<Duration>) -> Self {
        Self {
            failure_threshold,
            cooldown_millis: u64::try_from(cooldown.as_millis()).unwrap_or(u64::MAX),
            slow_call,
            phase: Mutex::new(CLOSED),
            rejected: AtomicU64::new(0),
            probes: AtomicU64::new(0),
        }
    }

    fn phase(&self) -> std::sync::MutexGuard<'_, Phase> {
        self.phase.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// `onClientRequest`: closed lets everything through; open past its cool-down lets one
    /// request probe; so does half-open with a probe that has had a whole cool-down without a
    /// verdict. Everything else is refused.
    pub fn admit(&self) -> Admit {
        self.admit_at(now_millis())
    }

    fn admit_at(&self, now: u64) -> Admit {
        let mut phase = self.phase();
        if phase.state == State::Closed {
            return Admit::Pass;
        }
        let since = if phase.state == State::Open {
            phase.opened_at
        } else {
            phase.probe_started_at
        };
        if now.saturating_sub(since) >= self.cooldown_millis {
            let probe = self.probes.fetch_add(1, Relaxed) + 1;
            *phase = Phase {
                state: State::HalfOpen,
                opened_at: phase.opened_at,
                probe_started_at: now,
                failures: 0,
                probe,
            };
            return Admit::Probe(probe);
        }
        self.rejected.fetch_add(1, Relaxed);
        Admit::Reject
    }

    pub fn status(&self) -> ComponentStatus {
        let phase = *self.phase();
        let (health, detail) = match phase.state {
            State::Closed => (Health::Ok, "Closed".to_owned()),
            State::HalfOpen => (
                Health::Warn,
                "Half-open: one request is probing the upstream".to_owned(),
            ),
            State::Open => {
                let open_for = Duration::from_millis(now_millis().saturating_sub(phase.opened_at));
                let since = SystemTime::now()
                    .checked_sub(open_for)
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                (Health::Error, format!("Open since {}", instant(since)))
            }
        };
        ComponentStatus {
            health,
            detail: Some(detail),
            values: BTreeMap::from([
                ("consecutive_failures", u64::try_from(phase.failures).unwrap_or(0)),
                ("rejected_requests", self.rejected.load(Relaxed)),
            ]),
        }
    }

    /// `onCompleted`.
    pub fn completed(&self, mark: Option<Mark>, outcome: Outcome) {
        self.completed_at(mark, outcome, now_millis());
    }

    fn completed_at(&self, mark: Option<Mark>, outcome: Outcome, now: u64) {
        let mark = mark.unwrap_or_default();
        if mark.rejected {
            // The breaker's own refusal says nothing about the upstream
            return;
        }
        let mut phase = self.phase();
        let probing = phase.state == State::HalfOpen && mark.probe == Some(phase.probe);
        if mark.probe.is_some() && !probing {
            // A probe's verdict applies only to the phase it probed: once another probe replaced
            // it, or the circuit moved on (closed by that probe), it says nothing
            return;
        }
        match self.verdict(mark, outcome) {
            Verdict::Failure => match phase.state {
                // Only the probe resolves half-open
                State::HalfOpen if probing => *phase = self.opened(now),
                State::Closed => {
                    let failures = phase.failures.saturating_add(1);
                    *phase = if failures >= self.failure_threshold {
                        self.opened(now)
                    } else {
                        Phase { failures, ..CLOSED }
                    };
                }
                _ => {}
            },
            Verdict::Success => match phase.state {
                State::HalfOpen if probing => *phase = CLOSED,
                State::Closed => *phase = CLOSED,
                _ => {}
            },
            Verdict::Neither => {
                // A probe that proved nothing must not leave the circuit half-open: open again,
                // its opening time kept, so the next request probes
                if probing {
                    *phase = Phase {
                        state: State::Open,
                        opened_at: phase.opened_at,
                        probe_started_at: 0,
                        failures: 0,
                        probe: 0,
                    };
                }
            }
        }
    }

    fn opened(&self, now: u64) -> Phase {
        Phase {
            state: State::Open,
            opened_at: now,
            probe_started_at: 0,
            failures: 0,
            probe: 0,
        }
    }

    fn verdict(&self, mark: Mark, outcome: Outcome) -> Verdict {
        // The fallback is the failure, once: what the fallback route answers is not counted
        if mark.fell_back {
            return Verdict::Failure;
        }
        if let (Some(head), Some(slow)) = (outcome.head, self.slow_call)
            && head > slow
        {
            return Verdict::Failure;
        }
        match outcome.kind {
            OutcomeKind::NotAsked | OutcomeKind::ClientAborted => Verdict::Neither,
            OutcomeKind::NoResponse | OutcomeKind::BodyFailed => Verdict::Failure,
            OutcomeKind::Answered if outcome.status.is_some_and(|s| (500..600).contains(&s)) => Verdict::Failure,
            OutcomeKind::Answered => Verdict::Success,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answered(status: u16) -> Outcome {
        Outcome {
            kind: OutcomeKind::Answered,
            head: Some(Duration::from_millis(1)),
            status: Some(status),
        }
    }

    #[test]
    fn opens_after_the_threshold_probes_after_the_cooldown_and_closes_on_success() {
        let b = CircuitBreaker::new(2, Duration::from_millis(100), None);
        b.completed_at(None, answered(503), 0);
        assert_eq!(b.admit_at(1), Admit::Pass);
        b.completed_at(None, answered(200), 1);
        b.completed_at(None, answered(500), 2);
        assert_eq!(b.admit_at(3), Admit::Pass, "a success reset the count");
        b.completed_at(None, answered(500), 3);
        assert_eq!(b.admit_at(4), Admit::Reject);
        let Admit::Probe(id) = b.admit_at(103) else {
            panic!("no probe")
        };
        assert_eq!(b.admit_at(104), Admit::Reject, "one probe at a time");
        let probe = Mark {
            probe: Some(id),
            ..Mark::default()
        };
        b.completed_at(Some(probe), answered(200), 105);
        assert_eq!(b.admit_at(106), Admit::Pass);
    }

    #[test]
    fn a_failed_probe_opens_again_and_one_that_proved_nothing_lets_the_next_probe() {
        let b = CircuitBreaker::new(1, Duration::from_millis(100), None);
        b.completed_at(None, answered(502), 0);
        let Admit::Probe(id) = b.admit_at(100) else {
            panic!("no probe")
        };
        let probe = Mark {
            probe: Some(id),
            ..Mark::default()
        };
        b.completed_at(Some(probe), answered(502), 150);
        assert_eq!(b.admit_at(200), Admit::Reject, "opened again at 150");
        let Admit::Probe(id) = b.admit_at(250) else {
            panic!("no probe")
        };
        let probe = Mark {
            probe: Some(id),
            ..Mark::default()
        };
        let nothing = Outcome {
            kind: OutcomeKind::ClientAborted,
            head: None,
            status: None,
        };
        b.completed_at(Some(probe), nothing, 260);
        assert!(matches!(b.admit_at(261), Admit::Probe(_)));
    }

    #[test]
    fn a_replaced_probe_cannot_resolve_the_circuit() {
        let b = CircuitBreaker::new(1, Duration::from_millis(100), None);
        b.completed_at(None, answered(500), 0);
        let Admit::Probe(first) = b.admit_at(100) else {
            panic!("no probe")
        };
        let Admit::Probe(second) = b.admit_at(200) else {
            panic!("no replacing probe")
        };
        let mark = |probe| Mark {
            probe: Some(probe),
            ..Mark::default()
        };
        b.completed_at(Some(mark(first)), answered(200), 201);
        assert_eq!(b.admit_at(202), Admit::Reject, "still half-open");
        b.completed_at(Some(mark(second)), answered(500), 203);
        assert_eq!(b.admit_at(204), Admit::Reject, "the current probe reopened it");
        assert!(matches!(b.admit_at(303), Admit::Probe(_)));
    }

    #[test]
    fn a_replaced_probe_finishing_after_the_circuit_closed_has_no_say() {
        let b = CircuitBreaker::new(1, Duration::from_millis(100), None);
        b.completed_at(None, answered(500), 0);
        let Admit::Probe(first) = b.admit_at(100) else {
            panic!("no probe")
        };
        let Admit::Probe(second) = b.admit_at(200) else {
            panic!("no replacing probe")
        };
        let mark = |probe| Mark {
            probe: Some(probe),
            ..Mark::default()
        };
        b.completed_at(Some(mark(second)), answered(200), 201);
        b.completed_at(Some(mark(first)), answered(500), 202);
        assert_eq!(
            b.admit_at(203),
            Admit::Pass,
            "the replaced probe's failure does not reopen it"
        );

        let b = CircuitBreaker::new(2, Duration::from_millis(100), None);
        b.completed_at(None, answered(500), 0);
        b.completed_at(None, answered(500), 0);
        let Admit::Probe(late) = b.admit_at(100) else {
            panic!("no probe")
        };
        let Admit::Probe(current) = b.admit_at(200) else {
            panic!("no replacing probe")
        };
        b.completed_at(Some(mark(current)), answered(200), 201);
        b.completed_at(None, answered(500), 202);
        b.completed_at(Some(mark(late)), answered(200), 203);
        b.completed_at(None, answered(500), 204);
        assert_eq!(
            b.admit_at(205),
            Admit::Reject,
            "the failure after recovery was not cleared"
        );
    }

    #[test]
    fn slow_heads_and_fallbacks_are_failures_and_refusals_are_not_counted() {
        let b = CircuitBreaker::new(1, Duration::from_secs(1), Some(Duration::from_millis(10)));
        let rejected = Mark {
            rejected: true,
            ..Mark::default()
        };
        b.completed_at(Some(rejected), answered(500), 0);
        assert_eq!(b.admit_at(1), Admit::Pass);
        let slow = Outcome {
            head: Some(Duration::from_millis(11)),
            ..answered(200)
        };
        b.completed_at(None, slow, 1);
        assert_eq!(b.admit_at(2), Admit::Reject);
        let b = CircuitBreaker::new(1, Duration::from_secs(1), None);
        let fell_back = Mark {
            fell_back: true,
            ..Mark::default()
        };
        b.completed_at(Some(fell_back), answered(200), 0);
        assert_eq!(b.admit_at(1), Admit::Reject);
    }
}
