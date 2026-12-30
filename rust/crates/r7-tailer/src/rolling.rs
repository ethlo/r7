//! Records appended to a rotating sequence of files, each sealed under its final name once
//! nothing more goes into it, as the journal's own segments are.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use r7_journal::segment::{FILE_MODE, create_directories, now_millis};

/// A file has to be able to hold a few records, or it is rolled at each.
pub use r7_config::tailer::MIN_FILE_SIZE;

/// What a file has after its name while it is written.
pub const OPEN_SUFFIX: &str = ".open";

/// Where files go, what they are called and when they are rolled.
#[derive(Clone, Debug)]
pub struct Rollover {
    pub directory: PathBuf,
    pub prefix: String,
    /// A size a file crosses, not one it keeps: a record is never split.
    pub max_size: u64,
    pub max_age: Duration,
}

/// What the files hold.
pub trait Format {
    /// Of the sealed file, with its dot.
    const EXTENSION: &'static str;

    /// How much of `file` is whole records. A crash leaves it cut back to that.
    fn whole(&self, file: &File) -> io::Result<u64>;

    /// What a new file begins with. A file with nothing after it is not worth sealing.
    fn header(&mut self, _file_name: &str) -> io::Result<Vec<u8>> {
        Ok(Vec::new())
    }

    /// `file` is finished and about to be renamed to `sealed`: the place for a file that must be
    /// there wherever the sealed one is. After an error it is asked again.
    fn sealing(&self, _file: &Path, _sealed: &Path) -> io::Result<()> {
        Ok(())
    }
}

struct Open {
    file: File,
    path: PathBuf,
    name: String,
    /// Where the next record goes.
    size: u64,
    header_size: u64,
    since: Instant,
    /// There may be more in the file than `size`, which must go before anything else is done.
    uncut: bool,
}

/// A file is `<prefix>-<millis>-<uuid><extension>.open` while it is written, and renamed without
/// the `.open` when it is sealed, so whoever picks files up by name gets finished ones only. A
/// file left open by a crash is cut back to its last whole record and sealed at the next start:
/// the tailer has moved past what is in it.
pub struct RollingFiles<F> {
    rollover: Rollover,
    pub format: F,
    open: Option<Open>,
    /// A file whose name a power loss could still take away.
    unsynced: bool,
    #[cfg(test)]
    pub faults: Faults,
}

/// Failures of the disk, for tests: they last until they are taken away.
#[cfg(test)]
#[derive(Default)]
pub struct Faults {
    /// An append gets this far.
    pub write_after: Option<usize>,
    pub cut: bool,
    pub sync_directory: bool,
    pub sync: bool,
}

impl<F: Format> RollingFiles<F> {
    /// Creates the directory if it is not there, and seals what an earlier run left open.
    pub fn new(rollover: Rollover, format: F) -> io::Result<RollingFiles<F>> {
        let invalid = |message: String| Err(io::Error::new(io::ErrorKind::InvalidInput, message));
        if rollover.max_size < MIN_FILE_SIZE {
            return invalid(format!(
                "files must hold at least {MIN_FILE_SIZE} bytes, not {}",
                rollover.max_size
            ));
        }
        if rollover.max_age.is_zero() {
            return invalid("files must be allowed some age".to_owned());
        }
        create_directories(&rollover.directory)?;
        let mut files = RollingFiles {
            rollover,
            format,
            open: None,
            unsynced: false,
            #[cfg(test)]
            faults: Faults::default(),
        };
        files.seal_leftovers()?;
        Ok(files)
    }

    /// The name the open file will have, opening one if none is.
    pub fn file_name(&mut self) -> io::Result<&str> {
        if self.open.is_none() {
            self.open_next()?;
        }
        Ok(self.open.as_ref().map_or("", |open| &open.name))
    }

    /// How long the open file is: where the next append goes.
    pub fn size(&self) -> u64 {
        self.open.as_ref().map_or(0, |open| open.size)
    }

    /// Appends whole records, all or none: what a failure left of them is cut off before anything
    /// else happens to the file. Returns the name of the file and where in it they start.
    pub fn append(&mut self, records: &[u8]) -> io::Result<(String, u64)> {
        self.file_name()?;
        self.cut_back()?;
        let Some(open) = &mut self.open else {
            return Err(io::Error::other("no file is open"));
        };
        let start = open.size;
        #[cfg(test)]
        let written = match self.faults.write_after {
            Some(limit) if limit < records.len() => open
                .file
                .write_all_at(&records[..limit], start)
                .and(Err(io::ErrorKind::StorageFull.into())),
            _ => open.file.write_all_at(records, start),
        };
        #[cfg(not(test))]
        let written = open.file.write_all_at(records, start);
        if let Err(e) = written {
            open.uncut = true;
            // What stays behind if this fails too is cut off before the next append or the seal
            let _ = self.cut_back();
            return Err(e);
        }
        open.size += records.len() as u64;
        Ok((open.name.clone(), start))
    }

    /// Takes back the last append, which began at `start`, when a later step of the same work
    /// failed. If the file cannot be cut now it is before anything else happens to it: nothing
    /// follows records that were taken back, and no file is sealed with them.
    pub fn take_back(&mut self, name: &str, start: u64) -> io::Result<()> {
        let open = self
            .open
            .as_mut()
            .filter(|open| open.name == name && (open.header_size..=open.size).contains(&start))
            .ok_or_else(|| io::Error::other(format!("nothing at {start} of {name} can be taken back")))?;
        open.size = start;
        open.uncut = true;
        self.cut_back()
    }

    fn cut_back(&mut self) -> io::Result<()> {
        if let Some(open) = self.open.as_mut().filter(|open| open.uncut) {
            #[cfg(test)]
            if self.faults.cut {
                return Err(io::ErrorKind::StorageFull.into());
            }
            open.file.set_len(open.size)?;
            open.uncut = false;
        }
        Ok(())
    }

    /// Seals the open file if it is full, or if it is old and holds anything. To be called before
    /// a unit of records, never after one, whose write would then be repeated for a failure that
    /// is not its own; and between reads, so a quiet stream has its files finished too.
    pub fn roll_if_due(&mut self) -> io::Result<()> {
        let due = self.open.as_ref().is_some_and(|open| {
            open.size >= self.rollover.max_size
                || (open.size > open.header_size && open.since.elapsed() >= self.rollover.max_age)
        });
        if due { self.seal() } else { self.sync_directory() }
    }

    /// What was appended is on disk once this returns, and so are the names of the files.
    pub fn sync(&mut self) -> io::Result<()> {
        if let Some(open) = &self.open {
            #[cfg(test)]
            if self.faults.sync {
                return Err(io::ErrorKind::StorageFull.into());
            }
            open.file.sync_data()?;
        }
        self.sync_directory()
    }

    /// Seals the open file; one with nothing in it is deleted. After an error it is still the open
    /// file, and is sealed by the next call.
    pub fn seal(&mut self) -> io::Result<()> {
        self.cut_back()?;
        let Some(open) = &self.open else {
            return self.sync_directory();
        };
        if open.size <= open.header_size {
            fs::remove_file(&open.path)?;
        } else {
            open.file.sync_all()?;
            self.finish(&open.path, &open.name)?;
            self.unsynced = true;
        }
        self.open = None;
        self.sync_directory()
    }

    fn finish(&self, open: &Path, name: &str) -> io::Result<()> {
        let sealed = self.rollover.directory.join(name);
        self.format.sealing(open, &sealed)?;
        fs::rename(open, sealed)
    }

    /// The names of the sealed files, and what [`Format::sealing`] put beside them, survive a power
    /// loss from here on. A failure is told by every call until one succeeds.
    fn sync_directory(&mut self) -> io::Result<()> {
        if self.unsynced {
            #[cfg(test)]
            if self.faults.sync_directory {
                return Err(io::ErrorKind::StorageFull.into());
            }
            File::open(&self.rollover.directory)?.sync_all()?;
            self.unsynced = false;
        }
        Ok(())
    }

    fn open_next(&mut self) -> io::Result<()> {
        let name = format!(
            "{}-{}-{}{}",
            self.rollover.prefix,
            now_millis(),
            uuid::Uuid::new_v4(),
            F::EXTENSION
        );
        let path = self.rollover.directory.join(format!("{name}{OPEN_SUFFIX}"));
        let header = self.format.header(&name)?;
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(FILE_MODE)
            .open(&path)?;
        if let Err(e) = file.write_all_at(&header, 0) {
            let _ = fs::remove_file(&path);
            return Err(e);
        }
        self.open = Some(Open {
            file,
            path,
            name,
            size: header.len() as u64,
            header_size: header.len() as u64,
            since: Instant::now(),
            uncut: false,
        });
        self.unsynced = true;
        Ok(())
    }

    fn seal_leftovers(&mut self) -> io::Result<()> {
        for path in named(
            &self.rollover.directory,
            &self.rollover.prefix,
            &format!("{}{OPEN_SUFFIX}", F::EXTENSION),
        )? {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let name = name.strip_suffix(OPEN_SUFFIX).unwrap_or(&name);
            let file = OpenOptions::new().read(true).write(true).open(&path)?;
            let size = file.metadata()?.len();
            let whole = self.format.whole(&file)?;
            if whole == 0 {
                fs::remove_file(&path)?;
                continue;
            }
            if whole < size {
                tracing::info!(
                    "Cut a torn last record ({} bytes) off {name}; it is written again",
                    size - whole
                );
                file.set_len(whole)?;
            }
            file.sync_all()?;
            self.finish(&path, name)?;
            self.unsynced = true;
        }
        self.sync_directory()
    }
}

/// The files in `directory` that begin with `prefix` and a dash and end with `suffix`.
pub fn named(directory: &Path, prefix: &str, suffix: &str) -> io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(directory)? {
        let name = entry?.file_name();
        if let Some(name) = name.to_str()
            && name
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('-') && rest.ends_with(suffix))
        {
            found.push(directory.join(name));
        }
    }
    found.sort();
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// Records are what ends with a `;`, after a header of `h;`.
    struct Semicolons;

    impl Format for Semicolons {
        const EXTENSION: &'static str = ".rec";

        fn whole(&self, file: &File) -> io::Result<u64> {
            let mut bytes = vec![0; file.metadata()?.len() as usize];
            file.read_exact_at(&mut bytes, 0)?;
            Ok(bytes
                .iter()
                .rposition(|&b| b == b';')
                .filter(|last| *last > 1)
                .map_or(0, |last| last as u64 + 1))
        }

        fn header(&mut self, _: &str) -> io::Result<Vec<u8>> {
            Ok(b"h;".to_vec())
        }

        fn sealing(&self, file: &Path, sealed: &Path) -> io::Result<()> {
            assert!(file.exists() && !sealed.exists());
            if file.with_file_name("fail").exists() {
                return Err(io::Error::other("no index today"));
            }
            Ok(())
        }
    }

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Dir {
            let dir = std::env::temp_dir().join(format!("r7-rolling-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            Dir(dir)
        }

        fn files(&self, max_age: Duration) -> RollingFiles<Semicolons> {
            let rollover = Rollover {
                directory: self.0.clone(),
                prefix: "r7".to_owned(),
                max_size: MIN_FILE_SIZE,
                max_age,
            };
            RollingFiles::new(rollover, Semicolons).expect("opened")
        }

        /// What each file whose name ends with `suffix` holds.
        fn holds(&self, suffix: &str) -> Vec<String> {
            let named = named(&self.0, "r7", suffix).expect("listed");
            named.iter().map(|f| fs::read_to_string(f).expect("read")).collect()
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const LONG: Duration = Duration::from_secs(3600);

    #[test]
    fn a_failed_append_leaves_the_records_before_it_and_can_be_repeated() {
        for cut_fails in [false, true] {
            let dir = Dir::new(&format!("failed-{cut_fails}"));
            let mut files = dir.files(LONG);
            files.append(b"one;").expect("written");
            files.faults = Faults {
                write_after: Some(3),
                cut: cut_fails,
                ..Faults::default()
            };
            assert!(files.append(b"second;").is_err());
            assert_eq!(files.size(), 6);
            if cut_fails {
                assert_eq!(dir.holds(OPEN_SUFFIX), ["h;one;sec"]);
                files.faults.write_after = None;
                assert!(files.append(b"2;").is_err(), "nothing follows what is not cut off");
                assert!(files.seal().is_err(), "nor is it sealed");
                assert!(dir.holds(".rec").is_empty());
            }
            files.faults = Faults::default();
            let (_, at) = files.append(b"2;").expect("written");
            assert_eq!(at, 6);
            files.seal().expect("sealed");
            assert_eq!(dir.holds(".rec"), ["h;one;2;"]);
        }
    }

    #[test]
    fn a_record_taken_back_is_not_in_the_file_even_if_it_cannot_be_cut_off_at_once() {
        let dir = Dir::new("taken-back");
        let mut files = dir.files(LONG);
        files.append(b"one;").expect("written");
        let (name, at) = files.append(b"longer;").expect("written");
        assert!(files.take_back("another", at).is_err());
        assert!(files.take_back(&name, 1).is_err(), "the header is no record");
        files.faults.cut = true;
        assert!(files.take_back(&name, at).is_err());
        assert!(files.append(b"2;").is_err());
        files.faults.cut = false;
        files.append(b"2;").expect("written");
        files.seal().expect("sealed");
        assert_eq!(dir.holds(".rec"), ["h;one;2;"]);
    }

    #[test]
    fn files_are_rolled_between_records_by_size_and_by_age() {
        let dir = Dir::new("rolled");
        let mut files = dir.files(LONG);
        let large = "x".repeat(MIN_FILE_SIZE as usize) + ";";
        for _ in 0..2 {
            files.roll_if_due().expect("not due");
            files.append(large.as_bytes()).expect("written");
        }
        assert_eq!(dir.holds(".rec"), [format!("h;{large}")]);
        files.roll_if_due().expect("rolled");
        assert_eq!(dir.holds(".rec").len(), 2, "a full one does not wait for a record");

        let dir = Dir::new("aged");
        let mut files = dir.files(Duration::from_millis(20));
        files.file_name().expect("opened");
        std::thread::sleep(Duration::from_millis(30));
        files.roll_if_due().expect("not due");
        assert_eq!(dir.holds(OPEN_SUFFIX), ["h;"], "there is nothing in it to finish");
        files.append(b"one;").expect("written");
        files.roll_if_due().expect("rolled");
        assert_eq!(dir.holds(".rec"), ["h;one;"]);
        assert!(dir.holds(OPEN_SUFFIX).is_empty());
    }

    #[test]
    fn a_seal_that_fails_is_repeated_and_the_file_stays_the_open_one() {
        let dir = Dir::new("seal-fails");
        let mut files = dir.files(LONG);
        files.append(b"one;").expect("written");
        fs::write(dir.0.join("fail"), "").expect("written");
        assert!(files.seal().is_err());
        files.append(b"2;").expect("written");
        fs::remove_file(dir.0.join("fail")).expect("removed");
        files.seal().expect("sealed");
        assert_eq!(dir.holds(".rec"), ["h;one;2;"]);
    }

    #[test]
    fn a_name_that_may_not_survive_a_power_loss_is_told_until_it_does() {
        let dir = Dir::new("sync-fails");
        let mut files = dir.files(LONG);
        files.append(b"one;").expect("written");
        files.faults.sync_directory = true;
        assert!(files.seal().is_err());
        assert_eq!(dir.holds(".rec"), ["h;one;"]);
        assert!(files.roll_if_due().is_err() && files.seal().is_err());
        files.append(b"2;").expect("the next file is another matter");
        files.faults.sync_directory = false;
        files.roll_if_due().expect("synced");
        assert_eq!(dir.holds(OPEN_SUFFIX), ["h;2;"]);
        assert!(!files.unsynced);
    }

    #[test]
    fn what_was_appended_is_on_disk_only_once_the_file_and_its_name_are() {
        let dir = Dir::new("sync");
        let mut files = dir.files(LONG);
        files.sync().expect("nothing to do");
        files.append(b"one;").expect("written");
        files.faults.sync = true;
        assert!(files.sync().is_err());
        files.faults.sync = false;
        files.faults.sync_directory = true;
        assert!(files.sync().is_err(), "the file is new");
        files.faults.sync_directory = false;
        files.sync().expect("synced");
        files.faults.sync_directory = true;
        files.append(b"2;").expect("written");
        files.sync().expect("its name is there already");
    }

    #[test]
    fn what_an_earlier_run_left_open_is_cut_to_whole_records_and_sealed() {
        let dir = Dir::new("leftovers");
        fs::create_dir(&dir.0).expect("created");
        for (name, holds) in [
            ("r7-1-a.rec.open", "h;one;tw"),
            ("r7-2-b.rec.open", "h;"),
            ("r7-3-c.rec.open", ""),
            ("r7-4-d.rec", "h;sealed;tw"),
            ("other-5-e.rec.open", "h;one;tw"),
            ("r7-6-f.other.open", "h;one;tw"),
        ] {
            fs::write(dir.0.join(name), holds).expect("written");
        }
        dir.files(LONG);
        assert_eq!(dir.holds(".rec"), ["h;one;", "h;sealed;tw"]);
        assert_eq!(dir.holds(OPEN_SUFFIX), ["h;one;tw"], "of another format");
        assert!(dir.0.join("other-5-e.rec.open").exists());
    }

    #[test]
    fn a_file_with_nothing_in_it_is_not_kept() {
        let dir = Dir::new("empty");
        let mut files = dir.files(LONG);
        files.seal().expect("nothing to do");
        files.file_name().expect("opened");
        files.seal().expect("deleted");
        assert_eq!(fs::read_dir(&dir.0).expect("listed").count(), 0);
    }

    #[test]
    fn files_are_readable_as_a_segment_is_and_limits_that_make_no_sense_are_refused() {
        let dir = Dir::new("modes");
        let mut files = dir.files(LONG);
        let name = files.append(b"one;").expect("written").0;
        files.seal().expect("sealed");
        let mode = |path: &Path| fs::metadata(path).expect("there").permissions().mode() & 0o777;
        assert_eq!(mode(&dir.0.join(name)) & !FILE_MODE, 0);
        assert_eq!(mode(&dir.0) & !0o750, 0);
        for (max_size, max_age) in [(MIN_FILE_SIZE - 1, LONG), (MIN_FILE_SIZE, Duration::ZERO)] {
            let rollover = Rollover {
                directory: dir.0.clone(),
                prefix: "r7".to_owned(),
                max_size,
                max_age,
            };
            assert!(RollingFiles::new(rollover, Semicolons).is_err());
        }
    }
}
