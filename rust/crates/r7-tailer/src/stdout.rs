//! Lines to standard output, without waiting for whoever reads them once the tailer is to stop.

use std::io::{self, Stdout as Std};
use std::os::fd::AsFd;

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{FileType, fstat};

use crate::json::LineOutput;
use crate::tailer::Stop;

/// What a pipe that is ready takes without blocking: it is ready while it has a free page.
const READY: usize = 4096;
const WAIT: Timespec = Timespec {
    tv_sec: 0,
    tv_nsec: 100_000_000,
};

/// A reader that has stopped reading would otherwise hold a write, and with it the checkpoints and
/// the open files, until the process is killed. The pipe is not made non-blocking for this: whoever
/// else has it open would find it so.
pub struct Stdout {
    to: Std,
    stop: Stop,
    /// A file never blocks for want of a reader.
    is_file: bool,
}

impl Stdout {
    pub fn new(stop: Stop) -> io::Result<Stdout> {
        let to = io::stdout();
        let is_file = FileType::from_raw_mode(fstat(&to)?.st_mode) == FileType::RegularFile;
        Ok(Stdout { to, stop, is_file })
    }

    fn wait_until_ready(&self) -> io::Result<()> {
        loop {
            let to = self.to.as_fd();
            match poll(&mut [PollFd::new(&to, PollFlags::OUT)], Some(&WAIT)) {
                Ok(0) if self.stop.is_stopped() => {
                    return Err(io::Error::other(
                        "nothing reads standard output, and the tailer is to stop",
                    ));
                }
                Ok(0) | Err(rustix::io::Errno::INTR) => {}
                // Or it failed, as the write then does
                Ok(_) => return Ok(()),
                Err(e) => return Err(e.into()),
            }
        }
    }
}

impl LineOutput for Stdout {
    fn write_line(&mut self, line: &[u8]) -> io::Result<()> {
        let mut rest = line;
        while !rest.is_empty() {
            let piece = if self.is_file {
                rest
            } else {
                self.wait_until_ready()?;
                &rest[..rest.len().min(READY)]
            };
            // Not through Rust's own buffer: it would keep what a failed write left
            match rustix::io::retry_on_intr(|| rustix::io::write(&self.to, piece))? {
                0 => return Err(io::ErrorKind::WriteZero.into()),
                written => rest = &rest[written..],
            }
        }
        Ok(())
    }
}
