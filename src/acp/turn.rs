//! Foreground prompt lifecycle. An ACP v1 response ends a turn. In v2 it
//! only acknowledges insertion, so keep reading until the session goes idle.
use super::{Client, Handler, PromptTimeout, ProtocolError, Updates};
use agent_client_protocol::{v1::schema as v1, v2::schema as v2};
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::collections::VecDeque;
use tokio::time::{timeout_at, Duration, Instant};

pub enum TurnOutcome {
    Finished,
    Cancelled,
}

fn unconfirmed(error: Option<ProtocolError>) -> super::Notice {
    super::Notice {
        title: "Steering was not confirmed. Check the restored draft before resending.".into(),
        description: error.map(|e| e.to_string()),
        severity: super::Severity::Warning,
    }
}

#[derive(Debug)]
pub enum Stopped {
    Cancelled,
    Failed(String),
}

pub fn is_cancelled(error: &anyhow::Error) -> bool {
    matches!(error.downcast_ref::<Stopped>(), Some(Stopped::Cancelled))
        || error
            .downcast_ref::<ProtocolError>()
            .is_some_and(|e| e.code == -32800)
}

impl std::fmt::Display for Stopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Cancelled => "Turn cancelled.",
            Self::Failed(message) => message,
        })
    }
}
impl std::error::Error for Stopped {}

pub(super) fn check_stop(result: &Value) -> Result<()> {
    use v1::StopReason;
    let reason = match serde_json::from_value::<StopReason>(result["stopReason"].clone()) {
        Ok(StopReason::EndTurn) => return Ok(()),
        Ok(StopReason::MaxTokens) => "Response truncated at the token limit.".into(),
        Ok(StopReason::MaxTurnRequests) => "Turn stopped at the model request limit.".into(),
        Ok(StopReason::Refusal) => "The agent refused to continue.".into(),
        Ok(StopReason::Cancelled) => return Err(Stopped::Cancelled.into()),
        _ if result["stopReason"] == "error" => format!(
            "The agent stopped: {}",
            result["error"]["message"]
                .as_str()
                .unwrap_or("unknown error")
        ),
        _ => format!(
            "Missing or unsupported ACP stop reason: {}",
            result["stopReason"]
        ),
    };
    Err(Stopped::Failed(crate::markdown::sanitize(&reason)).into())
}

#[derive(Default)]
pub(super) struct Foreground {
    pub active: bool,
    pub idle: Option<Value>,
    pub monitor: Option<Box<dyn crate::harness::ProviderMonitor>>,
    pub provider_error: Option<String>,
    pub acknowledged: bool,
    steer: Option<(u64, String)>,
    waiting: VecDeque<String>,
}

impl Foreground {
    pub(super) fn new(monitor: Option<Box<dyn crate::harness::ProviderMonitor>>) -> Self {
        Self {
            monitor,
            ..Default::default()
        }
    }
}

impl Client {
    pub(super) async fn run_prompt<H: Handler>(
        &mut self,
        id: u64,
        updates: &mut Updates<H>,
        limit: Option<Duration>,
        mut approvals: Option<crate::mcp::approval::Listener>,
    ) -> Result<Value> {
        let mut deadline = limit.map(|limit| Instant::now() + limit);
        let mut steer_deadline = None;
        // Keep the polling deadline across keystrokes and incoming ACP events.
        let mut check = tokio::time::interval(Duration::from_millis(150));
        check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let finished = self.turn.acknowledged && self.turn.idle.is_some();
            if self.turn.idle.is_some() {
                approvals.take();
            } else if self.turn.active && approvals.is_none() {
                // V2 steering can start new work before its acknowledgement.
                approvals = self.approvals.as_ref().map(|a| a.listen()).transpose()?;
            }
            // An idle agent can still owe a steering acknowledgement.
            // New activity ends this final wait and restores normal inactivity timing.
            if finished && self.turn.steer.is_some() {
                steer_deadline.get_or_insert_with(|| Instant::now() + super::CANCEL_DRAIN_TIMEOUT);
            } else {
                steer_deadline = None;
            }
            if self.turn.steer.is_none() {
                while let Some(text) = self.turn.waiting.pop_front() {
                    if self.turn.idle.is_some() || !self.capabilities.steering {
                        updates.handler.steered(&text, true)?;
                        continue;
                    }
                    let blocks = match updates.handler.prepare_steer(&text) {
                        Ok(blocks) => blocks,
                        Err(error) => {
                            updates.handler.notice(super::Notice {
                                title: error.to_string(),
                                description: None,
                                severity: super::Severity::Warning,
                            })?;
                            continue;
                        }
                    };
                    let mut params = json!({"sessionId":self.session_id});
                    params["prompt"] = Value::Array(blocks);
                    let method = if self.capabilities.preview {
                        "session/prompt"
                    } else {
                        params["_meta"] = json!({"steering":{"idleBehavior":"promptRequired"}});
                        "_session/steering"
                    };
                    let steer_id = self.send_request(method, params).await?;
                    self.turn.steer = Some((steer_id, text));
                    break;
                }
                if finished {
                    self.pending_prompt = None;
                    return Ok(self.turn.idle.take().expect("finished prompt"));
                }
            }

            // Only complete wire messages reset inactivity. Typing a draft does
            // not extend a stalled turn, and a human answering a form is untimed.
            let message = tokio::select! {
                stream = crate::mcp::approval::Listener::accept(approvals.as_ref()) => {
                    self.approve_builtin(stream?, updates).await?;
                    deadline = limit.map(|limit| Instant::now() + limit);
                    continue;
                }
                line = async {
                    match steer_deadline.or(deadline) {
                        Some(at) => timeout_at(at, self.read()).await,
                        None => Ok(self.read().await),
                    }
                } => match line {
                    Ok(line) => line?,
                    Err(_) if steer_deadline.is_some() => {
                        updates.handler.notice(unconfirmed(None))?;
                        self.pending_prompt = None;
                        return Ok(self.turn.idle.take().expect("finished prompt"));
                    }
                    Err(_) => {
                        self.cancel_pending_prompt(updates).await
                            .context(PromptTimeout { connection_ready: false })?;
                        return Err(PromptTimeout { connection_ready: true }.into());
                    }
                },
                _ = check.tick(), if self.turn.monitor.is_some() => {
                    let Some(error) = self.turn.monitor.as_mut().and_then(|m| m.read_error()) else {
                        continue;
                    };
                    if error.permanent {
                        self.cancel_pending_prompt(updates).await
                            .with_context(|| error.message.clone())?;
                        return Err(Stopped::Failed(error.message).into());
                    }
                    updates.handler.notice(super::Notice {
                        title: error.message,
                        description: Some(format!("{} is retrying.", self.harness.display_name())),
                        severity: super::Severity::Warning,
                    })?;
                    continue;
                }
                input = updates.handler.turn_input() => {
                    match input? {
                        Some(text) => self.turn.waiting.push_back(text),
                        None => return Err(inquire::InquireError::OperationInterrupted.into()),
                    }
                    continue;
                }
            };
            let response = self
                .dispatch(message, updates, self.turn.idle.is_some())
                .await?;
            deadline = limit.map(|limit| Instant::now() + limit);
            let Some(response) = response else {
                continue;
            };
            if response.id == Some(id) {
                let result = match response.result {
                    Ok(value) => value,
                    Err(error) => {
                        if !self.capabilities.preview && error.code == -32800 {
                            self.turn.acknowledged = true;
                        }
                        self.pending_prompt = None;
                        return Err(error.into());
                    }
                };
                if self.capabilities.preview {
                    serde_json::from_value::<v2::PromptResponse>(result)
                        .context("invalid ACP v2 prompt acknowledgement")?;
                    self.turn.acknowledged = true;
                } else {
                    self.turn.idle = Some(result);
                    self.turn.acknowledged = true;
                }
            } else if self
                .turn
                .steer
                .as_ref()
                .is_some_and(|(expected, _)| Some(*expected) == response.id)
            {
                let (_, text) = self.turn.steer.take().unwrap();
                let queued = match response.result {
                    Ok(value) if self.capabilities.preview => {
                        serde_json::from_value::<v2::PromptResponse>(value)
                            .context("invalid ACP v2 steering acknowledgement")?;
                        // The final idle update may precede this acknowledgement.
                        false
                    }
                    Ok(value) if value["outcome"] == "injected" => false,
                    Ok(value) if value["outcome"] == "promptRequired" => true,
                    Err(ProtocolError { code: -32601, .. }) => {
                        self.capabilities.steering = false;
                        true
                    }
                    // A failed or ambiguous acknowledgement must never cause an
                    // automatic retry. Leave the submitted line in the draft.
                    result => {
                        updates.handler.notice(unconfirmed(result.err()))?;
                        self.turn.waiting.clear();
                        self.capabilities.steering = false;
                        continue;
                    }
                };
                updates.handler.steered(&text, queued)?;
            }
        }
    }
}
