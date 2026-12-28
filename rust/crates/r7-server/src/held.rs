//! Calls into a plug-in that hold their worker. A worker is one thread serving many connections,
//! so a plug-in that blocks in a call, on a file, a lock, a synchronous client or a long
//! computation, stalls every connection on that thread. r7 cannot stop it, but it names the
//! plug-in: each call into one is timed, and a call that holds its thread [`SLOW`] or longer is
//! logged and counted. A watchdog thread looks for calls that have not returned at all, and says
//! so once one has held its thread [`STUCK`].
//!
//! Only the time inside a call counts: a plug-in that waits at an `.await` has returned from
//! `poll` and given the thread back. r7's own filters are not timed; they move what blocks to
//! `spawn_blocking` themselves, and timing them would cost every request.

use std::cell::Cell;
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering::{AcqRel, Acquire, Release};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

/// A call held its thread this long or longer: logged and counted.
pub const SLOW: Duration = Duration::from_millis(10);
/// A call has held its thread this long and still does: the watchdog says so.
pub const STUCK: Duration = Duration::from_secs(1);
/// How often the watchdog looks.
const TICK: Duration = Duration::from_millis(100);
/// After a warning, the next ones of the same call are summed up in one line at most this often.
const QUIET: Duration = Duration::from_secs(60);

/// What a warning names: the plug-in by the name `routes.yaml` gives it, and the method called.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Call {
    pub name: &'static str,
    pub stage: &'static str,
}

/// The call a thread is in, for the watchdog to read.
struct Slot {
    thread: String,
    /// When the call began, in nanoseconds since [`EPOCH`] and one more, so that 0 means none.
    since: AtomicU64,
    /// The `since` of the call the watchdog has reported, so that its end is reported too.
    reported: AtomicU64,
    call: Mutex<Option<Call>>,
}

static EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);
static SLOTS: Mutex<Vec<Arc<Slot>>> = Mutex::new(Vec::new());
static WATCHDOG: OnceLock<()> = OnceLock::new();

thread_local! {
    static SLOT: Arc<Slot> = new_slot();
    /// A plug-in's call is under way on this thread: one made inside it is part of it.
    static INSIDE: Cell<bool> = const { Cell::new(false) };
}

fn new_slot() -> Arc<Slot> {
    let slot = Arc::new(Slot {
        thread: std::thread::current().name().unwrap_or("unnamed").to_owned(),
        since: AtomicU64::new(0),
        reported: AtomicU64::new(0),
        call: Mutex::new(None),
    });
    locked(&SLOTS).push(Arc::clone(&slot));
    WATCHDOG.get_or_init(|| {
        // Without it calls are still timed when they return; only one that never does goes unsaid
        if let Err(e) = std::thread::Builder::new().name("r7-watchdog".into()).spawn(watch) {
            tracing::warn!("cannot start the watchdog for plug-in calls: {e}");
        }
    });
    slot
}

/// A poisoned lock only means a panic elsewhere; what it guards is still whole.
fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn since_epoch(at: Instant) -> u64 {
    u64::try_from(at.duration_since(*EPOCH).as_nanos())
        .unwrap_or(u64::MAX - 1)
        .saturating_add(1)
}

/// Runs `f`, a call into a plug-in, timed.
pub fn call<R>(call: Call, f: impl FnOnce() -> R) -> R {
    let _entered = Entered::enter(call);
    f()
}

/// A call under way; its end, a panic included, is when it is timed.
struct Entered {
    call: Call,
    started: Instant,
    since: u64,
}

impl Entered {
    fn enter(call: Call) -> Option<Self> {
        if INSIDE.replace(true) {
            return None;
        }
        let started = Instant::now();
        let since = since_epoch(started);
        SLOT.with(|slot| {
            *locked(&slot.call) = Some(call);
            slot.since.store(since, Release);
        });
        Some(Self { call, started, since })
    }
}

impl Drop for Entered {
    fn drop(&mut self) {
        let held = self.started.elapsed();
        INSIDE.set(false);
        let (reported, thread) = SLOT.with(|slot| {
            slot.since.store(0, Release);
            let reported = slot.reported.swap(0, AcqRel) == self.since;
            let thread = (reported || held >= SLOW).then(|| slot.thread.clone());
            (reported, thread)
        });
        if let Some(thread) = thread {
            slow(self.call, &thread, held, reported);
        }
    }
}

pin_project_lite::pin_project! {
    /// `future`, each poll of it a timed call.
    pub struct Timed<F> {
        call: Call,
        #[pin]
        future: F,
    }
}

impl<F: Future> Future for Timed<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        let this = self.project();
        let _entered = Entered::enter(*this.call);
        this.future.poll(cx)
    }
}

pub fn timed<F: Future>(call: Call, future: F) -> Timed<F> {
    Timed { call, future }
}

// --- What is told ------------------------------------------------------------------------------

#[derive(Default)]
struct Told {
    /// Calls that held their thread [`SLOW`] or longer, since the gateway started.
    total: u64,
    /// While the last warning is recent: since when, and how many more and how long the longest.
    quiet: Option<(Instant, u64, Duration)>,
}

static TOLD: LazyLock<Mutex<HashMap<Call, Told>>> = LazyLock::new(Mutex::default);

const ADVICE: &str = "work that blocks belongs in tokio::task::spawn_blocking";

fn slow(call: Call, thread: &str, held: Duration, reported: bool) {
    let mut told = locked(&TOLD);
    let told = told.entry(call).or_default();
    told.total += 1;
    let Call { name, stage } = call;
    if reported {
        // The watchdog said it was stuck; that it has ended is always said
        tracing::warn!("{name} gave thread {thread} back after {} in {stage}", shown(held));
        return;
    }
    match &mut told.quiet {
        Some((since, more, longest)) if since.elapsed() < QUIET => {
            *more += 1;
            *longest = (*longest).max(held);
        }
        quiet => {
            if let Some((_, more, longest)) = quiet.take() {
                summed(call, more, longest);
            }
            tracing::warn!("{name} held thread {thread} for {} in {stage}: {ADVICE}", shown(held));
            *quiet = Some((Instant::now(), 0, Duration::ZERO));
        }
    }
}

fn summed(call: Call, more: u64, longest: Duration) {
    if more > 0 {
        let Call { name, stage } = call;
        let times = if more == 1 { "time" } else { "times" };
        tracing::warn!(
            "{name} held a worker {more} more {times} in {stage} in the last minute, longest {}: {ADVICE}",
            shown(longest)
        );
    }
}

fn shown(held: Duration) -> String {
    if held < Duration::from_secs(10) {
        format!("{} ms", held.as_millis())
    } else {
        format!("{} s", held.as_secs())
    }
}

/// Each call that has held its thread [`SLOW`] or longer, and how often, since the gateway started.
pub fn counts() -> Vec<(Call, u64)> {
    let mut counts: Vec<(Call, u64)> = locked(&TOLD).iter().map(|(call, told)| (*call, told.total)).collect();
    counts.sort_by_key(|(call, _)| (call.name, call.stage));
    counts
}

// --- The watchdog ------------------------------------------------------------------------------

fn watch() {
    loop {
        std::thread::sleep(TICK);
        look();
    }
}

/// Says which calls are stuck, and sums up the warnings that have gone quiet.
fn look() {
    let now = Instant::now();
    let slots: Vec<Arc<Slot>> = locked(&SLOTS).clone();
    for slot in slots {
        let since = slot.since.load(Acquire);
        if since == 0 || slot.reported.load(Acquire) == since {
            continue;
        }
        let held = Duration::from_nanos(since_epoch(now).saturating_sub(since));
        if held < STUCK {
            continue;
        }
        let call = *locked(&slot.call);
        slot.reported.store(since, Release);
        // The call may have ended meanwhile; then its end has been timed, and that is enough
        if let Some(Call { name, stage }) = call
            && slot.since.load(Acquire) == since
        {
            let thread = &slot.thread;
            tracing::warn!(
                "{name} has held thread {thread} for {} in {stage} and still does: {ADVICE}",
                shown(held)
            );
        }
    }
    for (call, told) in locked(&TOLD).iter_mut() {
        if let Some((since, more, longest)) = told.quiet
            && now.duration_since(since) >= QUIET
        {
            told.quiet = None;
            summed(*call, more, longest);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn count(name: &str) -> u64 {
        counts().iter().filter(|(c, _)| c.name == name).map(|(_, n)| n).sum()
    }

    #[test]
    fn a_call_that_holds_its_thread_is_counted() {
        let at = Call {
            name: "SyncSlow",
            stage: "test",
        };
        call(at, || ());
        assert_eq!(count("SyncSlow"), 0);
        call(at, || std::thread::sleep(SLOW + Duration::from_millis(2)));
        call(at, || std::thread::sleep(SLOW + Duration::from_millis(2)));
        assert_eq!(count("SyncSlow"), 2);
    }

    #[test]
    fn a_call_that_panics_is_timed_and_leaves_the_thread_free() {
        let at = Call {
            name: "Panics",
            stage: "test",
        };
        let caught = std::panic::catch_unwind(|| {
            call(at, || {
                std::thread::sleep(SLOW + Duration::from_millis(2));
                panic!("as asked");
            })
        });
        assert!(caught.is_err());
        assert_eq!(count("Panics"), 1);
        assert!(!INSIDE.get());
        SLOT.with(|slot| assert_eq!(slot.since.load(Acquire), 0));
    }

    #[test]
    fn a_call_inside_another_is_part_of_it() {
        let outer = Call {
            name: "Outer",
            stage: "test",
        };
        let inner = Call {
            name: "Inner",
            stage: "test",
        };
        call(outer, || {
            call(inner, || std::thread::sleep(SLOW + Duration::from_millis(2)))
        });
        assert_eq!((count("Outer"), count("Inner")), (1, 0));
    }

    #[tokio::test]
    async fn waiting_at_an_await_is_not_holding() {
        let waits = Call {
            name: "Waits",
            stage: "test",
        };
        timed(waits, tokio::time::sleep(SLOW * 3)).await;
        assert_eq!(count("Waits"), 0);
        let blocks = Call {
            name: "Blocks",
            stage: "test",
        };
        timed(blocks, async {
            tokio::task::yield_now().await;
            std::thread::sleep(SLOW + Duration::from_millis(2));
        })
        .await;
        assert_eq!(count("Blocks"), 1);
    }

    #[test]
    fn the_watchdog_sees_a_call_that_has_not_returned() {
        let at = Call {
            name: "Stuck",
            stage: "test",
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let stuck = std::thread::spawn(move || {
            call(at, || {
                let slot = SLOT.with(Arc::clone);
                tx.send(slot).expect("sent");
                std::thread::sleep(STUCK + Duration::from_millis(300));
            });
        });
        let slot = rx.recv().expect("received");
        std::thread::sleep(STUCK + Duration::from_millis(100));
        look();
        let since = slot.since.load(Acquire);
        assert_ne!(since, 0);
        assert_eq!(slot.reported.load(Acquire), since, "reported while it holds the thread");
        stuck.join().expect("joined");
        assert_eq!(slot.reported.load(Acquire), 0, "its end took the report");
        assert_eq!(count("Stuck"), 1);
    }
}
