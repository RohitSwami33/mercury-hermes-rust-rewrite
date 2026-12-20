//! The durable ledger remains the source of truth. Readers and writers take
//! its lock before consulting the process-local, bounded summary cache.
use super::{LEDGER, Record, Usage};
use crate::prompt_cache::Tier;
use anyhow::{Context, Result};
use std::{
    collections::VecDeque,
    fs::{File, Metadata, OpenOptions},
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::Mutex,
    time::SystemTime,
};

/// Totals and the two facts needed for adaptive prompt caching. No prompts,
/// provider names or request history are retained here.
#[derive(Debug, Default, Copy, Clone, Eq, PartialEq)]
pub struct Summary {
    pub total: Usage,
    /// Provider requests with recorded usage.
    pub metered_requests: u64,
    pub latest_mark: Option<Tier>,
    pub(crate) last_at_ms: Option<i64>,
    pub(crate) used_hour: bool,
    route: Option<u64>,
    pub keep_alives: u64,
    pub prepared_summaries: u64,
    pub prepared_summary_micros: u64,
}

impl Summary {
    fn route(model: &str, scope: &str) -> u64 {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut hasher = DefaultHasher::new();
        (model, scope).hash(&mut hasher);
        hasher.finish()
    }

    /// The top-level latest mark is historical. Only reuse adaptive timing
    /// while the same provider and model are still serving this session.
    pub(crate) fn timing_for(self, model: &str, scope: &str) -> Self {
        if self.route == Some(Self::route(model, scope)) {
            self
        } else {
            Self::default()
        }
    }

    pub(crate) fn include(&mut self, record: &Record) {
        self.total.add(&record.usage);
        self.metered_requests = self.metered_requests.saturating_add(1);
        // Maintenance traffic must not reset a human's idle timer.
        if let Some(cost) = record.prepared_summary_micros {
            self.prepared_summaries = self.prepared_summaries.saturating_add(1);
            self.prepared_summary_micros = self.prepared_summary_micros.saturating_add(cost);
            return;
        }
        let route = Some(Self::route(&record.model, &record.route));
        if self.route != route {
            self.route = route;
            self.used_hour = false;
        }
        self.keep_alives = self.keep_alives.saturating_add(u64::from(record.keep_alive));
        self.last_at_ms = Some(record.at_ms);
        if let Some(tier) = record.cache_ttl {
            self.latest_mark = Some(tier);
            self.used_hour |= tier == Tier::OneHour;
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    length: u64,
    modified: SystemTime,
    identity: (u64, u64),
    #[cfg(unix)]
    changed: (i64, i64),
    #[cfg(windows)]
    content: [u8; 32],
}

// Last-write time can be restored after an in-place edit on Windows.
// Verify the entire locked ledger in bounded memory and restore the offset
// before the caller appends, even on a short read.
#[cfg(any(windows, test))]
fn ledger_signature(mut file: &File, length: u64) -> std::io::Result<[u8; 32]> {
    use ring::digest::{Context, SHA256};
    let saved = file.stream_position()?;
    let mut hash = Context::new(&SHA256);
    let read = (|| -> std::io::Result<()> {
        file.rewind()?;
        let mut block = [0; 8192];
        for offset in (0..length).step_by(block.len()) {
            let n = (length - offset).min(block.len() as u64) as usize;
            file.read_exact(&mut block[..n])?;
            hash.update(&block[..n]);
        }
        Ok(())
    })();
    file.seek(SeekFrom::Start(saved))?;
    read?;
    Ok(hash.finish().as_ref().try_into().expect("SHA-256"))
}

impl Stamp {
    fn new(_file: &File, metadata: &Metadata) -> Option<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        #[cfg(unix)]
        let identity = (metadata.dev(), metadata.ino());
        // Creation and write times can be identical on two different files.
        // Ask the locked handle itself, never a second lookup of the path.
        #[cfg(windows)]
        let identity = {
            let info = winapi_util::file::information(_file).ok()?;
            let index = info.file_index();
            if index == 0 {
                return None;
            }
            (info.volume_serial_number(), index)
        };
        #[cfg(not(any(unix, windows)))]
        let identity = None?;
        Some(Self {
            length: metadata.len(),
            modified: metadata.modified().ok()?,
            identity,
            #[cfg(unix)]
            changed: (metadata.ctime(), metadata.ctime_nsec()),
            #[cfg(windows)]
            content: ledger_signature(_file, metadata.len()).ok()?,
        })
    }
}

const CAPACITY: usize = 128;
type Recent = VecDeque<(PathBuf, Stamp, Summary)>;
static RECENT: Mutex<Recent> = Mutex::new(VecDeque::new());

fn lookup(path: &Path, stamp: Option<Stamp>) -> Option<Summary> {
    let stamp = stamp?;
    RECENT
        .lock()
        .ok()?
        .iter()
        .rev()
        .find_map(|(key, saved, summary)| (key == path && *saved == stamp).then_some(*summary))
}

fn remember(path: &Path, stamp: Option<Stamp>, summary: Summary) {
    let (Some(stamp), Ok(mut recent)) = (stamp, RECENT.lock()) else {
        return;
    };
    insert(&mut recent, path, stamp, summary);
}

fn insert(recent: &mut Recent, path: &Path, stamp: Stamp, summary: Summary) {
    recent.retain(|(key, _, _)| key != path);
    if recent.len() == CAPACITY {
        recent.pop_front();
    }
    recent.push_back((path.to_owned(), stamp, summary));
}

/// Find the last complete line, even when a crash split a UTF-8 character.
/// A normal ledger needs only its final byte. Torn tails are scanned backwards.
fn complete_end(file: &mut File, len: u64) -> std::io::Result<u64> {
    if len == 0 {
        return Ok(0);
    }
    file.seek(SeekFrom::End(-1))?;
    let mut last = [0];
    file.read_exact(&mut last)?;
    if last == [b'\n'] {
        return Ok(len);
    }
    // On the exceptional recovery path include the final byte in the first
    // block too, so all blocks are anchored at the original length.
    let mut end = len;
    let mut buf = [0u8; 8192];
    while end != 0 {
        let start = end.saturating_sub(buf.len() as u64);
        file.seek(SeekFrom::Start(start))?;
        let block = &mut buf[..(end - start) as usize];
        file.read_exact(block)?;
        if let Some(index) = block.iter().rposition(|b| *b == b'\n') {
            return Ok(start + index as u64 + 1);
        }
        end = start;
    }
    Ok(0)
}

pub(crate) fn append(directory: &Path, record: &Record) -> Result<()> {
    let mut line = serde_json::to_vec(record)?;
    line.push(b'\n');
    let path = directory.join(LEDGER);
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)?;
    fs2::FileExt::lock_exclusive(&file)?;
    let metadata = file.metadata()?;
    let committed = complete_end(&mut file, metadata.len())?;
    let previous = if committed == 0 {
        Some(Summary::default())
    } else {
        lookup(&path, Stamp::new(&file, &metadata))
    };
    if committed != metadata.len() {
        file.set_len(committed)?;
    }
    file.seek(SeekFrom::Start(committed))?;
    file.write_all(&line)?;
    if let Some(mut summary) = previous {
        summary.include(record);
        // The write has already succeeded. A metadata error only costs a cache miss.
        remember(
            &path,
            file.metadata().ok().and_then(|m| Stamp::new(&file, &m)),
            summary,
        );
    }
    Ok(())
}

#[cfg(test)]
thread_local! { pub(super) static DECODED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

fn scan(directory: &Path, mut collect: Option<&mut Vec<Record>>) -> Result<Summary> {
    const READ_ERROR: &str = "Could not read token usage";
    let path = directory.join(LEDGER);
    let mut file = match File::open(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Summary::default()),
        file => file.context(READ_ERROR)?,
    };
    fs2::FileExt::lock_shared(&file).context(READ_ERROR)?;
    let metadata = file.metadata().context(READ_ERROR)?;
    anyhow::ensure!(metadata.is_file(), READ_ERROR);
    let stamp = Stamp::new(&file, &metadata);
    if collect.is_none()
        && let Some(summary) = lookup(&path, stamp)
    {
        return Ok(summary);
    }
    let committed = complete_end(&mut file, metadata.len()).context(READ_ERROR)?;
    file.rewind().context(READ_ERROR)?;
    let mut reader = BufReader::new(Read::by_ref(&mut file).take(committed));
    let mut line = Vec::new();
    let mut summary = Summary::default();
    while reader.read_until(b'\n', &mut line).context(READ_ERROR)? != 0 {
        let row: Record = serde_json::from_slice(&line).context("Token usage record is damaged")?;
        #[cfg(test)]
        DECODED.with(|n| n.set(n.get() + 1));
        summary.include(&row);
        if let Some(records) = &mut collect {
            records.push(row);
        }
        line.clear();
    }
    remember(&path, stamp, summary);
    Ok(summary)
}

/// Read only complete records, in their original order.
pub fn read(directory: &Path) -> Result<Vec<Record>> {
    let mut records = Vec::new();
    scan(directory, Some(&mut records))?;
    Ok(records)
}

/// A first read streams the ledger one row at a time. In-process appends
/// update totals under the writer lock, and other changes trigger a fresh scan.
pub fn summary(directory: &Path) -> Result<Summary> {
    scan(directory, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn updating_a_full_cache_replaces_only_that_entry_then_evicts_the_oldest() {
        let mut recent = Recent::new();
        let stamp = Stamp {
            length: 7,
            modified: SystemTime::UNIX_EPOCH,
            identity: (3, 8),
            #[cfg(unix)]
            changed: (1, 2),
            #[cfg(windows)]
            content: [7; 32],
        };
        for i in 0..CAPACITY {
            insert(
                &mut recent,
                Path::new(&i.to_string()),
                stamp,
                Summary::default(),
            );
        }
        assert_eq!(recent.len(), 128);
        let mut updated = Summary::default();
        updated.total.input = 37;
        insert(&mut recent, Path::new("0"), stamp, updated);
        assert_eq!(recent.len(), CAPACITY);
        assert_eq!(recent.front().unwrap().0, Path::new("1"));
        assert_eq!(recent.back().unwrap().2, updated);
        insert(&mut recent, Path::new("next"), stamp, Summary::default());
        assert_eq!(recent.len(), CAPACITY);
        assert_eq!(recent.front().unwrap().0, Path::new("2"));
        assert_eq!(recent[CAPACITY - 2].0, Path::new("0"));
    }

    #[test]
    fn a_same_length_recent_edit_changes_the_signature_without_moving_the_writer() {
        let mut file = tempfile::tempfile().unwrap();
        for len in [0usize, 1, 4095, 4096, 4097, 8192, 8193, 20_000] {
            file.rewind().unwrap();
            file.set_len(0).unwrap();
            let data = vec![b'a'; len];
            file.write_all(&data).unwrap();
            let before = ledger_signature(&file, len as u64).unwrap();
            let expected = ring::digest::digest(&ring::digest::SHA256, &data);
            assert_eq!(before.as_slice(), expected.as_ref());
            assert_eq!(file.stream_position().unwrap(), len as u64);
            if len != 0 {
                file.seek(SeekFrom::End(-1)).unwrap();
                file.write_all(b"b").unwrap();
                file.rewind().unwrap();
                assert_ne!(ledger_signature(&file, len as u64).unwrap(), before);
                assert_eq!(file.stream_position().unwrap(), 0);
            }
            assert!(ledger_signature(&file, len as u64 + 1).is_err());
            assert_eq!(file.stream_position().unwrap(), 0);
        }
    }

    #[test]
    fn a_bounded_signature_ignores_the_suffix_and_restores_an_interior_position() {
        let mut file = tempfile::tempfile().unwrap();
        let data = vec![b'x'; 16_401];
        file.write_all(&data).unwrap();
        file.seek(SeekFrom::Start(17)).unwrap();
        for length in [0, 1, 8192, 8193, 16_384] {
            let expected = ring::digest::digest(&ring::digest::SHA256, &data[..length]);
            assert_eq!(
                ledger_signature(&file, length as u64).unwrap().as_slice(),
                expected.as_ref()
            );
            assert_eq!(file.stream_position().unwrap(), 17);
        }
    }

    #[test]
    fn recovery_finds_the_last_newline_at_each_block_boundary() {
        for tail in [0, 1, 8191, 8192, 8193, 16384] {
            let mut file = tempfile::tempfile().unwrap();
            file.write_all(b"one\ntwo\n").unwrap();
            file.write_all(&vec![0xc3; tail]).unwrap();
            let length = file.metadata().unwrap().len();
            assert_eq!(complete_end(&mut file, length).unwrap(), 8);
        }
    }
}
