//! Display, log and handle input during a single prompt.
use crate::terminal::interactive;
use std::collections::VecDeque;
use std::path::Path;
use std::time::Duration;

use anyhow::Result;
use inquire::InquireError;

use super::input::{ChatInput, TurnInput, TurnKey};
use super::output::{print_colored, TurnDisplay, LIGHT_GRAY};
use super::{attachments, commands::Command, elicitation, permissions};
use crate::acp::{
    Client, Elicitation, ElicitationAnswer, Handler, Notice, PermissionRequest, PromptTimeout,
    StreamEvent, TurnOutcome,
};
use crate::config::AgentConfig;
use crate::session::{Role, SessionEntry, SessionLog};
use crate::terminal::status::{ProgramStatus, Status};

/// Sends one prompt. Returns an error only when chat must stop.
pub(super) async fn run(
    client: &mut Client,
    log: &mut SessionLog,
    blocks: Vec<serde_json::Value>,
    config: &AgentConfig,
    input: &mut ChatInput,
    followups: &mut VecDeque<String>,
    root: &Path,
) -> Result<TurnOutcome> {
    let mut display = TurnDisplay::new();
    let turn_input = TurnInput::new(input, &mut display)?;
    input.status.set(Status::Working);
    crate::terminal::graphics::attachments(&blocks);
    display.start_waiting();
    let attachments = client.attachments();
    let answer = client
        .prompt_blocks(
            blocks,
            Turn {
                log: &mut *log,
                status: &mut input.status,
                display: &mut display,
                input: Some(&turn_input),
                followups,
                root,
                attachments,
            },
            Some(Duration::from_secs(config.idle_timeout.get())),
        )
        .await;
    drop(turn_input);
    // Pending work must not run automatically after cancellation or failure.
    if answer.is_err() && !followups.is_empty() {
        input.restore(&followups.drain(..).collect::<Vec<_>>().join("\n"))?;
    }
    let interrupted = answer
        .as_ref()
        .err()
        .and_then(|e| e.downcast_ref::<InquireError>())
        .is_some_and(|e| matches!(e, InquireError::OperationInterrupted));
    let answer = if interrupted {
        let cancelled = client
            .cancel_prompt(Turn {
                log: &mut *log,
                status: &mut input.status,
                display: &mut display,
                input: None,
                followups,
                root,
                attachments,
            })
            .await;
        match cancelled {
            Ok(TurnOutcome::Cancelled) => {
                display.finish();
                log.append(&SessionEntry::Error {
                    message: "Turn cancelled.".into(),
                    detail: "Cancelled by user".into(),
                    diagnostics: Vec::new(),
                })?;
                log.end_turn(client.prompt_accepted())?;
                print_colored(interactive(), LIGHT_GRAY, "Turn cancelled.\n");
                input.status.set(Status::Idle);
                return Ok(TurnOutcome::Cancelled);
            }
            Ok(TurnOutcome::Finished) => {
                display.finish();
                print_colored(
                    interactive(),
                    LIGHT_GRAY,
                    "Turn finished before cancellation.\n",
                );
                log.end_turn(client.prompt_accepted())?;
                input.status.set(Status::Done);
                return Ok(TurnOutcome::Finished);
            }
            Err(error) => Err(error),
        }
    } else {
        answer
    };
    display.finish();
    let error = match answer {
        Err(error) => error,
        Ok(text) => {
            crate::terminal::graphics::generated(&text);
            input.set_answer(text);
            log.end_turn(client.prompt_accepted())?;
            if followups.is_empty() {
                input.status.set(Status::Done);
            }
            return Ok(TurnOutcome::Finished);
        }
    };
    input.status.set(if crate::acp::is_cancelled(&error) {
        Status::Idle
    } else {
        Status::Error
    });
    let friendly = client.friendly_error(&error);
    log.append(&SessionEntry::Error {
        message: friendly.clone(),
        detail: format!("{error:#}"),
        diagnostics: client.diagnostics(),
    })?;
    log.end_turn(client.prompt_accepted())?;
    if !interactive() {
        client.close().await;
        return if error.is::<crate::acp::Stopped>() {
            Err(error)
        } else {
            Err(error.context(friendly))
        };
    }
    if let Some(timeout) = error.downcast_ref::<PromptTimeout>() {
        print_colored(interactive(), "31", &format!("✗ {timeout}.\n"));
        if timeout.connection_ready() {
            return Ok(TurnOutcome::Finished);
        }
    } else if error.is::<crate::acp::ProtocolError>() || error.is::<crate::acp::Stopped>() {
        print_colored(interactive(), "31", &format!("✗ {friendly}\n"));
        return Ok(TurnOutcome::Finished);
    }
    client.close().await;
    Err(error)
}

/// Logs and shows the events of one turn.
struct Turn<'a> {
    log: &'a mut SessionLog,
    status: &'a mut ProgramStatus,
    display: &'a mut TurnDisplay,
    /// Paused while the user answers a permission request or a form.
    input: Option<&'a TurnInput>,
    followups: &'a mut VecDeque<String>,
    root: &'a Path,
    attachments: (bool, bool),
}

impl Handler for Turn<'_> {
    async fn turn_input(&mut self) -> Result<Option<String>> {
        let Some(input) = self.input else {
            return std::future::pending().await;
        };
        loop {
            match input.next().await? {
                TurnKey::Cancel => return Ok(None),
                TurnKey::Steer(text) if Command::parse(text.trim()) == Some(Command::Harness) => {
                    input.accepted(&text)?;
                    self.display.notice(&Notice {
                        title: "Finish or cancel the current turn before switching harnesses."
                            .into(),
                        description: None,
                        severity: crate::acp::Severity::Warning,
                    })?;
                }
                TurnKey::Steer(text) => return Ok(Some(text)),
            }
        }
    }

    fn prepare_steer(&self, text: &str) -> Result<Vec<serde_json::Value>> {
        attachments::prepare(self.root, text, self.attachments.0, self.attachments.1)
    }

    fn steered(&mut self, text: &str, queued: bool) -> Result<()> {
        if queued {
            self.followups.push_back(text.to_owned());
        } else {
            self.log.message(Role::User, text)?;
        }
        if let Some(input) = self.input {
            input.accepted(text)?;
        }
        self.display.notice(&Notice {
            severity: crate::acp::Severity::Info,
            description: None,
            title: if queued {
                "Queued for the next turn."
            } else {
                "Instruction delivered."
            }
            .into(),
        })
    }

    fn event(&mut self, event: StreamEvent) -> Result<()> {
        self.log.stream(&event)?;
        self.display.handle(event)
    }

    fn image(&mut self, data: &str) -> Result<()> {
        self.display.view.lock().expect("turn view lock").hide()?;
        self.display.pause()?;
        crate::terminal::graphics::encoded(data);
        self.display.view.lock().expect("turn view lock").redraw()?;
        Ok(())
    }

    fn notice(&mut self, notice: Notice) -> Result<()> {
        self.display.notice(&notice)
    }

    fn permission(&mut self, request: &PermissionRequest) -> Result<Option<String>> {
        self.log
            .stream(&StreamEvent::PermissionRequest(request.clone()))?;
        if let Some(input) = self.input {
            input.pause()?;
        }
        let selected = self.display.permission(request, |title, options, details| {
            self.status.set(Status::Permission);
            let answer = permissions::select(title, options, details);
            self.status.set(Status::Working);
            answer
        });
        if let Some(input) = self.input {
            input.resume()?;
        }
        selected
    }

    fn elicitation(&mut self, request: &Elicitation) -> Result<ElicitationAnswer> {
        if let Some(input) = self.input {
            input.pause()?;
        }
        self.display.pause()?;
        self.status.set(Status::Question);
        let answer = elicitation::ask(request);
        self.status.set(Status::Working);
        if let Some(input) = self.input {
            input.resume()?;
        }
        answer
    }
}
