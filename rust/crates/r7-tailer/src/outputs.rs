//! What the tailer writes: WARC records, JSON lines, or both, with the lines pointing at the
//! records.

use std::fmt;
use std::io;
use std::num::NonZeroUsize;
use std::os::unix::fs::FileExt;

use lru::LruCache;
use r7_journal::events::Checksum;

use crate::bodies::{BodyFiles, Stored};
use crate::exchange::{Body, BodyKind, Exchange, ExchangeListener, Incomplete, Refusal};
use crate::json::{Bodies, LineOutput, Location, write_line};
use crate::rolling::{Format, RollingFiles, Rollover};
use crate::warc::{WarcWriter, Written};

/// The most exchanges whose records are kept for another try. The reader goes on with other shards
/// after a refusal, so there can be one for each; past this the oldest is archived again.
const MAX_KEPT: NonZeroUsize = NonZeroUsize::new(1024).unwrap();

/// Where the lines have the bodies of exchanges that no WARC file holds them of.
pub enum LineBodies {
    None,
    Inline,
    Files(Box<BodyFiles>),
}

/// JSON lines to one destination.
pub struct Lines {
    to: Box<dyn LineOutput>,
    bodies: LineBodies,
    line: Vec<u8>,
}

/// Why a line failed, and whether it can have reached its reader all the same.
#[derive(Debug)]
struct LineFailed {
    cause: io::Error,
    may_be_out: bool,
}

impl Lines {
    pub fn new(to: Box<dyn LineOutput>, bodies: LineBodies) -> Lines {
        Lines {
            to,
            bodies,
            line: Vec::new(),
        }
    }

    /// Bodies go to their files first. If the line then fails they are taken back, unless it may
    /// have got out: later bodies would then overwrite the bytes it points at. Those are kept, and
    /// the next try points at them.
    fn write(
        &mut self,
        exchange: &Exchange,
        incomplete: Option<Incomplete>,
        warc: Option<&Location>,
        in_warc: InWarc,
    ) -> Result<(), LineFailed> {
        let failed = |cause| LineFailed {
            cause,
            may_be_out: false,
        };
        let mut stored: Option<Stored> = None;
        if let LineBodies::Files(files) = &mut self.bodies
            && !(in_warc.request && in_warc.response)
        {
            let none = Body::default();
            let request = if in_warc.request { &none } else { &exchange.request_body };
            let response = if in_warc.response {
                &none
            } else {
                &exchange.response_body
            };
            stored = Some(files.store(request, response).map_err(failed)?);
        }
        let bodies = match (&stored, &self.bodies) {
            (Some(stored), _) => Bodies::Stored(stored.request.as_ref(), stored.response.as_ref()),
            (None, LineBodies::Inline) => Bodies::Inline {
                request: !in_warc.request,
                response: !in_warc.response,
            },
            _ => Bodies::None,
        };
        write_line(&mut self.line, exchange, incomplete, bodies, warc);
        let written = self.to.write_line(&self.line);
        // One line with a large body does not hold its memory for good
        self.line.clear();
        self.line.shrink_to(1024 * 1024);

        let may_be_out = !self.to.is_atomic();
        if let (LineBodies::Files(files), Some(stored)) = (&mut self.bodies, stored) {
            if written.is_ok() || may_be_out {
                files.commit(stored);
            } else if let Err(e) = files.take_back(&stored) {
                tracing::error!(
                    "Could not take back the bodies of exchange {} after its line failed; it is tried again before \
                     anything else is stored: {e}",
                    exchange.request_id
                );
            }
        }
        written.map_err(|cause| LineFailed { cause, may_be_out })
    }
}

/// The bodies that a WARC record has, so that the line need not.
#[derive(Clone, Copy, Default)]
struct InWarc {
    request: bool,
    response: bool,
}

/// How often something was told of that is only worth saying once.
#[derive(Default)]
struct Occurrences(u64);

impl Occurrences {
    fn tell(&mut self, message: fmt::Arguments<'_>) {
        if self.0 == 0 {
            tracing::warn!("{message}. Further ones are not logged.");
        }
        self.0 += 1;
    }
}

/// Hands each exchange to the outputs there are: its WARC records first, then its line, which has
/// the bodies only if the records do not.
///
/// The two are one unit. An exchange is offered again after a failure, so records whose line
/// failed are taken back, or every try would archive it once more. If the line may have got out
/// they stay, as it names them, and the next try points at them too.
///
/// Exchanges that are not whole have a line and no records.
pub struct Outputs {
    warc: Option<WarcWriter>,
    /// Only exchanges with a body are archived.
    only_with_body: bool,
    lines: Option<Lines>,
    /// Records of exchanges whose line may have got out, by request id.
    kept: LruCache<String, Location>,
    incomplete: Occurrences,
    abandoned: Occurrences,
    orphaned_ends: Occurrences,
    orphaned_bodies: Occurrences,
}

impl Outputs {
    pub fn new(warc: Option<WarcWriter>, only_with_body: bool, lines: Option<Lines>) -> Outputs {
        Outputs {
            warc,
            only_with_body,
            lines,
            kept: LruCache::new(MAX_KEPT),
            incomplete: Occurrences::default(),
            abandoned: Occurrences::default(),
            orphaned_ends: Occurrences::default(),
            orphaned_bodies: Occurrences::default(),
        }
    }

    /// Finishes the files that are full or old. To be called after each read, so that a quiet
    /// journal has its files finished too.
    pub fn roll_if_due(&mut self) -> io::Result<()> {
        self.each(WarcWriter::roll_if_due, |to| to.roll_if_due(), BodyFiles::roll_if_due)
    }

    /// Finishes every file.
    pub fn close(&mut self) -> io::Result<()> {
        self.each(WarcWriter::close, |to| to.close(), BodyFiles::close)
    }

    /// Every output has its turn, whatever happened to the others; the first failure is told.
    fn each(
        &mut self,
        warc: fn(&mut WarcWriter) -> io::Result<()>,
        lines: fn(&mut dyn LineOutput) -> io::Result<()>,
        bodies: fn(&mut BodyFiles) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut result = self.warc.as_mut().map_or(Ok(()), warc);
        if let Some(to) = &mut self.lines {
            result = result.and(lines(to.to.as_mut()));
            if let LineBodies::Files(files) = &mut to.bodies {
                result = result.and(bodies(files));
            }
        }
        result
    }

    fn archive(&mut self, exchange: &Exchange) -> io::Result<Option<Written>> {
        let without_body = exchange.request_body.is_empty() && exchange.response_body.is_empty();
        match &mut self.warc {
            Some(warc) if !(self.only_with_body && without_body) => warc.write(exchange),
            _ => Ok(None),
        }
    }

    fn not_whole(&mut self, exchange: &Exchange, reason: Incomplete) -> Result<(), Refusal> {
        match &mut self.lines {
            Some(lines) => Ok(lines
                .write(exchange, Some(reason), None, InWarc::default())
                .map_err(|failed| failed.cause)?),
            None => Ok(()),
        }
    }
}

impl ExchangeListener for Outputs {
    fn complete(&mut self, exchange: &Exchange) -> Result<(), Refusal> {
        let kept = self.kept.peek(&exchange.request_id).cloned();
        let mut written = match kept {
            Some(_) => None,
            None => self.archive(exchange)?,
        };
        let at = kept.as_ref().or(written.as_ref().map(|written| &written.at));
        let line = match &mut self.lines {
            Some(lines) => {
                // A head missing from the journal has no record, and then nor has its body; and
                // damaged bytes are never archived
                let stores = at.is_some() && self.warc.as_ref().is_some_and(WarcWriter::stores_bodies);
                let in_warc = InWarc {
                    request: stores
                        && exchange.client_request.start_line.is_some()
                        && exchange.mismatch(BodyKind::Request).is_none(),
                    response: stores
                        && exchange.client_response.start_line.is_some()
                        && exchange.mismatch(BodyKind::Response).is_none(),
                };
                lines.write(exchange, None, at, in_warc)
            }
            None => Ok(()),
        };
        if let (Some(warc), Some(written)) = (&mut self.warc, written.take()) {
            match &line {
                Err(LineFailed { may_be_out: false, .. }) => {
                    if let Err(e) = warc.take_back(&written) {
                        tracing::error!(
                            "Could not take back the WARC records of exchange {} after its line failed; it is tried \
                             again before anything else is written: {e}",
                            exchange.request_id
                        );
                    }
                }
                Err(_) => {
                    self.kept.put(exchange.request_id.clone(), written.at.clone());
                    warc.commit(written);
                }
                Ok(()) => warc.commit(written),
            }
        }
        line.map_err(|failed| failed.cause)?;
        self.kept.pop(&exchange.request_id);
        Ok(())
    }

    fn incomplete_end(&mut self, exchange: &Exchange, reason: Incomplete) -> Result<(), Refusal> {
        self.not_whole(exchange, reason)?;
        self.incomplete.tell(format_args!(
            "Exchange {} ended but is no whole record ({})",
            exchange.request_id,
            reason.name()
        ));
        Ok(())
    }

    fn abandoned(&mut self, exchange: &Exchange, reason: Incomplete) -> Result<(), Refusal> {
        self.not_whole(exchange, reason)?;
        self.abandoned.tell(format_args!(
            "Exchange {} never ended ({}); it is written as far as it is known",
            exchange.request_id,
            reason.name()
        ));
        Ok(())
    }

    fn orphaned_end(&mut self, request_id: &str) -> Result<(), Refusal> {
        self.orphaned_ends.tell(format_args!(
            "Exchange {request_id} ended and nothing else is known of it; expected while a tailer catches up, \
             suspicious otherwise"
        ));
        Ok(())
    }

    fn orphaned_body(&mut self, request_id: &str, kind: BodyKind) -> Result<(), Refusal> {
        self.orphaned_bodies.tell(format_args!(
            "There is a {} body for exchange {request_id} and no start of it",
            kind.name()
        ));
        Ok(())
    }

    fn sync(&mut self) -> io::Result<()> {
        self.each(WarcWriter::sync, |to| to.sync(), BodyFiles::sync)
    }

    fn checksum_mismatch(
        &mut self,
        exchange: &Exchange,
        kind: BodyKind,
        journaled: Checksum,
        observed: Checksum,
    ) -> Result<(), Refusal> {
        tracing::error!(
            "The {} body of exchange {} is not the one the gateway saw: recorded {journaled}, read {observed}",
            kind.name(),
            exchange.request_id
        );
        Ok(())
    }
}

/// JSON lines in rotating files.
pub struct LineFiles(RollingFiles<JsonLines>);

impl LineFiles {
    pub fn new(rollover: Rollover) -> io::Result<LineFiles> {
        Ok(LineFiles(RollingFiles::new(rollover, JsonLines)?))
    }
}

impl LineOutput for LineFiles {
    fn write_line(&mut self, line: &[u8]) -> io::Result<()> {
        self.0.roll_if_due()?;
        self.0.append(line).map(|_| ())
    }

    /// A line that failed is cut off again
    fn is_atomic(&self) -> bool {
        true
    }

    fn roll_if_due(&mut self) -> io::Result<()> {
        self.0.roll_if_due()
    }

    fn sync(&mut self) -> io::Result<()> {
        self.0.sync()
    }

    fn close(&mut self) -> io::Result<()> {
        self.0.seal()
    }
}

struct JsonLines;

impl Format for JsonLines {
    const EXTENSION: &'static str = ".jsonl";

    fn whole(&self, file: &std::fs::File) -> io::Result<u64> {
        let mut piece = [0; 64 * 1024];
        let mut end = file.metadata()?.len();
        while end > 0 {
            let start = end.saturating_sub(piece.len() as u64);
            let piece = &mut piece[..(end - start) as usize];
            file.read_exact_at(piece, start)?;
            if let Some(last) = piece.iter().rposition(|&byte| byte == b'\n') {
                return Ok(start + last as u64 + 1);
            }
            end = start;
        }
        Ok(0)
    }
}
