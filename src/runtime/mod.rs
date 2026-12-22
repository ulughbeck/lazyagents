//! Locate installed executables, resolve adapters and prepare the ACP process.
pub mod adapters;
mod auth;
mod shell;

use std::env;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use crate::harness::{self, Harness, LaunchContext, LaunchOptions};
use anyhow::{bail, Context, Result};
pub(crate) use auth::{ensure_authentication, Authentication};
pub(crate) use shell::provider_env;

pub struct Launch {
    pub harness: &'static dyn Harness,
    pub adapter_lease: Option<std::fs::File>,
    pub adapter_version: Option<String>,
    pub program: PathBuf,
    pub options: LaunchOptions,
    pub elicitation: bool,
}

impl Launch {
    pub fn prefer_preview(&self) -> bool {
        match (self.harness.adapter(), self.adapter_version.as_deref()) {
            (Some(spec), Some(version)) => spec.preview_versions.contains(&version),
            _ => false,
        }
    }
}

pub fn require_runtime(harness: &dyn Harness) -> Result<PathBuf> {
    find_command(harness.runtime_command()).with_context(|| {
        format!(
            "{} is not installed or is not on PATH",
            harness.display_name()
        )
    })
}

pub fn find_command(name: &str) -> Option<PathBuf> {
    let candidate = Path::new(name);
    if candidate.components().count() > 1 && candidate.is_file() {
        return Some(candidate.to_path_buf());
    }
    env::var_os("PATH").and_then(|path| {
        env::split_paths(&path)
            .map(|directory| directory.join(name))
            .find(|candidate| candidate.is_file())
    })
}

pub fn any_variable_set(names: &[&str]) -> bool {
    names
        .iter()
        .any(|name| env::var_os(name).is_some_and(|value| !value.is_empty()))
}

/// Parses `major.minor.patch`. A prerelease sorts before its release.
fn parse_version(version: &str) -> Option<(u64, u64, u64, bool)> {
    let version = version.trim().trim_start_matches('v');
    let version = version.split_once('+').map_or(version, |(core, _)| core);
    let (core, release) = match version.split_once('-') {
        Some((core, _)) => (core, false),
        None => (version, true),
    };
    let mut parts = core.split('.').map(str::parse::<u64>);
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(Ok(major)), Some(Ok(minor)), Some(Ok(patch)), None) => {
            Some((major, minor, patch, release))
        }
        _ => None,
    }
}

fn meets_floor(version: &str, floor: &str) -> bool {
    matches!(
        (parse_version(version), parse_version(floor)),
        (Some(version), Some(floor)) if version >= floor
    )
}

/// Rejects a native ACP runtime older than the release lazyagents was verified with.
fn check_runtime_version(name: &str, runtime_path: &Path, floor: &str) -> Result<()> {
    // An unknown version is allowed: the session start reports real failures.
    let Some(version) = runtime_version(runtime_path) else {
        return Ok(());
    };
    if !meets_floor(&version, floor) {
        bail!(
            "{name} {version} is older than {floor}, the oldest release lazyagents supports. Update {name} and try again"
        );
    }
    Ok(())
}

/// Runs `<runtime> --version` and returns the first version number it prints.
fn runtime_version(runtime_path: &Path) -> Option<String> {
    let output = probe_output(
        std::process::Command::new(runtime_path).arg("--version"),
        std::time::Duration::from_secs(5),
    )?;
    output
        .split_whitespace()
        .find(|word| parse_version(word).is_some())
        .map(|word| word.trim_start_matches('v').to_owned())
}

fn probe_output(
    command: &mut std::process::Command,
    timeout: std::time::Duration,
) -> Option<String> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    // Shell startup can leave a background process holding the write end.
    // Once the probe exits, consume only the output already in the pipe.
    use rustix::fs::{fcntl_getfl, fcntl_setfl, OFlags};
    let mut stdout = child.stdout.take()?;
    fcntl_setfl(&stdout, fcntl_getfl(&stdout).ok()? | OFlags::NONBLOCK).ok()?;
    let mut output = String::new();
    match io::Read::read_to_string(&mut stdout, &mut output) {
        Err(e) if e.kind() != io::ErrorKind::WouldBlock => None,
        _ => Some(output),
    }
}

pub fn launch(root: &Path, harness_id: &str, instruction: &str) -> Result<Launch> {
    let harness = harness::get(harness_id)?;
    let runtime_path = find_command(harness.runtime_command()).with_context(|| {
        format!(
            "{} is no longer installed or is not on PATH",
            harness.display_name()
        )
    })?;
    if let Some(floor) = harness.min_runtime_version() {
        check_runtime_version(harness.display_name(), &runtime_path, floor)?;
    }
    let adapter = adapters::executable(root, harness)?;
    let mut options = harness.launch_options(LaunchContext {
        root,
        runtime_path: &runtime_path,
        instruction,
    })?;
    let (program, adapter_version, adapter_lease) = if let Some(adapter) = adapter {
        let node = find_command("node").context("node is required to run the ACP adapter")?;
        check_runtime_version("Node.js", &node, "22.19.0")?;
        options.args.insert(0, adapter.path.into_os_string());
        (node, Some(adapter.version), adapter.lease)
    } else {
        (runtime_path, None, None)
    };
    Ok(Launch {
        adapter_version,
        adapter_lease,
        harness,
        program,
        options,
        elicitation: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn versions_compare_numerically_and_prereleases_sort_first() {
        assert!(meets_floor("0.76.0", "0.76.0"));
        assert!(meets_floor("0.100.0", "0.76.0"));
        assert!(meets_floor("2.0.0", "1.11.0"));
        assert!(meets_floor("v1.11.1+build.5", "1.11.0"));
        assert!(meets_floor("1.12.0-rc.1", "1.11.0"));
        assert!(!meets_floor("0.9.0", "0.76.0"));
        assert!(!meets_floor("1.11.0-beta.2", "1.11.0"));
        assert!(!meets_floor("1.11", "1.11.0"));
        assert!(!meets_floor("latest", "1.11.0"));
    }

    #[test]
    fn runtime_version_reads_the_first_version_number() {
        let root = tempfile::tempdir().unwrap();
        let runtime = root.path().join("runtime");
        fs::write(&runtime, "#!/bin/sh\necho 'Runtime CLI v1.5.15 (abc)'\n").unwrap();
        fs::set_permissions(
            &runtime,
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
        assert_eq!(runtime_version(&runtime).as_deref(), Some("1.5.15"));
        assert_eq!(runtime_version(&root.path().join("missing")), None);
    }
}
