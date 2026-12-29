//! A rebuildable cache of what the picker, search and prompt history need from each log.
//!
//! The JSONL logs stay canonical: the index only remembers facts derived from them, and it is
//! thrown away whenever it is missing, damaged or from another version. Logs are append-only, so
//! a log that grew is read from where the previous scan stopped instead of from the start.
//!
//! Local session names are not derivable from the logs. They live in their own small store.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs::{self, File, Metadata};
use std::io::{BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{value::RawValue, Value};

use super::SessionSummary;

const VERSION: u32 = 4;
const INDEX_FILE: &str = "index.json";
const TITLES_FILE: &str = "titles.json";
const TITLES_LOCK: &str = "titles.lock";
/// The picker needs only a short preview, even for very large messages.
const PREVIEW_CHARS: usize = 240;
pub(super) const HISTORY_LIMIT: usize = 1000;

#[derive(Deserialize, Serialize)]
pub(super) struct Index {
    version: u32,
    /// Keyed by file name. UUID v7 names sort by creation time.
    pub(super) logs: BTreeMap<String, LogEntry>,
}

#[derive(Clone, Default, Deserialize, Serialize)]
pub(super) struct LogEntry {
    // The log as it was when scanned. Any difference means it must be looked at again.
    size: u64,
    mtime: i64,
    mtime_nsec: i64,
    inode: u64,
    /// End of the last complete line that was read. A later scan continues from here.
    scanned: u64,
    /// Missing when the header is damaged or not written yet.
    pub(super) id: Option<String>,
    pub(super) harness: String,
    pub(super) native: String,
    pub(super) instruction_hash: Option<String>,
    pub(super) segment: u64,
    pub(super) turns: usize,
    pub(super) uncertain: bool,
    pub(super) deferred: bool,
    pub(super) compacted: bool,
    pub(super) legacy: bool,
    pub(super) settings: Option<crate::config::ModelSettings>,
    pub(super) last_message: String,
    last_message_at: Option<DateTime<Utc>>,
    assistant_open: bool,
    /// Byte offsets of the most recent user prompts, oldest first.
    pub(super) prompts: Vec<u64>,
    /// Hash of the latest prompt, to drop immediate repeats without keeping its text.
    last_prompt: u64,
}

/// The few fields the index reads. Everything else in a record is skipped without being built.
#[derive(Deserialize)]
struct Record<'a> {
    #[serde(borrow, rename = "type")]
    kind: Option<&'a RawValue>,
    #[serde(borrow)]
    role: Option<&'a RawValue>,
    #[serde(borrow)]
    content: Option<&'a RawValue>,
    #[serde(borrow)]
    created_at: Option<&'a RawValue>,
    #[serde(borrow)]
    event: Option<&'a RawValue>,
    #[serde(borrow)]
    acp_session_id: Option<&'a RawValue>,
    #[serde(borrow)]
    instruction_hash: Option<&'a RawValue>,
    #[serde(borrow)]
    conversation_id: Option<&'a RawValue>,
    segment: Option<u64>,
    accepted: Option<bool>,
    deferred: Option<bool>,
    #[serde(borrow)]
    harness: Option<&'a RawValue>,
    #[serde(borrow)]
    settings: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct Event<'a> {
    #[serde(borrow)]
    event: Option<&'a RawValue>,
    #[serde(borrow)]
    data: Option<&'a RawValue>,
}

/// A field counts only when it is a string. Other shapes belong to records the index ignores.
///
/// Borrows unless the string has escapes, because a scan calls this for every streamed chunk.
fn text(raw: Option<&RawValue>) -> Option<Cow<'_, str>> {
    let raw = raw?.get();
    match raw.strip_prefix('"')?.strip_suffix('"')? {
        plain if !plain.contains('\\') => Some(Cow::Borrowed(plain)),
        _ => serde_json::from_str(raw).ok().map(Cow::Owned),
    }
}

impl Index {
    /// Loads the index and brings it up to date with the logs in `directory`.
    ///
    /// Unchanged logs cost one `stat` each and are never opened.
    pub(super) fn load(directory: &Path) -> Result<Self> {
        let names = log_names(directory)?;
        let path = directory.join(INDEX_FILE);
        let mut changed = false;
        let mut index = match read_json::<Self>(&path) {
            Ok(Some(index)) if index.version == VERSION => index,
            stored => {
                // Rebuild silently: a missing, damaged or outdated index loses nothing.
                changed = !matches!(stored, Ok(None));
                Self {
                    version: VERSION,
                    logs: BTreeMap::new(),
                }
            }
        };
        let known = index.logs.len();
        index
            .logs
            .retain(|name, _| names.binary_search(name).is_ok());
        changed |= index.logs.len() != known;
        for name in names {
            let log = directory.join(&name);
            let previous = index.logs.get(&name);
            let scanned = match fs::metadata(&log) {
                Ok(metadata) if metadata.is_file() => {
                    if previous.is_some_and(|entry| entry.is_current(&metadata)) {
                        continue;
                    }
                    let resume = previous
                        .filter(|entry| entry.can_resume(&metadata))
                        .cloned()
                        .unwrap_or_default();
                    scan(&log, resume, &metadata)
                }
                Ok(_) => Err(anyhow::anyhow!("not a file")),
                Err(error) => Err(error.into()),
            };
            match scanned {
                Ok(entry) => {
                    index.logs.insert(name, entry);
                    changed = true;
                }
                // An unreadable log must not hide the others. It is tried again next time.
                Err(_) => changed |= index.logs.remove(&name).is_some(),
            }
        }
        if changed {
            // The index is only a cache, so a read-only directory must not break reading.
            let _ = write_atomic(&path, &index, false);
        }
        Ok(index)
    }

    /// Segment numbers survive clock changes. Pre-0.3 files sort by their
    /// original UUIDv7 names before the first numbered segment.
    pub(super) fn segments(&self, id: &str) -> Vec<(&str, &LogEntry)> {
        let mut logs = self
            .logs
            .iter()
            .filter(|(_, e)| e.id.as_deref() == Some(id))
            .map(|(name, e)| (name.as_str(), e))
            .collect::<Vec<_>>();
        logs.sort_by_key(|(_, e)| e.segment);
        logs
    }

    pub(super) fn sessions(&self) -> Vec<SessionSummary> {
        let mut groups = BTreeMap::<&str, Vec<&LogEntry>>::new();
        for log in self.logs.values() {
            if let Some(id) = log.id.as_deref() {
                groups.entry(id).or_default().push(log);
            }
        }
        groups
            .into_iter()
            .filter_map(|(id, mut logs)| {
                logs.sort_by_key(|e| e.segment);
                let session = Self::summary(id, logs.into_iter())?;
                (!session.last_message.is_empty()).then_some(session)
            })
            .collect()
    }

    /// Old command lines may still use an ACP id. Never guess if it collides.
    pub(super) fn resolve<'a>(&'a self, requested: &'a str) -> Result<&'a str> {
        if self
            .logs
            .values()
            .any(|e| e.id.as_deref() == Some(requested))
        {
            return Ok(requested);
        }
        let mut ids = self
            .logs
            .values()
            .filter(|e| e.native == requested)
            .filter_map(|e| e.id.as_deref());
        let Some(id) = ids.next() else {
            return Ok(requested);
        };
        anyhow::ensure!(
            ids.all(|other| other == id),
            "ambiguous native session ID, use the conversation ID from /sessions"
        );
        Ok(id)
    }

    pub(super) fn find(&self, id: &str) -> Option<SessionSummary> {
        Self::summary(id, self.segments(id).into_iter().map(|(_, e)| e))
    }

    fn summary<'a>(id: &str, logs: impl Iterator<Item = &'a LogEntry>) -> Option<SessionSummary> {
        let mut session = None;
        let mut harnesses = Vec::new();
        let mut latest = None;
        for log in logs {
            latest = Some(log);
            if !harnesses.contains(&log.harness) {
                harnesses.push(log.harness.clone());
            }
            if !log.last_message.is_empty() {
                session = Some(log);
            }
        }
        let latest = latest?;
        let preview = session.unwrap_or(latest);
        Some(SessionSummary {
            id: id.into(),
            harness: latest.harness.clone(),
            harnesses,
            last_message: preview.last_message.clone(),
            last_message_at: preview.last_message_at,
            title: None,
        })
    }
}

impl LogEntry {
    fn is_current(&self, metadata: &Metadata) -> bool {
        self.size == metadata.len()
            && self.mtime == metadata.mtime()
            && self.mtime_nsec == metadata.mtime_nsec()
            && self.inode == metadata.ino()
    }

    /// Whether the log only grew since the last scan.
    fn can_resume(&self, metadata: &Metadata) -> bool {
        self.scanned > 0
            && self.scanned <= self.size
            && self.size < metadata.len()
            && self.inode == metadata.ino()
    }

    /// `date` receives the time of the last message as written. Only the final one is parsed.
    fn apply(&mut self, record: &Record, offset: u64, date: &mut Option<String>) {
        let kind = text(record.kind);
        let mut assistant = false;
        let content = match kind.as_deref() {
            Some("turn_start") => {
                self.uncertain = true;
                self.deferred = record.deferred.unwrap_or_default();
                None
            }
            Some("turn_end") => {
                self.turns += 1;
                self.uncertain = record.accepted == Some(false);
                None
            }
            Some("model_settings") => {
                if let Some(settings) = record
                    .settings
                    .and_then(|raw| serde_json::from_str(raw.get()).ok())
                {
                    self.settings = Some(settings);
                }
                None
            }
            Some("message") => {
                let content = text(record.content);
                if let Some(prompt) = &content {
                    if text(record.role).as_deref() == Some("user") {
                        self.remember_prompt(prompt, offset);
                    }
                }
                content
            }
            Some("stream") => {
                let event = record
                    .event
                    .and_then(|raw| serde_json::from_str::<Event>(raw.get()).ok());
                if event.as_ref().is_some_and(|e| {
                    text(e.event).as_deref() == Some("compaction")
                        && e.data.is_some_and(|d| {
                            serde_json::from_str::<Value>(d.get())
                                .is_ok_and(|value| value["status"] == "completed")
                        })
                }) {
                    self.compacted = true;
                }
                assistant = event
                    .as_ref()
                    .is_some_and(|event| text(event.event).as_deref() == Some("assistant"));
                event
                    .filter(|_| assistant)
                    .and_then(|event| text(event.data))
            }
            _ => None,
        };
        if let Some(content) = content.filter(|content| !content.is_empty()) {
            // Assistant text arrives in chunks. Chunks of one answer form one preview.
            if !assistant || !self.assistant_open {
                self.last_message.clear();
            }
            let remaining = PREVIEW_CHARS.saturating_sub(self.last_message.chars().count());
            self.last_message.extend(content.chars().take(remaining));
            let date = date.get_or_insert_default();
            date.clear();
            date.push_str(&text(record.created_at).unwrap_or_default());
        }
        self.assistant_open = assistant;
    }

    fn remember_prompt(&mut self, prompt: &str, offset: u64) {
        let hash = fnv1a(prompt.as_bytes());
        if !self.prompts.is_empty() && self.last_prompt == hash {
            return;
        }
        if self.prompts.len() == HISTORY_LIMIT {
            self.prompts.remove(0);
        }
        self.prompts.push(offset);
        self.last_prompt = hash;
    }
}

/// Reads the part of a log that `entry` has not seen and returns the updated entry.
fn scan(path: &Path, mut entry: LogEntry, metadata: &Metadata) -> Result<LogEntry> {
    let mut file = File::open(path)?;
    if entry.scanned > 0 {
        // A scan always stops after a newline. Anything else means the log was rewritten.
        let mut byte = [0];
        file.seek(SeekFrom::Start(entry.scanned - 1))?;
        if file.read(&mut byte)? != 1 || byte[0] != b'\n' {
            entry = LogEntry::default();
            file.seek(SeekFrom::Start(0))?;
        }
    }
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut line = Vec::new();
    let mut date = None;
    let mut warned = false;
    loop {
        line.clear();
        let read = reader.read_until(b'\n', &mut line)?;
        if line.last() != Some(&b'\n') {
            // End of the log, or a line that is still being written. Read it next time.
            break;
        }
        let offset = entry.scanned;
        entry.scanned += read as u64;
        let problem = match serde_json::from_slice::<Record>(&line) {
            Ok(record) => {
                if offset == 0 {
                    entry.harness = text(record.harness).unwrap_or_default().into_owned();
                    entry.instruction_hash = text(record.instruction_hash).map(Cow::into_owned);
                    entry.native = text(record.acp_session_id).unwrap_or_default().into_owned();
                    entry.segment = record.segment.unwrap_or_default();
                    entry.legacy = record.conversation_id.is_none();
                    if !entry.native.is_empty() {
                        entry.id = Some(match text(record.conversation_id) {
                            Some(id) => id.into_owned(),
                            None if entry.harness.is_empty() => entry.native.clone(),
                            None => format!("{}:{}", entry.harness, entry.native),
                        });
                    }
                }
                entry.apply(&record, offset, &mut date);
                (offset == 0 && entry.id.is_none()).then_some("session header has no ACP ID")
            }
            Err(_) if line.iter().all(u8::is_ascii_whitespace) => None,
            Err(_) if offset == 0 => Some("session header is damaged"),
            Err(_) => Some("skipped a damaged record"),
        };
        // Reported once: the next scan starts after this line.
        if let Some(problem) = problem.filter(|_| !warned) {
            warned = true;
            eprintln!(
                "warning: could not read session {}: {problem}",
                path.display()
            );
        }
    }
    if let Some(date) = date {
        entry.last_message_at = date.parse().ok();
    }
    entry.size = metadata.len();
    entry.mtime = metadata.mtime();
    entry.mtime_nsec = metadata.mtime_nsec();
    entry.inode = metadata.ino();
    Ok(entry)
}

/// Reads the user prompts stored at `offsets`, which must be in ascending order.
///
/// A record that is no longer a user prompt is skipped: the log changed since it was indexed.
pub(super) fn read_prompts(path: &Path, offsets: &[u64]) -> Vec<String> {
    let mut prompts = Vec::with_capacity(offsets.len());
    let Ok(file) = File::open(path) else {
        return prompts;
    };
    let mut reader = BufReader::new(file);
    let mut position = 0u64;
    let mut line = Vec::new();
    for &offset in offsets {
        line.clear();
        // A relative seek keeps the buffer when prompts are close together.
        let Some(distance) = offset
            .checked_sub(position)
            .and_then(|distance| i64::try_from(distance).ok())
        else {
            break;
        };
        if reader.seek_relative(distance).is_err() {
            break;
        }
        let Ok(read) = reader.read_until(b'\n', &mut line) else {
            break;
        };
        position = offset + read as u64;
        let Ok(record) = serde_json::from_slice::<Record>(&line) else {
            continue;
        };
        if text(record.kind).as_deref() == Some("message")
            && text(record.role).as_deref() == Some("user")
        {
            prompts.extend(text(record.content).map(Cow::into_owned));
        }
    }
    prompts
}

#[derive(Default, Deserialize, Serialize)]
struct Titles {
    version: u32,
    titles: BTreeMap<String, String>,
}

/// Local session names by conversation ID. A damaged store reads as empty.
pub(super) fn titles(directory: &Path) -> BTreeMap<String, String> {
    read_json::<Titles>(&directory.join(TITLES_FILE))
        .ok()
        .flatten()
        .map(|store| store.titles)
        .unwrap_or_default()
}

/// Keep existing names, including names saved under older native IDs.
pub(super) fn suggest_title(directory: &Path, id: &str, title: String) -> Result<()> {
    fs::create_dir_all(directory)?;
    let path = directory.join(TITLES_FILE);
    // Another chat may be saving a title at the same time.
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(directory.join(TITLES_LOCK))?;
    lock.lock()?;
    let mut store = match read_json::<Titles>(&path) {
        Ok(store) => store.unwrap_or_default(),
        Err(_) => {
            // Keep the damaged store for manual recovery instead of overwriting it.
            fs::rename(&path, directory.join("titles.damaged.json"))?;
            Titles::default()
        }
    };
    if super::title_for(&store.titles, id).is_some() {
        return Ok(());
    }
    store.titles.insert(id.to_owned(), title);
    store.version = VERSION;
    write_atomic(&path, &store, true).with_context(|| format!("could not write {}", path.display()))
}

fn log_names(directory: &Path) -> Result<Vec<String>> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        if let Ok(name) = entry.file_name().into_string() {
            if Path::new(&name)
                .extension()
                .and_then(|value| value.to_str())
                == Some("jsonl")
            {
                names.push(name);
            }
        }
    }
    names.sort();
    Ok(names)
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    if path.is_symlink() {
        return Ok(None);
    }
    match fs::read(path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Replaces `path` in one step, so a reader never sees a partly written file.
fn write_atomic(path: &Path, value: &impl Serialize, durable: bool) -> Result<()> {
    let temporary = path.with_extension(format!("{}.tmp", uuid::Uuid::now_v7()));
    let mut file = File::create_new(&temporary)?;
    let result = (|| -> Result<()> {
        file.write_all(&serde_json::to_vec(value)?)?;
        if durable {
            file.sync_all()?;
        }
        fs::rename(&temporary, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

/// A hash that stays the same across builds, unlike the standard library's.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    })
}
