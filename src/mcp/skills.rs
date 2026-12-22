//! Filesystem access shared by the MCP tools and the chat's skill catalog.
//! Resolve one component at a time relative to an open directory. In particular,
//! swapping a references directory for a symlink cannot redirect an open.
use super::read_regular;
use anyhow::{ensure, Context, Result};
use rustix::fs::{self, AtFlags, Mode, OFlags};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::Write;
use std::path::Path;

const LIMIT: usize = 32 * 1024;
const MAIN: &str = "SKILL.md";

fn valid_component(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && !name.contains(['/', '\\'])
        && !name.chars().any(char::is_control)
}

fn child(dir: &File, name: &str, flags: OFlags) -> Result<File> {
    ensure!(
        valid_component(name),
        "Expected a local name without path separators or hidden components."
    );
    Ok(fs::openat(
        dir,
        name,
        flags | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )?
    .into())
}

fn root(directory: &Path) -> Result<File> {
    let state = File::from(fs::open(
        directory
            .parent()
            .context("Missing agent state directory")?,
        OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    child(&state, "skills", OFlags::DIRECTORY)
}

fn folder(directory: &Path, name: &str) -> Result<File> {
    child(&root(directory)?, name, OFlags::DIRECTORY)
}

fn main_text(folder: &File) -> Result<String> {
    read_regular(child(folder, MAIN, OFlags::RDONLY)?, LIMIT)
}

pub(super) fn read(directory: &Path, name: &str, path: Option<&str>) -> Result<String> {
    let mut folder = folder(directory, name)?;
    let path = path.unwrap_or(MAIN);
    ensure!(
        !crate::sensitive::sensitive(Path::new(path)),
        "Credential and runtime files are unavailable."
    );
    let mut parts = path.split('/');
    let file = parts.next_back().context("Expected a file path.")?;
    if path != MAIN {
        // Require a real skill even for an explicit companion-file request.
        main_text(&folder)?;
    }
    for part in parts {
        folder = child(&folder, part, OFlags::DIRECTORY)?;
    }
    read_regular(child(&folder, file, OFlags::RDONLY)?, LIMIT)
}

#[derive(Default, Deserialize)]
struct Header {
    name: Option<String>,
    description: Option<String>,
    #[serde(flatten)]
    extra: BTreeMap<String, serde_json::Value>,
}

/// Leave hand-written Markdown and YAML formatting intact, including CRLF.
fn parse(text: &str) -> Result<(Header, &str)> {
    let text = text.trim_start_matches('\u{feff}');
    let Some(rest) = text
        .strip_prefix("---\n")
        .or_else(|| text.strip_prefix("---\r\n"))
    else {
        return Ok((Header::default(), text));
    };
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        if matches!(line.trim_end(), "---" | "...") {
            let header = serde_saphyr::from_str(&rest[..offset])
                .context("Invalid SKILL.md front matter.")?;
            return Ok((header, &rest[offset + line.len()..]));
        }
        offset += line.len();
    }
    anyhow::bail!("Unclosed SKILL.md front matter.")
}

fn description(text: &str) -> String {
    // Do not push instruction text into change notifications for a legacy
    // skill that has no description. It is still searchable by its body.
    let (header, _) = parse(text).unwrap_or_default();
    header
        .description
        .as_deref()
        .unwrap_or_default()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(1024)
        .collect()
}

#[derive(Serialize)]
pub(super) struct Summary {
    name: String,
    description: String,
}

pub(super) fn list(directory: &Path, query: &str) -> Result<Vec<Summary>> {
    ensure!(query.len() <= 1024, "Search query too long.");
    let query = query.to_lowercase();
    let mut results = Vec::new();
    visit(directory, |name, file| {
        if let Ok(text) = read_regular(file, LIMIT) {
            let description = description(&text);
            if !query.is_empty() {
                let haystack = format!("{name}\n{description}\n{text}").to_lowercase();
                if !query.split_whitespace().all(|word| haystack.contains(word)) {
                    return;
                }
            }
            results.push(Summary { name, description });
        }
    })?;
    results.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(results)
}

/// Ignore incomplete skills and links. A single bad entry must not hide the rest.
fn visit(directory: &Path, mut f: impl FnMut(String, File)) -> Result<()> {
    if !directory.try_exists()? {
        return Ok(());
    }
    let root = root(directory)?;
    for item in fs::Dir::read_from(&root)? {
        let item = item?;
        let Ok(name) = item.file_name().to_str() else {
            continue;
        };
        let Ok(folder) = child(&root, name, OFlags::DIRECTORY) else {
            continue;
        };
        let Ok(file) = child(&folder, MAIN, OFlags::RDONLY) else {
            continue;
        };
        f(name.to_owned(), file);
    }
    Ok(())
}

#[derive(Clone)]
pub(crate) struct Entry {
    pub description: String,
    pub fingerprint: u64,
}
pub(crate) type Catalog = BTreeMap<String, Entry>;

/// Only parse new or changed SKILL.md files. The fingerprint suppresses
/// spurious change notices for saves that leave the contents identical.
pub(crate) fn snapshot(directory: &Path, previous: &Catalog) -> Result<Catalog> {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut catalog = Catalog::new();
    visit(directory, |name, file| {
        // Metadata can be identical across same-length edits on coarse clocks.
        let Ok(text) = read_regular(file, LIMIT) else {
            return;
        };
        let mut digest = DefaultHasher::new();
        text.hash(&mut digest);
        let fingerprint = digest.finish();
        let entry = previous
            .get(&name)
            .filter(|e| e.fingerprint == fingerprint)
            .cloned()
            .unwrap_or_else(|| Entry {
                description: description(&text),
                fingerprint,
            });
        catalog.insert(name, entry);
    })?;
    Ok(catalog)
}

fn validate_description(description: &str) -> Result<()> {
    ensure!(
        !description.trim().is_empty()
            && description.chars().count() <= 1024
            && !description
                .chars()
                .any(|c| c.is_control() && !c.is_whitespace()),
        "Expected a description of 1-1024 characters."
    );
    Ok(())
}

pub(super) fn create(
    directory: &Path,
    name: &str,
    description: &str,
    instructions: &str,
) -> Result<String> {
    ensure!(
        (1..=64).contains(&name.len())
            && name.split('-').all(|s| !s.is_empty()
                && s.bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())),
        "Use 1-64 lowercase letters or digits, separating words with single hyphens."
    );
    let description = description.trim();
    validate_description(description)?;
    ensure!(
        !description.chars().any(char::is_control),
        "Use a single-line description."
    );
    ensure!(
        !instructions.trim().is_empty() && !instructions.contains('\0'),
        "Expected skill instructions."
    );
    let content = format!(
        "---\nname: {}\ndescription: {}\n---\n\n{}\n",
        name,
        serde_json::to_string(description)?,
        instructions.trim()
    );
    ensure!(content.len() <= LIMIT, "Skill exceeds 32 KiB.");
    std::fs::create_dir_all(directory)?;
    let root = root(directory)?;
    fs::mkdirat(&root, name, Mode::RWXU)
        .context("Cannot create skill. Choose a new name without an existing folder.")?;
    let folder = child(&root, name, OFlags::DIRECTORY)?;
    if let Err(e) = save(&folder, &content, None) {
        let _ = fs::unlinkat(&root, name, AtFlags::REMOVEDIR);
        return Err(e);
    }
    Ok(format!(
        "Created {name}. Its instructions are available now via skill_read."
    ))
}

pub(super) fn edit(directory: &Path, name: &str, old: &str, new: &str) -> Result<String> {
    ensure!(
        !old.trim().is_empty() && !new.contains('\0') && new.len() <= LIMIT,
        "Expected a nonempty match and a text replacement."
    );
    let folder = folder(directory, name)?;
    folder.lock()?;
    let original = main_text(&folder)?;
    let start = original
        .find(old)
        .context("No exact match. Read the current skill before editing.")?;
    ensure!(
        original.rfind(old) == Some(start),
        "Ambiguous match. Include more surrounding text."
    );
    let updated = original.replacen(old, new, 1);
    ensure!(updated.len() <= LIMIT, "Skill exceeds 32 KiB.");
    let (before, _) = parse(&original)?;
    let (after, body) = parse(&updated)?;
    ensure!(!body.trim().is_empty(), "A skill needs instructions.");
    ensure!(
        before.name == after.name && before.extra == after.extra,
        "Only the description and instructions may change."
    );
    if before.description != after.description {
        validate_description(after.description.as_deref().unwrap_or_default())?;
    }
    if original == updated {
        return Ok("Skill unchanged.".into());
    }
    save(&folder, &updated, Some(&original))?;
    Ok(format!(
        "Updated {name}. Use skill_read for its current instructions."
    ))
}

/// Stage next to SKILL.md, recheck the original under the directory lock and
/// publish atomically. On create, a racing writer must never be overwritten.
fn save(folder: &File, text: &str, original: Option<&str>) -> Result<()> {
    let tmp = format!(".{}.tmp", uuid::Uuid::now_v7());
    let mut file = File::from(fs::openat(
        folder,
        tmp.as_str(),
        OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?);
    let result = (|| -> Result<()> {
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        if let Some(original) = original {
            ensure!(
                main_text(folder)? == original,
                "Skill changed during edit. Read it again."
            );
            fs::renameat(folder, tmp.as_str(), folder, MAIN)?;
        } else {
            fs::linkat(folder, tmp.as_str(), folder, MAIN, AtFlags::empty())?;
        }
        Ok(())
    })();
    if original.is_none() || result.is_err() {
        let _ = fs::unlinkat(folder, tmp.as_str(), AtFlags::empty());
    }
    result
}
