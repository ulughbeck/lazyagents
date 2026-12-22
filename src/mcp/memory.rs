//! Markdown is the only memory store. Coordinate writers on the stable
//! directory inode, since an atomic save replaces the file itself.
use super::{read_text, require_directory};
use anyhow::{ensure, Context, Result};
use std::fs::File;
use std::io::Write;
use std::path::Path;

const LIMIT: usize = 16 * 1024;
const EMPTY: &str = "# Memory\n";

pub(crate) fn read(state: &Path) -> Result<String> {
    require_directory(state)?;
    read_text(&state.join("MEMORY.md"), LIMIT)
}

fn update(state: &Path, edit: impl FnOnce(&mut String) -> Result<()>) -> Result<String> {
    require_directory(state)?;
    let lock = File::open(state)?;
    lock.lock()?;
    let original = read(state)?;
    let mut next = original.clone();
    edit(&mut next)?;
    if next.trim().is_empty() {
        next = EMPTY.into();
    }
    if next == original {
        return Ok("Memory unchanged.".into());
    }
    ensure!(
        next.len() <= LIMIT,
        "Memory would exceed 16 KiB. Shorten existing notes first."
    );
    let mut temp = tempfile::NamedTempFile::new_in(state)?;
    temp.write_all(next.as_bytes())?;
    temp.as_file().sync_all()?;
    ensure!(
        read(state)? == original,
        "Memory changed. Read it again before editing."
    );
    temp.persist(state.join("MEMORY.md"))
        .context("could not save memory")?;
    Ok("Memory updated.".into())
}

fn validate(text: &str) -> Result<()> {
    ensure!(
        !text.trim().is_empty() && !text.contains('\0'),
        "Expected nonempty memory text."
    );
    ensure!(text.len() <= LIMIT, "Memory text exceeds 16 KiB.");
    Ok(())
}

pub(super) fn add(state: &Path, text: &str) -> Result<String> {
    validate(text)?;
    let text = text.trim().trim_start_matches("- ").trim();
    validate(text)?;
    ensure!(!text.contains(['\n', '\r']), "Add one memory per call.");
    update(state, |memory| {
        if !memory
            .lines()
            .any(|line| line.trim().trim_start_matches("- ") == text)
        {
            if !memory.is_empty() && !memory.ends_with('\n') {
                memory.push('\n');
            }
            memory.push_str(&format!("- {text}\n"));
        }
        Ok(())
    })
}

pub(super) fn edit(state: &Path, old: &str, new: &str) -> Result<String> {
    validate(old)?;
    if !new.is_empty() {
        validate(new)?;
    }
    update(state, |memory| {
        let start = memory
            .find(old)
            .context("No exact match. Read memory again.")?;
        ensure!(
            memory.rfind(old) == Some(start),
            "Ambiguous match. Include more surrounding text."
        );
        let mut end = start + old.len();
        let mut begin = start;
        if new.is_empty() {
            // Removing an entire bullet by its text should leave no empty marker.
            let line = memory[..start].rfind('\n').map_or(0, |i| i + 1);
            if matches!(&memory[line..start], "" | "- ")
                && (memory[end..].starts_with('\n') || end == memory.len())
            {
                begin = line;
                end += usize::from(end < memory.len());
            }
        }
        memory.replace_range(begin..end, new);
        Ok(())
    })
}
