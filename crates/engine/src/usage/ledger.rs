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
    pub latest_mark: Option<Tier>,
    pub(crate) last_at_ms: Option<i64>,
    pub(crate) used_hour: bool,
    route: Option<u64>,
    pub keep_alives: u64,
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
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
    #[cfg(not(unix))]
    created: SystemTime,
}

impl Stamp {
    fn new(metadata: &Metadata) -> Option<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Some(Self {
            length: metadata.len(),
            modified: metadata.modified().ok()?,
            #[cfg(unix)]
            identity: (
                metadata.dev(),
                metadata.ino(),
                metadata.ctime(),
                metadata.ctime_nsec(),
            ),
            #[cfg(not(unix))]
            created: metadata.created().ok()?,
        })
    }
}

const CAPACITY: usize = 128;
static RECENT: Mutex<VecDeque<(PathBuf, Stamp, Summary)>> = Mutex::new(VecDeque::new());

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
    file.seek(SeekFrom::Start(len - 1))?;
    let mut last = [0];
    file.read_exact(&mut last)?;
    if last == [b'\n'] {
        return Ok(len);
    }
    let mut end = len - 1;
    let mut buf = [0u8; 8192];
    while end > 0 {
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
        lookup(&path, Stamp::new(&metadata))
    };
    if committed != metadata.len() {
        file.set_len(committed)?;
        file.seek(SeekFrom::Start(committed))?;
    }
    file.write_all(&line)?;
    if let Some(mut summary) = previous {
        summary.include(record);
        // The write has already succeeded. A metadata error only costs a cache miss.
        remember(
            &path,
            file.metadata().ok().as_ref().and_then(Stamp::new),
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
    let stamp = Stamp::new(&metadata);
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
