//! ACP v2 Preview differences at the adapter boundary.
use super::{Client, Handler, Notice, Severity, StreamEvent, Updates};
use anyhow::Result;
use serde_json::{json, Value};
use std::collections::HashMap;

#[derive(Default)]
pub(super) struct Preview {
    // Upserts can repeat text already displayed by chunks.
    pub(super) messages: HashMap<(String, String), String>,
    children: HashMap<String, String>,
}

impl Client {
    /// V2 child activity is attributed separately. In particular a child going
    /// idle must never finish the root prompt or overwrite its configuration.
    pub(super) fn preview_update<H: Handler>(
        &mut self,
        params: &Value,
        updates: &mut Updates<H>,
    ) -> Result<bool> {
        let session = params["sessionId"].as_str().unwrap_or(&self.session_id);
        let child = !self.session_id.is_empty() && session != self.session_id;
        let update = &params["update"];
        let kind = update["sessionUpdate"].as_str().unwrap_or_default();
        let mut report = |title: String| {
            updates.handler.notice(Notice {
                title,
                description: None,
                severity: Severity::Info,
            })
        };
        if kind == "subagent_update" {
            if let Some(id) = update["sessionId"].as_str() {
                let name = self
                    .preview
                    .children
                    .entry(id.to_owned())
                    .or_insert_with(|| id.to_owned());
                if let Some(title) = update["title"].as_str() {
                    *name = title.to_owned();
                }
                let state = update["state"]["state"].as_str().unwrap_or("updated");
                report(format!("Subagent {name} · {state}"))?;
            }
            return Ok(true);
        }
        if child || matches!(kind, "session_message" | "session_message_chunk") {
            let label = self
                .preview
                .children
                .get(session)
                .map_or(session, String::as_str);
            let text = content_text(&update["content"]);
            if !text.is_empty() || update["title"].is_string() {
                report(format!(
                    "{label} · {}",
                    update["title"].as_str().unwrap_or(&text)
                ))?;
            }
            return Ok(true);
        }
        match kind {
            "state_update" => {
                if self.pending_prompt.is_some() && params["sessionId"] == self.session_id {
                    // An idle snapshot can describe the *previous* turn. Only a
                    // transition out of foreground work completes this prompt.
                    match update["state"].as_str() {
                        Some("idle") if self.turn.active => {
                            self.turn.active = false;
                            self.turn.idle = Some(update.clone());
                        }
                        Some("idle") => {}
                        state => {
                            self.turn.active = matches!(state, Some("running" | "requires_action"));
                            self.turn.idle = None;
                        }
                    }
                }
            }
            "agent_message" | "agent_message_chunk" | "agent_thought" | "agent_thought_chunk" => {
                let Some(id) = update["messageId"].as_str() else {
                    return Ok(false);
                };
                let Some(content) = update.get("content") else {
                    return Ok(true);
                };
                let tag = kind.trim_end_matches("_chunk");
                let old = self
                    .preview
                    .messages
                    .entry((tag.to_owned(), id.to_owned()))
                    .or_default();
                let mut text = content_text(content);
                if kind.ends_with("_chunk") {
                    old.push_str(&text);
                } else {
                    let new = text;
                    text = new.strip_prefix(old.as_str()).unwrap_or(&new).to_owned();
                    *old = new;
                }
                if !text.is_empty() {
                    updates.update(serde_json::from_value(
                        json!({"sessionUpdate":format!("{tag}_chunk"),"content":text}),
                    )?)?;
                }
            }
            "tool_call_content_chunk" => {
                if let Some(id) = update["toolCallId"].as_str() {
                    updates.event(StreamEvent::Tool {
                        call_id: id.into(),
                        title: "Tool call".into(),
                        kind: None,
                        status: None,
                        input: None,
                        output: Some(update["content"].clone()),
                    })?;
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    pub(super) fn preview_permission(&self, value: &mut Value) {
        let mut subject = match value["subject"]["type"].as_str() {
            Some("tool_call") => value["subject"]["toolCall"].clone(),
            Some("command") => json!({"kind":"execute","rawInput":value["subject"]}),
            _ => json!({}),
        };
        if !subject.is_object() {
            subject = json!({});
        }
        let mut title = value["title"]
            .as_str()
            .unwrap_or("Permission required")
            .to_string();
        if let Some(id) = value["sessionId"]
            .as_str()
            .filter(|id| *id != self.session_id)
        {
            let label = self.preview.children.get(id).map_or(id, String::as_str);
            title = format!("Subagent {label} · {title}");
        }
        subject["title"] = title.into();
        if let Some(detail) = value.get("description") {
            subject["description"] = detail.clone();
        }
        value["toolCall"] = subject;
    }
}

fn content_text(value: &Value) -> String {
    match value {
        Value::Array(parts) => parts.iter().map(content_text).collect(),
        _ => value["text"].as_str().unwrap_or_default().to_owned(),
    }
}
