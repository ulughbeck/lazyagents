//! Write-only OSC 52. Never request clipboard contents.
use base64::{engine::general_purpose::STANDARD, Engine};
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use pulldown_cmark::{Event as Md, Parser, Tag, TagEnd};

pub fn shortcut(event: &Event) -> Option<bool> {
    let Event::Key(key) = event else { return None };
    if key.kind != KeyEventKind::Press || key.code != KeyCode::Char('o') {
        return None;
    }
    match key.modifiers {
        KeyModifiers::CONTROL => Some(false),
        KeyModifiers::ALT => Some(true),
        _ => None,
    }
}

fn code_block(answer: &str) -> Option<String> {
    let mut current = None;
    let mut last = None;
    for event in Parser::new(answer) {
        match event {
            Md::Start(Tag::CodeBlock(_)) => current = Some(String::new()),
            Md::Text(text) => {
                if let Some(code) = &mut current {
                    code.push_str(&text)
                }
            }
            Md::End(TagEnd::CodeBlock) => last = current.take(),
            _ => {}
        }
    }
    last
}

pub fn copy(answer: &str, code: bool) -> &'static str {
    if !super::enabled() {
        return "Clipboard unavailable.";
    }
    if answer.is_empty() {
        return "No reply to copy.";
    }
    let block = code.then(|| code_block(answer)).flatten();
    if code && block.is_none() {
        return "No code block in the last reply.";
    }
    let text = crate::markdown::sanitize(block.as_deref().unwrap_or(answer));
    if text.is_empty() {
        return "Nothing to copy.";
    }
    if text.len() > 1024 * 1024 {
        return "Too large to copy (1 MiB limit).";
    }
    super::emit(&format!("\x1b]52;c;{}\x1b\\", STANDARD.encode(text)));
    if code {
        "Sent last code block to clipboard."
    } else {
        "Sent last reply to clipboard."
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn last_code_is_literal() {
        assert_eq!(
            code_block("~~~\na\n~~~\n\n```rs\nlet x = 3;\n```").unwrap(),
            "let x = 3;\n"
        );
        assert!(code_block("no code").is_none());
    }
}
