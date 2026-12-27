//! Journal rules: `on_request` and `on_response` conditions tested against the exchange, as
//! Java's `JournalRule` tests a `ConditionInput`. Unlike a route's `match`, a rule may look at
//! the responses, draw a `Sample` and read why a request went unrouted.

use std::cell::Cell;
use std::sync::Arc;

use r7_core::build::JournalRule as BuiltRule;
use r7_core::predicates::{Condition, Leg, Predicate, UnroutedReason};
use r7_journal::events::Level;

use crate::extension::{self, AnyResponsePredicate};
use crate::headers::Headers;
use crate::matching::{self, OverBudget, Pattern, Pred, RequestView};

/// A response a condition can look at.
#[derive(Clone, Copy)]
pub struct ResponseView<'a> {
    pub status: u16,
    pub headers: &'a Headers,
}

/// What a rule's condition tests: the client request, the responses there are so far, and the
/// exchange's one journal draw.
pub struct RuleInput<'a> {
    pub request: RequestView<'a>,
    pub upstream: Option<ResponseView<'a>>,
    pub client: Option<ResponseView<'a>>,
    pub unrouted: Option<UnroutedReason>,
    /// The exchange's journal draw, made the first time a `Sample` asks: `NaN` until then.
    pub draw: &'a Cell<f64>,
}

impl RuleInput<'_> {
    fn draw(&self) -> f64 {
        crate::matching::drawn(self.draw)
    }
}

pub enum ResponsePred {
    HasHeader(String),
    Header {
        name: String,
        value: String,
    },
    MatchHeader {
        name: String,
        pattern: Pattern,
    },
    Status(Vec<(u16, u16)>),
    /// Not one of r7's own
    Extension(Arc<dyn AnyResponsePredicate>),
}

impl ResponsePred {
    fn matches(&self, response: &ResponseView<'_>) -> Result<bool, OverBudget> {
        Ok(match self {
            ResponsePred::HasHeader(name) => response.headers.first(name).is_some(),
            ResponsePred::Header { name, value } => {
                let mut any = false;
                for v in response.headers.all(name) {
                    if v != value {
                        return Ok(false);
                    }
                    any = true;
                }
                any
            }
            ResponsePred::MatchHeader { name, pattern } => matching::all_match(response.headers.all(name), pattern)?,
            ResponsePred::Status(ranges) => ranges
                .iter()
                .any(|&(low, high)| (low..=high).contains(&response.status)),
            ResponsePred::Extension(predicate) => predicate.test(&extension::Response::new(*response)),
        })
    }
}

/// A rule's condition, compiled.
pub enum RuleCond {
    Const(bool),
    And(Vec<RuleCond>),
    Or(Vec<RuleCond>),
    Not(Box<RuleCond>),
    Request(Pred),
    Response(ResponsePred, Leg),
    Sample(f64),
    Unrouted(Vec<UnroutedReason>),
}

impl RuleCond {
    pub fn build(condition: &Condition) -> Result<RuleCond, String> {
        let all = |c: &[Condition]| c.iter().map(RuleCond::build).collect::<Result<Vec<_>, _>>();
        Ok(match condition {
            Condition::Constant(value) => RuleCond::Const(*value),
            Condition::And(c) => RuleCond::And(all(c)?),
            Condition::Or(c) => RuleCond::Or(all(c)?),
            Condition::Not(c) => RuleCond::Not(Box::new(RuleCond::build(c)?)),
            Condition::Request(predicate) => RuleCond::Request(Pred::build(predicate)?),
            Condition::Response(predicate, leg) => RuleCond::Response(
                match predicate {
                    Predicate::HasResponseHeader { name } => ResponsePred::HasHeader(name.clone()),
                    Predicate::ResponseHeader { name, value } => ResponsePred::Header {
                        name: name.clone(),
                        value: value.clone(),
                    },
                    Predicate::MatchResponseHeader { name, regexp } => ResponsePred::MatchHeader {
                        name: name.clone(),
                        pattern: Pattern::new(regexp)?,
                    },
                    Predicate::Status { ranges, .. } => ResponsePred::Status(ranges.clone()),
                    Predicate::Extension(extension) => {
                        ResponsePred::Extension(extension::running(&extension.instance)?)
                    }
                    other => return Err(format!("the {} predicate does not test a response", other.name())),
                },
                *leg,
            ),
            Condition::Sample(rate) => RuleCond::Sample(*rate),
            Condition::UnroutedReason(reasons) => RuleCond::Unrouted(reasons.clone()),
        })
    }

    pub fn matches(&self, input: &RuleInput<'_>) -> Result<bool, OverBudget> {
        Ok(match self {
            RuleCond::Const(value) => *value,
            RuleCond::And(all) => {
                for c in all {
                    if !c.matches(input)? {
                        return Ok(false);
                    }
                }
                true
            }
            RuleCond::Or(any) => {
                for c in any {
                    if c.matches(input)? {
                        return Ok(true);
                    }
                }
                false
            }
            RuleCond::Not(inner) => !inner.matches(input)?,
            RuleCond::Request(predicate) => predicate.matches(&input.request)?,
            RuleCond::Response(predicate, leg) => {
                let response = match leg {
                    Leg::Client => input.client.as_ref(),
                    Leg::Upstream => input.upstream.as_ref(),
                };
                match response {
                    Some(response) => predicate.matches(response)?,
                    None => false,
                }
            }
            RuleCond::Sample(rate) => input.draw() < *rate,
            RuleCond::Unrouted(reasons) => input.unrouted.is_some_and(|r| reasons.contains(&r)),
        })
    }
}

/// A rule ready to test: what it decides, and its condition.
pub struct Rule {
    pub label: String,
    pub path: String,
    pub condition: RuleCond,
    pub request: Option<Level>,
    pub response: Option<Level>,
    pub request_truncate_at: Option<u64>,
    pub response_truncate_at: Option<u64>,
    errors: std::sync::atomic::AtomicU64,
    warned: std::sync::atomic::AtomicBool,
}

/// How a rule's test came out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Matched,
    NotMatched,
    /// The condition could not be decided (a regular expression ran past its budget, or a
    /// predicate that is not r7's own panicked): the rule
    /// does not fire, and the exchange records that it failed.
    Failed,
}

pub fn level(level: r7_core::routes::JournalLevel) -> Level {
    use r7_core::routes::JournalLevel as L;
    match level {
        L::None => Level::None,
        L::Metadata => Level::Metadata,
        L::Headers => Level::Headers,
        L::Full => Level::Full,
    }
}

impl Rule {
    pub fn build(rule: &BuiltRule) -> Result<Rule, String> {
        Ok(Rule {
            label: rule.label.clone(),
            path: rule.path.clone(),
            condition: RuleCond::build(&rule.condition)?,
            request: rule.request.map(level),
            response: rule.response.map(level),
            request_truncate_at: rule.request_truncate_at,
            response_truncate_at: rule.response_truncate_at,
            errors: Default::default(),
            warned: Default::default(),
        })
    }

    pub fn evaluate(&self, input: &RuleInput<'_>) -> Outcome {
        use std::sync::atomic::Ordering::Relaxed;
        // A predicate that is not r7's own can panic. It only reads, so nothing is left half done
        let tested = std::panic::AssertUnwindSafe(|| self.condition.matches(input));
        match std::panic::catch_unwind(tested) {
            Ok(Ok(true)) => Outcome::Matched,
            Ok(Ok(false)) => Outcome::NotMatched,
            Ok(Err(OverBudget)) | Err(_) => {
                self.errors.fetch_add(1, Relaxed);
                // Later failures only count: a failing rule on a hot route must not flood the log
                if !self.warned.swap(true, Relaxed) {
                    tracing::warn!(
                        "Journal rule {} could not be evaluated and did not fire; further failures of it are only counted",
                        self.path
                    );
                }
                Outcome::Failed
            }
        }
    }

    /// How often the rule could not be evaluated.
    pub fn errors(&self) -> u64 {
        self.errors.load(std::sync::atomic::Ordering::Relaxed)
    }
}
