//! Files attached to a prompt.
//!
//! `@path` and `@"path with spaces"` attach a file when the path names an existing file,
//! and stay plain text otherwise. Relative paths resolve in `workspace/` first,
//! then in the agent folder.

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{bail, ensure, Context, Result};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use serde_json::{json, Value};

use crate::sensitive::sensitive;
use crate::terminal::links::file_uri;

/// The largest image or PDF.
const MAX_FILE: u64 = 5 * 1024 * 1024;
/// The largest text file.
const MAX_TEXT: u64 = 512 * 1024;
/// The largest sum of all files in one prompt.
const MAX_TOTAL: u64 = 10 * 1024 * 1024;
const MAX_COUNT: usize = 10;

/// Turns a prompt into ACP prompt blocks: the text, then one block per attached file.
///
/// `image` and `embedded` are the agent's `image` and `embeddedContext` prompt capabilities.
/// The blocks hold file contents, so store the prompt text and not the blocks.
pub(super) fn prepare(
    root: &Path,
    prompt: &str,
    image: bool,
    embedded: bool,
) -> Result<Vec<Value>> {
    if prompt.is_empty() {
        return Ok(Vec::new());
    }
    let mut blocks = vec![json!({"type":"text","text":prompt})];
    if !prompt.contains('@') {
        return Ok(blocks);
    }
    let mut files = Files {
        root: fs::canonicalize(root)
            .with_context(|| format!("cannot open the agent folder {}", root.display()))?,
        image,
        embedded,
        seen: Vec::new(),
        total: 0,
        blocks: Vec::new(),
    };
    for (path, quoted) in mentions(prompt) {
        // A sentence can end right after a path, so `@notes.md.` also means `notes.md`.
        let mut candidate = path.as_str();
        loop {
            if let Some(file) = files.find(candidate) {
                files.attach(candidate, file)?;
                break;
            }
            // Remove one character at a time, so `a.txt).` tries `a.txt)` before `a.txt`.
            match candidate.chars().next_back() {
                Some(last) if !quoted && ".,;:!?)]}>'\"".contains(last) => {
                    candidate = &candidate[..candidate.len() - last.len_utf8()];
                }
                _ => break,
            }
        }
    }
    blocks.append(&mut files.blocks);
    Ok(blocks)
}

/// Reads a path from the start of `text`: quoted, or up to the first unescaped space.
/// Returns the path, the bytes read, and whether the path was quoted.
/// Returns `None` for empty text, leading whitespace, and a quote that is never closed.
fn token(text: &str) -> Option<(String, usize, bool)> {
    let first = text.chars().next()?;
    let mut path = String::new();
    let mut chars = text.char_indices();
    if first == '"' || first == '\'' {
        chars.next();
        while let Some((index, c)) = chars.next() {
            if c == first {
                return Some((path, index + 1, true));
            }
            if c == '\\' && first == '"' {
                match chars.next()? {
                    (_, next) if next == '"' || next == '\\' => path.push(next),
                    (_, next) => path.extend(['\\', next]),
                }
            } else {
                path.push(c);
            }
        }
        return None;
    }
    if first.is_whitespace() {
        return None;
    }
    let mut end = text.len();
    while let Some((index, c)) = chars.next() {
        if c.is_whitespace() {
            end = index;
            break;
        }
        if c != '\\' {
            path.push(c);
            continue;
        }
        match chars.next() {
            Some((_, next)) if next.is_whitespace() || "\\\"'@".contains(next) => path.push(next),
            Some((_, next)) => path.extend(['\\', next]),
            None => path.push('\\'),
        }
    }
    Some((path, end, false))
}

/// The paths written as `@path` in `text`, each with whether it was quoted.
/// `@` counts only at the start of a word, so an email address is not a mention.
fn mentions(text: &str) -> Vec<(String, bool)> {
    let mut found = Vec::new();
    let mut previous: Option<char> = None;
    let mut index = 0;
    while let Some(c) = text[index..].chars().next() {
        let word_start = previous.is_none_or(|p| p.is_whitespace() || p == '(');
        index += c.len_utf8();
        previous = Some(c);
        if c != '@' || !word_start {
            continue;
        }
        if let Some((path, used, quoted)) = token(&text[index..]) {
            index += used;
            previous = text[..index].chars().next_back();
            if !path.is_empty() {
                found.push((path, quoted));
            }
        }
    }
    found
}

struct Files {
    /// The agent folder, with symbolic links resolved.
    root: PathBuf,
    image: bool,
    embedded: bool,
    /// The files attached so far, to attach each file once.
    seen: Vec<PathBuf>,
    total: u64,
    blocks: Vec<Value>,
}

impl Files {
    fn find(&self, path: &str) -> Option<PathBuf> {
        if let Some(rest) = path.strip_prefix("~/") {
            let home = std::env::var_os("HOME").filter(|home| !home.is_empty())?;
            let file = Path::new(&home).join(rest);
            return file.is_file().then_some(file);
        }
        [self.root.join("workspace").join(path), self.root.join(path)]
            .into_iter()
            .find(|candidate| candidate.is_file())
    }

    fn attach(&mut self, path: &str, file: PathBuf) -> Result<()> {
        let file = fs::canonicalize(file).with_context(|| format!("cannot attach {path}"))?;
        let relative = file
            .strip_prefix(&self.root)
            .with_context(|| format!("cannot attach {path}: it is outside the agent folder"))?;
        ensure!(
            !sensitive(relative),
            "cannot attach {path}: it looks like a credential or runtime file"
        );
        if self.seen.contains(&file) {
            return Ok(());
        }
        ensure!(
            self.seen.len() < MAX_COUNT,
            "cannot attach {path}: a prompt can have at most {MAX_COUNT} attachments"
        );
        let name = relative.display().to_string();
        let bytes = read(&file, &name)?;
        let size = bytes.len() as u64;
        let block = self.block(&file, &name, bytes)?;
        ensure!(
            self.total + size <= MAX_TOTAL,
            "cannot attach {name}: the attachments are larger than {} together",
            mebibytes(MAX_TOTAL)
        );
        self.total += size;
        self.seen.push(file);
        self.blocks.push(block);
        Ok(())
    }

    fn block(&self, file: &Path, name: &str, bytes: Vec<u8>) -> Result<Value> {
        let uri = file_uri(file);
        if let Some(mime) = image_type(&bytes) {
            ensure!(
                self.image,
                "cannot attach {name}: this agent does not accept images"
            );
            return Ok(json!({
                "type": "image", "mimeType": mime, "data": STANDARD.encode(&bytes), "uri": uri,
            }));
        }
        if bytes.starts_with(b"%PDF-") {
            ensure!(
                self.embedded,
                "cannot attach {name}: this agent does not accept PDF files"
            );
            return Ok(json!({"type": "resource", "resource": {
                "uri": uri, "mimeType": "application/pdf", "blob": STANDARD.encode(&bytes),
            }}));
        }
        let text = match String::from_utf8(bytes) {
            Ok(text) if !text.contains('\0') => text,
            _ => bail!(
                "cannot attach {name}: unsupported binary file; \
                 attach PNG, JPEG, GIF, or WebP images, PDF files, or UTF-8 text files"
            ),
        };
        ensure!(
            text.len() as u64 <= MAX_TEXT,
            "cannot attach {name}: text files can be at most {} KiB",
            MAX_TEXT / 1024
        );
        if self.embedded {
            return Ok(json!({"type": "resource", "resource": {
                "uri": uri, "mimeType": text_type(file), "text": text,
            }}));
        }
        // The fence is longer than every run of backticks in the file,
        // so the file cannot close it.
        let longest = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
        let fence = "`".repeat(longest.max(2) + 1);
        let newline = if text.ends_with('\n') { "" } else { "\n" };
        Ok(json!({
            "type": "text",
            "text": format!("Attached file {name}:\n{fence}\n{text}{newline}{fence}"),
        }))
    }
}

/// Reads a regular file of at most `MAX_FILE` bytes.
fn read(file: &Path, name: &str) -> Result<Vec<u8>> {
    let too_large = || {
        format!(
            "cannot attach {name}: files can be at most {}",
            mebibytes(MAX_FILE)
        )
    };
    let handle = File::open(file).with_context(|| format!("cannot read {name}"))?;
    let meta = handle
        .metadata()
        .with_context(|| format!("cannot read {name}"))?;
    ensure!(
        meta.is_file(),
        "cannot attach {name}: it is not a regular file"
    );
    ensure!(meta.len() <= MAX_FILE, too_large());
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    // The file can grow after the size check.
    handle
        .take(MAX_FILE + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("cannot read {name}"))?;
    ensure!(bytes.len() as u64 <= MAX_FILE, too_large());
    Ok(bytes)
}

/// The media type of an image, from its first bytes.
fn image_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

fn text_type(file: &Path) -> &'static str {
    let extension = file.extension().map(|e| e.to_string_lossy().to_lowercase());
    match extension.as_deref() {
        Some("md" | "markdown") => "text/markdown",
        Some("json") => "application/json",
        Some("html" | "htm") => "text/html",
        Some("csv") => "text/csv",
        Some("xml") => "application/xml",
        Some("yaml" | "yml") => "application/yaml",
        Some("toml") => "application/toml",
        Some("svg") => "image/svg+xml",
        _ => "text/plain",
    }
}

fn mebibytes(bytes: u64) -> String {
    format!("{} MiB", bytes / (1024 * 1024))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";

    /// An agent folder with `workspace/` and the given files.
    fn agent(files: &[(&str, &[u8])]) -> TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("workspace")).unwrap();
        for (name, bytes) in files {
            let path = dir.path().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }
        dir
    }

    fn all(dir: &TempDir, prompt: &str) -> Result<Vec<Value>> {
        prepare(dir.path(), prompt, true, true)
    }

    fn error(dir: &TempDir, prompt: &str) -> String {
        all(dir, prompt).unwrap_err().to_string()
    }

    #[test]
    fn prompt_without_files_is_one_text_block() {
        let dir = agent(&[]);
        let prompt = "mail me@example.com, ask @agents and @nobody.txt";
        assert_eq!(
            all(&dir, prompt).unwrap(),
            vec![json!({"type": "text", "text": prompt})]
        );
        assert!(all(&dir, "").unwrap().is_empty());
    }

    #[test]
    fn mention_attaches_an_existing_text_file_and_keeps_the_prompt() {
        let dir = agent(&[("workspace/notes.md", b"# Notes\n")]);
        assert_eq!(all(&dir, r"literal \@notes.md").unwrap().len(), 1);
        let blocks = all(&dir, "read @notes.md.").unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(
            blocks[0],
            json!({"type": "text", "text": "read @notes.md."})
        );
        assert_eq!(blocks[1]["type"], "resource");
        assert_eq!(blocks[1]["resource"]["text"], "# Notes\n");
        assert_eq!(blocks[1]["resource"]["mimeType"], "text/markdown");
        let uri = blocks[1]["resource"]["uri"].as_str().unwrap();
        assert!(uri.starts_with("file:///") && uri.ends_with("/workspace/notes.md"));
    }

    #[test]
    fn workspace_wins_over_the_agent_folder() {
        let dir = agent(&[
            ("workspace/a.txt", b"inner"),
            ("a.txt", b"outer"),
            ("b.txt", b"b"),
        ]);
        let blocks = all(&dir, "@a.txt @b.txt @workspace/a.txt").unwrap();
        // `@workspace/a.txt` is the file that `@a.txt` already attached.
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[1]["resource"]["text"], "inner");
        assert_eq!(blocks[2]["resource"]["text"], "b");
    }

    #[test]
    fn mention_accepts_quotes_escapes_and_brackets() {
        let dir = agent(&[
            ("workspace/my file.txt", b"one"),
            ("workspace/b.txt", b"two"),
        ]);
        for prompt in [
            r#"see @"my file.txt", please"#,
            r"see @my\ file.txt",
            "see @'my file.txt'",
        ] {
            let blocks = all(&dir, prompt).unwrap();
            assert_eq!(blocks[1]["resource"]["text"], "one", "{prompt}");
            assert!(blocks[1]["resource"]["uri"]
                .as_str()
                .unwrap()
                .ends_with("/my%20file.txt"));
        }
        let blocks = all(&dir, "both (@b.txt).").unwrap();
        assert_eq!(blocks[1]["resource"]["text"], "two");
    }

    #[test]
    fn absolute_paths_must_stay_inside_the_agent_folder() {
        let dir = agent(&[]);
        let other = agent(&[("report.txt", b"far")]);
        let path = other.path().join("report.txt");
        assert!(error(&dir, &format!("check @{}", path.display())).contains("outside"));
        let blocks = all(&other, &format!("@{}", path.display())).unwrap();
        assert_eq!(blocks[1]["resource"]["text"], "far");
    }

    #[test]
    fn directories_and_missing_files_stay_text_in_a_mention() {
        let dir = agent(&[("agents/readme.txt", b"x")]);
        assert_eq!(all(&dir, "ask @agents and @workspace").unwrap().len(), 1);
    }

    #[test]
    fn images_need_the_image_capability() {
        let dir = agent(&[
            ("workspace/shot.png", PNG),
            ("workspace/photo.dat", b"\xff\xd8\xff\xe0"),
        ]);
        let blocks = all(&dir, "@shot.png what is this? @photo.dat").unwrap();
        assert_eq!(blocks[1]["type"], "image");
        assert_eq!(blocks[1]["mimeType"], "image/png");
        assert_eq!(
            STANDARD
                .decode(blocks[1]["data"].as_str().unwrap())
                .unwrap(),
            PNG
        );
        // The content decides the type, not the file name.
        assert_eq!(blocks[2]["mimeType"], "image/jpeg");

        let message = prepare(dir.path(), "@shot.png", false, true)
            .unwrap_err()
            .to_string();
        assert!(message.contains("does not accept images"), "{message}");
    }

    #[test]
    fn pdf_needs_embedded_context() {
        let dir = agent(&[("workspace/paper.pdf", b"%PDF-1.7\n\xe2\xe3\xcf\xd3")]);
        let blocks = all(&dir, "@paper.pdf").unwrap();
        assert_eq!(blocks[1]["resource"]["mimeType"], "application/pdf");
        assert!(blocks[1]["resource"]["blob"].is_string());

        let message = prepare(dir.path(), "@paper.pdf", true, false)
            .unwrap_err()
            .to_string();
        assert!(message.contains("does not accept PDF"), "{message}");
    }

    #[test]
    fn text_becomes_a_fenced_block_without_embedded_context() {
        let dir = agent(&[("workspace/a.md", b"```sh\nls\n```")]);
        let blocks = prepare(dir.path(), "@a.md", false, false).unwrap();
        assert_eq!(
            blocks[1],
            json!({"type": "text", "text": "Attached file workspace/a.md:\n````\n```sh\nls\n```\n````"})
        );
    }

    #[test]
    fn unsupported_binary_is_rejected() {
        let dir = agent(&[
            ("workspace/app.bin", b"\x7fELF\0\0\xff"),
            ("workspace/nul.txt", b"a\0b"),
        ]);
        assert!(error(&dir, "@app.bin").contains("unsupported binary file"));
        assert!(error(&dir, "@nul.txt").contains("unsupported binary file"));
    }

    #[test]
    fn credential_and_runtime_files_are_blocked() {
        let dir = agent(&[
            (".env", b"KEY=1"),
            (".agents/agent.toml", b"x"),
            ("workspace/.env.local", b"KEY=1"),
            ("workspace/server.pem", b"x"),
            ("workspace/.env.example", b"KEY="),
        ]);
        for prompt in ["@.env", "@.agents/agent.toml", "@.env.local", "@server.pem"] {
            assert!(
                error(&dir, prompt).contains("credential or runtime file"),
                "{prompt}"
            );
        }
        let env = dir.path().join(".env");
        assert!(error(&dir, &format!("@{}", env.display())).contains("credential"));
        assert_eq!(all(&dir, "@.env.example").unwrap().len(), 2);
    }

    #[test]
    fn relative_paths_stay_in_the_agent_folder() {
        let parent = tempfile::tempdir().unwrap();
        fs::write(parent.path().join("out.txt"), "out").unwrap();
        let root = parent.path().join("agent");
        fs::create_dir_all(root.join("workspace")).unwrap();
        let message = prepare(&root, "@../../out.txt", true, true)
            .unwrap_err()
            .to_string();
        assert!(message.contains("outside the agent folder"), "{message}");

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(parent.path().join("out.txt"), root.join("link.txt"))
                .unwrap();
            let message = prepare(&root, "@link.txt", true, true)
                .unwrap_err()
                .to_string();
            assert!(message.contains("outside the agent folder"), "{message}");
        }
    }

    #[test]
    fn size_and_count_are_bounded() {
        let big_text = vec![b'a'; MAX_TEXT as usize + 1];
        let mut big_image = PNG.to_vec();
        big_image.resize(MAX_FILE as usize + 1, 0);
        let mut image = PNG.to_vec();
        image.resize(4 * 1024 * 1024, 0);
        let mut files: Vec<(String, &[u8])> = vec![
            ("workspace/big.txt".into(), &big_text),
            ("workspace/big.png".into(), &big_image),
        ];
        files.extend((0..3).map(|n| (format!("workspace/{n}.png"), image.as_slice())));
        files.extend((0..=MAX_COUNT).map(|n| (format!("workspace/{n}.txt"), b"x".as_slice())));
        let files: Vec<(&str, &[u8])> = files.iter().map(|(n, b)| (n.as_str(), *b)).collect();
        let dir = agent(&files);

        assert!(error(&dir, "@big.txt").contains("at most 512 KiB"));
        assert!(error(&dir, "@big.png").contains("at most 5 MiB"));
        assert!(error(&dir, "@0.png @1.png @2.png").contains("larger than 10 MiB together"));
        let many: Vec<String> = (0..=MAX_COUNT).map(|n| format!("@{n}.txt")).collect();
        assert!(error(&dir, &many.join(" ")).contains("at most 10 attachments"));
    }
}
