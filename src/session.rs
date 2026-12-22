use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::acp::{PermissionRequest, StreamEvent, ToolStatus};
use crate::config::AgentConfig;

mod conversation;
mod index;
mod transcript;
pub use conversation::{Continuation, Conversation};

use index::Index;

/// Longest local session name, in characters.
const TITLE_CHARS: usize = 200;

pub struct SessionLog {
    path: PathBuf,
    writer: BufWriter<File>,
}

#[derive(Debug, PartialEq, Deserialize, Serialize)]
pub struct SessionMessage {
    pub role: Role,
    pub content: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    User,
    Assistant,
    #[serde(other)]
    Other,
}

#[derive(Debug, PartialEq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionEntry {
    Message(SessionMessage),
    Stream {
        event: StreamEvent,
    },
    TurnEnd,
    /// Display-only marker between conversation segments from different harnesses.
    Harness {
        name: String,
    },
    Error {
        message: String,
        #[serde(default)]
        detail: String,
        #[serde(default)]
        diagnostics: Vec<String>,
    },
}

#[derive(Clone, Debug)]
pub struct SessionSummary {
    pub id: String,
    pub harness: String,
    harnesses: Vec<String>,
    pub last_message: String,
    pub last_message_at: Option<DateTime<Utc>>,
    /// The saved name or the first title supplied by a harness.
    pub title: Option<String>,
}

impl SessionSummary {
    /// Whether every word of `query` appears in the name, preview, ID or harness.
    ///
    /// Case is ignored. An empty query matches every session.
    pub fn matches(&self, query: &str) -> bool {
        let text = [
            self.title.as_deref().unwrap_or_default(),
            &self.last_message,
            &self.id,
            &self.harnesses.join(" "),
        ]
        .join("\n")
        .to_lowercase();
        query
            .split_whitespace()
            .all(|word| text.contains(&word.to_lowercase()))
    }
}

fn title_for(titles: &std::collections::BTreeMap<String, String>, id: &str) -> Option<String> {
    titles
        .get(id)
        .or_else(|| titles.get(id.split_once(':')?.1))
        .cloned()
}

impl SessionLog {
    /// Sessions that have at least one message, most recent first.
    pub fn list(directory: &Path) -> Result<Vec<SessionSummary>> {
        let mut sessions = Index::load(directory)?.sessions();
        let titles = index::titles(directory);
        for session in &mut sessions {
            session.title = title_for(&titles, &session.id);
        }
        sessions.sort_by(|left, right| {
            right
                .last_message_at
                .cmp(&left.last_message_at)
                .then_with(|| right.id.cmp(&left.id))
        });
        Ok(sessions)
    }

    /// Looks up one session without reading any unchanged log.
    ///
    /// Unlike [`Self::list`], this also finds a session that has a log but no message yet.
    pub fn find(directory: &Path, id: &str) -> Result<Option<SessionSummary>> {
        let index = Index::load(directory)?;
        let Some(mut session) = index.find(index.resolve(id)?) else {
            return Ok(None);
        };
        session.title = title_for(&index::titles(directory), &session.id);
        Ok(Some(session))
    }

    pub fn title(directory: &Path, id: &str) -> Option<String> {
        title_for(&index::titles(directory), id)
    }

    pub fn suggest_title(directory: &Path, id: &str, title: &str) -> Result<()> {
        anyhow::ensure!(!id.is_empty(), "conversation has no ID");
        let name = crate::markdown::sanitize(title)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if name.is_empty() {
            return Ok(());
        }
        index::suggest_title(directory, id, name.chars().take(TITLE_CHARS).collect())
    }

    pub fn prompt_history(directory: &Path) -> Result<Vec<String>> {
        let index = Index::load(directory)?;
        let mut history = VecDeque::new();
        // UUID v7 file names sort by creation time. Read recent files first.
        for (name, entry) in index.logs.iter().rev() {
            // One extra prompt covers a repeat across two logs, which is dropped below.
            let wanted = index::HISTORY_LIMIT - history.len() + 1;
            let offsets = &entry.prompts[entry.prompts.len().saturating_sub(wanted)..];
            if offsets.is_empty() {
                continue;
            }
            for prompt in index::read_prompts(&directory.join(name), offsets)
                .into_iter()
                .rev()
            {
                if history.front() != Some(&prompt) {
                    history.push_front(prompt);
                }
                if history.len() == index::HISTORY_LIMIT {
                    return Ok(history.into_iter().collect());
                }
            }
        }
        Ok(history.into_iter().collect())
    }

    pub fn messages(directory: &Path, id: &str) -> Result<Vec<SessionEntry>> {
        let mut entries = Vec::new();
        // The index knows which logs belong to the session. No other log is opened.
        let index = Index::load(directory)?;
        let segments = index.segments(index.resolve(id)?);
        let mixed = segments
            .windows(2)
            .any(|pair| pair[0].1.harness != pair[1].1.harness);
        let mut last_harness = "";
        for (name, log) in segments {
            if mixed && log.harness != last_harness && !log.last_message.is_empty() {
                entries.push(SessionEntry::Harness {
                    name: log.harness.clone(),
                });
                last_harness = &log.harness;
            }
            let path = directory.join(name);
            let mut records = Records::open(&path)?;
            // Skip the header.
            records.next_value()?;
            while let Some(value) = records.next_value()? {
                if let Some(entry) = decode_entry(value).with_context(|| {
                    format!(
                        "could not read {} at line {}",
                        path.display(),
                        records.line_number
                    )
                })? {
                    entries.push(entry);
                }
            }
        }
        Ok(entries)
    }

    #[cfg(test)]
    fn create(directory: &Path, config: &AgentConfig, id: &str) -> Result<Self> {
        let mut conversation = Conversation::new();
        conversation.id = id.into();
        conversation.create_log(directory, config, id, None)
    }

    /// Used only when saving the harness selection failed before any turn.
    pub fn discard_new_segment(self) -> Result<()> {
        fs::remove_file(self.path).context("could not roll back the harness selection")
    }

    pub fn begin_turn(&mut self, handoff: Option<(usize, usize)>, deferred: bool) -> Result<()> {
        let mut record = json!({"type":"turn_start"});
        if deferred {
            record["deferred"] = true.into();
        }
        if let Some((turns, bytes)) = handoff {
            record["handoff"] = json!({"turns": turns,"bytes":bytes,"status":"pending"});
        }
        self.write(record)
    }

    pub fn end_turn(&mut self, accepted: bool) -> Result<()> {
        self.write(json!({"type":"turn_end","accepted":accepted,"created_at":Utc::now()}))
    }

    pub fn record_settings(&mut self, settings: &crate::config::ModelSettings) -> Result<()> {
        self.write(json!({"type":"model_settings","settings":settings}))
    }

    pub fn append(&mut self, entry: &SessionEntry) -> Result<()> {
        #[derive(Serialize)]
        struct Record<'a> {
            #[serde(flatten)]
            entry: &'a SessionEntry,
            created_at: DateTime<Utc>,
        }
        self.write(Record {
            entry,
            created_at: Utc::now(),
        })
    }

    pub fn message(&mut self, role: Role, content: &str) -> Result<()> {
        self.append(&SessionEntry::Message(SessionMessage {
            role,
            content: content.to_owned(),
        }))
    }

    pub fn stream(&mut self, event: &StreamEvent) -> Result<()> {
        #[derive(Serialize)]
        struct Record<'a> {
            r#type: &'static str,
            event: &'a StreamEvent,
            created_at: DateTime<Utc>,
        }
        self.write(Record {
            r#type: "stream",
            event,
            created_at: Utc::now(),
        })
    }

    fn write(&mut self, value: impl Serialize) -> Result<()> {
        serde_json::to_writer(&mut self.writer, &value)?;
        self.writer.write_all(b"\n")?;
        self.writer.flush()?;
        Ok(())
    }
}

/// Reads one record at a time and tolerates an interrupted final write.
struct Records {
    reader: BufReader<File>,
    path: PathBuf,
    line_number: usize,
    line: String,
}

impl Records {
    fn open(path: &Path) -> Result<Self> {
        Ok(Self {
            reader: BufReader::new(
                File::open(path)
                    .with_context(|| format!("could not read session log {}", path.display()))?,
            ),
            path: path.to_owned(),
            line_number: 0,
            line: String::new(),
        })
    }

    fn next_value(&mut self) -> Result<Option<Value>> {
        self.line.clear();
        if self.reader.read_line(&mut self.line)? == 0 {
            return Ok(None);
        }
        self.line_number += 1;
        match serde_json::from_str(&self.line) {
            Ok(value) => Ok(Some(value)),
            Err(_) if !self.line.ends_with('\n') => Ok(None),
            Err(error) => Err(error).with_context(|| {
                format!(
                    "{} contains invalid JSONL at line {}",
                    self.path.display(),
                    self.line_number
                )
            }),
        }
    }
}

/// Converts the original activity records at the storage boundary.
fn decode_entry(value: Value) -> Result<Option<SessionEntry>> {
    let kind = value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let text = |key: &str, fallback: &str| {
        value
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or(fallback)
            .to_owned()
    };
    let event = match kind {
        "message" | "stream" | "turn_end" | "error" => {
            return Ok(Some(serde_json::from_value(value)?))
        }
        "reasoning" => StreamEvent::Reasoning(text("content", "")),
        "tool_call" | "tool_result" => StreamEvent::Tool {
            call_id: text("id", ""),
            title: text("title", "Tool call"),
            kind: value.get("kind").and_then(Value::as_str).map(str::to_owned),
            status: value
                .get("status")
                .and_then(|status| ToolStatus::deserialize(status).ok()),
            input: value.get("input").filter(|v| !v.is_null()).cloned(),
            output: value.get("output").filter(|v| !v.is_null()).cloned(),
        },
        "permission_request" => StreamEvent::PermissionRequest(PermissionRequest {
            title: text("title", "Permission required"),
            tool_call: value.get("toolCall").cloned(),
            options: Vec::new(),
            cancelled: false,
        }),
        "permission_decision" => StreamEvent::PermissionDecision {
            title: text("title", "Permission"),
            allowed: value.get("allowed").and_then(Value::as_bool) == Some(true),
        },
        _ => return Ok(None),
    };
    Ok(Some(SessionEntry::Stream { event }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::CompactionEnd;
    use tempfile::tempdir;

    #[test]
    fn history_stops_before_opening_older_logs_and_keeps_chronological_order() {
        let directory = tempdir().unwrap();
        // Opening a dangling link fails if the history reader reaches this old log.
        std::os::unix::fs::symlink("missing", directory.path().join("00.jsonl")).unwrap();
        let mut log = String::new();
        for index in 0..1005 {
            log.push_str(&format!(
                "{{\"type\":\"message\",\"role\":\"user\",\"content\":\"Prompt {index}\"}}\n"
            ));
        }
        fs::write(directory.path().join("01.jsonl"), log).unwrap();
        let history = SessionLog::prompt_history(directory.path()).unwrap();
        assert_eq!(history.len(), 1000);
        assert_eq!(history.first().unwrap(), "Prompt 5");
        assert_eq!(history.last().unwrap(), "Prompt 1004");
    }

    #[test]
    fn picker_joins_resumed_logs_and_uses_the_last_message_date() {
        let directory = tempdir().unwrap();
        for (name, content) in [
            ("01.jsonl", concat!(
                "{\"acp_session_id\":\"same\",\"harness\":\"codex\"}\n",
                "{\"type\":\"message\",\"role\":\"user\",\"content\":\"Old prompt\",\"created_at\":\"2026-09-01T12:00:00Z\"}\n")),
            ("02.jsonl", concat!(
                "{\"acp_session_id\":\"other\",\"harness\":\"codex\"}\n",
                "{\"type\":\"message\",\"role\":\"user\",\"content\":\"Other prompt\",\"created_at\":\"2026-09-02T12:00:00Z\"}\n")),
            ("03.jsonl", concat!(
                "{\"acp_session_id\":\"same\",\"harness\":\"codex\"}\n",
                "{\"type\":\"stream\",\"event\":{\"event\":\"assistant\",\"data\":\"Latest \"},\"created_at\":\"2026-09-03T12:00:00Z\"}\n",
                "{\"type\":\"stream\",\"event\":{\"event\":\"assistant\",\"data\":\"answer\"},\"created_at\":\"2026-09-03T12:00:01Z\"}\n",
                "{\"type\":\"turn_end\",\"created_at\":\"2026-09-04T12:00:00Z\"}\n")),
        ] { fs::write(directory.path().join(name), content).unwrap(); }
        let sessions = SessionLog::list(directory.path()).unwrap();
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].id, "codex:same");
        assert_eq!(sessions[0].last_message, "Latest answer");
        assert_eq!(
            sessions[0].last_message_at.unwrap().to_rfc3339(),
            "2026-09-03T12:00:01+00:00"
        );
        assert_eq!(
            SessionLog::prompt_history(directory.path()).unwrap(),
            ["Old prompt", "Other prompt"]
        );
    }

    #[test]
    fn resume_does_not_parse_an_unrelated_session_body() {
        let directory = tempdir().unwrap();
        fs::write(
            directory.path().join("01.jsonl"),
            "{\"acp_session_id\":\"other\"}\ninvalid\n",
        )
        .unwrap();
        fs::write(directory.path().join("02.jsonl"), "{\"acp_session_id\":\"wanted\"}\n{\"type\":\"message\",\"role\":\"user\",\"content\":\"Hi\"}\n").unwrap();
        assert_eq!(
            SessionLog::messages(directory.path(), "wanted")
                .unwrap()
                .len(),
            1
        );
        assert!(SessionLog::messages(directory.path(), "other").is_err());
    }

    #[test]
    fn stream_events_are_readable_before_the_turn_finishes() {
        let directory = tempdir().unwrap();
        let config = AgentConfig::new("Test", "test", "Test", "fake");
        let mut log = SessionLog::create(directory.path(), &config, "session").unwrap();
        let events = [
            StreamEvent::Assistant("Before".into()),
            StreamEvent::Tool {
                call_id: "1".into(),
                title: "Read".into(),
                kind: None,
                status: Some(ToolStatus::Pending),
                input: None,
                output: None,
            },
            StreamEvent::Assistant("After".into()),
        ];
        for event in &events {
            log.stream(event).unwrap();
        }
        let entries = SessionLog::messages(directory.path(), "session").unwrap();
        assert_eq!(
            entries,
            events
                .into_iter()
                .map(|event| SessionEntry::Stream { event })
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn lists_sessions_by_last_message_date() {
        let directory = tempdir().unwrap();
        fs::write(
            directory.path().join("01-old.jsonl"),
            r#"{"acp_session_id":"old"}
{"type":"message","role":"user","content":"old","created_at":"2026-09-01T10:00:00Z"}
"#,
        )
        .unwrap();
        fs::write(
            directory.path().join("02-new.jsonl"),
            r#"{"acp_session_id":"new"}
{"type":"message","role":"user","content":"new","created_at":"2026-09-02T10:00:00Z"}
"#,
        )
        .unwrap();
        assert_eq!(SessionLog::list(directory.path()).unwrap()[0].id, "new");
    }

    #[test]
    fn ignores_a_newer_empty_session() {
        let directory = tempdir().unwrap();
        fs::write(
            directory.path().join("01-useful.jsonl"),
            concat!(
                "{\"acp_session_id\":\"useful\"}\n",
                "{\"type\":\"message\",\"role\":\"user\",\"content\":\"Hello\"}\n"
            ),
        )
        .unwrap();
        fs::write(
            directory.path().join("02-empty.jsonl"),
            "{\"acp_session_id\":\"empty\"}\n",
        )
        .unwrap();

        assert_eq!(SessionLog::list(directory.path()).unwrap()[0].id, "useful");
    }

    #[test]
    fn reports_when_no_previous_session_exists() {
        let directory = tempdir().unwrap();
        assert!(SessionLog::list(directory.path()).unwrap().is_empty());
    }

    #[test]
    fn collects_messages_from_every_log_for_the_session() {
        let directory = tempdir().unwrap();
        fs::write(
            directory.path().join("01.jsonl"),
            concat!(
                "{\"acp_session_id\":\"same\"}\n",
                "{\"type\":\"message\",\"role\":\"user\",\"content\":\"Hello\"}\n"
            ),
        )
        .unwrap();
        fs::write(
            directory.path().join("02.jsonl"),
            concat!(
                "{\"acp_session_id\":\"same\"}\n",
                "{\"type\":\"message\",\"role\":\"assistant\",\"content\":\"Hi\"}\n"
            ),
        )
        .unwrap();
        fs::write(
            directory.path().join("03.jsonl"),
            "{\"acp_session_id\":\"other\"}\n",
        )
        .unwrap();

        assert_eq!(
            SessionLog::messages(directory.path(), "same").unwrap(),
            [
                SessionEntry::Message(SessionMessage {
                    role: Role::User,
                    content: "Hello".into()
                }),
                SessionEntry::Message(SessionMessage {
                    role: Role::Assistant,
                    content: "Hi".into()
                })
            ]
        );
    }

    #[test]
    fn collects_activity_events() {
        let directory = tempdir().unwrap();
        fs::write(
            directory.path().join("01.jsonl"),
            concat!(
                "{\"acp_session_id\":\"same\"}\n",
                "{\"type\":\"reasoning\",\"content\":\"Inspecting\"}\n",
                "{\"type\":\"tool_call\",\"id\":\"call-1\",\"title\":\"Read file\"}\n"
            ),
        )
        .unwrap();

        let entries = SessionLog::messages(directory.path(), "same").unwrap();
        assert_eq!(entries.len(), 2);
        assert!(matches!(
            &entries[0],
            SessionEntry::Stream {
                event: StreamEvent::Reasoning(_)
            }
        ));
    }

    #[test]
    fn permission_requests_keep_their_stored_format() {
        let stored = json!({"event": "permission_request", "data": {
            "title": "bash",
            "tool_call": {"title": "bash"},
            "options": [{"id": "once", "kind": "allow_once", "label": "Allow once"}],
            "cancelled": true
        }});
        let event = StreamEvent::PermissionRequest(PermissionRequest {
            title: "bash".into(),
            tool_call: Some(json!({"title": "bash"})),
            options: vec![crate::acp::PermissionOption {
                id: "once".into(),
                kind: "allow_once".into(),
                label: "Allow once".into(),
            }],
            cancelled: true,
        });
        assert_eq!(serde_json::to_value(&event).unwrap(), stored);
        let directory = tempdir().unwrap();
        fs::write(
            directory.path().join("01.jsonl"),
            format!(
                "{}\n{}\n",
                json!({"acp_session_id": "same"}),
                json!({"type": "stream", "event": {"event": "permission_request",
                    "data": {"title": "old", "options": []}}})
            ),
        )
        .unwrap();
        let entries = SessionLog::messages(directory.path(), "same").unwrap();
        assert!(matches!(
            &entries[0],
            SessionEntry::Stream {
                event: StreamEvent::PermissionRequest(PermissionRequest { title, cancelled: false, .. })
            } if title == "old"
        ));
    }

    #[test]
    fn compaction_events_keep_their_stored_format() {
        for (event, stored) in [
            (
                StreamEvent::Compaction(CompactionEnd::Failed {
                    error: Some("too large".into()),
                }),
                json!({"event": "compaction", "data": {"status": "failed", "error": "too large"}}),
            ),
            (
                StreamEvent::Compaction(CompactionEnd::Completed),
                json!({"event": "compaction", "data": {"status": "completed"}}),
            ),
        ] {
            assert_eq!(serde_json::to_value(&event).unwrap(), stored);
            assert_eq!(
                serde_json::from_value::<StreamEvent>(stored).unwrap(),
                event
            );
        }
    }

    #[test]
    fn old_system_error_events_still_load() {
        let directory = tempdir().unwrap();
        fs::write(
            directory.path().join("01.jsonl"),
            format!(
                "{}\n{}\n",
                json!({"acp_session_id": "same"}),
                json!({"type": "stream", "event": {"event": "system_error",
                    "data": "[SYSTEM_ERROR] Internal error"}})
            ),
        )
        .unwrap();
        let entries = SessionLog::messages(directory.path(), "same").unwrap();
        assert!(matches!(
            &entries[..],
            [SessionEntry::Stream { event: StreamEvent::SystemError(text) }] if text.starts_with("[SYSTEM_ERROR]")
        ));
    }

    #[test]
    fn prompt_history_skips_an_unreadable_log() {
        let directory = tempdir().unwrap();
        std::os::unix::fs::symlink("missing", directory.path().join("02.jsonl")).unwrap();
        fs::write(
            directory.path().join("01.jsonl"),
            "{\"type\":\"message\",\"role\":\"user\",\"content\":\"Hello\"}\n",
        )
        .unwrap();
        assert_eq!(
            SessionLog::prompt_history(directory.path()).unwrap(),
            ["Hello"]
        );
    }

    #[test]
    fn ignores_a_truncated_final_record() {
        let directory = tempdir().unwrap();
        fs::write(
            directory.path().join("01.jsonl"),
            concat!(
                "{\"acp_session_id\":\"same\"}\n",
                "{\"type\":\"message\",\"role\":\"user\",\"content\":\"Hello\"}\n",
                "{\"type\":\"message\""
            ),
        )
        .unwrap();

        let entries = SessionLog::messages(directory.path(), "same").unwrap();
        assert_eq!(entries.len(), 1);
    }

    fn write_log(directory: &Path, name: &str, lines: &[Value]) {
        let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
        fs::write(directory.join(name), text).unwrap();
    }

    fn user(content: &str, created_at: &str) -> Value {
        json!({"type": "message", "role": "user", "content": content, "created_at": created_at})
    }

    #[test]
    fn unchanged_logs_are_answered_from_the_index() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("01.jsonl");
        write_log(
            directory.path(),
            "01.jsonl",
            &[
                json!({"acp_session_id": "same", "harness": "codex"}),
                user("First", "2026-09-01T10:00:00Z"),
            ],
        );
        assert_eq!(
            SessionLog::list(directory.path()).unwrap()[0].last_message,
            "First"
        );
        assert_eq!(
            SessionLog::prompt_history(directory.path()).unwrap(),
            ["First"]
        );

        // Same size, date and file, but another text: only a new scan would notice it.
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        let text = fs::read_to_string(&path).unwrap().replace("First", "Other");
        let mut file = File::options().write(true).open(&path).unwrap();
        file.write_all(text.as_bytes()).unwrap();
        file.set_modified(modified).unwrap();
        drop(file);
        let session = SessionLog::find(directory.path(), "same").unwrap().unwrap();
        assert_eq!(session.last_message, "First");
        assert_eq!(session.harness, "codex");

        // Same inode and length, different modification time: rescan from byte zero.
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified + std::time::Duration::from_secs(1))
            .unwrap();
        assert_eq!(
            SessionLog::list(directory.path()).unwrap()[0].last_message,
            "Other"
        );

        // The index is disposable. Without it the logs are read again.
        fs::remove_file(directory.path().join("index.json")).unwrap();
        assert_eq!(
            SessionLog::list(directory.path()).unwrap()[0].last_message,
            "Other"
        );
        fs::write(directory.path().join("index.json"), "damaged").unwrap();
        assert_eq!(
            SessionLog::prompt_history(directory.path()).unwrap(),
            ["Other"]
        );
    }

    #[test]
    fn a_growing_log_is_read_from_where_the_last_scan_stopped() {
        let directory = tempdir().unwrap();
        let config = AgentConfig::new("Test", "test", "Test", "fake");
        let mut log = SessionLog::create(directory.path(), &config, "live").unwrap();
        assert!(SessionLog::list(directory.path()).unwrap().is_empty());
        log.message(Role::User, "One").unwrap();
        log.stream(&StreamEvent::Assistant("Ans".into())).unwrap();
        assert_eq!(
            SessionLog::list(directory.path()).unwrap()[0].last_message,
            "Ans"
        );
        // The next chunk continues the answer that the previous scan left open.
        log.stream(&StreamEvent::Assistant("wer".into())).unwrap();
        assert_eq!(
            SessionLog::list(directory.path()).unwrap()[0].last_message,
            "Answer"
        );
        log.message(Role::User, "Two").unwrap();
        log.message(Role::User, "Two").unwrap();
        let sessions = SessionLog::list(directory.path()).unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].last_message, "Two");
        assert_eq!(sessions[0].harness, "fake");
        assert_eq!(
            SessionLog::prompt_history(directory.path()).unwrap(),
            ["One", "Two"]
        );
        assert_eq!(
            SessionLog::messages(directory.path(), "live")
                .unwrap()
                .len(),
            5
        );
    }

    #[test]
    fn a_rewritten_or_removed_log_is_read_again() {
        let directory = tempdir().unwrap();
        write_log(
            directory.path(),
            "01.jsonl",
            &[
                json!({"acp_session_id": "first"}),
                user("A long first prompt", "2026-09-01T10:00:00Z"),
            ],
        );
        write_log(
            directory.path(),
            "02.jsonl",
            &[
                json!({"acp_session_id": "second"}),
                user("Second", "2026-09-02T10:00:00Z"),
            ],
        );
        assert_eq!(SessionLog::list(directory.path()).unwrap().len(), 2);

        write_log(
            directory.path(),
            "01.jsonl",
            &[
                json!({"acp_session_id": "new"}),
                user("Short", "2026-09-03T10:00:00Z"),
            ],
        );
        fs::remove_file(directory.path().join("02.jsonl")).unwrap();
        let sessions = SessionLog::list(directory.path()).unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, "new");
        assert!(SessionLog::find(directory.path(), "second")
            .unwrap()
            .is_none());
        assert_eq!(
            SessionLog::prompt_history(directory.path()).unwrap(),
            ["Short"]
        );
    }

    #[test]
    fn a_record_that_is_still_being_written_is_read_once_complete() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("01.jsonl");
        fs::write(&path, "{\"acp_session_id\":\"sa").unwrap();
        assert!(SessionLog::find(directory.path(), "same")
            .unwrap()
            .is_none());
        let mut file = File::options().append(true).open(&path).unwrap();
        file.write_all(b"me\"}\n{\"type\":\"message\",\"role\":\"user\",\"content\":\"Hel")
            .unwrap();
        assert_eq!(
            SessionLog::find(directory.path(), "same")
                .unwrap()
                .unwrap()
                .last_message,
            ""
        );
        file.write_all(b"lo\"}\n").unwrap();
        assert_eq!(
            SessionLog::list(directory.path()).unwrap()[0].last_message,
            "Hello"
        );
        assert_eq!(
            SessionLog::prompt_history(directory.path()).unwrap(),
            ["Hello"]
        );
    }

    #[test]
    fn a_damaged_header_or_record_does_not_hide_other_sessions() {
        let directory = tempdir().unwrap();
        fs::write(directory.path().join("01.jsonl"), "not json\n").unwrap();
        fs::write(directory.path().join("02.jsonl"), [0xff, 0xfe, b'\n']).unwrap();
        fs::write(
            directory.path().join("03.jsonl"),
            concat!(
                "{\"acp_session_id\":\"wanted\"}\n",
                "{\"type\":\"message\",\"role\":\"user\",\"content\":\"Before\"}\n",
                "damaged\n",
                "{\"type\":\"message\",\"role\":\"user\",\"content\":\"After\"}\n"
            ),
        )
        .unwrap();
        write_log(
            directory.path(),
            "04.jsonl",
            &[
                json!({"acp_session_id": "good"}),
                user("Hi", "2026-09-01T10:00:00Z"),
            ],
        );
        assert_eq!(
            SessionLog::messages(directory.path(), "good")
                .unwrap()
                .len(),
            1
        );
        let sessions = SessionLog::list(directory.path()).unwrap();
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].id, "good");
        // The summary skips the damaged record. Reading the session itself still reports it.
        assert_eq!(sessions[1].last_message, "After");
        assert!(SessionLog::messages(directory.path(), "wanted").is_err());
        assert_eq!(
            SessionLog::prompt_history(directory.path()).unwrap(),
            ["Before", "After", "Hi"]
        );
    }

    #[test]
    fn a_session_can_be_named_before_its_first_prompt() {
        let parent = tempdir().unwrap();
        // Not even the directory exists yet.
        let directory = parent.path().join("sessions");
        SessionLog::suggest_title(&directory, "early", "  My\n plan\t ").unwrap();
        assert!(SessionLog::find(&directory, "early").unwrap().is_none());
        assert!(SessionLog::list(&directory).unwrap().is_empty());

        let config = AgentConfig::new("Test", "test", "Test", "fake");
        let mut log = SessionLog::create(&directory, &config, "early").unwrap();
        let session = SessionLog::find(&directory, "early").unwrap().unwrap();
        assert_eq!(session.title.as_deref(), Some("My plan"));
        assert_eq!(session.last_message, "");
        assert!(SessionLog::list(&directory).unwrap().is_empty());

        log.message(Role::User, "Hello").unwrap();
        let sessions = SessionLog::list(&directory).unwrap();
        assert_eq!(sessions[0].title.as_deref(), Some("My plan"));
        // The name is not a session record and never reaches the transcript.
        assert_eq!(SessionLog::messages(&directory, "early").unwrap().len(), 1);

        SessionLog::suggest_title(&directory, "early", "Later suggestion").unwrap();
        // Names survive the loss of the index.
        fs::remove_file(directory.join("index.json")).unwrap();
        assert_eq!(
            SessionLog::list(&directory).unwrap()[0].title.as_deref(),
            Some("My plan")
        );
        SessionLog::suggest_title(&directory, "early", " ").unwrap();
        assert_eq!(
            SessionLog::title(&directory, "early").as_deref(),
            Some("My plan")
        );
        assert!(SessionLog::suggest_title(&directory, "", "Name").is_err());
    }

    #[test]
    fn concurrent_title_suggestions_keep_the_first_name_for_each_session() {
        let directory = tempdir().unwrap();
        for index in 0..8 {
            write_log(
                directory.path(),
                &format!("{index:02}.jsonl"),
                &[
                    json!({"acp_session_id": format!("session-{index}")}),
                    user("Hi", "2026-09-01T10:00:00Z"),
                ],
            );
        }
        std::thread::scope(|scope| {
            for index in 0..8 {
                let directory = directory.path();
                scope.spawn(move || {
                    for round in 0..20 {
                        let id = format!("session-{index}");
                        SessionLog::suggest_title(directory, &id, &format!("Name {index} {round}"))
                            .unwrap();
                        assert_eq!(SessionLog::list(directory).unwrap().len(), 8);
                    }
                });
            }
        });
        let sessions = SessionLog::list(directory.path()).unwrap();
        for index in 0..8 {
            let session = sessions
                .iter()
                .find(|session| session.id == format!("session-{index}"))
                .unwrap();
            assert_eq!(
                session.title.as_deref(),
                Some(format!("Name {index} 0").as_str())
            );
        }
        // No temporary file is left behind.
        let mut names: Vec<_> = fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| !name.ends_with(".jsonl"))
            .collect();
        names.sort();
        assert_eq!(names, ["index.json", "titles.json", "titles.lock"]);
    }

    #[test]
    fn a_damaged_name_store_is_set_aside() {
        let directory = tempdir().unwrap();
        fs::write(directory.path().join("titles.json"), "damaged").unwrap();
        write_log(
            directory.path(),
            "01.jsonl",
            &[
                json!({"acp_session_id": "same"}),
                user("Hi", "2026-09-01T10:00:00Z"),
            ],
        );
        assert_eq!(SessionLog::list(directory.path()).unwrap()[0].title, None);
        SessionLog::suggest_title(directory.path(), "same", "Name").unwrap();
        assert_eq!(
            SessionLog::list(directory.path()).unwrap()[0]
                .title
                .as_deref(),
            Some("Name")
        );
        assert_eq!(
            fs::read_to_string(directory.path().join("titles.damaged.json")).unwrap(),
            "damaged"
        );
    }

    #[test]
    fn search_matches_every_word_in_any_field() {
        let session = SessionSummary {
            id: "abc-123".into(),
            harness: "codex".into(),
            harnesses: vec!["codex".into()],
            last_message: "Fix the Parser".into(),
            last_message_at: None,
            title: Some("Release notes".into()),
        };
        for query in ["", "  ", "release", "PARSER notes", "abc codex", "fix 123"] {
            assert!(session.matches(query), "{query}");
        }
        for query in ["missing", "release missing", "notes fix the"] {
            assert_eq!(session.matches(query), query == "notes fix the", "{query}");
        }
        // Words do not match across two fields.
        assert!(!session.matches("notesfix"));
    }

    #[test]
    fn history_keeps_the_latest_prompts_of_each_log() {
        let directory = tempdir().unwrap();
        let prompts = |from: usize, to: usize| -> Vec<Value> {
            (from..to)
                .map(|index| user(&format!("Prompt {index}"), "2026-09-01T10:00:00Z"))
                .collect()
        };
        write_log(directory.path(), "01.jsonl", &prompts(0, 700));
        // The first prompt repeats the last one of the older log.
        write_log(directory.path(), "02.jsonl", &prompts(699, 1300));
        let history = SessionLog::prompt_history(directory.path()).unwrap();
        assert_eq!(history.len(), 1000);
        assert_eq!(history.first().unwrap(), "Prompt 300");
        assert_eq!(history[399], "Prompt 699");
        assert_eq!(history[400], "Prompt 700");
        assert_eq!(history.last().unwrap(), "Prompt 1299");
    }
}
