use crate::terminal::interactive;
use anyhow::{bail, Context, Result};
use chrono::Local;
use inquire::{InquireError, Select};
use std::io::{self, Write};
use std::path::Path;

use super::output::{compact_line, display_width, print_colored, render_history, LIGHT_GRAY};
use super::{
    attachments, chat_header, commands::Command, handoff, input::ChatInput,
    models::current_settings, skill_changes, start_client, ChatState,
};
use crate::acp::Client;
use crate::config::{paths, AgentConfig};
use crate::session::{Continuation, Conversation, SessionLog, SessionSummary};
use crate::{harness, runtime};

/// Keep the original connection alive until the replacement is fully ready.
pub(super) async fn switch(
    command: Command,
    arg: &str,
    client: &mut Client,
    root: &Path,
    config: &mut AgentConfig,
    state: &mut ChatState,
    input: &ChatInput,
) -> Result<()> {
    let directory = paths(root).sessions;
    let mut next = AgentConfig::load(root)?;
    let mut replacement = None;
    let mut replay = false;
    match command {
        Command::Sessions => {
            let mut sessions = SessionLog::list(&directory)?;
            sessions.retain(|item| item.matches(arg));
            if !interactive() {
                print_sessions(sessions);
                return Ok(());
            }
            let Some(session) = select_session(sessions)? else {
                return Ok(());
            };
            if session.id == state.conversation.id {
                print_colored(interactive(), LIGHT_GRAY, "Already in this session.\n");
                return Ok(());
            }
            if !session.harness.is_empty() {
                next.select_harness(&session.harness);
            }
            replacement = Some(Conversation::open(&directory, session.id)?);
            replay = true;
        }
        Command::Harness => {
            let mut args = arg.split_whitespace();
            let arg = args.next().unwrap_or_default();
            let fresh = match (args.next(), args.next()) {
                (None, None) => false,
                (Some("--fresh"), None) => true,
                _ => bail!("usage: /harness <id> [--fresh]"),
            };
            let selected = if arg.is_empty() {
                anyhow::ensure!(interactive(), "use /harness <id> in a pipe");
                let installed = harness::installed();
                let choices: Vec<_> = installed.iter().map(|h| h.display_name()).collect();
                let cursor = installed
                    .iter()
                    .position(|h| h.id() == config.harness)
                    .unwrap_or_default();
                let name = match crate::prompts::select(
                    Select::new("Harness", choices).with_starting_cursor(cursor),
                ) {
                    Ok(name) => name,
                    Err(InquireError::OperationCanceled | InquireError::OperationInterrupted) => {
                        return Ok(())
                    }
                    Err(e) => return Err(e.into()),
                };
                installed
                    .iter()
                    .find(|h| h.display_name() == name)
                    .context("harness unavailable")?
                    .id()
            } else {
                harness::get(arg)?.id()
            };
            if fresh {
                replacement = Some(Conversation::new());
            } else if selected == config.harness {
                return Ok(());
            }
            next.select_harness(selected);
        }
        Command::New => {
            replacement = Some(Conversation::new());
            next.select_harness(&config.harness);
            let settings = current_settings(client);
            next.model = settings.model;
            next.thinking = settings.thinking;
            next.model_config = settings.model_config;
        }
        _ => unreachable!(),
    }
    let target = harness::get(&next.harness)?;
    if interactive() && command == Command::Harness {
        runtime::ensure_authentication(target).await?;
    }
    runtime::adapters::ensure(root, target).await?;
    let conversation = replacement.as_ref().unwrap_or(&state.conversation);
    let history = if replay {
        SessionLog::messages(&directory, &conversation.id)?
    } else {
        Vec::new()
    };
    let (fresh, pending) = connect(root, &next, conversation, false).await?;
    let header = chat_header(&next, &fresh);
    // Persist the selection even if chat exits before the next prompt.
    // An empty segment cannot advance the target's confirmed history.
    let continuing = replacement.is_none();
    let mut selected_log = None;
    if continuing && state.conversation.has_log() {
        let mut segment = state.conversation.create_log(
            &directory,
            &next,
            fresh.session_id(),
            fresh.instruction_hash.as_deref(),
        )?;
        if let Err(error) = segment.record_settings(&current_settings(&fresh)) {
            segment.discard_new_segment()?;
            return Err(error);
        }
        selected_log = Some(segment);
    }
    if command == Command::Harness {
        let saved = crate::config::update(root, |value| {
            let mut latest: AgentConfig = serde_json::from_value(value.clone())?;
            latest.select_harness(&next.harness);
            let saved = serde_json::to_value(latest)?;
            for key in [
                "harness",
                "model",
                "thinking",
                "model_config",
                "harness_settings",
            ] {
                if let Some(field) = saved.get(key) {
                    value[key] = field.clone();
                } else if let Some(object) = value.as_object_mut() {
                    object.remove(key);
                }
            }
            Ok(())
        });
        if let Err(error) = saved {
            if let Some(segment) = selected_log {
                segment.discard_new_segment()?;
            }
            return Err(error);
        }
    }
    if let Some(conversation) = replacement {
        state.skills = skill_changes::Tracker::start(&paths(root).skills);
        state.conversation = conversation;
    }
    state.pending = pending;
    state.log = selected_log;
    state.recover = false;
    client.close().await;
    *client = fresh;
    *config = next;
    io::stdout().flush()?;
    let message = if replay {
        "Session resumed".to_owned()
    } else if continuing {
        format!(
            "Switched to {} · conversation preserved",
            target.display_name()
        )
    } else {
        "New session started".to_owned()
    };
    let prefix = if interactive() { "\n\n" } else { "" };
    print_colored(interactive(), LIGHT_GRAY, &format!("{prefix}{message}\n"));
    if interactive() {
        eprint!("{}", header.render(true));
    }
    announce(state, config);
    if !continuing {
        input.restore_answer(&history);
    }
    render_history(history)?;
    Ok(())
}

pub(super) fn lookup(directory: &Path, requested: &str) -> Result<SessionSummary> {
    if let Some(item) = SessionLog::find(directory, requested)? {
        return Ok(item);
    }
    let query = requested.to_lowercase();
    let mut matches = SessionLog::list(directory)?.into_iter().filter(|s| {
        s.title
            .as_ref()
            .is_some_and(|name| name.to_lowercase() == query)
    });
    let found = matches
        .next()
        .with_context(|| format!("session {requested:?} was not found"))?;
    anyhow::ensure!(
        matches.next().is_none(),
        "several sessions have this name, specify the session ID"
    );
    Ok(found)
}

pub(super) fn save_generated_title(directory: &Path, client: &mut Client, id: &str) -> Result<()> {
    if let Some(title) = client.take_title() {
        SessionLog::suggest_title(directory, id, &title)?;
    }
    Ok(())
}

pub(super) async fn connect(
    root: &Path,
    config: &AgentConfig,
    conversation: &Conversation,
    fresh: bool,
) -> Result<(Client, Option<Continuation>)> {
    let directory = paths(root).sessions;
    let mut plan = conversation.plan(&directory, &config.harness, fresh)?;
    let instructions = super::load_instructions(root)?;
    if plan.native.is_some()
        && harness::get(&config.harness)?.retains_instructions_on_resume()
        && plan.instruction_hash.as_ref() != Some(&instructions.hash)
    {
        plan = conversation.plan(&directory, &config.harness, true)?;
        print_colored(
            interactive(),
            "33",
            "Refreshing instructions and memory from disk. Restoring from local history.\n",
        );
    }
    let client = match start_client(
        root,
        config,
        plan.native.as_deref(),
        &instructions,
        plan.settings.as_ref(),
    )
    .await
    {
        Ok(client) => client,
        Err(error) if plan.native.is_some() && error.is::<crate::acp::MissingSession>() => {
            plan = conversation.plan(&directory, &config.harness, true)?;
            print_colored(
                interactive(),
                "33",
                "Native session unavailable. Restoring from local history.\n",
            );
            start_client(root, config, None, &instructions, plan.settings.as_ref()).await?
        }
        Err(error) => return Err(error),
    };
    if plan.stale {
        print_colored(
            interactive(),
            "33",
            "Previous context is stale or unconfirmed. Using a fresh native session.\n",
        );
    }
    Ok((client, (plan.turns > 0).then_some(plan)))
}

pub(super) fn announce(state: &ChatState, config: &AgentConfig) {
    if let Some(plan) = &state.pending {
        let mode = if plan.native.is_some() {
            "missed"
        } else {
            "prior"
        };
        let turns = plan.turns;
        let noun = if turns == 1 { "turn" } else { "turns" };
        let message = format!(
            "{} will receive history from {turns} {mode} {noun} with your next message. Use /new to start empty.\n",
            config.harness
        );
        print_colored(interactive(), LIGHT_GRAY, &message);
    }
}

/// Keep commands and attachments separate from the historical quotation.
/// The only outbound request is the user's actual prompt.
pub(super) async fn prepare(
    root: &Path,
    config: &AgentConfig,
    client: &mut Client,
    state: &mut ChatState,
    prompt: &str,
) -> Result<(Vec<serde_json::Value>, Option<(usize, usize)>)> {
    let (image, embedded) = client.attachments();
    let mut blocks = attachments::prepare(root, prompt, image, embedded)?;
    // Native slash commands must remain at the start of a prompt. Let the
    // adapter handle them as usual and keep the transfer for the next message.
    if let Some(command) = prompt
        .split_whitespace()
        .next()
        .and_then(|w| w.strip_prefix('/'))
    {
        if !command.contains('/') {
            state.skills.defer();
            return Ok((blocks, None));
        }
    }
    let notice = state.skills.prepare(&paths(root).skills);
    if let Some(note) = &notice {
        blocks.insert(0, note.clone());
    }
    if state.pending.is_none() {
        return Ok((blocks, None));
    }
    let limit = handoff::budget(client.context_usage(), &blocks);
    if state.recover || (limit < 1024 && state.pending.as_ref().is_some_and(|p| p.native.is_some()))
    {
        let (fresh, pending) = connect(root, config, &state.conversation, true).await?;
        let (image, embedded) = fresh.attachments();
        blocks = attachments::prepare(root, prompt, image, embedded)?;
        if let Some(note) = notice {
            blocks.insert(0, note);
        }
        client.close().await;
        *client = fresh;
        state.pending = pending;
        state.log = None;
        state.recover = false;
        print_colored(
            interactive(),
            "33",
            "Restoring conversation in a fresh native session.\n",
        );
    }
    let Some(plan) = &state.pending else {
        return Ok((blocks, None));
    };
    let (history, partial) =
        handoff::render(plan, handoff::budget(client.context_usage(), &blocks))?;
    let bytes = history.len();
    let label = if partial {
        "partial history"
    } else {
        "history"
    };
    print_colored(
        interactive(),
        LIGHT_GRAY,
        &format!("Sending {label} to {} ({bytes} bytes).\n", config.harness),
    );
    blocks.insert(0, serde_json::json!({"type":"text","text":history}));
    Ok((blocks, Some((plan.turns, bytes))))
}

struct SessionChoice(SessionSummary);

impl std::fmt::Display for SessionChoice {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let date = self
            .0
            .last_message_at
            .map(|date| {
                date.with_timezone(&Local)
                    .format("%Y-%m-%d %H:%M")
                    .to_string()
            })
            .unwrap_or_else(|| "Unknown date".into());
        write!(
            formatter,
            "{date}  {}  {}{}",
            compact_line(&self.0.harness, 16),
            self.0
                .title
                .as_deref()
                .map(|title| format!("{} · ", compact_line(title, 48)))
                .unwrap_or_default(),
            compact_line(
                &crate::markdown::preview(&self.0.last_message),
                display_width().saturating_sub(18).max(10)
            )
        )
    }
}

fn print_sessions(sessions: Vec<SessionSummary>) {
    for session in sessions {
        let choice = SessionChoice(session);
        eprintln!("{}  {choice}", crate::markdown::sanitize(&choice.0.id));
    }
}

pub(super) fn select_session(sessions: Vec<SessionSummary>) -> Result<Option<SessionSummary>> {
    if sessions.is_empty() {
        bail!("no previous session is available");
    }
    if !interactive() {
        print_sessions(sessions);
        bail!("the session picker needs a terminal; use `chat -r <session-id>` for a specific session");
    }
    match crate::prompts::select(
        Select::new(
            "Resume session",
            sessions.into_iter().map(SessionChoice).collect(),
        )
        .with_page_size(8),
    ) {
        Ok(choice) => Ok(Some(choice.0)),
        Err(InquireError::OperationCanceled | InquireError::OperationInterrupted) => Ok(None),
        Err(error) => Err(error.into()),
    }
}
