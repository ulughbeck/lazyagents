//! Read only conversational text for MCP. Never materialize an entire chat
//! or return raw events, tool I/O, reasoning, permissions or diagnostics.
use super::*;

const PAGE: usize = 6000;

impl SessionLog {
    pub fn transcript(
        directory: &Path,
        id: &str,
        offset: usize,
    ) -> Result<(String, Option<usize>)> {
        let index = Index::load(directory)?;
        let segments = index.segments(index.resolve(id)?);
        anyhow::ensure!(!segments.is_empty(), "Unknown conversation ID.");
        let mut skip = offset;
        let mut page = String::new();
        for (name, log) in segments {
            let mut records = Records::open(&directory.join(name))?;
            records.next_value()?;
            let mut streaming = false;
            while let Some(value) = records.next_value()? {
                let (role, content, stream) = match decode_entry(value)? {
                    Some(SessionEntry::Message(SessionMessage {
                        role: Role::User,
                        content,
                    })) => ("user", content, false),
                    Some(SessionEntry::Message(SessionMessage {
                        role: Role::Assistant,
                        content,
                    })) => ("assistant", content, false),
                    Some(SessionEntry::Stream {
                        event: StreamEvent::Assistant(text),
                    }) => ("assistant", text, true),
                    _ => {
                        streaming = false;
                        continue;
                    }
                };
                let label = if stream && streaming {
                    String::new()
                } else {
                    format!("\n[{role} / {}] ", log.harness)
                };
                streaming = stream;
                for part in [label, content] {
                    if skip >= part.len() {
                        skip -= part.len();
                        continue;
                    }
                    let rest = part.get(skip..).context("Invalid page offset.")?;
                    skip = 0;
                    let n = rest.floor_char_boundary(PAGE - page.len());
                    page.push_str(&rest[..n]);
                    if n < rest.len() {
                        let next = offset + page.len();
                        return Ok((page, Some(next)));
                    }
                }
            }
        }
        anyhow::ensure!(skip == 0, "Offset is beyond the conversation.");
        Ok((page, None))
    }
}
