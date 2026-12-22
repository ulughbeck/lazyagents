//! Terminal-only integrations. Never send control sequences to a pipe.
pub mod clipboard;
pub mod graphics;
pub mod links;
mod probe;
pub use probe::InputEvents;
pub mod resume;
pub mod status;

use crossterm::event::{self, KeyboardEnhancementFlags};
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

static FEATURES: OnceLock<probe::Features> = OnceLock::new();

pub fn interactive() -> bool {
    io::stdin().is_terminal() && io::stdout().is_terminal()
}

fn enabled() -> bool {
    interactive() && std::env::var("TERM").as_deref() != Ok("dumb")
}

fn emit(text: &str) {
    let mut out = io::stdout().lock();
    let _ = out.write_all(text.as_bytes()).and_then(|_| out.flush());
}

pub fn light() -> bool {
    FEATURES.get().is_some_and(|f| f.light)
}

pub fn color(code: &str) -> &str {
    if !light() {
        return code;
    }
    match code {
        "38;5;250" => "38;5;238",
        "38;5;242" => "38;5;243",
        "93" => "38;5;130",
        "97" => "39",
        "0;97" => "0;39",
        "0;1;97" => "0;1;39",
        _ => code,
    }
}

fn fallback_progress() -> bool {
    FEATURES.get().is_some_and(|f| f.progress)
}

/// Save the tab and window titles once for the lifetime of an interactive chat.
pub struct TerminalTitle;

impl TerminalTitle {
    pub fn set(title: &str) -> Option<Self> {
        if !enabled() {
            return None;
        }
        if title.is_empty() || title.contains(char::is_control) {
            return None;
        }
        // Push both titles before setting them with OSC 0. Never query the
        // terminal for the old title, since replies can end up in the editor.
        let mut out = io::stdout().lock();
        write!(out, "\x1b[22;0t\x1b]0;{title}\x07").ok()?;
        out.flush().ok()?;
        Some(Self)
    }
}

impl Drop for TerminalTitle {
    fn drop(&mut self) {
        let mut out = io::stdout().lock();
        let _ = out.write_all(b"\x1b[23;0t").and_then(|_| out.flush());
    }
}

pub struct Directory(PathBuf);

/// One bounded probe per chat, before the editor takes ownership of stdin.
pub fn start(root: &Path) -> (Option<Directory>, InputEvents) {
    if !enabled() {
        return (None, InputEvents::default());
    }
    let (features, pending) = probe::detect();
    let _ = FEATURES.set(features);
    let workspace = root.join("workspace");
    change_dir(if workspace.is_dir() { &workspace } else { root });
    (Some(Directory(root.into())), pending)
}

fn change_dir(path: &Path) {
    emit(&format!("\x1b]7;{}\x1b\\", links::file_uri(path)));
}

impl Drop for Directory {
    fn drop(&mut self) {
        change_dir(&self.0);
    }
}

/// Only change keyboard modes while the raw editor owns the terminal.
pub struct Keys;

impl Keys {
    pub fn enter() -> Option<Self> {
        if !enabled() {
            return None;
        }
        let guard = Self;
        crossterm::execute!(
            io::stdout(),
            event::PushKeyboardEnhancementFlags(
                KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
            ),
            event::EnableFocusChange
        )
        .ok()?;
        Some(guard)
    }
}
impl Drop for Keys {
    fn drop(&mut self) {
        let _ = crossterm::execute!(
            io::stdout(),
            event::DisableFocusChange,
            event::PopKeyboardEnhancementFlags
        );
    }
}
