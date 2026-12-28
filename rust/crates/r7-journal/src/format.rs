//! The numbers and the arithmetic of r7f version 2 (`design/journal-format.md`), shared by
//! the writer, the reader and recovery. Every integer of the framing is big-endian.

/// `R7F1`, the file magic at offset 0 (design/journal-format.md §3.2).
pub const MAGIC: u32 = 0x5237_4631;
/// The format version this crate writes and reads.
pub const VERSION: u16 = 2;
/// Bytes before the first fragment.
pub const PREAMBLE_SIZE: u64 = 1024;

pub const OFF_MAGIC: u64 = 0;
pub const OFF_VERSION: u64 = 4;
pub const OFF_SEGMENT_SEQUENCE: u64 = 6;
pub const OFF_CREATED: u64 = 14;
pub const OFF_SEAL_MAGIC: u64 = 22;
pub const OFF_ENTRY_COUNT: u64 = 26;
pub const OFF_LAST_SEQUENCE: u64 = 34;
pub const OFF_DATA_END: u64 = 38;
pub const OFF_SEAL_FLAGS: u64 = 46;
pub const OFF_BLOCK_SIZE: u64 = 50;
pub const OFF_CODEC: u64 = 54;

/// `R7FS`, written last when a segment is sealed.
pub const SEAL_MAGIC: u32 = 0x5237_4653;
/// Seal flag: readable content past Data End was deliberately not published (design/journal-format.md §3.2).
pub const SEAL_FLAG_RETAIN: u32 = 0x1;

/// The block size the gateway writes. A reader takes it from each segment's preamble.
pub const DEFAULT_BLOCK_SIZE: u32 = 32 * 1024;
pub const MIN_BLOCK_SIZE: u32 = 4 * 1024;
pub const MAX_BLOCK_SIZE: u32 = 1024 * 1024;

/// Entries stored as written.
pub const CODEC_NONE: u16 = 0;
/// Entries stored in zstd batches (design/journal-format.md §4.4).
pub const CODEC_ZSTD_BATCH: u16 = 2;
/// A batch's PlainLength and EntryCount.
pub const BATCH_HEADER_SIZE: usize = 8;

/// `R7F2`, every fragment's magic; for a FULL or FIRST fragment it is the commit (§5.1).
pub const FRAGMENT_MAGIC: u32 = 0x5237_4632;
pub const FRAGMENT_HEADER_SIZE: u64 = 16;
/// A header and one byte of data: less than this left in a block is padding (§4.3).
pub const MIN_FRAGMENT_SIZE: u64 = FRAGMENT_HEADER_SIZE + 1;
pub const OFF_FRAGMENT_TYPE: u64 = 4;
pub const OFF_FRAGMENT_LENGTH: u64 = 8;
pub const OFF_FRAGMENT_CRC: u64 = 12;

pub const FULL: u8 = 1;
pub const FIRST: u8 = 2;
pub const MIDDLE: u8 = 3;
pub const LAST: u8 = 4;

/// An entry's Sequence, FBLen and RawLen (§4.2).
pub const ENTRY_HEADER_SIZE: usize = 12;
pub const FIRST_SEQUENCE: u32 = 1;

/// `.flux`: a segment being written.
pub const ACTIVE_EXTENSION: &str = ".flux";
/// `.r7f`: a sealed segment.
pub const SEALED_EXTENSION: &str = ".r7f";
/// `.corrupt`: a file recovery could not read at all, set aside.
pub const CORRUPT_EXTENSION: &str = ".corrupt";

/// What a segment's file name says: `shard-<shard>-<created>-<sequence>` while it is written, with
/// `-<first event>-<last event>` appended once sealed. Times are epoch milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SegmentName {
    pub shard: i32,
    pub created: i64,
    pub sequence: i64,
    pub last_event: Option<i64>,
}

impl SegmentName {
    /// Of a file name without its extensions; `None` for a name the gateway does not give.
    pub fn parse(stem: &str) -> Option<SegmentName> {
        let mut parts = stem.strip_prefix("shard-")?.split('-');
        let shard = parts.next()?.parse().ok()?;
        let numbers: Vec<i64> = parts.map(str::parse).collect::<Result<_, _>>().ok()?;
        Some(SegmentName {
            shard,
            created: *numbers.first()?,
            sequence: *numbers.get(1)?,
            last_event: numbers.get(3).copied(),
        })
    }
}

pub fn is_valid_block_size(size: u64) -> bool {
    (u64::from(MIN_BLOCK_SIZE)..=u64::from(MAX_BLOCK_SIZE)).contains(&size) && size.is_power_of_two()
}

/// The first block boundary after `position`.
pub fn next_boundary(position: u64, block: u64) -> u64 {
    (position & !(block - 1)) + block
}

/// Where an entry placed at `position` starts: past the padding when fewer than
/// [`MIN_FRAGMENT_SIZE`] bytes remain in the block.
pub fn entry_start(position: u64, block: u64) -> u64 {
    let boundary = next_boundary(position, block);
    if boundary - position < MIN_FRAGMENT_SIZE {
        boundary
    } else {
        position
    }
}

/// Data bytes a fragment starting at `start` can carry before the block ends.
pub fn first_capacity(start: u64, block: u64) -> u64 {
    next_boundary(start, block) - start - FRAGMENT_HEADER_SIZE
}

/// Data bytes a continuation fragment, which starts at a boundary, can carry.
pub fn continuation_capacity(block: u64) -> u64 {
    block - FRAGMENT_HEADER_SIZE
}

/// One past the last byte of `content` bytes placed from `start`, split if they do not fit.
pub fn entry_end(start: u64, content: u64, block: u64) -> u64 {
    let first = first_capacity(start, block);
    if content <= first {
        return start + FRAGMENT_HEADER_SIZE + content;
    }
    let rest = content - first;
    let per_block = continuation_capacity(block);
    let continuations = rest.div_ceil(per_block);
    let last = rest - (continuations - 1) * per_block;
    next_boundary(start, block) + (continuations - 1) * block + FRAGMENT_HEADER_SIZE + last
}

/// zstd's `ZSTD_COMPRESSBOUND`: the most one frame of `plain` bytes can take.
pub fn compress_bound(plain: usize) -> usize {
    let small = 128 << 10;
    plain + (plain >> 8) + if plain < small { (small - plain) >> 11 } else { 0 }
}

/// The CRC32C of a fragment: Type, Flags, Reserved and Length (header bytes 4..12), then Data.
pub fn fragment_crc(header: &[u8], data: &[u8]) -> u32 {
    crc32c::crc32c_append(crc32c::crc32c(&header[4..12]), data)
}

pub fn be_u16(bytes: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([bytes[at], bytes[at + 1]])
}

pub fn be_u32(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(bytes[at..at + 4].try_into().expect("four bytes"))
}

pub fn be_u64(bytes: &[u8], at: usize) -> u64 {
    u64::from_be_bytes(bytes[at..at + 8].try_into().expect("eight bytes"))
}

/// What a segment's preamble says about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preamble {
    pub segment_sequence: u64,
    pub created_epoch_millis: i64,
    pub block_size: u64,
    pub codec: u16,
    /// The seal record, when the seal magic is there (§3.2).
    pub seal: Option<Seal>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Seal {
    pub entry_count: u64,
    pub last_sequence: u32,
    pub data_end: u64,
    pub flags: u32,
}

/// Why a file cannot be read as a segment at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreambleError {
    TooShort,
    /// All zero: a segment created and never written.
    Unwritten,
    Magic(u32),
    Version(u16),
    BlockSize(u32),
    Codec(u16),
}

impl std::fmt::Display for PreambleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooShort => write!(f, "shorter than the {PREAMBLE_SIZE}-byte preamble"),
            Self::Unwritten => write!(f, "preamble never written"),
            Self::Magic(m) => write!(f, "bad file magic 0x{m:08X}"),
            Self::Version(v) => write!(f, "unsupported version {v}"),
            Self::BlockSize(b) => write!(f, "invalid block size {b}"),
            Self::Codec(c) => write!(f, "unsupported codec {c}"),
        }
    }
}

impl Preamble {
    pub fn parse(bytes: &[u8]) -> Result<Preamble, PreambleError> {
        if (bytes.len() as u64) < PREAMBLE_SIZE {
            return Err(PreambleError::TooShort);
        }
        let magic = be_u32(bytes, OFF_MAGIC as usize);
        if magic != MAGIC {
            return Err(if bytes[..PREAMBLE_SIZE as usize].iter().all(|&b| b == 0) {
                PreambleError::Unwritten
            } else {
                PreambleError::Magic(magic)
            });
        }
        let version = be_u16(bytes, OFF_VERSION as usize);
        if version != VERSION {
            return Err(PreambleError::Version(version));
        }
        let block_size = be_u32(bytes, OFF_BLOCK_SIZE as usize);
        if !is_valid_block_size(u64::from(block_size)) {
            return Err(PreambleError::BlockSize(block_size));
        }
        let codec = be_u16(bytes, OFF_CODEC as usize);
        if codec != CODEC_NONE && codec != CODEC_ZSTD_BATCH {
            return Err(PreambleError::Codec(codec));
        }
        let seal = (be_u32(bytes, OFF_SEAL_MAGIC as usize) == SEAL_MAGIC).then(|| Seal {
            entry_count: be_u64(bytes, OFF_ENTRY_COUNT as usize),
            last_sequence: be_u32(bytes, OFF_LAST_SEQUENCE as usize),
            data_end: be_u64(bytes, OFF_DATA_END as usize),
            flags: be_u32(bytes, OFF_SEAL_FLAGS as usize),
        });
        Ok(Preamble {
            segment_sequence: be_u64(bytes, OFF_SEGMENT_SEQUENCE as usize),
            created_epoch_millis: be_u64(bytes, OFF_CREATED as usize) as i64,
            block_size: u64::from(block_size),
            codec,
            seal,
        })
    }

    /// The preamble of a fresh segment: everything past the fixed fields stays zero.
    pub fn encode(segment_sequence: u64, created_epoch_millis: i64, block_size: u32, codec: u16) -> Vec<u8> {
        let mut out = vec![0; PREAMBLE_SIZE as usize];
        out[0..4].copy_from_slice(&MAGIC.to_be_bytes());
        out[4..6].copy_from_slice(&VERSION.to_be_bytes());
        out[6..14].copy_from_slice(&segment_sequence.to_be_bytes());
        out[14..22].copy_from_slice(&created_epoch_millis.to_be_bytes());
        out[50..54].copy_from_slice(&block_size.to_be_bytes());
        out[54..56].copy_from_slice(&codec.to_be_bytes());
        out
    }
}

/// The seal record's fields before the seal magic: Entry Count, Last Sequence, Data End and
/// Seal Flags, 24 bytes from [`OFF_ENTRY_COUNT`].
pub fn seal_fields(seal: &Seal) -> [u8; 24] {
    let mut out = [0; 24];
    out[0..8].copy_from_slice(&seal.entry_count.to_be_bytes());
    out[8..12].copy_from_slice(&seal.last_sequence.to_be_bytes());
    out[12..20].copy_from_slice(&seal.data_end.to_be_bytes());
    out[20..24].copy_from_slice(&seal.flags.to_be_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const B: u64 = 32 * 1024;

    #[test]
    fn an_entry_that_fits_its_block_is_one_fragment_and_one_that_does_not_is_split() {
        assert_eq!(entry_end(1024, 100, B), 1024 + 16 + 100);
        // The rest of the first block, then a whole continuation, then 10 bytes
        let first = B - 1024 - 16;
        assert_eq!(entry_end(1024, first, B), B);
        assert_eq!(entry_end(1024, first + (B - 16) + 10, B), 2 * B + 16 + 10);
    }

    #[test]
    fn fewer_than_seventeen_bytes_left_in_a_block_are_padding() {
        assert_eq!(entry_start(B - 17, B), B - 17);
        assert_eq!(entry_start(B - 16, B), B);
        assert_eq!(entry_start(B, B), B);
    }

    #[test]
    fn compress_bound_is_zstds() {
        for n in [0, 1, 100, 32 * 1024, 128 << 10, 1 << 20] {
            assert_eq!(compress_bound(n), zstd::zstd_safe::compress_bound(n), "{n}");
        }
    }

    #[test]
    fn a_preamble_reads_back_what_was_written() {
        let bytes = Preamble::encode(7, 1_767_225_600_000, DEFAULT_BLOCK_SIZE, CODEC_ZSTD_BATCH);
        let p = Preamble::parse(&bytes).expect("valid");
        assert_eq!(
            (
                p.segment_sequence,
                p.created_epoch_millis,
                p.block_size,
                p.codec,
                p.seal
            ),
            (7, 1_767_225_600_000, B, 2, None)
        );
        assert_eq!(Preamble::parse(&[0; 1024]), Err(PreambleError::Unwritten));
        let mut v1 = bytes.clone();
        v1[5] = 1;
        assert_eq!(Preamble::parse(&v1), Err(PreambleError::Version(1)));
        let mut codec1 = bytes;
        codec1[55] = 1;
        assert_eq!(Preamble::parse(&codec1), Err(PreambleError::Codec(1)));
    }
}
