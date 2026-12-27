//! The gateway's journal: shards, each its own segments and writer, with an exchange's entries
//! all in the shard its request id picks.

use std::cell::RefCell;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use crate::events::{self, Encoder, End, Fields, IpSource, Level};
use crate::shard::{JournalError, Shard, ShardConfig};

/// How the journal is set up: `storage` in server.yaml.
#[derive(Debug, Clone)]
pub struct JournalConfig {
    pub dir: PathBuf,
    /// A power of two.
    pub shard_count: u32,
    pub segment_size: u64,
    pub pre_fault: bool,
    /// zstd level from 1 to 19, or 0 to write entries uncompressed.
    pub compression_level: i32,
}

thread_local! {
    static ENCODER: RefCell<Encoder> = RefCell::new(Encoder::default());
}

pub struct Journal {
    shards: Vec<Shard>,
}

impl Journal {
    /// Opens every shard. Run recovery over the directory first.
    pub fn open(config: &JournalConfig) -> io::Result<Journal> {
        if !config.shard_count.is_power_of_two() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "shard count must be a power of 2",
            ));
        }
        let mut shards = Vec::with_capacity(config.shard_count as usize);
        for shard in 0..config.shard_count {
            let opened = Shard::open(&ShardConfig {
                dir: config.dir.clone(),
                shard,
                segment_size: config.segment_size,
                pre_fault: config.pre_fault,
                compression_level: config.compression_level,
            });
            match opened {
                Ok(opened) => shards.push(opened),
                Err(e) => {
                    // The shards already open have writer and warmer threads and a segment
                    // each: closed, not left running behind a journal that never opened
                    for open in &shards {
                        let _ = open.close();
                    }
                    return Err(e);
                }
            }
        }
        Ok(Journal { shards })
    }

    /// The shard every entry of this exchange goes to, as the Java gateway picks it.
    pub fn shard(&self, request_id: &str) -> &Shard {
        &self.shards[events::shard_of(request_id, self.shards.len())]
    }

    pub fn shards(&self) -> &[Shard] {
        &self.shards
    }

    /// Bytes placed in segments across every shard, after compression.
    pub fn bytes_placed(&self) -> u64 {
        self.shards.iter().map(Shard::bytes_placed).sum()
    }

    /// The first shard failure, if any shard stopped accepting entries.
    pub fn failure(&self) -> Option<Arc<str>> {
        self.shards.iter().find_map(Shard::failure)
    }

    pub fn flush(&self) -> Result<(), JournalError> {
        self.shards.iter().try_for_each(Shard::flush)
    }

    /// Closes every shard, sealing its segment; the first error is returned after all are closed.
    pub fn close(&self) -> io::Result<()> {
        let mut first = Ok(());
        for shard in &self.shards {
            if let Err(e) = shard.close()
                && first.is_ok()
            {
                first = Err(e);
            }
        }
        first
    }

    fn write(
        &self,
        request_id: &str,
        raw: &[u8],
        encode: impl FnOnce(&mut Encoder) -> &[u8],
    ) -> Result<usize, JournalError> {
        let shard = self.shard(request_id);
        ENCODER.with_borrow_mut(|encoder| shard.append(encode(encoder), raw))
    }

    pub fn client_request<H: Fields + ?Sized>(
        &self,
        level: Level,
        request_id: &str,
        start_line: &[u8],
        headers: &H,
        client_ip: &[u8],
        source: IpSource,
    ) -> Result<usize, JournalError> {
        self.write(request_id, &[], |e| {
            e.client_request(level, request_id, start_line, headers, client_ip, source)
        })
    }

    pub fn upstream_request<H: Fields + ?Sized, B: Fields + ?Sized>(
        &self,
        level: Level,
        request_id: &str,
        start_line: &[u8],
        headers: &H,
        base: Option<&B>,
    ) -> Result<usize, JournalError> {
        self.write(request_id, &[], |e| {
            e.upstream_request(level, request_id, start_line, headers, base)
        })
    }

    pub fn upstream_response<H: Fields + ?Sized>(
        &self,
        level: Level,
        request_id: &str,
        status: u16,
        start_line: &[u8],
        headers: &H,
        relayed: bool,
    ) -> Result<usize, JournalError> {
        self.write(request_id, &[], |e| {
            e.upstream_response(level, request_id, status, start_line, headers, relayed)
        })
    }

    pub fn client_response<H: Fields + ?Sized, B: Fields + ?Sized>(
        &self,
        level: Level,
        request_id: &str,
        status: u16,
        start_line: &[u8],
        headers: &H,
        base: Option<&B>,
    ) -> Result<usize, JournalError> {
        self.write(request_id, &[], |e| {
            e.client_response(level, request_id, status, start_line, headers, base)
        })
    }

    /// Journals body bytes, in pieces small enough to batch when the journal compresses.
    /// Empty data writes nothing.
    pub fn request_body(&self, request_id: &str, data: &[u8]) -> Result<usize, JournalError> {
        self.body(request_id, data, Encoder::request_body)
    }

    pub fn response_body(&self, request_id: &str, data: &[u8]) -> Result<usize, JournalError> {
        self.body(request_id, data, Encoder::response_body)
    }

    fn body(
        &self,
        request_id: &str,
        data: &[u8],
        event: for<'a> fn(&'a mut Encoder, &'a str, u32) -> &'a [u8],
    ) -> Result<usize, JournalError> {
        let shard = self.shard(request_id);
        // A piece's length is a uint32 in the event, whatever the shard would take
        let piece = shard.body_piece().min(u32::MAX as usize);
        let mut written = 0;
        for chunk in data.chunks(piece) {
            let length = chunk.len() as u32;
            written += ENCODER.with_borrow_mut(|encoder| shard.append(event(encoder, request_id, length), chunk))?;
        }
        Ok(written)
    }

    pub fn end_exchange(&self, request_id: &str, end: &End) -> Result<usize, JournalError> {
        self.write(request_id, &[], |e| e.end_exchange(request_id, end))
    }
}
