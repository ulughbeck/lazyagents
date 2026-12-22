//! Install and resolve shared npm adapters. Native ACP commands bypass this module.
//!
//! Agents share releases under `~/.lazyagents/adapters/<package>/<version>`.
//! Installs lock the package directory, verify the staged release, then publish
//! it with a rename. Chats share a read lock on their release until the adapter exits.

use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use tokio::process::Command;

use super::{find_command, meets_floor, parse_version, Harness};
use crate::config::paths;

#[derive(Clone, Copy)]
pub struct AdapterSpec {
    pub package: &'static str,
    /// The verified release that setup and repair install into the shared cache.
    pub version: &'static str,
    /// The oldest tested release. Chat stops if the only adapter it finds is older.
    pub min_version: &'static str,
    /// Exclusive upper bound for fallback releases in the shared cache.
    pub max_exclusive: &'static str,
    /// Releases verified against ACP v2 preview. Others start with v1.
    pub preview_versions: &'static [&'static str],
    pub binary: &'static str,
}

impl AdapterSpec {
    /// The npm package specification for the pinned release.
    fn npm_package(&self) -> String {
        format!("{}@{}", self.package, self.version)
    }
}

/// Makes the pinned adapter release available in the shared cache and returns
/// its version. A valid cached release is reused without the network.
pub async fn install(harness: &dyn Harness) -> Result<Option<String>> {
    prepare(harness, false).await
}

/// Reinstalls the pinned adapter for `lazyagents repair` after validating it in staging.
pub async fn repair(harness: &dyn Harness) -> Result<Option<String>> {
    prepare(harness, true).await
}

async fn prepare(harness: &dyn Harness, replace: bool) -> Result<Option<String>> {
    let Some(adapter) = harness.adapter() else {
        return Ok(None);
    };
    let adapters = cache_dir()?;
    let release = release_dir(&adapters, &adapter, adapter.version);
    if replace || !valid_release(&release, &adapter, adapter.version) {
        let npm = find_command("npm").context("npm is required to install the ACP adapter")?;
        let input = crate::prompts::CancellationInput::new()?;
        let spinner = crate::progress::start("Preparing harness...".to_owned());
        let result = install_release(&npm, &adapters, &adapter, replace, &input).await;
        spinner.finish_and_clear();
        drop(input);
        result?;
    }
    Ok(Some(adapter.version.to_owned()))
}

/// Installs one release under the package lock. Another process may finish the same
/// release first, which makes this install unnecessary unless it replaces it.
async fn install_release(
    npm: &Path,
    adapters: &Path,
    adapter: &AdapterSpec,
    replace: bool,
    input: &crate::prompts::CancellationInput,
) -> Result<()> {
    let _lock = tokio::select! {
        biased;
        lock = PackageLock::acquire(adapters, adapter) => lock?,
        result = input.cancelled(true) => {
            result?;
            return Err(crate::prompts::Cancelled.into());
        }
    };
    let release = release_dir(adapters, adapter, adapter.version);
    if !replace && valid_release(&release, adapter, adapter.version) {
        return Ok(());
    }
    // Do not remove modules from under a running Node process. The package
    // lock serializes installers, while this lock only affects this version.
    let _exclusive = match File::open(&release) {
        Ok(file) => match file.try_lock() {
            Ok(()) => Some(file),
            Err(fs::TryLockError::WouldBlock) => bail!(
                "{} is in use. Close chats using this adapter before running repair.",
                adapter.npm_package()
            ),
            Err(fs::TryLockError::Error(error)) => return Err(error.into()),
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let staging = Staging::create(adapters, adapter)?;
    let package = adapter.npm_package();
    let child = npm_install(npm, &staging.path, &package)
        .spawn()
        .context("could not run npm")?;
    let pid = child.id();
    let output = child.wait_with_output();
    tokio::pin!(output);
    let output = tokio::select! {
        biased;
        result = &mut output => result.context("could not run npm")?,
        result = input.cancelled(true) => {
            // Stop npm and its children before the staging files are removed.
            if let Some(pid) = pid {
                unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGKILL); }
            }
            let _ = output.await;
            result?;
            return Err(crate::prompts::Cancelled.into());
        }
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let detail = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        if detail.is_empty() {
            bail!("npm could not install {package}");
        }
        bail!("npm could not install {package}: {detail}");
    }
    seal(&staging.path, adapter)?;
    staging.publish(adapters, adapter)?;
    Ok(())
}

fn npm_install(npm: &Path, prefix: &Path, package: &str) -> Command {
    let mut command = Command::new(npm);
    command
        .args([
            "install",
            "--ignore-scripts",
            "--no-audit",
            "--no-fund",
            "--package-lock=false",
            "--no-save",
            "--prefix",
        ])
        .arg(prefix)
        .arg(package)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .process_group(0);
    command
}

/// The agent-local adapter directory that lazyagents 0.2 and older installed.
fn adapter_runtime(root: &Path, harness: &dyn Harness) -> PathBuf {
    paths(root).runtime.join(format!("acp-{}", harness.id()))
}

fn resolve(root: &Path, harness: &dyn Harness, adapter: &AdapterSpec) -> Result<Resolved> {
    let local = adapter_runtime(root, harness);
    Ok(resolve_installed(&cache_dir()?, &local, adapter))
}

pub(super) struct Executable {
    pub path: PathBuf,
    pub version: String,
    pub lease: Option<File>,
}

/// Keep the exact release selected at startup for negotiation and /status.
pub(super) fn executable(root: &Path, harness: &dyn Harness) -> Result<Option<Executable>> {
    let Some(spec) = harness.adapter() else {
        return Ok(None);
    };
    let resolved = resolve(root, harness, &spec)?;
    let (path, version) = require_release(resolved, root, &spec)?;
    let release = release_dir(&cache_dir()?, &spec, &version);
    let lease = if path == binary(&release, &spec) {
        let file = File::open(&release)?;
        file.try_lock_shared()
            .context("ACP adapter is being repaired. Try again when repair finishes")?;
        // A repair may have published a replacement between open and lock.
        let locked = file.metadata()?;
        let current = fs::metadata(&release)?;
        if (locked.dev(), locked.ino()) != (current.dev(), current.ino())
            || !valid_release(&release, &spec, &version)
        {
            bail!("ACP adapter changed during startup. Start chat again.");
        }
        Some(file)
    } else {
        None
    };
    Ok(Some(Executable {
        path,
        version,
        lease,
    }))
}

fn require_release(
    resolved: Resolved,
    root: &Path,
    adapter: &AdapterSpec,
) -> Result<(PathBuf, String)> {
    match resolved {
        Resolved::Found { binary, version } => Ok((binary, version)),
        Resolved::TooOld(version) => bail!(
            "the ACP adapter {} {version} is older than {}; run `lazyagents repair` in {}",
            adapter.package,
            adapter.min_version,
            root.display()
        ),
        Resolved::Unreadable => bail!(
            "could not read the ACP adapter version; run `lazyagents repair` in {}",
            root.display()
        ),
        Resolved::Missing => bail!(
            "the ACP adapter is missing; run `lazyagents repair` in {}",
            root.display()
        ),
    }
}

/// Installs a missing adapter only after an interactive first-use choice.
/// A cached or agent-local adapter is used without the network.
pub async fn ensure(root: &Path, harness: &dyn Harness) -> Result<()> {
    super::require_runtime(harness)?;
    let Some(spec) = harness.adapter() else {
        return Ok(());
    };
    let resolved = resolve(root, harness, &spec)?;
    if matches!(resolved, Resolved::Found { .. }) {
        return Ok(());
    }
    if !crate::terminal::interactive() {
        if matches!(resolved, Resolved::Missing) {
            bail!(
                "the ACP adapter is missing; run `lazyagents repair` before using chat in a pipe"
            );
        }
        return require_release(resolved, root, &spec).map(drop);
    }
    let message = "Install the missing ACP adapter now";
    match crate::prompts::confirm(message, true) {
        Ok(true) => install(harness).await.map(drop),
        Err(error) if !error.is::<crate::prompts::Cancelled>() => Err(error),
        _ => bail!("chat needs the ACP adapter; run `lazyagents repair` when ready"),
    }
}

/// Written last into a release directory. A directory without it is not trusted.
const MARKER: &str = ".lazyagents-adapter.json";

fn cache_dir() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(|home| PathBuf::from(home).join(".lazyagents/adapters"))
        .context("HOME is not set, so lazyagents cannot find ~/.lazyagents")
}

/// Reads the version npm installed from the package manifest.
fn installed_version(prefix: &Path, package: &str) -> Result<String> {
    let path = prefix
        .join("node_modules")
        .join(package)
        .join("package.json");
    let contents = fs::read(&path).with_context(|| format!("could not read {}", path.display()))?;
    let manifest: Value = serde_json::from_slice(&contents)
        .with_context(|| format!("could not parse {}", path.display()))?;
    manifest["version"]
        .as_str()
        .map(str::to_owned)
        .with_context(|| format!("{} has no version", path.display()))
}

/// Where one adapter release is published.
fn release_dir(cache: &Path, spec: &AdapterSpec, version: &str) -> PathBuf {
    cache.join(spec.package).join(version)
}

/// The binary npm links for the adapter inside an install prefix.
fn binary(prefix: &Path, spec: &AdapterSpec) -> PathBuf {
    prefix.join("node_modules/.bin").join(spec.binary)
}

/// The adapter that a chat should run.
#[derive(Debug, PartialEq)]
enum Resolved {
    Found {
        binary: PathBuf,
        version: String,
    },
    /// Only adapters below the tested floor are installed.
    TooOld(String),
    /// An agent-local adapter exists but its version cannot be read.
    Unreadable,
    Missing,
}

/// Prefer the pinned release. Otherwise pick the newest compatible adapter
/// across the shared cache and the agent's legacy installation.
fn resolve_installed(cache: &Path, legacy: &Path, spec: &AdapterSpec) -> Resolved {
    let pinned = release_dir(cache, spec, spec.version);
    if valid_release(&pinned, spec, spec.version) {
        return Resolved::Found {
            binary: binary(&pinned, spec),
            version: spec.version.to_owned(),
        };
    }
    let mut best: Option<(Version, PathBuf, String)> = None;
    let mut consider = |version: String, prefix: PathBuf| {
        let Some(parsed) = parse_version(&version) else {
            return;
        };
        if best.as_ref().is_none_or(|(current, ..)| parsed > *current) {
            best = Some((parsed, prefix, version));
        }
    };
    if let Ok(entries) = fs::read_dir(cache.join(spec.package)) {
        for entry in entries.filter_map(|entry| entry.ok()) {
            let Ok(version) = entry.file_name().into_string() else {
                continue;
            };
            if in_range(&version, spec) && valid_release(&entry.path(), spec, &version) {
                consider(version, entry.path());
            }
        }
    }
    let mut legacy_state = Resolved::Missing;
    if legacy.exists() {
        // Earlier releases accepted any agent adapter at or above the floor.
        match installed_version(legacy, spec.package) {
            Ok(version) if !meets_floor(&version, spec.min_version) => {
                legacy_state = Resolved::TooOld(version);
            }
            Ok(version) if binary(legacy, spec).is_file() => consider(version, legacy.into()),
            Ok(_) => {}
            Err(_) => legacy_state = Resolved::Unreadable,
        }
    }
    match best {
        Some((_, prefix, version)) => Resolved::Found {
            binary: binary(&prefix, spec),
            version,
        },
        None => legacy_state,
    }
}

type Version = (u64, u64, u64, bool);

/// At or above the tested floor and below the first untested release above the compatible range.
fn in_range(version: &str, spec: &AdapterSpec) -> bool {
    meets_floor(version, spec.min_version) && !meets_floor(version, spec.max_exclusive)
}

/// A published release has its marker, the expected package version, and the binary.
fn valid_release(prefix: &Path, spec: &AdapterSpec, version: &str) -> bool {
    let marker = fs::read(prefix.join(MARKER))
        .ok()
        .and_then(|contents| serde_json::from_slice::<Value>(&contents).ok());
    let Some(marker) = marker else {
        return false;
    };
    marker["package"] == spec.package
        && marker["version"] == version
        && installed_version(prefix, spec.package).is_ok_and(|installed| installed == version)
        && binary(prefix, spec).is_file()
}

/// Checks a finished npm install and marks it as a complete release.
fn seal(prefix: &Path, spec: &AdapterSpec) -> Result<()> {
    let version = installed_version(prefix, spec.package)?;
    if version != spec.version {
        bail!(
            "npm installed {} {version}, but lazyagents needs {}",
            spec.package,
            spec.version
        );
    }
    let binary = binary(prefix, spec);
    if !binary.is_file() {
        bail!(
            "npm did not install the ACP adapter binary {}",
            binary.display()
        );
    }
    let marker = json!({"package": spec.package, "version": version, "binary": spec.binary});
    fs::write(prefix.join(MARKER), serde_json::to_vec_pretty(&marker)?)
        .context("could not mark the ACP adapter as installed")
}

/// A private temporary directory holds the install and any rollback copy.
/// Publication uses rename, so use the package directory as a fallback when
/// the system temp directory is unavailable or on another filesystem.
struct Staging {
    workspace: tempfile::TempDir,
    path: PathBuf,
}

impl Staging {
    fn create(cache: &Path, spec: &AdapterSpec) -> Result<Self> {
        let package = cache.join(spec.package);
        let device = fs::metadata(&package)?.dev();
        let mut builder = tempfile::Builder::new();
        builder
            .prefix(".lazyagents-")
            .permissions(fs::Permissions::from_mode(0o700));
        let temp = std::env::temp_dir();
        let workspace = if fs::metadata(&temp).is_ok_and(|m| m.dev() == device) {
            builder
                .tempdir_in(&temp)
                .or_else(|_| builder.tempdir_in(&package))
        } else {
            builder.tempdir_in(&package)
        }
        .context("could not create a temporary adapter directory")?;
        let path = workspace.path().join("install");
        fs::create_dir(&path)?;
        Ok(Self { workspace, path })
    }

    fn publish(self, cache: &Path, spec: &AdapterSpec) -> Result<PathBuf> {
        let release = release_dir(cache, spec, spec.version);
        let previous = self.workspace.path().join("previous");
        let had_previous = match fs::rename(&release, &previous) {
            Ok(()) => true,
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => {
                return Err(error).context("could not move the previous ACP adapter aside")
            }
        };
        if let Err(error) = fs::rename(&self.path, &release) {
            if had_previous {
                if let Err(restore) = fs::rename(&previous, &release) {
                    // Never drop the only remaining copy of the previous release.
                    let _ = self.workspace.keep();
                    bail!(
                        "could not publish the ACP adapter ({error}) or restore it ({restore}); the previous adapter is at {}",
                        previous.display()
                    );
                }
            }
            return Err(error).context("could not publish the ACP adapter");
        }
        Ok(release)
    }
}

/// Lock the package directory itself. All processes sharing the cache use the
/// same lock even when they have different temporary directories.
struct PackageLock {
    _file: File,
}

impl PackageLock {
    fn try_acquire(cache: &Path, spec: &AdapterSpec) -> Result<Option<Self>> {
        let path = cache.join(spec.package);
        fs::create_dir_all(&path)
            .with_context(|| format!("could not create {}", path.display()))?;
        let file =
            File::open(&path).with_context(|| format!("could not open {}", path.display()))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self { _file: file })),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(error)) => {
                Err(error).with_context(|| format!("could not lock {}", path.display()))
            }
        }
    }

    /// Waits while another lazyagents process installs this package.
    async fn acquire(cache: &Path, spec: &AdapterSpec) -> Result<Self> {
        loop {
            if let Some(lock) = Self::try_acquire(cache, spec)? {
                return Ok(lock);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::{all, get};

    #[test]
    fn pinned_adapters_are_inside_their_tested_range() {
        for harness in all() {
            let Some(adapter) = harness.adapter() else {
                continue;
            };
            assert!(meets_floor(adapter.version, adapter.min_version));
            assert!(!meets_floor(adapter.version, adapter.max_exclusive));
            assert_eq!(
                adapter.npm_package(),
                format!("{}@{}", adapter.package, adapter.version)
            );
        }
    }

    #[tokio::test]
    async fn native_acp_harnesses_do_not_install_an_adapter() {
        let root = tempfile::tempdir().unwrap();
        for harness in all().iter().copied().filter(|h| h.adapter().is_none()) {
            assert_eq!(install(harness).await.unwrap(), None);
            assert!(executable(root.path(), harness).unwrap().is_none());
        }
        assert!(!paths(root.path()).runtime.exists());
    }

    fn write_manifest(root: &Path, contents: &str) {
        let package = adapter_runtime(root, get("claude").unwrap())
            .join("node_modules/@agentclientprotocol/claude-agent-acp");
        fs::create_dir_all(&package).unwrap();
        fs::write(package.join("package.json"), contents).unwrap();
    }

    #[test]
    fn agent_adapters_from_earlier_releases_still_run() {
        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join("cache");
        let legacy = adapter_runtime(root.path(), get("claude").unwrap());
        let adapter = get("claude").unwrap().adapter().unwrap();
        let resolve = || resolve_installed(&cache, &legacy, &adapter);

        let error = require_release(resolve(), root.path(), &adapter).unwrap_err();
        assert!(error.to_string().contains("adapter is missing"), "{error}");

        write_manifest(root.path(), "invalid");
        let error = require_release(resolve(), root.path(), &adapter).unwrap_err();
        assert!(error.to_string().contains("could not read"), "{error}");
        assert!(error.to_string().contains("lazyagents repair"), "{error}");

        write_manifest(root.path(), r#"{"version":"0.106.9"}"#);
        let error = require_release(resolve(), root.path(), &adapter).unwrap_err();
        assert!(
            error.to_string().contains("0.106.9 is older than 0.107.0"),
            "{error}"
        );

        write_manifest(root.path(), r#"{"version":"0.107.1"}"#);
        let binary = binary(&legacy, &adapter);
        fs::create_dir_all(binary.parent().unwrap()).unwrap();
        fs::write(&binary, "").unwrap();
        assert_eq!(
            require_release(resolve(), root.path(), &adapter).unwrap(),
            (binary, "0.107.1".into())
        );
    }

    const SPEC: AdapterSpec = AdapterSpec {
        package: "@scope/test-acp",
        version: "1.4.0",
        min_version: "1.2.0",
        max_exclusive: "2.0.0",
        preview_versions: &[],
        binary: "test-acp",
    };

    fn write_release(prefix: &Path, version: &str, sealed: bool) {
        let package = prefix.join("node_modules/@scope/test-acp");
        fs::create_dir_all(&package).unwrap();
        fs::write(
            package.join("package.json"),
            format!(r#"{{"version":"{version}"}}"#),
        )
        .unwrap();
        fs::create_dir_all(prefix.join("node_modules/.bin")).unwrap();
        fs::write(binary(prefix, &SPEC), "#!/bin/sh\n").unwrap();
        if sealed {
            fs::write(
                prefix.join(MARKER),
                json!({"package": SPEC.package, "version": version}).to_string(),
            )
            .unwrap();
        }
    }

    #[test]
    fn prefers_the_pinned_release_then_the_newest_compatible_one() {
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path().join("adapters");
        let legacy = temp.path().join("legacy");
        assert_eq!(resolve_installed(&cache, &legacy, &SPEC), Resolved::Missing);

        write_release(&release_dir(&cache, &SPEC, "1.1.0"), "1.1.0", true);
        write_release(&release_dir(&cache, &SPEC, "2.0.0"), "2.0.0", true);
        write_release(&release_dir(&cache, &SPEC, "1.9.0"), "1.9.0", false);
        assert_eq!(resolve_installed(&cache, &legacy, &SPEC), Resolved::Missing);

        write_release(&release_dir(&cache, &SPEC, "1.3.0"), "1.3.0", true);
        write_release(&legacy, "1.3.5", false);
        assert_eq!(
            resolve_installed(&cache, &legacy, &SPEC),
            Resolved::Found {
                binary: binary(&legacy, &SPEC),
                version: "1.3.5".into()
            }
        );

        write_release(&release_dir(&cache, &SPEC, "1.5.0"), "1.5.0", true);
        write_release(&release_dir(&cache, &SPEC, "1.4.0"), "1.4.0", true);
        assert_eq!(
            resolve_installed(&cache, &legacy, &SPEC),
            Resolved::Found {
                binary: binary(&release_dir(&cache, &SPEC, "1.4.0"), &SPEC),
                version: "1.4.0".into()
            }
        );
    }

    #[test]
    fn reports_an_old_or_unreadable_agent_adapter() {
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path().join("adapters");
        let legacy = temp.path().join("legacy");
        write_release(&legacy, "1.0.0", false);
        assert_eq!(
            resolve_installed(&cache, &legacy, &SPEC),
            Resolved::TooOld("1.0.0".into())
        );
        fs::write(
            legacy.join("node_modules/@scope/test-acp/package.json"),
            "invalid",
        )
        .unwrap();
        assert_eq!(
            resolve_installed(&cache, &legacy, &SPEC),
            Resolved::Unreadable
        );
    }

    #[test]
    fn a_release_with_a_mismatched_marker_or_missing_binary_is_invalid() {
        let temp = tempfile::tempdir().unwrap();
        let release = release_dir(temp.path(), &SPEC, "1.4.0");
        write_release(&release, "1.4.0", true);
        assert!(valid_release(&release, &SPEC, "1.4.0"));
        assert!(!valid_release(&release, &SPEC, "1.4.1"));
        fs::remove_file(binary(&release, &SPEC)).unwrap();
        assert!(!valid_release(&release, &SPEC, "1.4.0"));
    }

    #[test]
    fn seal_requires_the_pinned_version_and_binary() {
        let temp = tempfile::tempdir().unwrap();
        write_release(temp.path(), "1.5.0", false);
        let error = seal(temp.path(), &SPEC).unwrap_err();
        assert!(error.to_string().contains("needs 1.4.0"), "{error}");
        write_release(temp.path(), "1.4.0", false);
        fs::remove_file(binary(temp.path(), &SPEC)).unwrap();
        let error = seal(temp.path(), &SPEC).unwrap_err();
        assert!(error.to_string().contains("binary"), "{error}");
        write_release(temp.path(), "1.4.0", false);
        seal(temp.path(), &SPEC).unwrap();
        assert!(valid_release(temp.path(), &SPEC, "1.4.0"));
    }

    #[test]
    fn publish_replaces_a_release_and_removes_the_workspace() {
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path();
        let release = release_dir(cache, &SPEC, SPEC.version);
        write_release(&release, SPEC.version, true);
        fs::write(release.join("old-only"), "old").unwrap();
        let staging = Staging::create(cache, &SPEC).unwrap();
        let workspace = staging.workspace.path().to_owned();
        assert_eq!(workspace.parent(), Some(std::env::temp_dir().as_path()));
        assert_eq!(fs::metadata(&workspace).unwrap().mode() & 0o777, 0o700);
        write_release(&staging.path, SPEC.version, false);
        seal(&staging.path, &SPEC).unwrap();
        assert_eq!(staging.publish(cache, &SPEC).unwrap(), release);
        assert!(valid_release(&release, &SPEC, SPEC.version));
        assert!(!release.join("old-only").exists());
        assert!(!workspace.exists());
    }

    #[test]
    fn failed_publish_restores_the_previous_release() {
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path();
        let release = release_dir(cache, &SPEC, SPEC.version);
        write_release(&release, SPEC.version, true);
        let staging = Staging::create(cache, &SPEC).unwrap();
        let workspace = staging.workspace.path().to_owned();
        fs::remove_dir(&staging.path).unwrap();
        assert!(staging.publish(cache, &SPEC).is_err());
        assert!(valid_release(&release, &SPEC, SPEC.version));
        assert!(!workspace.exists());
    }

    #[test]
    fn dropped_staging_is_removed() {
        let temp = tempfile::tempdir().unwrap();
        let _lock = PackageLock::try_acquire(temp.path(), &SPEC)
            .unwrap()
            .unwrap();
        let staging = Staging::create(temp.path(), &SPEC).unwrap();
        let path = staging.workspace.path().to_owned();
        drop(staging);
        assert!(!path.exists());
    }

    #[test]
    fn package_lock_is_exclusive_until_dropped() {
        let temp = tempfile::tempdir().unwrap();
        let lock = PackageLock::try_acquire(temp.path(), &SPEC).unwrap();
        assert!(lock.is_some());
        assert!(PackageLock::try_acquire(temp.path(), &SPEC)
            .unwrap()
            .is_none());
        drop(lock);
        assert!(PackageLock::try_acquire(temp.path(), &SPEC)
            .unwrap()
            .is_some());
    }
}
