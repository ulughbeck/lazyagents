use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::{json, Map, Value};

use crate::config::paths;

use super::{link_file, Harness, LaunchContext, LaunchOptions, ProviderFailure, ProviderMonitor};

/// Provider choices carried from the owner's `settings.json`. Rules, skills,
/// plugins, MCP servers, hooks, and permissions stay with the owner.
const CARRIED_SETTINGS: &[&str] = &["modelProvider", "customModels"];

/// The ACP login choice that `agy acp` saves, such as a Gemini API key.
const AUTH_STATE: &str = "antigravity-cli/cache/acp-auth-state.json";
const SETTINGS: &str = "antigravity-cli/settings.json";

pub static ANTIGRAVITY: Antigravity = Antigravity;

pub struct Antigravity;

impl Harness for Antigravity {
    fn id(&self) -> &'static str {
        "antigravity"
    }

    fn retains_instructions_on_resume(&self) -> bool {
        true
    }

    fn display_name(&self) -> &'static str {
        "Antigravity"
    }

    fn runtime_command(&self) -> &'static str {
        "agy"
    }

    // agy resets the selected model and reasoning level on session/load.
    fn resets_model_on_resume(&self) -> bool {
        true
    }

    fn session_error_hint(&self, code: i64) -> Option<&'static str> {
        (code == -32000).then_some(
            "Antigravity needs authentication. Run `agy acp --login` or export GEMINI_API_KEY",
        )
    }

    fn monitor(&self, root: &Path, session: &str) -> Option<Box<dyn ProviderMonitor>> {
        Some(Box::new(Transcript::start(root, session)))
    }

    /// The first release verified to take `_meta.antigravity.systemPrompt`.
    fn min_runtime_version(&self) -> Option<&'static str> {
        Some("1.5.15")
    }

    fn launch_options(&self, context: LaunchContext<'_>) -> Result<LaunchOptions> {
        let mut options = prepare(context.root, context.instruction, owner_gemini_dir())?;
        options.env = crate::runtime::provider_env(self.runtime_command());
        Ok(options)
    }
}

fn gemini_dir(root: &Path) -> PathBuf {
    paths(root).runtime.join("antigravity/gemini")
}

fn owner_gemini_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(|home| PathBuf::from(home).join(".gemini"))
}

fn prepare(root: &Path, instruction: &str, owner: Option<PathBuf>) -> Result<LaunchOptions> {
    // `--gemini-dir` moves every Antigravity file, including global rules,
    // skills, and plugins, into the agent runtime. The agent's own skills load
    // from `.agents/skills` in the working directory.
    let gemini = gemini_dir(root);
    fs::create_dir_all(gemini.join(AUTH_STATE).parent().unwrap())
        .with_context(|| format!("could not create {}", gemini.display()))?;
    link_file(
        owner.as_ref().map(|owner| owner.join(AUTH_STATE)),
        &gemini.join(AUTH_STATE),
    )?;
    carry_settings(
        owner.as_ref().map(|owner| owner.join(SETTINGS)).as_deref(),
        &gemini.join(SETTINGS),
    )?;
    Ok(LaunchOptions {
        args: vec![
            OsString::from("acp"),
            OsString::from("--gemini-dir"),
            gemini.into_os_string(),
        ],
        // `agy acp` advertises `_meta.antigravity.systemPrompt.append` instead of
        // the standard `systemPrompt` session capability.
        session_meta: Some(json!({"antigravity": {"systemPrompt": {"append": instruction}}})),
        ..LaunchOptions::default()
    })
}

/// Copies the owner's provider choices into the private settings and keeps
/// what the agent saved there itself, such as its permission rules.
fn carry_settings(owner: Option<&Path>, private: &Path) -> Result<()> {
    let owner = owner.map(read_object).unwrap_or_default();
    let current = fs::read(private).ok();
    let mut settings = current
        .as_deref()
        .and_then(parse_object)
        .unwrap_or_default();
    for key in CARRIED_SETTINGS {
        match owner.get(*key) {
            Some(value) => settings.insert((*key).to_owned(), value.clone()),
            None => settings.remove(*key),
        };
    }
    let contents = serde_json::to_vec_pretty(&Value::Object(settings))?;
    if current.as_deref() == Some(contents.as_slice()) {
        return Ok(());
    }
    let temporary = private.with_extension(format!("{}.tmp", uuid::Uuid::now_v7()));
    let result = fs::write(&temporary, &contents).and_then(|()| fs::rename(&temporary, private));
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result.with_context(|| format!("could not write {}", private.display()))
}

fn read_object(path: &Path) -> Map<String, Value> {
    fs::read(path)
        .ok()
        .and_then(|contents| parse_object(&contents))
        .unwrap_or_default()
}

/// Antigravity accepts a UTF-8 byte order mark and JSONC comments.
fn parse_object(contents: &[u8]) -> Option<Map<String, Value>> {
    let text = std::str::from_utf8(contents).ok()?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    match jsonc_parser::parse_to_serde_value(text, &Default::default()) {
        Ok(Some(Value::Object(object))) => Some(object),
        _ => None,
    }
}

// agy can retry without notifying ACP. Only inspect new system errors
// for the active session, never the global CLI or title logs.
struct Transcript {
    // Invalid transcript IDs still allow error detection in ACP updates.
    log: Option<Log>,
    warned: bool,
}

impl Transcript {
    fn start(root: &Path, session: &str) -> Self {
        Self {
            log: Log::open(root, session),
            warned: false,
        }
    }
}

struct Log {
    path: PathBuf,
    offset: u64,
}

impl Log {
    fn open(root: &Path, session: &str) -> Option<Self> {
        if session.is_empty()
            || !session
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return None;
        }
        let path = gemini_dir(root)
            .join("antigravity-cli/brain")
            .join(session)
            .join(".system_generated/logs/transcript.jsonl");
        let offset = fs::metadata(&path).map_or(0, |m| m.len());
        Some(Self { path, offset })
    }

    fn read_error(&mut self) -> Option<ProviderFailure> {
        let mut file = File::open(&self.path).ok()?;
        let size = file.metadata().ok()?.len();
        if size < self.offset {
            self.offset = 0;
        }
        file.seek(SeekFrom::Start(self.offset)).ok()?;
        let mut reader = BufReader::new(file.take(size - self.offset));
        let mut line = Vec::new();
        while reader.read_until(b'\n', &mut line).ok()? > 0 {
            if !line.ends_with(b"\n") {
                break;
            }
            self.offset += line.len() as u64;
            if let Some(error) = failure(&line) {
                return Some(error);
            }
            line.clear();
        }
        None
    }
}

fn failure(line: &[u8]) -> Option<ProviderFailure> {
    let record: Value = serde_json::from_slice(line).ok()?;
    if record["source"] != "SYSTEM" || record["type"] != "ERROR_MESSAGE" {
        return None;
    }
    let error = record["error"].as_str()?.strip_prefix("API error")?;
    let (_, description) = error.split_once(": ")?;
    Some(provider_failure(description))
}

impl ProviderMonitor for Transcript {
    fn read_error(&mut self) -> Option<ProviderFailure> {
        let error = self.log.as_mut()?.read_error()?;
        if error.permanent || !self.warned {
            self.warned = true;
            return Some(error);
        }
        None
    }

    /// agy 1.5.32 can report a terminal failure as a single assistant chunk
    /// followed by a successful end_turn. Only recognize its exact diagnostic.
    fn update_error(&self, update: &Value) -> Option<String> {
        if update["sessionUpdate"] != "agent_message_chunk" {
            return None;
        }
        let text = update["content"]["text"].as_str()?;
        let description =
            text.strip_prefix("\n⚠ agent executor error: generating and executing: ")?;
        let code = description
            .strip_prefix("Error ")?
            .split_once(", Message: ")?
            .0
            .parse::<u16>()
            .ok()?;
        (400..600)
            .contains(&code)
            .then(|| provider_failure(description).message)
    }
}

fn provider_failure(description: &str) -> ProviderFailure {
    // Provider responses can contain URLs, headers and credentials. Report
    // known reasons and status codes without forwarding arbitrary log text.
    let code = description
        .strip_prefix("Error ")
        .and_then(|s| s.split_once(','))
        .and_then(|(code, _)| code.parse::<u16>().ok())
        .filter(|code| (400..600).contains(code));
    let unavailable = description.contains("no saved account serves");
    let reason = match code {
        _ if unavailable => {
            "No saved account serves the selected model. Choose another with /model."
        }
        Some(503) if description.contains("No capacity available for model") => {
            "No capacity is available for this model. Try again later or choose another with /model."
        }
        Some(401 | 403) => "Check your provider credentials and model access.",
        Some(404) => "Check the provider endpoint and selected model.",
        Some(429) => "The provider rate limit was reached.",
        _ => "The model request failed.",
    };
    let status = code.map(|c| format!(" (HTTP {c})")).unwrap_or_default();
    ProviderFailure {
        message: format!("Antigravity provider error{status}. {reason}"),
        permanent: unavailable || matches!(code, Some(400 | 401 | 403 | 404 | 422)),
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn launch_isolates_the_gemini_dir_and_sends_instructions_in_meta() {
        let root = tempdir().unwrap();
        let owner = tempdir().unwrap();
        fs::create_dir_all(owner.path().join("antigravity-cli/cache")).unwrap();
        fs::write(
            owner.path().join(AUTH_STATE),
            r#"{"methodId":"gemini-api-key"}"#,
        )
        .unwrap();

        let options = prepare(
            root.path(),
            "You are a gardener.",
            Some(owner.path().to_path_buf()),
        )
        .unwrap();
        let gemini = paths(root.path()).runtime.join("antigravity/gemini");

        assert_eq!(
            options.args,
            [
                OsString::from("acp"),
                OsString::from("--gemini-dir"),
                gemini.clone().into_os_string()
            ]
        );
        assert!(options.system_prompt.is_none());
        assert_eq!(
            options.session_meta.unwrap(),
            json!({"antigravity": {"systemPrompt": {"append": "You are a gardener."}}})
        );
        assert!(options.env.is_empty());
        assert_eq!(
            fs::read_link(gemini.join(AUTH_STATE)).unwrap(),
            owner.path().join(AUTH_STATE)
        );
    }

    #[test]
    fn carries_only_provider_settings_and_keeps_private_ones() {
        let root = tempdir().unwrap();
        let owner = root.path().join("owner.json");
        let private = root.path().join("private.json");
        fs::write(
            &owner,
            "\u{feff}{\n  // owner settings\n  \"modelProvider\": \"gemini\",\n  \"customModels\": [{\"id\": \"m\"}],\n  \"model\": \"Owner model\",\n  \"permissions\": {\"allow\": [\"command(*)\"]},\n  \"trustedWorkspaces\": [\"/\"],\n}",
        )
        .unwrap();
        fs::write(
            &private,
            r#"{"modelProvider": "vertex", "permissions": {"allow": ["read(*)"]}}"#,
        )
        .unwrap();

        carry_settings(Some(&owner), &private).unwrap();
        let settings: Value = serde_json::from_slice(&fs::read(&private).unwrap()).unwrap();
        assert_eq!(
            settings,
            json!({
                "modelProvider": "gemini",
                "customModels": [{"id": "m"}],
                "permissions": {"allow": ["read(*)"]}
            })
        );

        fs::write(&owner, "{").unwrap();
        carry_settings(Some(&owner), &private).unwrap();
        let settings: Value = serde_json::from_slice(&fs::read(&private).unwrap()).unwrap();
        assert_eq!(settings, json!({"permissions": {"allow": ["read(*)"]}}));
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 2);
    }

    #[test]
    fn launch_without_owner_files_starts_clean() {
        let root = tempdir().unwrap();
        prepare(root.path(), "x", None).unwrap();
        let gemini = paths(root.path()).runtime.join("antigravity/gemini");
        assert!(!gemini.join(AUTH_STATE).exists());
        assert_eq!(fs::read_to_string(gemini.join(SETTINGS)).unwrap(), "{}");
    }

    #[test]
    fn skips_history_partial_lines_and_non_system_events() {
        let root = tempdir().unwrap();
        assert!(Log::open(root.path(), "../another").is_none());
        let path = Log::open(root.path(), "abc").unwrap().path;
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut file = File::create(path).unwrap();
        let line = r#"{"source":"SYSTEM","type":"ERROR_MESSAGE","error":"API error (attempt 1): Error 429, Message: retry later"}"#;
        writeln!(file, "{line}").unwrap();
        let mut transcript = Log::open(root.path(), "abc").unwrap();
        writeln!(file, "{}", line.replace("SYSTEM", "USER")).unwrap();
        write!(file, "{line}").unwrap();
        assert!(transcript.read_error().is_none());
        writeln!(file).unwrap();
        let error = transcript.read_error().unwrap();
        assert!(error.message.contains("429"));
        assert!(!error.permanent);
        assert!(transcript.read_error().is_none());
    }
}
