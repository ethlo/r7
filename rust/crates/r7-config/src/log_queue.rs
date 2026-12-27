//! Between whoever logs and standard error, which may be a pipe that nobody empties: a thread that
//! serves requests must not wait for it.

use std::io::{self, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::time::{Duration, Instant};

use jiff::Timestamp;

/// Messages waiting to be written, before the next is left out.
const WAITING: usize = 1024;

enum Entry {
    Message(Vec<u8>),
    /// Answered once all before it is written.
    Flush(SyncSender<()>),
}

/// Takes messages, one with each `write`, and returns at once: a thread of its own writes them out.
/// One that finds no room is left out, and the output says how many were.
#[derive(Clone)]
pub struct LogQueue {
    entries: SyncSender<Entry>,
    left_out: Arc<AtomicU64>,
}

impl LogQueue {
    pub fn start(output: impl Write + Send + 'static) -> io::Result<Self> {
        let (entries, waiting) = sync_channel(WAITING);
        let left_out = Arc::new(AtomicU64::new(0));
        let queue = Self {
            entries,
            left_out: left_out.clone(),
        };
        std::thread::Builder::new()
            .name("r7-log".to_owned())
            .spawn(move || write_all(&waiting, &left_out, output))?;
        Ok(queue)
    }

    /// Waits until what was logged so far is written, but no longer than `limit`.
    pub fn flush(&self, limit: Duration) {
        let end = Instant::now() + limit;
        let (done, written) = sync_channel(1);
        let mut entry = Entry::Flush(done);
        while let Err(TrySendError::Full(back)) = self.entries.try_send(entry) {
            if Instant::now() >= end {
                return;
            }
            entry = back;
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = written.recv_timeout(end.saturating_duration_since(Instant::now()));
    }
}

impl Write for LogQueue {
    fn write(&mut self, message: &[u8]) -> io::Result<usize> {
        if self.entries.try_send(Entry::Message(message.to_vec())).is_err() {
            self.left_out.fetch_add(1, Ordering::Relaxed);
        }
        Ok(message.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// An output that fails, such as a standard error that is gone, does not end it: the next message
/// may get through.
fn write_all(waiting: &Receiver<Entry>, left_out: &AtomicU64, mut output: impl Write) {
    for entry in waiting {
        let asked = match entry {
            Entry::Message(message) => {
                let _ = output.write_all(&message);
                None
            }
            Entry::Flush(done) => Some(done),
        };
        let missing = left_out.swap(0, Ordering::Relaxed);
        if missing > 0 {
            let _ = writeln!(
                output,
                "{:.3}  WARN r7_config::logging: {missing} messages left out: standard error did not take them in time",
                Timestamp::now()
            );
        }
        if let Some(done) = asked {
            let _ = output.flush();
            let _ = done.try_send(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::mpsc::channel;

    /// Takes nothing until its gate opens.
    struct Stalled {
        gate: Option<Receiver<()>>,
        written: Arc<Mutex<Vec<u8>>>,
    }

    impl Write for Stalled {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if let Some(gate) = self.gate.take() {
                let _ = gate.recv();
            }
            self.written.lock().expect("written").extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_stalled_output_holds_nobody_up_and_what_is_left_out_is_counted() {
        let (open, gate) = channel();
        let written = Arc::new(Mutex::new(Vec::new()));
        let output = Stalled {
            gate: Some(gate),
            written: written.clone(),
        };
        let mut queue = LogQueue::start(output).expect("started");
        let sent = WAITING * 2;
        for number in 0..sent {
            (queue.write_all(format!("message {number}\n").as_bytes())).expect("taken");
        }
        // Nor does stopping the process wait for it for long
        queue.flush(Duration::from_millis(20));
        assert!(written.lock().expect("written").is_empty());

        drop(open);
        queue.flush(Duration::from_secs(10));
        let text = String::from_utf8(written.lock().expect("written").clone()).expect("UTF-8");
        let (told, messages): (Vec<&str>, Vec<&str>) = text.lines().partition(|line| line.contains(" WARN "));
        let numbers: Vec<usize> = (messages.iter())
            .map(|m| m.strip_prefix("message ").expect(m).parse().expect(m))
            .collect();
        assert!(numbers.is_sorted_by(|a, b| a < b), "{numbers:?}");
        assert!(messages.len() >= WAITING);
        let missing = sent - messages.len();
        assert_eq!(told.len(), 1, "{told:?}");
        assert!(told[0].contains(&format!(": {missing} messages left out")), "{told:?}");
    }
}
