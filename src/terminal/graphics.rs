//! Render bounded, re-encoded thumbnails. No filenames or remote URLs are
//! handed to the terminal and no control bytes from ACP enter the protocol.
use base64::{engine::general_purpose::STANDARD, Engine};
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits};
use pulldown_cmark::{Event, Parser, Tag, TagEnd};
use serde_json::Value;
use std::fmt::Write;
use std::io::{Cursor, Read};

const MAX_BYTES: usize = 5 * 1024 * 1024;

fn enabled() -> bool {
    super::FEATURES.get().is_some_and(|f| f.graphics)
}

fn thumbnail(bytes: &[u8], size: (u16, u16)) -> Option<String> {
    if bytes.len() > MAX_BYTES || size.0 < 4 || size.1 < 4 {
        return None;
    }
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = Limits::default();
    limits.max_image_height = Some(8192);
    limits.max_image_width = Some(8192);
    limits.max_alloc = Some(96 * 1024 * 1024);
    reader.limits(limits);
    let decoder = reader.into_decoder().ok()?;
    let (w, h) = decoder.dimensions();
    if w == 0
        || h == 0
        || u64::from(w) * u64::from(h) > 16_000_000
        || decoder.total_bytes() > 96 * 1024 * 1024
    {
        return None;
    }
    let image = DynamicImage::from_decoder(decoder).ok()?;
    let cols = u32::from(size.0 - 2).min(52);
    let rows = u32::from(size.1 / 2).min(14);
    let thumb = image.thumbnail((cols * 16).min(w), (rows * 32).min(h));
    let cols = thumb.width().div_ceil(16).max(1);
    let rows = thumb.height().div_ceil(32).max(1);
    let mut png = Cursor::new(Vec::new());
    thumb.write_to(&mut png, ImageFormat::Png).ok()?;
    let data = STANDARD.encode(png.into_inner());
    let mut out = String::new();
    let mut chunks = data.as_bytes().chunks(4096).peekable();
    while let Some(chunk) = chunks.next() {
        let more = u8::from(chunks.peek().is_some());
        if out.is_empty() {
            write!(out, "\x1b_Ga=T,f=100,t=d,q=2,c={cols},r={rows},m={more};").ok()?;
        } else {
            write!(out, "\x1b_Gq=2,m={more};").ok()?;
        }
        out.push_str(std::str::from_utf8(chunk).ok()?);
        out.push_str("\x1b\\");
    }
    out.push_str("\r\n");
    Some(out)
}

fn display(bytes: &[u8]) -> bool {
    let Some(frame) = thumbnail(bytes, crossterm::terminal::size().unwrap_or((80, 24))) else {
        return false;
    };
    super::emit(&frame);
    true
}

pub fn encoded(data: &str) -> bool {
    enabled()
        && data.len() <= MAX_BYTES.div_ceil(3) * 4
        && STANDARD.decode(data).is_ok_and(|bytes| display(&bytes))
}

pub fn attachments(blocks: &[Value]) {
    if !enabled() {
        return;
    }
    for block in blocks {
        if block["type"] == "image" {
            if let Some(data) = block["data"].as_str() {
                encoded(data);
            }
        }
    }
}

pub fn generated(text: &str) {
    if !enabled() {
        return;
    }
    let Ok(root) = std::env::current_dir() else {
        return;
    };
    for path in local_images(&root, text) {
        let mut bytes = Vec::new();
        if let Ok(file) = std::fs::File::open(&path) {
            if file
                .take((MAX_BYTES + 1) as u64)
                .read_to_end(&mut bytes)
                .is_ok()
            {
                display(&bytes);
            }
        }
    }
}

fn local_images(root: &std::path::Path, text: &str) -> Vec<std::path::PathBuf> {
    let mut paths = Vec::new();
    let mut depth = 0;
    let mut add = |dest: &str| {
        let Some((_, ext)) = dest.rsplit_once('.') else {
            return false;
        };
        if ["png", "jpeg", "jpg", "gif", "webp"]
            .iter()
            .any(|e| ext.eq_ignore_ascii_case(e))
        {
            if let Some(path) = super::links::local(root, dest) {
                if !paths.contains(&path) {
                    paths.push(path);
                }
            }
        }
        paths.len() == 4
    };
    for event in Parser::new(text) {
        let full = match event {
            Event::Start(Tag::Image { dest_url, .. } | Tag::Link { dest_url, .. }) => {
                depth += 1;
                add(&dest_url)
            }
            Event::Start(Tag::CodeBlock(_)) => {
                depth += 1;
                continue;
            }
            Event::End(TagEnd::CodeBlock | TagEnd::Image | TagEnd::Link) => {
                depth -= 1;
                continue;
            }
            Event::Code(dest) if depth == 0 => add(&dest),
            Event::Text(words) if depth == 0 => words
                .split_whitespace()
                .map(super::links::trim_word)
                .any(&mut add),
            _ => continue,
        };
        if full {
            break;
        }
    }
    paths
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn previews_local_images_once_outside_code_blocks_and_link_labels() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for file in ["a.png", "b.jpg", "c.webp", "skip.png"] {
            std::fs::write(root.join(file), []).unwrap();
        }
        let text = "See (a.png), `b.jpg`, ![image](c.webp) and a.png. [skip.png](https://example.org/skip.png)\n\n~~~\nskip.png\n~~~";
        assert_eq!(
            local_images(&root, text),
            ["a.png", "b.jpg", "c.webp"].map(|name| root.join(name))
        );
    }

    #[test]
    fn thumbnail_only_emits_kitty_png() {
        let mut png = Cursor::new(Vec::new());
        DynamicImage::new_rgb8(8, 8)
            .write_to(&mut png, ImageFormat::Png)
            .unwrap();
        let output = thumbnail(png.get_ref(), (80, 24)).unwrap();
        assert!(output.starts_with("\x1b_Ga=T,f=100,t=d,q=2,c=1,r=1,m=0;iVBOR"));
        assert!(output.ends_with("\x1b\\\r\n"));
        assert!(thumbnail(b"invalid", (80, 24)).is_none());
    }
}
