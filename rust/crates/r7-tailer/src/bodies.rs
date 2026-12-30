//! Bodies stored beside the JSON lines (`json.bodies: files`), which point at them.

use std::borrow::Cow;
use std::fs::File;
use std::io;
use std::num::NonZeroUsize;

use lru::LruCache;

use crate::exchange::Body;
use crate::frames::{Compressor, Frames, record};
use crate::json::Location;
use crate::rolling::{Format, RollingFiles, Rollover};

/// The bodies of one exchange as they were stored: to be passed to [`BodyFiles::commit`] once the
/// line pointing at them is out, or to [`BodyFiles::take_back`] when it failed.
pub struct Stored {
    /// Where the body is; none when there was no body.
    pub request: Option<Location>,
    pub response: Option<Location>,
    /// Those that were not in the file before, by their digests.
    new: Vec<([u8; 32], Location)>,
}

/// Each body is one Zstandard frame in a rotating `.bodies.zst` file: the bytes a [`Location`]
/// names decompress to it, and there is nothing else in the file.
///
/// A body that is in the open file already is pointed at and not stored again. The digests are
/// forgotten with the file, so no line points into a file of an earlier period, and a body is
/// remembered only once its line is out, so none points at bytes that were taken back. They are
/// SHA-256 and not the journal's CRC32C: callers choose their bodies, and a collision would point
/// one caller's line at another's body.
pub struct BodyFiles {
    files: RollingFiles<Bodies>,
    compressor: Compressor,
    digests: LruCache<[u8; 32], Location>,
    /// The file they are of.
    digests_file: String,
}

impl BodyFiles {
    /// `remembered` is how many bodies of the open file are known again.
    pub fn new(rollover: Rollover, level: i32, remembered: NonZeroUsize) -> io::Result<BodyFiles> {
        Ok(BodyFiles {
            compressor: Compressor::new(level)?,
            files: RollingFiles::new(rollover, Bodies)?,
            digests: LruCache::new(remembered),
            digests_file: String::new(),
        })
    }

    /// Stores the bodies of one exchange, both or neither.
    pub fn store(&mut self, request: &Body, response: &Body) -> io::Result<Stored> {
        self.files.roll_if_due()?;
        let file = self.files.file_name()?;
        if file != self.digests_file {
            self.digests_file = file.to_owned();
            self.digests.clear();
        }
        let mut frames = Vec::new();
        let mut new: Vec<([u8; 32], Location)> = Vec::new();
        let mut places = [None, None];
        for (place, body) in places.iter_mut().zip([request, response]) {
            if body.is_empty() {
                continue;
            }
            let digest = body.sha256();
            let known = self.digests.get(&digest);
            let known = known.or_else(|| new.iter().find(|(d, _)| *d == digest).map(|(_, at)| at));
            *place = Some(match known {
                Some(known) => known.clone(),
                None => {
                    let frame = self.compressor.frame(&whole(body))?;
                    let at = Location {
                        file: self.digests_file.clone(),
                        offset: self.files.size() + frames.len() as u64,
                        length: frame.len() as u64,
                    };
                    frames.extend(frame);
                    new.push((digest, at.clone()));
                    at
                }
            });
        }
        if !frames.is_empty() {
            self.files.append(&frames)?;
        }
        let [request, response] = places;
        Ok(Stored { request, response, new })
    }

    /// The line is out: later exchanges with the same bodies may point at these.
    pub fn commit(&mut self, stored: Stored) {
        for (digest, at) in stored.new {
            if at.file == self.digests_file {
                self.digests.put(digest, at);
            }
        }
    }

    /// The line failed, and the exchange is offered again: without this its bodies would be stored
    /// twice.
    pub fn take_back(&mut self, stored: &Stored) -> io::Result<()> {
        match stored.new.first() {
            Some((_, first)) => self.files.take_back(&first.file, first.offset),
            None => Ok(()),
        }
    }

    pub fn roll_if_due(&mut self) -> io::Result<()> {
        self.files.roll_if_due()
    }

    /// What was written is on disk once this returns.
    pub fn sync(&mut self) -> io::Result<()> {
        self.files.sync()
    }

    pub fn close(&mut self) -> io::Result<()> {
        self.files.seal()
    }
}

fn whole(body: &Body) -> Cow<'_, [u8]> {
    match body.fragments.as_slice() {
        [one] => Cow::Borrowed(one),
        more => Cow::Owned(more.concat()),
    }
}

struct Bodies;

impl Format for Bodies {
    const EXTENSION: &'static str = ".bodies.zst";

    /// Up to the first frame that is torn or does not decompress: what follows one cannot be
    /// trusted. Each is decompressed whole, as only its checksum tells of damage inside.
    fn whole(&self, file: &File) -> io::Result<u64> {
        let mut frames = Frames::of(file)?;
        let mut end = 0;
        while let Some((offset, frame)) = frames.next_frame()? {
            let length = frame.len() as u64;
            if record(frame)
                .and_then(|mut body| io::copy(&mut body, &mut io::sink()))
                .is_err()
            {
                tracing::error!("The body at offset {offset} cannot be read; keeping those before it");
                break;
            }
            end = offset + length;
        }
        Ok(end)
    }
}
