use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::task::JoinHandle;
use tokio::time::timeout;

use super::events::SessionUpdate;
use super::{
    Client, Handler, Notice, ProtocolError, StreamEvent, Updates, Usage, CONTROL_REQUEST_TIMEOUT,
};

/// One JSON-RPC message from the agent.
pub(super) enum Message {
    Request {
        id: Value,
        method: String,
        /// Kept as text, so that request handlers can read fields in their order.
        params: Box<RawValue>,
    },
    Notification {
        method: String,
        params: Value,
    },
    Response(Response),
}

/// An agent message that arrived while no request was in flight.
pub struct Incoming(Message);

pub(super) struct Response {
    /// Only numeric ids are matched, because this client sends numeric ids.
    pub(super) id: Option<u64>,
    pub(super) result: Result<Value, ProtocolError>,
}

impl Message {
    /// Returns `None` for valid JSON that is not a JSON-RPC message.
    fn parse(line: &str) -> Result<Option<Self>> {
        use agent_client_protocol::{RawJsonRpcMessage as Wire, RawJsonRpcResponse as Reply};
        let frame = match serde_json::from_str::<Wire>(line) {
            Ok(raw) => raw,
            Err(error) if error.is_data() => return Ok(None),
            Err(error) => return Err(error).context("ACP adapter returned invalid JSON"),
        };
        Ok(Some(match frame {
            Wire::Request(r) => Self::Request {
                id: serde_json::to_value(r.id)?,
                method: r.method.to_string(),
                params: serde_json::value::to_raw_value(&r.params)?,
            },
            Wire::Notification(n) => Self::Notification {
                method: n.method.to_string(),
                params: n.params.map(|p| p.into_value()).unwrap_or_default(),
            },
            Wire::Response(response) => {
                let (id, result) = match response {
                    Reply::Result { id, result } => (id, Ok(result)),
                    Reply::Error { id, error } => (
                        id,
                        Err(ProtocolError {
                            code: error.code.into(),
                            message: error.message,
                            // pi-acp reports a missing session as Invalid params.
                            // Keep the classification only, not arbitrary debug data.
                            unknown_session: error
                                .data
                                .as_opt_ref()
                                .flatten()
                                .and_then(Value::as_str)
                                .is_some_and(|s| s.starts_with("Unknown sessionId:")),
                        }),
                    ),
                };
                Self::Response(Response {
                    id: serde_json::to_value(id)?.as_u64(),
                    result,
                })
            }
        }))
    }
}

impl Client {
    /// Sends a control request. Permission requests during it are cancelled,
    /// and notices are kept for `take_notices`.
    pub(super) async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let mut notices = Notices::default();
        let mut updates = Updates::new(&mut notices);
        let id = self.send_request(method, params).await?;
        let result = timeout(
            CONTROL_REQUEST_TIMEOUT,
            self.await_response(id, &mut updates),
        )
        .await;
        self.notices.append(&mut notices.0);
        match result {
            Ok(result) => result,
            Err(_) => bail!("ACP {method} did not respond after 30 seconds"),
        }
    }

    /// Waits for the next agent message while no request is in flight.
    /// Cancellation safe: no message is lost when another event wins a `select!`.
    pub async fn next_message(&mut self) -> Result<Incoming> {
        self.read().await.map(Incoming)
    }

    /// Handles a message from `next_message`. No turn is active, so requests
    /// are answered at once and permission requests are cancelled.
    pub async fn handle_idle(&mut self, message: Incoming, handler: impl Handler) -> Result<()> {
        self.dispatch(message.0, &mut Updates::new(handler), true)
            .await
            .map(drop)
    }

    pub(super) async fn send_request(&mut self, method: &str, params: Value) -> Result<u64> {
        let id = self.next_id;
        self.next_id += 1;
        let request = super::sdk::request(id, method, params, self.capabilities.preview)
            .with_context(|| format!("could not encode ACP {method}"))?;
        self.write(&request).await?;
        Ok(id)
    }

    /// Handles agent messages until the response to `id` arrives.
    pub(super) async fn await_response<H: Handler>(
        &mut self,
        id: u64,
        updates: &mut Updates<H>,
    ) -> Result<Value> {
        loop {
            let message = self.read().await?;
            let Some(response) = self.dispatch(message, updates, true).await? else {
                continue;
            };
            if response.id != Some(id) {
                continue;
            }
            return Ok(response.result?);
        }
    }

    /// Stops an unfinished prompt and drains messages until its response arrives.
    pub(super) async fn drain_cancelled<H: Handler>(
        &mut self,
        id: u64,
        updates: &mut Updates<H>,
    ) -> Result<Value> {
        loop {
            if self.capabilities.preview && self.turn.acknowledged {
                if let Some(completed) = self.turn.idle.take() {
                    self.pending_prompt = None;
                    return Ok(completed);
                }
            }
            let message = self.read().await?;
            let Some(response) = self.dispatch(message, updates, true).await? else {
                continue;
            };
            if response.id != Some(id) {
                continue;
            }
            match response.result {
                Ok(_) if self.capabilities.preview => self.turn.acknowledged = true,
                result => {
                    if !self.capabilities.preview
                        && matches!(&result, Ok(_) | Err(ProtocolError { code: -32800, .. }))
                    {
                        self.turn.acknowledged = true;
                    }
                    self.pending_prompt = None;
                    return match result {
                        Err(ProtocolError { code: -32800, .. }) => {
                            Ok(serde_json::json!({"stopReason":"cancelled"}))
                        }
                        other => Ok(other?),
                    };
                }
            }
        }
    }

    /// Answers requests and applies notifications. Returns responses to the caller.
    pub(super) async fn dispatch<H: Handler>(
        &mut self,
        message: Message,
        updates: &mut Updates<H>,
        cancelled: bool,
    ) -> Result<Option<Response>> {
        match message {
            Message::Request { id, method, params } => {
                let params = if self.capabilities.preview && method == "session/request_permission"
                {
                    let mut value = serde_json::from_str(params.get())?;
                    self.preview_permission(&mut value);
                    serde_json::value::to_raw_value(&value)?
                } else {
                    params
                };
                self.handle_request(id, &method, &params, updates, cancelled)
                    .await?;
            }
            Message::Notification { method, mut params } if method == "session/update" => {
                if params["sessionId"]
                    .as_str()
                    .is_none_or(|id| id == self.session_id)
                {
                    if let Some(update) = params.get_mut("update") {
                        if matches!(
                            update["sessionUpdate"].as_str(),
                            Some(
                                "agent_message"
                                    | "agent_message_chunk"
                                    | "tool_call_content_chunk"
                                    | "tool_call"
                                    | "tool_call_update"
                            )
                        ) {
                            for field in ["content", "rawOutput"] {
                                if let Some(value) = update.get_mut(field) {
                                    updates.images(value, !cancelled)?;
                                }
                            }
                        }
                    }
                }
                if self.capabilities.preview && self.preview_update(&params, updates)? {
                    return Ok(None);
                }
                if !self.session_id.is_empty()
                    && params["sessionId"]
                        .as_str()
                        .is_some_and(|id| id != self.session_id)
                {
                    return Ok(None);
                }
                let update = &params["update"];
                if self.pending_prompt.is_some() {
                    if let Some(error) = self
                        .turn
                        .monitor
                        .as_ref()
                        .and_then(|m| m.update_error(update))
                    {
                        // Drain the final prompt response before accepting another turn.
                        self.turn.provider_error = Some(error);
                        return Ok(None);
                    }
                }
                if update["sessionUpdate"] == "session_info_update" {
                    if let Some(name) = update["title"].as_str().filter(|s| !s.trim().is_empty()) {
                        self.title = Some(name.to_string());
                    }
                }
                // A malformed update is skipped so that it cannot stop the turn.
                let Some(Ok(update)) = params.get("update").map(SessionUpdate::deserialize) else {
                    return Ok(None);
                };
                match update {
                    SessionUpdate::UsageUpdate(usage) => self.context_usage = Some(usage),
                    SessionUpdate::ConfigOptionUpdate { config_options } => {
                        self.set_config_options(&config_options);
                    }
                    SessionUpdate::CompactionUpdate(update) => {
                        if let Some(end) = self.compactions.apply(update) {
                            updates.event(StreamEvent::Compaction(end))?;
                        }
                    }
                    update => updates.update(update)?,
                }
            }
            Message::Notification { .. } => {}
            Message::Response(response) => {
                if let Some(Ok(usage)) = response
                    .result
                    .as_ref()
                    .ok()
                    .and_then(|result| result.get("usage"))
                    .map(Usage::deserialize)
                {
                    self.usage = Some(usage);
                }
                return Ok(Some(response));
            }
        }
        Ok(None)
    }

    pub(super) async fn read(&mut self) -> Result<Message> {
        loop {
            let Some(line) = self.output.next_line().await? else {
                let status = self.child.wait().await?;
                bail!("ACP adapter stopped unexpectedly with {status}");
            };
            if let Some(message) = Message::parse(&line)? {
                return Ok(message);
            }
        }
    }

    pub(super) async fn write(&mut self, value: &impl serde::Serialize) -> Result<()> {
        self.input
            .write_all(serde_json::to_string(value)?.as_bytes())
            .await?;
        self.input.write_all(b"\n").await?;
        self.input.flush().await?;
        Ok(())
    }

    pub(super) fn terminate_process_group(&self, signal: libc::c_int) {
        if let Some(pid) = self.child.id() {
            // The adapter is the leader of its own process group.
            unsafe {
                libc::kill(-(pid as libc::pid_t), signal);
            }
        }
    }
}

/// Keeps notices and ignores other events.
#[derive(Default)]
struct Notices(Vec<Notice>);

impl Handler for Notices {
    fn event(&mut self, _: StreamEvent) -> Result<()> {
        Ok(())
    }

    fn notice(&mut self, notice: Notice) -> Result<()> {
        self.0.push(notice);
        Ok(())
    }
}

pub(super) fn capture_stderr(
    stderr: tokio::process::ChildStderr,
    diagnostics: Arc<Mutex<VecDeque<String>>>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if let Ok(mut buffer) = diagnostics.lock() {
                if buffer.len() == 50 {
                    buffer.pop_front();
                }
                buffer.push_back(line);
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguishes_missing_native_sessions_from_other_resume_failures() {
        use crate::acp::{error::resume_error, MissingSession};
        for (code, message, data, missing) in [
            (-32602, "Invalid params", "Unknown sessionId: 123", true),
            (-32002, "Resource not found", "", true),
            (-32603, "No rollout found for thread", "", true),
            (-32602, "Invalid params", "invalid cwd", false),
            (-32000, "Authentication required", "", false),
            (-32603, "Session busy", "", false),
            (-32603, "Could not resume: token expired", "", false),
        ] {
            let wire = serde_json::json!({"jsonrpc":"2.0","id":2,"error":{ "code":code, "message":message,"data":data}});
            let Some(Message::Response(response)) = Message::parse(&wire.to_string()).unwrap()
            else {
                panic!()
            };
            let error = resume_error(response.result.unwrap_err().into());
            assert_eq!(error.is::<MissingSession>(), missing, "{message}");
        }
    }

    #[test]
    fn classifies_messages_and_skips_non_rpc_json() {
        assert!(matches!(
            Message::parse(r#"{"jsonrpc":"2.0","id":"a","method":"m"}"#).unwrap(),
            Some(Message::Request { id, .. }) if id == "a"
        ));
        assert!(matches!(
            Message::parse(r#"{"jsonrpc":"2.0","method":"session/update","params":{}}"#).unwrap(),
            Some(Message::Notification { .. })
        ));
        assert!(matches!(
            Message::parse(r#"{"jsonrpc":"2.0","id":3,"error":{"code":-32603,"message":"boom"}}"#).unwrap(),
            Some(Message::Response(Response { id: Some(3), result: Err(error) }))
                if error.code == -32603 && error.message == "boom"
        ));
        assert!(Message::parse("[1, 2]").unwrap().is_none());
        assert!(Message::parse("{").is_err());
    }
}
