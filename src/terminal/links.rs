//! OSC 7 and 8 share file URLs. Keep all terminal escapes application-owned.
use percent_encoding::percent_decode_str;
use std::fmt::Write;
use std::path::{Path, PathBuf};

pub fn file_uri(path: &Path) -> String {
    let mut uri = String::from("file://");
    for &byte in path.as_os_str().as_encoded_bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            uri.push(byte as char);
        } else {
            let _ = write!(uri, "%{byte:02X}");
        }
    }
    uri
}

pub(super) fn local(root: &Path, dest: &str) -> Option<PathBuf> {
    let path = dest.strip_prefix("file://").unwrap_or(dest);
    if path != dest && !path.starts_with('/') {
        return None;
    }
    let path = percent_decode_str(path).decode_utf8().ok()?;
    if path.contains(char::is_control)
        || path.contains("://")
        || path.starts_with("//")
        || path.len() > 2048
    {
        return None;
    }
    let candidate = Path::new(&*path);
    if (candidate.is_absolute() && !candidate.starts_with(root))
        || candidate
            .components()
            .any(|part| part == std::path::Component::ParentDir)
    {
        return None;
    }
    for file in [root.join("workspace").join(&*path), root.join(&*path)] {
        let Ok(canonical) = file.canonicalize() else {
            continue;
        };
        let relative = canonical.strip_prefix(root).ok()?;
        if crate::sensitive::sensitive(relative) || !canonical.is_file() {
            return None;
        }
        return Some(canonical);
    }
    None
}

fn target(root: &Path, dest: &str) -> Option<String> {
    if dest.is_empty() || dest.len() > 2048 || dest.contains(char::is_control) {
        return None;
    }
    if let Some(rest) = dest
        .strip_prefix("https://")
        .or_else(|| dest.strip_prefix("http://"))
    {
        let host = rest.split(['/', '?', '#']).next()?;
        if host.is_empty() || host.contains('@') || rest.contains(['\\', ' ']) {
            return None;
        }
        return Some(dest.to_owned());
    }
    local(root, dest).map(|p| file_uri(&p))
}

pub fn link(label: &str, dest: &str) -> String {
    if super::FEATURES.get().is_some() {
        if let Some(uri) = std::env::current_dir()
            .ok()
            .and_then(|root| target(&root, dest))
        {
            return format!("\x1b]8;;{uri}\x1b\\{label}\x1b]8;;\x1b\\");
        }
    }
    label.to_owned()
}

pub fn auto(text: &str) -> String {
    if super::FEATURES.get().is_none() {
        return text.to_owned();
    }
    let mut output = String::new();
    for word in text.split_inclusive(char::is_whitespace) {
        let start = word.trim_start_matches(['(', '[', '"', '\'']);
        let dest = trim_word(start);
        if dest.starts_with("https://")
            || dest.starts_with("http://")
            || (dest.len() <= 512
                && (dest.contains('/') || dest.contains('.'))
                && !dest.contains("://"))
        {
            output.push_str(&word[..word.len() - start.len()]);
            output.push_str(&link(dest, dest));
            output.push_str(&start[dest.len()..]);
        } else {
            output.push_str(word);
        }
    }
    output
}

pub(super) fn trim_word(word: &str) -> &str {
    word.trim_start_matches(['(', '[', '"', '\''])
        .trim_end()
        .trim_end_matches(['.', ',', '!', ')', ']', '"', '\'', ';', ':'])
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn links_are_confined_and_encoded() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        std::fs::write(root.join("a #.txt"), "text").unwrap();
        assert!(target(&root, "a%20%23.txt")
            .unwrap()
            .ends_with("a%20%23.txt"));
        for bad in [
            "javascript:foo",
            "file:///etc/passwd",
            "https://user@host/path",
            "https://host/\x07",
            "https://host/\x1b]52;x",
        ] {
            assert!(target(&root, bad).is_none());
        }
        assert_eq!(
            target(&root, "https://example.com").unwrap(),
            "https://example.com"
        );
    }
}
