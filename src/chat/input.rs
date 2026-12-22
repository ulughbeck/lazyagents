use std::borrow::Cow;
use std::collections::VecDeque;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use indicatif::ProgressBar;
use tokio::signal::unix::{signal, Signal, SignalKind};
use tokio::sync::oneshot;

use super::editor::{Action, Editor};
use super::layout::Display;
use super::output::{print_line, Line, TurnDisplay};
use crate::prompts::CancellationInput;

/// How often the editor checks for agent updates while it waits for a key.
const LIVE_INTERVAL: Duration = Duration::from_millis(100);

pub const DARK_GRAY: &str = "38;5;242";

pub struct ChatHeader {
    name: String,
    harness: String,
    model: String,
    thinking: String,
    name_color: crate::config::AgentColor,
}

impl ChatHeader {
    pub fn new(
        name: &str,
        name_color: crate::config::AgentColor,
        harness: &str,
        model: &str,
        thinking: &str,
    ) -> Self {
        Self {
            name: crate::markdown::sanitize(name),
            harness: crate::markdown::sanitize(harness),
            model: crate::markdown::sanitize(&model.to_lowercase()),
            thinking: crate::markdown::sanitize(thinking),
            name_color,
        }
    }

    pub fn render(&self, colored: bool) -> String {
        let paint = |color: &str, text: &str| {
            if colored {
                format!("\x1b[{}m{text}\x1b[0m", crate::terminal::color(color))
            } else {
                text.to_owned()
            }
        };
        let rule = paint(DARK_GRAY, "───");
        let mut text = format!(
            "{rule}\n{}\n{rule}\n",
            paint(self.name_color.ansi(), &self.name)
        );
        text.push_str(&paint("38;5;250", "harness: "));
        text.push_str(&paint("93", &self.harness));
        text.push('\n');
        text.push_str(&paint("38;5;250", "model: "));
        text.push_str(&paint("93", &self.model));
        text.push_str(&paint("35", &format!(" ({})", self.thinking)));
        text.push_str(&format!("\n{rule}\n\n"));
        text
    }
}

#[derive(Clone)]
struct DraftWriter(mpsc::Sender<DraftUpdate>);

enum DraftUpdate {
    Changed(String),
    Flush(String, mpsc::Sender<Result<()>>),
}

impl DraftWriter {
    fn new(root: PathBuf) -> Self {
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let mut pending = None;
            let mut saved = crate::config::AgentConfig::load(&root)
                .map(|config| config.draft)
                .unwrap_or_default();
            loop {
                match receiver.recv_timeout(Duration::from_millis(400)) {
                    Ok(DraftUpdate::Changed(text)) => {
                        if text.is_empty() && saved != text {
                            if crate::config::save_draft(&root, &text).is_ok() {
                                saved = text;
                                pending = None;
                            } else {
                                pending = Some(text);
                            }
                        } else {
                            pending = Some(text);
                        }
                    }
                    Ok(DraftUpdate::Flush(text, reply)) => {
                        pending = None;
                        let result = crate::config::save_draft(&root, &text);
                        if result.is_ok() {
                            saved = text;
                        }
                        let _ = reply.send(result);
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if let Some(text) = pending.take().filter(|text| text != &saved) {
                            match crate::config::save_draft(&root, &text) {
                                Ok(()) => saved = text,
                                Err(_) => pending = Some(text),
                            }
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        if let Some(text) = pending {
                            let _ = crate::config::save_draft(&root, &text);
                        }
                        break;
                    }
                }
            }
        });
        Self(sender)
    }

    fn changed(&self, text: &str) {
        let _ = self.0.send(DraftUpdate::Changed(text.to_owned()));
    }

    fn flush(&self, text: &str) -> Result<()> {
        let (sender, receiver) = mpsc::channel();
        self.0
            .send(DraftUpdate::Flush(text.to_owned(), sender))
            .context("draft writer stopped")?;
        receiver.recv().context("draft writer stopped")?
    }
}

pub enum Input {
    Line(String),
    Interrupted,
    Eof,
}

/// Agent updates for the editor. The editor owns the terminal while it reads,
/// so it prints the lines itself.
#[derive(Default)]
struct Live {
    /// The idle reader and turn input take turns owning the same editor.
    editor: Option<Editor>,
    lines: Vec<Line>,
    answer: String,
}

/// Reads only on request. Permission prompts retain exclusive terminal access
/// between turns, and a blocked pipe read does not hold up Tokio shutdown.
pub struct ChatInput {
    pub(super) status: crate::terminal::status::ProgramStatus,
    requests: mpsc::Sender<oneshot::Sender<Result<Input>>>,
    draft: Option<DraftWriter>,
    live: Arc<Mutex<Live>>,
    events: Arc<Mutex<crate::terminal::InputEvents>>,
}

impl ChatInput {
    pub fn new(
        history: Vec<String>,
        root: PathBuf,
        header: Option<ChatHeader>,
        pending_keys: crate::terminal::InputEvents,
    ) -> Self {
        let (requests, receiver) = mpsc::channel::<oneshot::Sender<Result<Input>>>();
        let draft = crate::terminal::interactive().then(|| DraftWriter::new(root.clone()));
        let writer = draft.clone();
        let live = Arc::new(Mutex::new(Live::default()));
        let shared = Arc::clone(&live);
        let events = Arc::new(Mutex::new(pending_keys));
        let reader = events.clone();
        std::thread::spawn(move || {
            let mut history = history;
            let mut header = header;
            while let Ok(reply) = receiver.recv() {
                let result = (|| -> Result<Input> {
                    if crate::terminal::interactive() {
                        let previous = shared.lock().expect("live state lock").editor.take();
                        let mut editor = match previous {
                            Some(editor) => editor,
                            None => Editor::new(
                                std::mem::take(&mut history),
                                crate::config::AgentConfig::load(&root)?.draft,
                            ),
                        };
                        let result = read_terminal(
                            &mut editor,
                            writer.as_ref().expect("interactive draft writer"),
                            header.take(),
                            &shared,
                            &reader,
                        );
                        shared.lock().expect("live state lock").editor = Some(editor);
                        result
                    } else {
                        eprint!("> ");
                        io::stderr().flush()?;
                        let mut line = String::new();
                        let count = io::stdin().read_line(&mut line)?;
                        Ok(if count == 0 {
                            Input::Eof
                        } else {
                            Input::Line(line)
                        })
                    }
                })();
                if reply.send(result).is_err() {
                    break;
                }
            }
        });
        Self {
            status: crate::terminal::status::ProgramStatus::new(),
            requests,
            draft,
            events,
            live,
        }
    }

    pub(super) fn set_answer(&self, answer: String) {
        if self.draft.is_some() {
            self.live.lock().expect("live state lock").answer = answer;
        }
    }

    pub(super) fn restore_answer(&self, entries: &[crate::session::SessionEntry]) {
        use crate::session::{Role, SessionEntry};
        if self.draft.is_none() {
            return;
        }
        let mut last = String::new();
        let mut new_turn = true;
        for entry in entries {
            match entry {
                SessionEntry::Message(message) if message.role == Role::Assistant => {
                    last.clone_from(&message.content);
                    new_turn = false;
                }
                SessionEntry::Stream {
                    event: crate::acp::StreamEvent::Assistant(text),
                } => {
                    if new_turn {
                        last.clear();
                        new_turn = false;
                    }
                    last.push_str(text);
                }
                SessionEntry::TurnEnd => new_turn = true,
                _ => {}
            }
        }
        self.set_answer(last);
    }

    /// Shows a line from the agent. The editor prints it while it reads.
    /// Piped chat prints it to stderr at once.
    pub fn show(&self, line: Line) {
        if self.draft.is_some() {
            self.live.lock().expect("live state lock").lines.push(line);
        } else {
            print_line(false, &line);
        }
    }

    /// Prints the lines that the editor did not print before it returned.
    pub fn flush_lines(&self) -> Result<()> {
        let lines = std::mem::take(&mut self.live.lock().expect("live state lock").lines);
        for line in &lines {
            print_line(true, line);
        }
        io::stdout().flush()?;
        Ok(())
    }

    /// Clear only after the caller has saved the prompt or accepted a command.
    pub fn accepted(&self) -> Result<()> {
        if let Some(draft) = &self.draft {
            draft.flush("")?;
        }
        Ok(())
    }

    /// Put a prompt rejected before submission back in the idle editor.
    pub fn restore(&self, text: &str) -> Result<()> {
        if let Some(draft) = &self.draft {
            let mut live = self.live.lock().expect("live state lock");
            let editor = live
                .editor
                .as_mut()
                .context("cannot restore an active prompt")?;
            // A queued follow-up can fail while another draft is unfinished.
            let restored = if editor.text.is_empty() {
                text.to_owned()
            } else {
                format!("{text}\n{}", editor.text)
            };
            editor.restore(restored);
            draft.flush(&editor.text)?;
        }
        Ok(())
    }

    pub async fn read_line(&self) -> Result<Input> {
        let (reply, receiver) = oneshot::channel();
        self.requests.send(reply).context("input reader stopped")?;
        receiver.await.context("input reader stopped")?
    }
}

// Each read owns raw mode and paste mode. Drop also restores them on an I/O error.
struct TerminalMode(Option<crate::terminal::Keys>);

impl TerminalMode {
    fn enter() -> io::Result<Self> {
        crossterm::terminal::enable_raw_mode()?;
        let mode = Self(crate::terminal::Keys::enter());
        crossterm::execute!(io::stderr(), event::EnableBracketedPaste)?;
        Ok(mode)
    }
}

impl Drop for TerminalMode {
    fn drop(&mut self) {
        self.0.take();
        let _ = io::stderr().write_all(b"\x1b]133;C\x07");
        let _ = crossterm::execute!(
            io::stderr(),
            event::DisableBracketedPaste,
            crossterm::terminal::EnableLineWrap,
            crossterm::style::SetAttribute(crossterm::style::Attribute::Reset),
            crossterm::cursor::Show,
            crossterm::terminal::EndSynchronizedUpdate
        );
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

fn take_lines(live: &Mutex<Live>) -> String {
    let lines = std::mem::take(&mut live.lock().expect("live state lock").lines);
    lines
        .iter()
        .map(|line| {
            format!(
                "\x1b[{}m{}\x1b[0m\r\n",
                crate::terminal::color(line.color),
                line.text
            )
        })
        .collect()
}

fn edit(editor: &mut Editor, event: Event) -> Action {
    match event {
        Event::Key(key) => editor.key(key),
        Event::Paste(text) => {
            editor.insert(&text);
            Action::Redraw
        }
        Event::FocusGained | Event::Resize(_, _) => Action::Redraw,
        _ => Action::None,
    }
}

fn read_terminal(
    editor: &mut Editor,
    draft: &DraftWriter,
    header: Option<ChatHeader>,
    live: &Mutex<Live>,
    events: &Mutex<crate::terminal::InputEvents>,
) -> Result<Input> {
    io::stdout().flush()?;
    let mut size = crossterm::terminal::size()?;
    // The header is normal output, not part of the editable region. Print it
    // once so a resize can never leave multiple copies in terminal scrollback.
    if let Some(header) = header {
        eprint!("{}", header.render(true));
        io::stderr().flush()?;
    }
    let _mode = TerminalMode::enter()?;
    let mut display = Display::new();
    let result = (|| {
        let lines = take_lines(live);
        display.print_above(&mut io::stderr(), &lines, editor, size)?;
        loop {
            let event = match events.lock().expect("terminal events").next(LIVE_INTERVAL) {
                Ok(Some(event)) => event,
                Ok(None) => {
                    let lines = take_lines(live);
                    if !lines.is_empty() {
                        display.print_above(&mut io::stderr(), &lines, editor, size)?;
                    }
                    continue;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                    draft.flush(&editor.text)?;
                    display.finish(&mut io::stderr(), "", size)?;
                    return Ok(Input::Interrupted);
                }
                Err(error) => return Err(error.into()),
            };
            if let Some(code) = crate::terminal::clipboard::shortcut(&event) {
                let message = crate::terminal::clipboard::copy(
                    &live.lock().expect("live state lock").answer,
                    code,
                );
                display.print_above(&mut io::stderr(), &format!("{message}\r\n"), editor, size)?;
                continue;
            }
            if matches!(event, Event::FocusLost) {
                draft.flush(&editor.text)?;
            }
            let revision = editor.revision();
            let resized = matches!(event, Event::Resize(_, _));
            let mut action = edit(editor, event);
            // A key can arrive before its resize event. Also redraw when sizes
            // match: a shrink and grow can be coalesced into one final signal.
            let current = crossterm::terminal::size()?;
            if resized || current != size {
                display.resized(&mut io::stderr())?;
                size = current;
                if matches!(action, Action::None) {
                    action = Action::Redraw;
                }
            }
            match action {
                Action::None => continue,
                Action::Redraw => {
                    if revision != editor.revision() {
                        draft.changed(&editor.text);
                    }
                    display.draw(&mut io::stderr(), editor, size)?;
                }
                Action::Submit => {
                    let line = editor.submit();
                    // Keep a recoverable copy until the caller saves the session entry.
                    draft.flush(&line)?;
                    display.finish(&mut io::stderr(), &line, size)?;
                    return Ok(Input::Line(line));
                }
                Action::Eof => {
                    draft.flush("")?;
                    display.finish(&mut io::stderr(), "", size)?;
                    return Ok(Input::Eof);
                }
            }
        }
    })();
    if result.is_err() {
        let _ = display.finish(&mut io::stderr(), "", size);
    }
    result
}

pub(super) enum TurnKey {
    Cancel,
    Steer(String),
}

/// While a turn runs, the ACP loop owns the terminal. Polling for a key never
/// leaves a blocking reader behind when a permission dialog or form opens.
pub(super) struct TurnInput {
    keys: Mutex<Option<crate::terminal::Keys>>,
    mode: CancellationInput,
    /// Retain the listener when a message wins the transport's select and
    /// drops the input future. SIGINT during dispatch must still stop the turn.
    interrupt: tokio::sync::Mutex<Signal>,
    live: Arc<Mutex<Live>>,
    events: Arc<Mutex<crate::terminal::InputEvents>>,
    view: Arc<Mutex<TurnView>>,
    terminal: bool,
}

/// Shared by the input future and the synchronous ACP event handler. No guard
/// is held across a poll of the adapter or a modal prompt.
#[derive(Default)]
pub(super) struct TurnView {
    pub waiting: Option<ProgressBar>,
    edit: Option<Editing>,
    // A long line in a fenced code block can be printed in pieces.
    pub partial_line: bool,
}

struct Editing {
    editor: Editor,
    writer: DraftWriter,
    pending: VecDeque<String>,
    display: Display,
    size: (u16, u16),
    visible: bool,
    paused: bool,
}

impl Editing {
    /// A submitted steer stays recoverable until its receipt is confirmed.
    fn draft(&self) -> Cow<'_, str> {
        if self.pending.is_empty() {
            return Cow::Borrowed(&self.editor.text);
        }
        let lines = self
            .pending
            .iter()
            .chain(std::iter::once(&self.editor.text))
            .filter(|line| !line.is_empty())
            .map(String::as_str)
            .collect::<Vec<_>>();
        Cow::Owned(lines.join("\n"))
    }

    fn submit(&mut self) -> Result<Option<String>> {
        let line = self.editor.submit();
        if line.trim().is_empty() {
            self.writer.changed(&self.draft());
            return Ok(None);
        }
        self.pending.push_back(line.clone());
        self.writer.flush(&self.draft())?;
        Ok(Some(line))
    }

    fn accepted(&mut self, text: &str) -> Result<()> {
        // A previous delivery may have failed. Never discard its draft when
        // a later message is accepted or queued for a new turn.
        if let Some(index) = self.pending.iter().position(|line| line == text) {
            self.pending.remove(index);
            self.writer.flush(&self.draft())?;
        }
        Ok(())
    }

    fn into_editor(mut self) -> Editor {
        self.editor.steering = false;
        if !self.pending.is_empty() {
            let draft = self.draft().into_owned();
            self.editor.restore(draft);
        }
        if !self.editor.text.is_empty() {
            let _ = self.writer.flush(&self.editor.text);
        }
        self.editor
    }

    fn resize(&mut self, force: bool) -> io::Result<()> {
        let size = crossterm::terminal::size()?;
        if self.visible && (force || self.size != size) {
            self.display.resized(&mut io::stderr())?;
        }
        self.size = size;
        Ok(())
    }

    fn hide(&mut self) -> io::Result<()> {
        if self.visible {
            self.resize(false)?;
            self.display.finish(&mut io::stderr(), "", self.size)?;
            self.visible = false;
        }
        Ok(())
    }
}

impl TurnView {
    pub fn editing(&self) -> bool {
        self.edit
            .as_ref()
            .is_some_and(|e| !e.editor.text.is_empty())
    }

    pub fn stop_waiting(&mut self) {
        if let Some(spinner) = self.waiting.take() {
            spinner.finish_and_clear();
        }
    }

    pub fn hide(&mut self) -> io::Result<()> {
        if let Some(edit) = &mut self.edit {
            edit.hide()?;
        }
        Ok(())
    }

    pub fn redraw(&mut self) -> io::Result<()> {
        if !self.editing() {
            return self.hide();
        }
        self.stop_waiting();
        let edit = self.edit.as_mut().expect("active editor");
        if edit.paused {
            return Ok(());
        }
        if self.partial_line {
            println!();
            self.partial_line = false;
        }
        io::stdout().flush()?;
        edit.resize(false)?;
        edit.display
            .draw(&mut io::stderr(), &edit.editor, edit.size)?;
        edit.visible = true;
        Ok(())
    }
}

impl TurnInput {
    pub fn new(input: &ChatInput, display: &mut TurnDisplay) -> Result<Self> {
        let turn = Self {
            mode: CancellationInput::for_chat()?,
            keys: Mutex::new(crate::terminal::Keys::enter()),
            interrupt: tokio::sync::Mutex::new(signal(SignalKind::interrupt())?),
            live: input.live.clone(),
            events: input.events.clone(),
            view: display.view.clone(),
            terminal: input.draft.is_some(),
        };
        if let Some(writer) = &input.draft {
            let size = crossterm::terminal::size()?;
            crossterm::execute!(io::stderr(), event::EnableBracketedPaste)?;
            let mut editor = turn
                .live
                .lock()
                .expect("live state lock")
                .editor
                .take()
                .context("cannot start a turn while the prompt is being edited")?;
            editor.steering = true;
            let mut view = turn.view.lock().expect("turn view lock");
            view.edit = Some(Editing {
                editor,
                writer: writer.clone(),
                pending: VecDeque::new(),
                display: Display::new(),
                size,
                visible: false,
                paused: false,
            });
            view.redraw()?;
        }
        Ok(turn)
    }

    pub fn pause(&self) -> Result<()> {
        if self.terminal {
            let mut view = self.view.lock().expect("turn view lock");
            view.hide()?;
            if let Some(edit) = &mut view.edit {
                edit.paused = true;
            }
            crossterm::execute!(io::stderr(), event::DisableBracketedPaste)?;
        }
        self.keys.lock().expect("keyboard mode").take();
        self.mode.pause()
    }

    pub fn resume(&self) -> Result<()> {
        self.mode.resume()?;
        *self.keys.lock().expect("keyboard mode") = crate::terminal::Keys::enter();
        if self.terminal {
            crossterm::execute!(io::stderr(), event::EnableBracketedPaste)?;
            let mut view = self.view.lock().expect("turn view lock");
            if let Some(edit) = &mut view.edit {
                edit.paused = false;
            }
            view.redraw()?;
        }
        Ok(())
    }

    pub fn accepted(&self, text: &str) -> Result<()> {
        let mut view = self.view.lock().expect("turn view lock");
        if let Some(edit) = &mut view.edit {
            edit.accepted(text)?;
        }
        Ok(())
    }

    pub async fn next(&self) -> Result<TurnKey> {
        let mut signal = self.interrupt.lock().await;
        if !self.terminal {
            signal
                .recv()
                .await
                .context("input signal listener stopped")?;
            return Ok(TurnKey::Cancel);
        }
        loop {
            // Bound each batch so sustained input cannot starve ACP events.
            for _ in 0..64 {
                let Some(event) = self
                    .events
                    .lock()
                    .expect("terminal events")
                    .next(Duration::ZERO)?
                else {
                    break;
                };
                if cancels(&event) {
                    return Ok(TurnKey::Cancel);
                }
                if let Some(key) = self.key(event)? {
                    return Ok(key);
                }
            }
            tokio::select! {
                result = signal.recv() => {
                    result.context("input signal listener stopped")?;
                    return Ok(TurnKey::Cancel);
                }
                _ = tokio::time::sleep(Duration::from_millis(16)) => {}
            }
        }
    }

    fn key(&self, event: Event) -> Result<Option<TurnKey>> {
        let mut view = self.view.lock().expect("turn view lock");
        let editing = view.edit.as_mut().expect("interactive editor");
        if matches!(event, Event::Resize(..)) {
            editing.resize(true)?;
        }
        if matches!(event, Event::FocusLost) {
            editing.writer.flush(&editing.draft())?;
        }
        if let Some(code) = crate::terminal::clipboard::shortcut(&event) {
            crate::terminal::clipboard::copy(
                &self.live.lock().expect("live state lock").answer,
                code,
            );
            return Ok(None);
        }
        let revision = editing.editor.revision();
        match edit(&mut editing.editor, event) {
            Action::None => {}
            Action::Eof => return Ok(Some(TurnKey::Cancel)),
            Action::Submit => {
                let Some(line) = editing.submit()? else {
                    editing.hide()?;
                    return Ok(None);
                };
                editing.resize(false)?;
                editing
                    .display
                    .finish_text(&mut io::stderr(), &line, editing.size)?;
                editing.visible = false;
                return Ok(Some(TurnKey::Steer(line)));
            }
            Action::Redraw => {
                if revision != editing.editor.revision() {
                    editing.writer.changed(&editing.draft());
                }
                view.redraw()?;
            }
        }
        Ok(None)
    }
}

fn cancels(event: &Event) -> bool {
    matches!(event, Event::Key(key) if key.kind != KeyEventKind::Release
        && (key.code == KeyCode::Esc || (key.code == KeyCode::Char('c')
            && key.modifiers.contains(KeyModifiers::CONTROL))))
}

impl Drop for TurnInput {
    fn drop(&mut self) {
        self.keys.lock().expect("keyboard mode").take();
        if !self.terminal {
            return;
        }
        let mut view = self.view.lock().expect("turn view lock");
        if let Some(mut edit) = view.edit.take() {
            let _ = edit.hide();
            let editor = edit.into_editor();
            self.live.lock().expect("live state lock").editor = Some(editor);
        }
        let _ = crossterm::execute!(
            io::stderr(),
            event::DisableBracketedPaste,
            crossterm::cursor::Show,
            crossterm::terminal::EndSynchronizedUpdate
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{paths, AgentConfig};
    use crossterm::event::KeyEvent;

    #[test]
    fn only_confirmed_lines_leave_the_recoverable_draft() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        std::fs::create_dir(paths(root).state).unwrap();
        AgentConfig::new("Test", "test", "Test", "opencode")
            .save(root)
            .unwrap();
        let mut edit = Editing {
            editor: Editor::new(Vec::new(), String::new()),
            writer: DraftWriter::new(root.to_owned()),
            pending: VecDeque::new(),
            display: Display::new(),
            size: (80, 24),
            visible: false,
            paused: false,
        };
        edit.editor.steering = true;
        edit.editor.insert("/mo");
        assert!(edit.editor.choices().is_empty());
        assert_eq!(edit.submit().unwrap().unwrap(), "/mo");
        edit.editor.insert("second");
        assert_eq!(edit.submit().unwrap().unwrap(), "second");
        let draft = || AgentConfig::load(root).unwrap().draft;
        assert_eq!(draft(), "/mo\nsecond");
        edit.editor.insert("multiline\nunfinished");
        edit.accepted("second").unwrap();
        assert_eq!(draft(), "/mo\nmultiline\nunfinished");
        let editor = edit.into_editor();
        assert_eq!(editor.prompt(), "> ");
        assert_eq!(editor.text, draft());
        assert_eq!(editor.cursor, editor.text.len());
    }

    #[test]
    fn cancellation_keys_exclude_pasted_text_and_key_releases() {
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(cancels(&Event::Key(ctrl_c)));
        assert!(cancels(&Event::Key(KeyEvent::new(
            KeyCode::Esc,
            KeyModifiers::NONE
        ))));
        assert!(!cancels(&Event::Key(KeyEvent {
            kind: KeyEventKind::Release,
            ..ctrl_c
        })));
        assert!(!cancels(&Event::Paste("\x03\x1b".into())));
    }
}
