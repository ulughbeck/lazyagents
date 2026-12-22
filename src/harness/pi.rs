use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use serde_json::{json, Map, Value};

use crate::config::paths;

use super::{owner_directory, AdapterSpec, Harness, LaunchContext, LaunchOptions};

// Pi only lets an in-process extension stop a tool before execution. Keep
// this bridge small: pi-acp forwards confirm() to the Rust permission policy.
// Deny on cancellation, disconnect, or any response other than explicit yes.
const PERMISSION_HOOK: &str = r#"import { writeFileSync } from "node:fs";

export default function (pi) {
  pi.on("tool_call", async (event, ctx) => {
    try {
      const title = "Lazyagents tool: " + event.toolName;
      if (await ctx.ui.confirm(title, JSON.stringify(event.input)) === true) return;
    } catch {}
    return { block: true, reason: "Permission denied" };
  });
  const ready = process.env.LAZYAGENTS_PI_READY;
  if (ready) writeFileSync(ready, "", { mode: 0o600 });
}
"#;

pub static PI: Pi = Pi;

pub struct Pi;

impl Harness for Pi {
    fn id(&self) -> &'static str {
        "pi"
    }

    fn display_name(&self) -> &'static str {
        "Pi"
    }

    fn runtime_command(&self) -> &'static str {
        "pi"
    }

    fn adapter(&self) -> Option<AdapterSpec> {
        Some(AdapterSpec {
            package: "pi-acp",
            version: "0.0.36",
            min_version: "0.0.36",
            max_exclusive: "0.1.0",
            preview_versions: &[],
            binary: "pi-acp",
        })
    }

    fn prepare_session(
        &self,
        options: &mut LaunchOptions,
        servers: &mut Vec<Value>,
        _resume: Option<&str>,
    ) -> Result<()> {
        let dir = options
            .env
            .get("PI_CODING_AGENT_DIR")
            .context("missing Pi agent directory")?;
        configure_mcp(Path::new(dir), servers)?;
        servers.clear();
        Ok(())
    }

    fn verify_startup(&self, options: &LaunchOptions) -> Result<()> {
        let ready = options
            .startup_marker
            .as_ref()
            .context("missing Pi permission hook marker")?;
        fs::remove_file(ready)
            .context("Pi did not load the permission hook. Update Pi before using this adapter")
    }

    /// pi-acp transports the private permission hook through a generic confirm
    /// dialog. Restore tool identity and structured input for preview and saved rules.
    fn normalize_tool(&self, call: &mut Value) {
        if call["rawInput"]["method"] != "confirm" {
            return;
        }
        let Some(name) = call["title"]
            .as_str()
            .and_then(|s| s.strip_prefix("Lazyagents tool: "))
            .map(str::to_owned)
        else {
            return;
        };
        let Some(input) = call["rawInput"]["message"]
            .as_str()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
        else {
            return;
        };
        call["name"] = name.clone().into();
        call["title"] = name.into();
        call["rawInput"] = input;
    }

    fn approves_tool_names(&self) -> bool {
        true
    }

    fn always_allow_is_session_only(&self) -> bool {
        true
    }

    fn launch_options(&self, context: LaunchContext<'_>) -> Result<LaunchOptions> {
        let agent_paths = paths(context.root);
        let runtime = agent_paths.runtime.join(self.id());
        let agent_dir = runtime.join("rpc");
        let private_home = runtime.join("home");
        let session_dir = runtime.join("sessions");
        fs::create_dir_all(&agent_dir)?;
        fs::create_dir_all(&private_home)?;
        fs::create_dir_all(&session_dir)?;
        let source_agent_dir = owner_directory("PI_CODING_AGENT_DIR", ".pi/agent")
            .map(|path| {
                let path = match (path.strip_prefix("~"), std::env::var_os("HOME")) {
                    (Ok(relative), Some(home)) => Path::new(&home).join(relative),
                    _ => path,
                };
                std::path::absolute(path)
            })
            .transpose()?;
        link_profile(source_agent_dir.as_deref(), &agent_dir)?;
        if let Some(source) = &source_agent_dir {
            copy_model_catalog(
                &source.join("models-store.json"),
                &agent_dir.join("models-store.json"),
            )?;
        }
        fs::write(
            agent_dir.join("APPEND_SYSTEM.md"),
            format!("{}\n", context.instruction.trim_end()),
        )
        .context("could not prepare the Pi system prompt")?;

        let mut options = LaunchOptions {
            env: crate::runtime::provider_env(self.runtime_command()),
            ..LaunchOptions::default()
        };
        options
            .env
            .insert("HOME".into(), private_home.display().to_string());
        options.env.insert(
            "PI_CODING_AGENT_DIR".into(),
            agent_dir.display().to_string(),
        );
        options.env.insert(
            "PI_CODING_AGENT_SESSION_DIR".into(),
            session_dir.display().to_string(),
        );
        prepare_settings(
            &agent_dir,
            &session_dir,
            &agent_paths.skills,
            source_agent_dir.as_deref(),
        )?;
        options.env.insert(
            "PI_ACP_PI_COMMAND".into(),
            context.runtime_path.display().to_string(),
        );
        options
            .env
            .insert("PI_SKIP_VERSION_CHECK".into(), "1".into());
        let marker = tempfile::TempPath::try_from_path(
            agent_dir.join(format!(".ready-{}", uuid::Uuid::now_v7())),
        )?;
        options
            .env
            .insert("LAZYAGENTS_PI_READY".into(), marker.display().to_string());
        options.startup_marker = Some(marker);
        Ok(options)
    }
}

/// A different PI_CODING_AGENT_DIR must not leave the previous profile's
/// credentials or extensions active. Preserve files created locally by Pi.
fn link_profile(owner: Option<&Path>, agent: &Path) -> Result<()> {
    for name in ["auth.json", "models.json", "extensions", "npm", "git"] {
        let link = agent.join(name);
        let target = owner.map(|dir| dir.join(name)).filter(|path| {
            if name.ends_with(".json") {
                path.is_file()
            } else {
                path.is_dir()
            }
        });
        if name.ends_with(".json") {
            // A signed-out Pi creates an empty placeholder on its first run.
            if name == "auth.json"
                && target.is_some()
                && !link.is_symlink()
                && link.is_file()
                && fs::read(&link)
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                    == Some(json!({}))
            {
                fs::remove_file(&link)?;
            }
            super::link_file(target, &link)?;
            continue;
        }
        if link.is_symlink() {
            if target.as_deref() == Some(fs::read_link(&link)?.as_path()) {
                continue;
            }
            fs::remove_file(&link)?;
        } else if link.exists() {
            continue;
        }
        if let Some(target) = target {
            std::os::unix::fs::symlink(&target, &link)
                .with_context(|| format!("could not link Pi profile path {}", target.display()))?;
        }
    }
    Ok(())
}

/// Let Pi discover the owner's extensions and installed packages, while keeping
/// prompts, skills, trust decisions, MCP configuration and sessions agent-local.
fn prepare_settings(
    agent: &Path,
    sessions: &Path,
    skills: &Path,
    source: Option<&Path>,
) -> Result<()> {
    let hook = agent.join("lazyagents-permissions.js");
    write_private(&hook, PERMISSION_HOOK.as_bytes())?;
    let mut settings = json!({
        "quietStartup": true,
        "sessionDir": sessions,
        "skills": [skills],
        "extensions": [hook],
    });
    if let Some(owner) = source {
        let path = owner.join("settings.json");
        let user: Value = match fs::read(&path) {
            Ok(contents) => serde_json::from_slice(&contents)
                .with_context(|| format!("invalid Pi settings in {}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({}),
            Err(e) => return Err(e).with_context(|| format!("could not read {}", path.display())),
        };
        for key in [
            "defaultProvider",
            "defaultModel",
            "defaultThinkingLevel",
            "modelThinkingLevels",
            "enabledModels",
            "transport",
            "httpProxy",
            "httpIdleTimeoutMs",
            "websocketConnectTimeoutMs",
        ] {
            if let Some(value) = user.get(key) {
                settings[key] = value.clone();
            }
        }
        let extensions = settings["extensions"].as_array_mut().unwrap();
        for entry in user["extensions"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            // Keep Pi's enable/disable patterns relative to the linked extensions directory.
            let (prefix, path) = match entry.as_bytes().first() {
                Some(b'!' | b'+' | b'-') => entry.split_at(1),
                _ => ("", entry),
            };
            if path.starts_with("builtin:")
                || Path::new(path).starts_with("extensions")
                || (prefix == "!" && !path.contains('/'))
            {
                extensions.push(entry.into());
            } else {
                extensions.push(format!("{prefix}{}", owner_path(owner, path).display()).into());
            }
        }
        // A broad user exclusion like !*.js must not suppress the approval hook.
        extensions.push(format!("+{}", hook.display()).into());
        let mut packages = Vec::new();
        for entry in user["packages"].as_array().into_iter().flatten() {
            let Some(source) = entry.as_str().or_else(|| entry["source"].as_str()) else {
                continue;
            };
            let mut package = json!({"source":source,"skills":[],"prompts":[],"themes":[]});
            if !source.contains(':') {
                package["source"] = json!(owner_path(owner, source));
            }
            for key in ["extensions", "autoload"] {
                if let Some(value) = entry.get(key) {
                    package[key] = value.clone();
                }
            }
            packages.push(package);
        }
        settings["packages"] = packages.into();
    }
    write_private(
        &agent.join("settings.json"),
        &serde_json::to_vec_pretty(&settings)?,
    )
}

fn owner_path(owner: &Path, path: &str) -> std::path::PathBuf {
    if let (Some(home), Some(relative)) = (std::env::var_os("HOME"), path.strip_prefix("~/")) {
        return Path::new(&home).join(relative);
    }
    owner.join(path)
}

/// The registry adapter accepts ACP mcpServers but does not pass them to Pi.
/// Configure only this agent's enabled servers using Pi's native MCP format.
fn configure_mcp(agent: &Path, servers: &[Value]) -> Result<()> {
    let mut configured = Map::new();
    let mut names = std::collections::HashSet::new();
    for server in servers {
        let name = server["name"].as_str().context("missing MCP server name")?;
        anyhow::ensure!(
            !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
            "Pi MCP server name {name:?} must use letters, digits, - or _"
        );
        let (mut config, field) = if server["command"].is_string() {
            (
                json!({"command":server["command"],"args":server["args"]}),
                "env",
            )
        } else {
            (json!({"url":server["url"]}), "headers")
        };
        let mut pairs = Map::new();
        for pair in server[field].as_array().into_iter().flatten() {
            let key = pair["name"].as_str().context("missing MCP field name")?;
            let value = pair["value"].as_str().context("missing MCP field value")?;
            // Pi treats !values as commands and expands environment references.
            anyhow::ensure!(
                !value.starts_with('!') && !value.contains("${"),
                "Pi cannot pass a literal {field} value for {key:?} on MCP server {name:?}"
            );
            pairs.insert(key.into(), Value::String(value.into()));
        }
        config[field] = Value::Object(pairs);
        anyhow::ensure!(
            names.insert(name.replace('-', "_")),
            "duplicate Pi MCP server {name:?}"
        );
        configured.insert(name.into(), config);
    }
    write_private(
        &agent.join("mcp.json"),
        &serde_json::to_vec_pretty(&json!({"mcpServers":configured}))?,
    )
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let temp = path.with_extension(format!("{}.tmp", uuid::Uuid::now_v7()));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)?;
    let result = file.write_all(bytes).and_then(|()| fs::rename(&temp, path));
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result.with_context(|| format!("could not write {}", path.display()))
}

/// Refreshes the private catalogue without replacing it with a missing or partial source file.
fn copy_model_catalog(source: &Path, destination: &Path) -> Result<()> {
    let Ok(contents) = fs::read(source) else {
        return Ok(());
    };
    if serde_json::from_slice::<Map<String, Value>>(&contents).is_err() {
        return Ok(());
    }
    let temporary = destination.with_extension(format!("{}.tmp", uuid::Uuid::now_v7()));
    let result = fs::write(&temporary, contents).and_then(|()| fs::rename(&temporary, destination));
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result.context("could not copy the Pi model catalogue")
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn pi_login_replaces_only_the_signed_out_placeholder() {
        let owner = tempdir().unwrap();
        let agent = tempdir().unwrap();
        let login = agent.path().join("auth.json");
        fs::write(&login, "{ }\n").unwrap();
        link_profile(Some(owner.path()), agent.path()).unwrap();
        assert!(login.is_file() && !login.is_symlink());
        fs::write(owner.path().join("auth.json"), "owner").unwrap();
        link_profile(Some(owner.path()), agent.path()).unwrap();
        assert_eq!(fs::read_to_string(&login).unwrap(), "owner");
        fs::remove_file(&login).unwrap();
        fs::write(&login, r#"{"account":"private"}"#).unwrap();
        link_profile(Some(owner.path()), agent.path()).unwrap();
        assert!(!login.is_symlink());
        assert_eq!(
            fs::read_to_string(login).unwrap(),
            r#"{"account":"private"}"#
        );
    }

    #[test]
    fn changing_pi_profiles_replaces_login_and_clears_unavailable_extensions() {
        let first = tempdir().unwrap();
        let second = tempdir().unwrap();
        let agent = tempdir().unwrap();
        fs::write(first.path().join("auth.json"), "first").unwrap();
        fs::write(second.path().join("auth.json"), "second").unwrap();
        fs::create_dir(first.path().join("extensions")).unwrap();
        fs::write(agent.path().join("models.json"), "private").unwrap();
        link_profile(Some(first.path()), agent.path()).unwrap();
        assert!(agent.path().join("extensions").is_dir());
        link_profile(Some(second.path()), agent.path()).unwrap();
        let login = agent.path().join("auth.json");
        assert_eq!(fs::read_to_string(&login).unwrap(), "second");
        assert!(!agent.path().join("extensions").is_symlink());
        link_profile(None, agent.path()).unwrap();
        assert!(!login.is_symlink());
        assert_eq!(
            fs::read_to_string(agent.path().join("models.json")).unwrap(),
            "private"
        );
        assert!(first.path().join("extensions").is_dir());
        assert!(first.path().join("auth.json").is_file());
        assert!(second.path().join("auth.json").is_file());
    }

    #[test]
    fn refreshes_model_catalog_and_keeps_the_last_valid_copy() {
        let root = tempdir().unwrap();
        let source = root.path().join("source.json");
        let destination = root.path().join("models-store.json");
        let original = br#"{"openai-codex":{"models":[]}}"#;
        let updated = br#"{"openai-codex":{"models":[{"id":"gpt-6-astra"}]}}"#;
        fs::write(&source, original).unwrap();
        copy_model_catalog(&source, &destination).unwrap();
        assert_eq!(fs::read(&destination).unwrap(), original);
        fs::write(&source, updated).unwrap();
        copy_model_catalog(&source, &destination).unwrap();
        assert_eq!(fs::read(&destination).unwrap(), updated);
        assert_eq!(fs::read(&source).unwrap(), updated);
        assert!(!fs::symlink_metadata(&destination)
            .unwrap()
            .file_type()
            .is_symlink());
        for invalid in [b"{".as_slice(), b"null", b"[]"] {
            fs::write(&source, invalid).unwrap();
            copy_model_catalog(&source, &destination).unwrap();
            assert_eq!(fs::read(&destination).unwrap(), updated);
        }
        fs::remove_file(&source).unwrap();
        copy_model_catalog(&source, &destination).unwrap();
        assert_eq!(fs::read(&destination).unwrap(), updated);
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[test]
    fn launch_uses_an_isolated_runtime_and_appends_the_system_prompt() {
        let root = tempdir().unwrap();
        let options = PI
            .launch_options(LaunchContext {
                root: root.path(),
                runtime_path: Path::new("/runtime/pi"),
                instruction: "You are a researcher.\n",
            })
            .unwrap();
        let runtime = paths(root.path()).runtime.join("pi");

        assert_eq!(
            options.env["PI_CODING_AGENT_DIR"],
            runtime.join("rpc").display().to_string()
        );
        assert_eq!(
            options.env["PI_CODING_AGENT_SESSION_DIR"],
            runtime.join("sessions").display().to_string()
        );
        assert_eq!(
            options.env["HOME"],
            runtime.join("home").display().to_string()
        );
        assert_eq!(
            fs::read_to_string(runtime.join("rpc/APPEND_SYSTEM.md")).unwrap(),
            "You are a researcher.\n"
        );
        assert!(options.session_meta.is_none());
        assert!(options.system_prompt.is_none());
    }

    #[test]
    fn pi_tool_dialog_preserves_saved_tool_scope_and_input() {
        let mut dialog = json!({"title":"Lazyagents tool: read","rawInput":{
            "method":"confirm", "message":r#"{"path":"workspace/file"}"#
        }});
        PI.normalize_tool(&mut dialog);
        assert_eq!(dialog["name"], "read");
        assert_eq!(dialog["rawInput"]["path"], "workspace/file");
        let mut ordinary = json!({"title":"Choose a color","rawInput":{"method":"select"}});
        PI.normalize_tool(&mut ordinary);
        assert!(ordinary.get("name").is_none());
    }
}
