//! Files of Zstandard frames, one frame a record: how records are written, and how they are found
//! again without an index.

use std::fs::File;
use std::io::{self, BufReader, Read};
use std::os::unix::fs::FileExt;

use zstd::bulk;
use zstd::zstd_safe::{self, CParameter};

pub const MIN_LEVEL: i32 = 1;

/// The highest compression level there is.
pub fn max_level() -> i32 {
    zstd_safe::max_c_level()
}

/// Compresses each record into a frame of its own, with its size and a checksum.
pub struct Compressor(bulk::Compressor<'static>);

impl Compressor {
    pub fn new(level: i32) -> io::Result<Compressor> {
        if !(MIN_LEVEL..=max_level()).contains(&level) {
            let message = format!("zstd level {level} is not between {MIN_LEVEL} and {}", max_level());
            return Err(io::Error::new(io::ErrorKind::InvalidInput, message));
        }
        let mut compressor = bulk::Compressor::new(level)?;
        compressor.set_parameter(CParameter::ChecksumFlag(true))?;
        compressor.set_parameter(CParameter::ContentSizeFlag(true))?;
        Ok(Compressor(compressor))
    }

    pub fn frame(&mut self, record: &[u8]) -> io::Result<Vec<u8>> {
        self.0.compress(record)
    }
}

/// Reads the record of `frame`; its checksum is compared at the end.
pub fn record(frame: &[u8]) -> io::Result<BufReader<impl Read>> {
    let decoder = zstd::stream::read::Decoder::with_buffer(frame)?.single_frame();
    Ok(BufReader::new(decoder))
}

/// How much is read of a file at a time.
const PIECE: usize = 256 * 1024;

/// The frames of a file, in order.
pub struct Frames<'a> {
    file: &'a File,
    size: u64,
    /// The file from `at` on, as far as it was read.
    ahead: Vec<u8>,
    at: u64,
    /// The frames of `ahead` handed out, and the last of them.
    given: std::ops::Range<usize>,
}

impl<'a> Frames<'a> {
    pub fn of(file: &'a File) -> io::Result<Frames<'a>> {
        Ok(Frames {
            file,
            size: file.metadata()?.len(),
            ahead: Vec::new(),
            at: 0,
            given: 0..0,
        })
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    /// The next whole frame and its offset. `None` at the end of the file, or where what follows
    /// is no whole frame; [`Frames::end`] says which.
    pub fn next_frame(&mut self) -> io::Result<Option<(u64, &[u8])>> {
        loop {
            let next = &self.ahead[self.given.end..];
            match zstd_safe::find_frame_compressed_size(next) {
                Ok(length) if length > 0 => {
                    self.given = self.given.end..self.given.end + length;
                    let offset = self.at + self.given.start as u64;
                    return Ok(Some((offset, &self.ahead[self.given.clone()])));
                }
                Err(code) if !next.is_empty() && !is_cut_short(code) => return Ok(None),
                _ => {}
            }
            // Only here, as each time moves what is left
            self.at += self.given.end as u64;
            self.ahead.drain(..self.given.end);
            self.given = 0..0;
            let have = self.ahead.len();
            let left = self.size - self.at - have as u64;
            if left == 0 {
                return Ok(None);
            }
            let more = have.max(PIECE).min(usize::try_from(left).unwrap_or(usize::MAX));
            self.ahead.resize(have + more, 0);
            self.file
                .read_exact_at(&mut self.ahead[have..], self.at + have as u64)?;
        }
    }

    /// One past the last frame handed out.
    pub fn end(&self) -> u64 {
        self.at + self.given.end as u64
    }
}

/// Whether a frame's size is not known because the data ends too soon, and not because it is
/// damaged.
fn is_cut_short(code: usize) -> bool {
    zstd_safe::get_error_name(code) == "Src size is incorrect"
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn file(name: &str, bytes: &[u8]) -> File {
        let path = std::env::temp_dir().join(format!("r7-frames-{}-{name}", std::process::id()));
        let mut file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .expect("opened");
        std::fs::remove_file(path).expect("unlinked");
        file.write_all(bytes).expect("written");
        file
    }

    #[test]
    fn frames_larger_than_a_piece_are_found_and_a_torn_or_foreign_end_is_not_one() {
        let mut compressor = Compressor::new(1).expect("a level");
        let noise: Vec<u8> = (0..3 * PIECE as u64)
            .map(|n| (n.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 56) as u8)
            .collect();
        let records = [&b"first"[..], &noise, b"", b"last"];
        let mut bytes = Vec::new();
        let mut starts = Vec::new();
        for record in records {
            starts.push(bytes.len() as u64);
            bytes.extend(compressor.frame(record).expect("compressed"));
        }
        let whole = bytes.len() as u64;
        let last = bytes[starts[3] as usize..].to_vec();
        for tail in [&[][..], &last[..last.len() - 1], &last[..3], b"no frame at all"] {
            let file = file("frames", &[&bytes[..], tail].concat());
            let mut frames = Frames::of(&file).expect("opened");
            for (start, expected) in starts.iter().zip(records) {
                let (offset, frame) = frames.next_frame().expect("read").expect("a frame");
                assert_eq!(offset, *start);
                let mut read = Vec::new();
                record(frame).expect("a frame").read_to_end(&mut read).expect("whole");
                assert!(read == expected);
            }
            assert!(frames.next_frame().expect("read").is_none());
            assert_eq!((frames.end(), frames.size()), (whole, whole + tail.len() as u64));
        }
    }

    #[test]
    fn levels_are_those_of_the_library() {
        assert!(Compressor::new(0).is_err() && Compressor::new(23).is_err());
        assert!(Compressor::new(1).is_ok() && Compressor::new(22).is_ok());
    }
}
