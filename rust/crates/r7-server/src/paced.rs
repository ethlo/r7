//! Log lines a request can cause: one a second of a kind, saying how many were left out, so that
//! an outage or a client cannot flood the log or hold requests up behind it.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug, Default)]
pub struct Paced {
    said: Mutex<Option<Instant>>,
    left_out: AtomicU64,
}

impl Paced {
    pub const fn new() -> Self {
        Self {
            said: Mutex::new(None),
            left_out: AtomicU64::new(0),
        }
    }

    /// What to end the line with when one is due: nothing, or how many were left out since the
    /// last one. `None` when this one is left out.
    pub fn due(&self) -> Option<String> {
        self.due_at(Instant::now())
    }

    fn due_at(&self, now: Instant) -> Option<String> {
        let due = self.said.lock().is_ok_and(|mut said| {
            let due = said.is_none_or(|at| now.saturating_duration_since(at) >= INTERVAL);
            if due {
                *said = Some(now);
            }
            due
        });
        if !due {
            self.left_out.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        Some(match self.left_out.swap(0, Ordering::Relaxed) {
            0 => String::new(),
            n => format!(" ({n} more since the last such line)"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_line_a_second_counts_those_left_out() {
        let paced = Paced::new();
        let start = Instant::now();
        assert_eq!(paced.due_at(start).as_deref(), Some(""));
        assert_eq!(paced.due_at(start), None);
        assert_eq!(paced.due_at(start + INTERVAL / 2), None);
        let told = paced.due_at(start + INTERVAL);
        assert_eq!(told.as_deref(), Some(" (2 more since the last such line)"));
        assert_eq!(paced.due_at(start + 2 * INTERVAL).as_deref(), Some(""));
    }
}
