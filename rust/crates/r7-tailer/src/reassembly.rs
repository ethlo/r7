//! Exchanges put together from events that arrive interleaved, and handed over once they end.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use r7_journal::events::Checksum;

use crate::event::{self, Event, HeaderSet, Kind};
use crate::exchange::{BodyKind, Exchange, ExchangeListener, Head, Headers, Incomplete, Refusal};
use crate::integrity::Integrity;

/// How long, and how many, unfinished exchanges are kept in memory.
#[derive(Clone, Debug)]
pub struct ReassemblyOptions {
    /// An exchange with no end event after this long, by this process's clock, is given up on.
    pub max_age: Duration,
    /// At this many open exchanges all of them are given up on, rather than run out of memory.
    pub max_in_flight: usize,
}

impl Default for ReassemblyOptions {
    fn default() -> ReassemblyOptions {
        ReassemblyOptions {
            max_age: Duration::from_secs(5 * 60),
            max_in_flight: 250_000,
        }
    }
}

/// Between looks for exchanges that are too old while reading, in events.
const SWEEP_INTERVAL: u32 = 8192;

/// Where an exchange's first entry is: what a restart reads again from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Start {
    pub segment: i64,
    pub offset: u64,
    pub sequence: i64,
}

/// The entry an event was read from.
#[derive(Clone, Copy, Debug)]
pub struct Origin {
    pub shard: i32,
    pub start: Start,
}

/// The open exchanges of one shard, and the earliest of their first entries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resume {
    pub from: Start,
    pub request_ids: HashSet<String>,
}

struct Tracked {
    exchange: Exchange,
    origin: Origin,
}

/// How many of each there were since the start.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub completed: u64,
    pub incomplete_ends: u64,
    pub abandoned: u64,
    pub orphaned_ends: u64,
    pub orphaned_bodies: u64,
    pub checksum_mismatches: u64,
}

pub struct Reassembler<L> {
    listener: L,
    options: ReassemblyOptions,
    in_flight: HashMap<String, Tracked>,
    /// Whole exchanges the listener refused, held until their end event is read again. Not swept:
    /// the consumer may be down for longer than an exchange may take.
    refused: HashMap<String, Tracked>,
    /// Only these exchanges, while their entries are read again.
    rebuilding: Option<HashSet<String>>,
    counts: Counts,
    events_since_sweep: u32,
    /// No open exchange is older than this.
    oldest: Option<Instant>,
}

impl<L: ExchangeListener> Reassembler<L> {
    pub fn new(listener: L, options: ReassemblyOptions) -> Reassembler<L> {
        Reassembler {
            listener,
            options,
            in_flight: HashMap::new(),
            refused: HashMap::new(),
            rebuilding: None,
            counts: Counts::default(),
            events_since_sweep: 0,
            oldest: None,
        }
    }

    pub fn listener(&self) -> &L {
        &self.listener
    }

    pub fn listener_mut(&mut self) -> &mut L {
        &mut self.listener
    }

    pub fn counts(&self) -> Counts {
        self.counts
    }

    pub fn is_open(&self, request_id: &str) -> bool {
        self.in_flight.contains_key(request_id) || self.refused.contains_key(request_id)
    }

    /// Puts together these exchanges only, from entries read before, until called with `None`. None
    /// of them ends in those entries, so nothing is delivered: an end is that of an earlier exchange
    /// with the same id, which was delivered then.
    pub fn rebuild(&mut self, request_ids: Option<HashSet<String>>) {
        self.rebuilding = request_ids;
    }

    /// Drops what there is of these exchanges, telling nobody.
    pub fn forget(&mut self, request_ids: &HashSet<String>) {
        self.in_flight.retain(|id, _| !request_ids.contains(id));
    }

    /// What is open now, by shard.
    pub fn resume_points(&self) -> BTreeMap<i32, Resume> {
        let mut shards: BTreeMap<i32, Resume> = BTreeMap::new();
        for (id, tracked) in self.in_flight.iter().chain(&self.refused) {
            let start = tracked.origin.start;
            let resume = shards.entry(tracked.origin.shard).or_insert_with(|| Resume {
                from: start,
                request_ids: HashSet::new(),
            });
            resume.from = resume.from.min(start);
            resume.request_ids.insert(id.clone());
        }
        shards
    }

    /// Takes one event. An error is the listener's refusal: the same event must come again.
    pub fn event(&mut self, integrity: &mut dyn Integrity, origin: Origin, event: Event<'_>) -> Result<(), Refusal> {
        let Event { request_id, kind } = event;
        if let Some(rebuilding) = &self.rebuilding {
            if !rebuilding.contains(&request_id) {
                return Ok(());
            }
            match kind {
                Kind::End(_) => {
                    self.in_flight.remove(&request_id);
                    return Ok(());
                }
                Kind::Body(..) if !self.in_flight.contains_key(&request_id) => return Ok(()),
                _ => {}
            }
        }
        match kind {
            Kind::ClientRequest {
                level,
                start_line,
                headers,
                remote_address,
                source,
            } => {
                let exchange = self.open(request_id, origin);
                exchange.client_request = head(level, start_line, Some(Arc::new(headers)));
                exchange.remote_address = remote_address;
                exchange.remote_address_source = Some(source);
            }
            Kind::UpstreamRequest {
                level,
                start_line,
                headers,
            } => {
                let exchange = self.open(request_id, origin);
                let base = exchange.client_request.headers.as_ref();
                let headers = resolve(integrity, &exchange.request_id, "upstream request", headers, base);
                exchange.upstream_request = head(level, start_line, headers);
            }
            Kind::UpstreamResponse {
                level,
                start_line,
                headers,
                relayed,
            } => {
                let exchange = self.open(request_id, origin);
                exchange.upstream_response = head(level, start_line, Some(Arc::new(headers)));
                exchange.upstream_response_relayed = relayed;
            }
            Kind::ClientResponse {
                level,
                start_line,
                headers,
            } => {
                let exchange = self.open(request_id, origin);
                let base = exchange.upstream_response.headers.as_ref();
                let headers = resolve(integrity, &exchange.request_id, "client response", headers, base);
                exchange.client_response = head(level, start_line, headers);
            }
            Kind::Body(kind, bytes) => {
                if let Some(tracked) = self.in_flight.get_mut(&request_id) {
                    match kind {
                        BodyKind::Request => tracked.exchange.request_body.append(bytes),
                        BodyKind::Response => tracked.exchange.response_body.append(bytes),
                    }
                } else {
                    // Counted after it is taken, like everything a listener is told: a refusal
                    // comes again
                    self.listener.orphaned_body(&request_id, kind)?;
                    self.counts.orphaned_bodies += 1;
                }
                self.maybe_sweep();
            }
            Kind::End(end) => {
                // A refused exchange answers first: it is whole, and one a later event began anew
                // under its id is not
                let tracked = self
                    .refused
                    .remove(&request_id)
                    .or_else(|| self.in_flight.remove(&request_id));
                let Some(mut tracked) = tracked else {
                    // Its start was before what this tailer read, or is lost
                    self.listener.orphaned_end(&request_id)?;
                    self.counts.orphaned_ends += 1;
                    return Ok(());
                };
                tracked.exchange.end = Some(*end);
                if let Err(refusal) = self.finish(&tracked.exchange) {
                    // Everything before its end event is only here
                    self.refused.insert(request_id, tracked);
                    return Err(refusal);
                }
                self.maybe_sweep();
            }
        }
        Ok(())
    }

    fn finish(&mut self, exchange: &Exchange) -> Result<(), Refusal> {
        let Some(end) = &exchange.end else { return Ok(()) };
        for (kind, journaled, observed) in [
            (BodyKind::Request, end.request_checksum, exchange.request_body.observed),
            (
                BodyKind::Response,
                end.response_checksum,
                exchange.response_body.observed,
            ),
        ] {
            // A recorded checksum is the whole condition, and a body nothing was read of does not
            // equal it
            if journaled != Checksum::NotRecorded && journaled != observed {
                self.listener.checksum_mismatch(exchange, kind, journaled, observed)?;
                self.counts.checksum_mismatches += 1;
            }
        }
        if exchange.client_request.start_line.is_some() && end.status > 0 {
            self.listener.complete(exchange)?;
            self.counts.completed += 1;
        } else {
            let reason = match exchange.client_request.start_line {
                None => Incomplete::NoStartEvent,
                Some(_) => Incomplete::NoStatus,
            };
            self.listener.incomplete_end(exchange, reason)?;
            self.counts.incomplete_ends += 1;
        }
        Ok(())
    }

    fn open(&mut self, request_id: String, origin: Origin) -> &mut Exchange {
        self.maybe_sweep();
        if !self.in_flight.contains_key(&request_id) && self.in_flight.len() >= self.options.max_in_flight {
            self.sweep();
            if self.in_flight.len() >= self.options.max_in_flight {
                // A backstop against running out of memory, not a way to tune anything
                let given_up = self.give_up_on(Incomplete::CapacityEvicted, |_| true);
                eprintln!(
                    "More than {} exchanges are open; gave up on all {given_up}, some of which may have been about to end",
                    self.options.max_in_flight
                );
            }
        }
        let tracked = self.in_flight.entry(request_id).or_insert_with_key(|id| Tracked {
            exchange: Exchange::new(id.clone()),
            origin,
        });
        self.oldest.get_or_insert(tracked.exchange.created);
        &mut tracked.exchange
    }

    fn maybe_sweep(&mut self) {
        self.events_since_sweep += 1;
        if self.events_since_sweep >= SWEEP_INTERVAL {
            self.sweep();
        }
    }

    /// Gives up on every exchange older than the maximum age. Also called when nothing arrives.
    pub fn sweep(&mut self) {
        self.events_since_sweep = 0;
        let max_age = self.options.max_age;
        let now = Instant::now();
        let too_old = |created: Instant| now.duration_since(created) > max_age;
        if !self.oldest.is_some_and(too_old) {
            return;
        }
        let given_up = self.give_up_on(Incomplete::TimedOut, |exchange| too_old(exchange.created));
        self.oldest = self.in_flight.values().map(|t| t.exchange.created).min();
        if given_up > 0 {
            eprintln!(
                "Gave up on {given_up} exchange(s) that did not end within {}s: the journal of those requests is incomplete",
                max_age.as_secs()
            );
        }
    }

    fn give_up_on(&mut self, reason: Incomplete, which: impl Fn(&Exchange) -> bool) -> usize {
        let mut given_up: Vec<Tracked> = self
            .in_flight
            .extract_if(|_, tracked| which(&tracked.exchange))
            .map(|(_, tracked)| tracked)
            .collect();
        given_up.sort_by_key(|tracked| tracked.exchange.created);
        for tracked in &given_up {
            self.counts.abandoned += 1;
            if let Err(e) = self.listener.abandoned(&tracked.exchange, reason) {
                eprintln!(
                    "The consumer refused abandoned exchange {} ({}); there is no entry to offer again, so it is dropped: {e}",
                    tracked.exchange.request_id,
                    reason.name()
                );
            }
        }
        given_up.len()
    }
}

fn head(level: r7_journal::events::Level, start_line: Vec<u8>, headers: Option<Arc<Headers>>) -> Head {
    Head {
        level: Some(level),
        start_line: Some(start_line),
        headers,
    }
}

fn resolve(
    integrity: &mut dyn Integrity,
    request_id: &str,
    part: &str,
    headers: HeaderSet<'_>,
    base: Option<&Arc<Headers>>,
) -> Option<Arc<Headers>> {
    match headers {
        HeaderSet::Whole(headers) => Some(Arc::new(headers)),
        HeaderSet::Delta(delta) => match event::rebuild(base, &delta) {
            Ok(headers) => Some(headers),
            Err(reason) => {
                integrity.delta_unreconstructable(request_id, part, &reason);
                None
            }
        },
    }
}
