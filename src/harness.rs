//! Supported harnesses and the behavior each one supplies.
mod antigravity;
mod claude;
mod codex;
mod opencode;
mod pi;

use std::collections::BTreeMap;
use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use crate::runtime::{adapters::AdapterSpec, find_command, Authentication};
use anyhow::{Context, Result};
use serde_json::Value;

pub struct LaunchContext<'a> {
    pub root: &'a Path,
    pub runtime_path: &'a Path,
    pub instruction: &'a str,
}

#[derive(Default)]
pub struct LaunchOptions {
    pub args: Vec<OsString>,
    pub env: BTreeMap<String, String>,
    pub remove_env: &'static [&'static str],
    pub session_meta: Option<Value>,
    /// Removed even when the adapter fails before startup verification.
    pub startup_marker: Option<tempfile::TempPath>,
    /// Instructions sent with the standard ACP `systemPrompt` field.
    pub system_prompt: Option<String>,
}

/// Some harnesses report provider failures outside ACP's error responses.
/// A monitor belongs to one prompt, starting before its first wire message.
pub trait ProviderMonitor: Send {
    fn read_error(&mut self) -> Option<ProviderFailure>;
    fn update_error(&self, update: &Value) -> Option<String>;
}

pub struct ProviderFailure {
    pub message: String,
    pub permanent: bool,
}

/// All provider-specific behavior needed to run one ACP harness.
pub trait Harness: Sync {
    fn id(&self) -> &'static str;
    /// Whether native resume can retain old instructions despite a new prompt.
    fn retains_instructions_on_resume(&self) -> bool {
        false
    }

    fn display_name(&self) -> &'static str;
    fn runtime_command(&self) -> &'static str;
    fn adapter(&self) -> Option<AdapterSpec> {
        None
    }
    fn authentication(&self) -> Option<Authentication> {
        None
    }
    fn launch_options(&self, context: LaunchContext<'_>) -> Result<LaunchOptions>;

    /// Finalize native session settings after the built-in tools are added.
    fn prepare_session(
        &self,
        _options: &mut LaunchOptions,
        _servers: &mut Vec<Value>,
        _resume: Option<&str>,
    ) -> Result<()> {
        Ok(())
    }

    fn verify_startup(&self, _options: &LaunchOptions) -> Result<()> {
        Ok(())
    }

    fn normalize_tool(&self, _call: &mut Value) {}

    /// The adapter bypasses ACP permissions for the built-in MCP tools.
    fn needs_builtin_approval(&self) -> bool {
        false
    }

    fn resets_model_on_resume(&self) -> bool {
        false
    }

    fn session_error_hint(&self, _code: i64) -> Option<&'static str> {
        None
    }

    fn monitor(&self, _root: &Path, _session: &str) -> Option<Box<dyn ProviderMonitor>> {
        None
    }

    /// Saved approvals match the tool name instead of the exact request.
    fn approves_tool_names(&self) -> bool {
        false
    }

    /// The adapter's own "always allow" choice lasts only for the session.
    fn always_allow_is_session_only(&self) -> bool {
        false
    }

    /// The oldest native runtime release that works, read from `--version`.
    fn min_runtime_version(&self) -> Option<&'static str> {
        None
    }
}

const HARNESSES: &[&dyn Harness] = &[
    &codex::CODEX,
    &claude::CLAUDE,
    &opencode::OPENCODE,
    &antigravity::ANTIGRAVITY,
    &pi::PI,
];

/// Every supported harness, in the order setup offers them.
pub fn all() -> &'static [&'static dyn Harness] {
    HARNESSES
}

pub fn get(id: &str) -> Result<&'static dyn Harness> {
    HARNESSES
        .iter()
        .copied()
        .find(|harness| harness.id() == id)
        .with_context(|| format!("unsupported harness {id:?}"))
}

pub fn installed() -> Vec<&'static dyn Harness> {
    HARNESSES
        .iter()
        .copied()
        .filter(|harness| find_command(harness.runtime_command()).is_some())
        .collect()
}

fn local_skills(directory: &Path) -> Result<Vec<String>> {
    if !directory.is_dir() {
        return Ok(Vec::new());
    }
    let mut skills = fs::read_dir(directory)?
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().join("SKILL.md").is_file())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect::<Vec<_>>();
    skills.sort();
    Ok(skills)
}

/// The owner's harness configuration directory: `$variable`, else `~/<default>`.
fn owner_directory(variable: &str, default: &str) -> Option<PathBuf> {
    env::var_os(variable)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(default)))
}

/// Links an owner file into the private runtime unless the runtime has its own copy.
fn link_file(source: Option<PathBuf>, destination: &Path) -> Result<()> {
    let source = source.filter(|path| path.is_file());
    if destination.is_symlink() {
        let Some(source) = source else {
            fs::remove_file(destination)?;
            return Ok(());
        };
        if fs::read_link(destination)? != source {
            let staging =
                tempfile::tempdir_in(destination.parent().context("missing runtime directory")?)?;
            let link = staging.path().join("new");
            std::os::unix::fs::symlink(source, &link)?;
            fs::rename(link, destination)?;
        }
    } else if let Some(source) = source.filter(|_| !destination.exists()) {
        std::os::unix::fs::symlink(&source, destination)
            .with_context(|| format!("could not link {}", source.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn registry_ids_are_unique_and_resolvable() {
        let ids = all()
            .iter()
            .map(|harness| harness.id())
            .collect::<BTreeSet<_>>();
        assert_eq!(ids.len(), all().len());
        for id in ids {
            assert_eq!(get(id).unwrap().id(), id);
        }
        assert!(get("antigravity").unwrap().adapter().is_none());
    }

    #[test]
    fn link_file_replaces_a_dangling_link() {
        let root = tempfile::tempdir().unwrap();
        let destination = root.path().join("auth.json");
        std::os::unix::fs::symlink(root.path().join("removed.json"), &destination).unwrap();
        let source = root.path().join("source.json");
        fs::write(&source, "{}").unwrap();

        link_file(Some(source.clone()), &destination).unwrap();

        assert_eq!(fs::read_link(&destination).unwrap(), source);
        let next = root.path().join("next.json");
        fs::write(&next, "new account").unwrap();
        link_file(Some(next.clone()), &destination).unwrap();
        assert_eq!(fs::read_link(&destination).unwrap(), next);
        link_file(None, &destination).unwrap();
        assert!(!destination.is_symlink());
        fs::write(&destination, "private").unwrap();
        link_file(Some(source), &destination).unwrap();
        assert_eq!(fs::read_to_string(&destination).unwrap(), "private");
    }
}
