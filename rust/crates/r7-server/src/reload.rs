//! Hot reload of `routes.yaml`: the running routes are swapped whole for routes built from a
//! changed file, once two polls at least half a second apart have seen it the same. A request
//! runs to its end on the routes it was accepted under; a file that does not load leaves the
//! running routes in place.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use arc_swap::ArcSwap;
use r7_config::server::ServerConfig;

use crate::runtime::{Runtime, Shared};

/// How often the file is looked at
pub const POLL_INTERVAL: Duration = Duration::from_secs(1);
/// The least time between the two polls that must agree before a change is loaded: two close together
/// could both see the same half-written file
pub const SETTLE_TIME: Duration = Duration::from_millis(500);
/// How many polls in a row cannot read the file before it is told: one that is being replaced is
/// gone for a moment
const UNREADABLE_POLLS: u32 = 5;

/// The routes in service, replaced whole on a reload.
pub struct Gateway {
    current: ArcSwap<Runtime>,
    status: Mutex<Status>,
    /// One place per client connection under `max_connections`, across every listener
    open: Arc<tokio::sync::Semaphore>,
    places: u32,
    stopping: tokio::sync::watch::Sender<bool>,
}

/// How long the requests in flight get to finish once the gateway is stopping.
pub const SHUTDOWN_GRACE: Duration = Duration::from_millis(500);

/// When the running routes were loaded, when an edit was last refused, and since when the file cannot be
/// read.
#[derive(Debug, Clone, Copy)]
pub struct Status {
    pub loaded_at: SystemTime,
    pub rejected_at: Option<SystemTime>,
    pub unreadable_since: Option<SystemTime>,
}

impl Gateway {
    pub fn new(runtime: Runtime) -> Arc<Self> {
        Self::shared(Arc::new(runtime))
    }

    pub fn shared(runtime: Arc<Runtime>) -> Arc<Self> {
        let places = runtime.settings.max_connections.clamp(1, u32::MAX as usize) as u32;
        Arc::new(Self {
            current: ArcSwap::new(runtime),
            open: Arc::new(tokio::sync::Semaphore::new(places as usize)),
            places,
            stopping: tokio::sync::watch::Sender::new(false),
            status: Mutex::new(Status {
                loaded_at: SystemTime::now(),
                rejected_at: None,
                unreadable_since: None,
            }),
        })
    }

    /// Places for client connections, shared by every listener serving this gateway.
    pub fn connection_places(&self) -> Arc<tokio::sync::Semaphore> {
        self.open.clone()
    }

    /// Stops the gateway: every listener closes, and every connection once the request it is
    /// serving has been answered.
    pub fn stop(&self) {
        self.stopping.send_replace(true);
    }

    /// Becomes ready once [`Gateway::stop`] is called.
    pub fn stopping(&self) -> impl Future<Output = ()> + Send + use<> {
        let mut stopping = self.stopping.subscribe();
        async move {
            // The gateway gone, its sender too, is as good as stopped
            let _ = stopping.wait_for(|stopping| *stopping).await;
        }
    }

    /// Waits until every connection is closed, tunnels included, though no longer than `grace`.
    pub async fn drained(&self, grace: Duration) {
        let _ = tokio::time::timeout(grace, self.open.acquire_many(self.places)).await;
    }

    /// The routes a request accepted now runs on, to its end.
    pub fn current(&self) -> Arc<Runtime> {
        self.current.load_full()
    }

    pub fn status(&self) -> Status {
        *self.status.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Puts `runtime` in service: its health monitors start, the previous routes' stop.
    /// Requests already running keep the previous routes until they end.
    pub fn replace(&self, runtime: Runtime) {
        let runtime = Arc::new(runtime);
        runtime.start_health_checks();
        runtime.configure_metrics();
        let previous = self.current.swap(runtime);
        previous.stop_health_checks();
        // Loaded: an earlier refusal no longer describes what runs
        *self.status.lock().unwrap_or_else(PoisonError::into_inner) = Status {
            loaded_at: SystemTime::now(),
            rejected_at: None,
            unreadable_since: None,
        };
    }

    fn rejected(&self) {
        self.status.lock().unwrap_or_else(PoisonError::into_inner).rejected_at = Some(SystemTime::now());
    }

    fn unreadable(&self, since: Option<SystemTime>) {
        self.status
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .unreadable_since = since;
    }
}

/// What tells two reads of the file apart: its time, its size and a hash of its content.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Fingerprint {
    modified: Option<SystemTime>,
    size: usize,
    hash: u64,
}

impl Fingerprint {
    fn of(modified: Option<SystemTime>, content: &[u8]) -> Self {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        content.hash(&mut hasher);
        Self {
            modified,
            size: content.len(),
            hash: hasher.finish(),
        }
    }
}

fn read(path: &PathBuf) -> std::io::Result<(Fingerprint, Vec<u8>)> {
    let modified = std::fs::metadata(path)?.modified().ok();
    let content = std::fs::read(path)?;
    Ok((Fingerprint::of(modified, &content), content))
}

/// The environment `${...}` references are read from.
pub type Env = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Builds the routes from a changed file, as startup builds them.
pub type Builder = Arc<dyn Fn(&std::path::Path, &str) -> Result<Runtime, String> + Send + Sync>;

/// A builder from the server settings in service and `env` for `${...}` references.
/// Every generation writes to the one journal and counts in the same counters.
pub fn builder(server: ServerConfig, env: Env, shared: Shared) -> Builder {
    Arc::new(move |path, text| {
        let snapshot = r7_core::build::build_from(path, text, &|name| env(name)).map_err(|e| e.to_string())?;
        Runtime::new(&server, &snapshot, shared.clone())
    })
}

/// The file as startup loaded it: its time, seen just before it was read, and its bytes.
pub struct Loaded<'a> {
    pub modified: Option<SystemTime>,
    pub content: &'a [u8],
}

/// Polls `path` and reloads the gateway's routes when it changes from what startup `loaded`;
/// runs until aborted. Reading and building run off the async threads.
pub fn watch(gateway: Arc<Gateway>, path: PathBuf, loaded: Loaded<'_>, build: Builder) -> tokio::task::JoinHandle<()> {
    watch_every(gateway, path, loaded, build, POLL_INTERVAL, SETTLE_TIME)
}

pub fn watch_every(
    gateway: Arc<Gateway>,
    path: PathBuf,
    loaded: Loaded<'_>,
    build: Builder,
    interval: Duration,
    settle: Duration,
) -> tokio::task::JoinHandle<()> {
    // An edit between startup's read and now differs from this, so it is loaded once settled
    let mut known = Some(Fingerprint::of(loaded.modified, loaded.content));
    tokio::spawn(async move {
        let mut ticks = tokio::time::interval(interval);
        // Polls that fell behind are not made up for: several at once would see one moment, not a while
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticks.tick().await;
        let mut pending: Option<(Fingerprint, Instant)> = None;
        // The polls in a row that could not read the file, and when the first of them was
        let mut failed: Option<(u32, SystemTime)> = None;
        loop {
            ticks.tick().await;
            // Between an unlink and the rename that replaces it, or deleted: keep the running
            // routes and look again next time
            let reading = path.clone();
            let read = tokio::task::spawn_blocking(move || read(&reading)).await;
            let (current, content) = match read.unwrap_or_else(|e| Err(std::io::Error::other(e))) {
                Ok(read) => read,
                Err(e) => {
                    pending = None;
                    let (polls, since) = failed.map_or((1, SystemTime::now()), |(polls, since)| {
                        (polls.saturating_add(1), since)
                    });
                    // Told once
                    if polls == UNREADABLE_POLLS {
                        gateway.unreadable(Some(since));
                        tracing::warn!(
                            "{} cannot be read, the running routes stay and no edit is loaded until it can: {e}",
                            path.display()
                        );
                    }
                    failed = Some((polls, since));
                    continue;
                }
            };
            if failed.take().is_some_and(|(polls, _)| polls >= UNREADABLE_POLLS) {
                gateway.unreadable(None);
                tracing::info!("{} can be read again", path.display());
            }
            // The whole fingerprint, not a newer time: `cp -p` restores an older one
            if known.as_ref() == Some(&current) {
                pending = None;
                continue;
            }
            let now = Instant::now();
            match &pending {
                Some((seen, since)) if *seen == current => {
                    if now.duration_since(*since) < settle {
                        continue;
                    }
                }
                _ => {
                    pending = Some((current, now));
                    continue;
                }
            }
            pending = None;
            known = Some(current);
            // What is loaded is the content fingerprinted, not a second read that could differ
            let (building, builder) = (path.clone(), build.clone());
            let loaded = tokio::task::spawn_blocking(move || {
                r7_core::check::decode(&building, content)
                    .map_err(|e| e.to_string())
                    .and_then(|text| builder(&building, &text))
            })
            .await
            .unwrap_or_else(|e| Err(format!("building the routes failed: {e}")));
            match loaded {
                Ok(runtime) => {
                    gateway.replace(runtime);
                    tracing::info!("loaded {}", path.display());
                }
                Err(message) => {
                    gateway.rejected();
                    tracing::error!("{} not loaded, the running routes stay: {message}", path.display());
                }
            }
        }
    })
}
