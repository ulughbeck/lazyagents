use super::emit;
use crossterm::{
    event::{self, Event, KeyCode, KeyModifiers},
    terminal,
};
use std::env;
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct Features {
    pub light: bool,
    pub graphics: bool,
    pub progress: bool,
}

#[derive(Default)]
struct Replies {
    foreground: Option<u32>,
    background: Option<u32>,
    status: bool,
    graphics: bool,
}

impl Replies {
    fn parse(&mut self, s: &str) -> bool {
        if let Some(rgb) = s.strip_prefix("]10;rgb:") {
            self.foreground = brightness(rgb);
        } else if let Some(rgb) = s.strip_prefix("]11;rgb:") {
            self.background = brightness(rgb);
        } else if s.starts_with("]7501;?") {
            self.status = true;
        } else if let Some(answer) = s.strip_prefix("_Gi=31;") {
            self.graphics = answer == "OK";
        } else {
            return false;
        }
        true
    }
}

fn brightness(color: &str) -> Option<u32> {
    let mut parts = color.split('/');
    let mut value = 0;
    for weight in [2126, 7152, 722] {
        let part = parts.next()?;
        if !(1..=4).contains(&part.len()) {
            return None;
        }
        value +=
            weight * (u32::from_str_radix(part, 16).ok()? * 255 / ((1 << (4 * part.len())) - 1));
    }
    parts.next().is_none().then_some(value / 10000)
}

// Crossterm delivers OSC/APC as Alt+] or Alt+_, printable keys, then
// Alt+\ or Ctrl+G. Keep the same parser from startup through active turns:
// terminal replies can be split across reads or arrive after detection ends.
#[derive(Default)]
pub struct InputEvents {
    ready: std::collections::VecDeque<Event>,
    held: Vec<Event>,
    sequence: String,
    last: Option<Instant>,
}

impl InputEvents {
    fn flush(&mut self) {
        self.ready.extend(self.held.drain(..));
        self.sequence.clear();
        self.last = None;
    }

    fn feed(&mut self, event: Event, replies: &mut Replies) {
        if let Event::Key(key) = &event {
            if let KeyCode::Char(c) = key.code {
                let alt = key.modifiers.contains(KeyModifiers::ALT);
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                if alt && matches!(c, ']' | '_') {
                    self.flush();
                    self.sequence.push(c);
                    self.held.push(event);
                    self.last = Some(Instant::now());
                    return;
                }
                if !self.held.is_empty() {
                    if (alt && c == '\\') || (ctrl && c == 'g') {
                        if replies.parse(&self.sequence) {
                            self.held.clear();
                            self.flush();
                            return;
                        }
                    } else if self.sequence.len() < 512 && !alt && !ctrl {
                        self.sequence.push(c);
                        if ["]10;rgb:", "]11;rgb:", "]7501;?", "_Gi=31;"]
                            .iter()
                            .any(|p| p.starts_with(&self.sequence) || self.sequence.starts_with(p))
                        {
                            self.held.push(event);
                            self.last = Some(Instant::now());
                            return;
                        }
                    }
                }
            }
        }
        self.flush();
        self.ready.push_back(event);
    }

    pub fn next(&mut self, wait: Duration) -> std::io::Result<Option<Event>> {
        // Bound work per poll so terminal input cannot starve ACP messages.
        for _ in 0..64 {
            if let Some(event) = self.ready.pop_front() {
                return Ok(Some(event));
            }
            if !event::poll(wait)? {
                if self
                    .last
                    .is_some_and(|t| t.elapsed() >= Duration::from_millis(250))
                {
                    self.flush();
                }
                break;
            }
            self.feed(event::read()?, &mut Replies::default());
        }
        Ok(self.ready.pop_front())
    }
}

fn probe(
    images: bool,
    status: bool,
    pending: &mut InputEvents,
    replies: &mut Replies,
) -> std::io::Result<()> {
    terminal::enable_raw_mode()?;
    struct Raw;
    impl Drop for Raw {
        fn drop(&mut self) {
            let _ = crossterm::execute!(std::io::stdout(), event::DisableBracketedPaste);
            let _ = terminal::disable_raw_mode();
        }
    }
    let _guard = Raw;
    crossterm::execute!(std::io::stdout(), event::EnableBracketedPaste)?;
    let graphics = if images {
        "\x1b_Gi=31,a=q,t=d,f=24,s=1,v=1;AAAA\x1b\\"
    } else {
        ""
    };
    let status = if status { "\x1b]7501;?\x1b\\" } else { "" };
    emit(&format!("\x1b]10;?\x1b\\\x1b]11;?\x1b\\{status}{graphics}"));
    let deadline = Instant::now() + Duration::from_millis(100);
    while Instant::now() < deadline
        && event::poll(deadline.saturating_duration_since(Instant::now()))?
    {
        pending.feed(event::read()?, replies);
        if replies.foreground.is_some()
            && replies.background.is_some()
            && (status.is_empty() || replies.status)
            && (!images || replies.graphics)
        {
            break;
        }
    }
    Ok(())
}

pub(super) fn detect() -> (Features, InputEvents) {
    let mut pending = InputEvents::default();
    let mut replies = Replies::default();
    let term = env::var("TERM").unwrap_or_default();
    let app = env::var("TERM_PROGRAM").unwrap_or_default();
    let rex = env::var_os("REX_BLOCK").is_some();
    let kitty = term.contains("kitty")
        || term.contains("ghostty")
        || matches!(app.as_str(), "ghostty" | "WezTerm" | "kitty")
        || rex;
    // Query native status separately from the OSC 9 progress fallback.
    // Some terminals treat OSC 9 as a desktop notification.
    let candidate = !rex && (kitty || app == "vscode" || env::var_os("WT_SESSION").is_some());
    let _ = probe(kitty, candidate, &mut pending, &mut replies);
    let light = replies.background.map_or_else(
        || {
            env::var("COLORFGBG")
                .ok()
                .and_then(|s| s.rsplit(';').next()?.parse::<u8>().ok())
                .is_some_and(|index| matches!(index, 7 | 15))
        },
        |bg| bg > replies.foreground.unwrap_or(128),
    );
    let progress = candidate
        && !replies.status
        && (term.contains("ghostty")
            || matches!(app.as_str(), "ghostty" | "vscode")
            || env::var_os("WT_SESSION").is_some());
    (
        Features {
            light,
            graphics: replies.graphics,
            progress,
        },
        pending,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_variable_depth_terminal_colors() {
        assert_eq!(brightness("ffff/ffff/ffff"), Some(255));
        assert_eq!(brightness("0/0/0"), Some(0));
        assert_eq!(brightness("ff/00/00"), Some(54));
        assert_eq!(brightness("00000/00/00"), None);
    }
}
