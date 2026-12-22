#![cfg(unix)]

//! The shared adapter cache under `$HOME/.lazyagents`. Every test runs the
//! real binary with a temporary HOME and fake `npm`, `node`, and `pi`.

use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const PACKAGE: &str = "pi-acp";
const VERSION: &str = "0.0.36";

/// A minimal ACP agent that answers one prompt.
const AGENT: &str = r#"#!/bin/sh
if [ -n "$LAZYAGENTS_PI_READY" ]; then : > "$LAZYAGENTS_PI_READY"; fi
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"agentCapabilities":{"sessionCapabilities":{"close":{}}}}}\n' "$id" ;;
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"s"}}\n' "$id" ;;
    *'"method":"session/prompt"'*)
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Cached reply\n\n"}}}}'
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id" ;;
    *'"method":"session/close"'*) exit 0 ;;
  esac
done
"#;

/// Installs the requested release, records each run, and detects overlapping runs.
const NPM: &str = r#"#!/bin/sh
set -eu
state="$FAKE_NPM_STATE"
while [ "$#" -gt 0 ]; do
  case "$1" in
    --prefix) shift; prefix=$1 ;;
    *@*) package=$1 ;;
  esac
  shift
done
printf '%s %s\n' "$package" "$prefix" >> "$state/runs"
if ! mkdir "$state/running" 2>/dev/null; then touch "$state/overlap"; fi
sleep 0.3
rmdir "$state/running"
[ ! -f "$state/fail" ] || { echo 'registry unavailable' >&2; exit 1; }
version=${package##*@}
mkdir -p "$prefix/node_modules/.bin" "$prefix/node_modules/pi-acp"
cp "$state/agent" "$prefix/node_modules/.bin/pi-acp"
chmod +x "$prefix/node_modules/.bin/pi-acp"
printf '{"version":"%s"}\n' "$version" > "$prefix/node_modules/pi-acp/package.json"
"#;

struct Machine {
    _temp: tempfile::TempDir,
    home: PathBuf,
    bin: PathBuf,
    offline_bin: PathBuf,
    npm_state: PathBuf,
}

impl Machine {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let bin = temp.path().join("bin");
        let offline_bin = temp.path().join("offline-bin");
        let npm_state = temp.path().join("npm");
        for directory in [&home, &bin, &offline_bin, &npm_state] {
            fs::create_dir_all(directory).unwrap();
        }
        fs::write(npm_state.join("agent"), AGENT).unwrap();
        for (directory, name, script) in [
            (&bin, "npm", NPM),
            (&bin, "node", "#!/bin/sh\nexec \"$@\"\n"),
            (&bin, "pi", "#!/bin/sh\nexit 0\n"),
            (&offline_bin, "node", "#!/bin/sh\nexec \"$@\"\n"),
            (&offline_bin, "pi", "#!/bin/sh\nexit 0\n"),
        ] {
            executable(&directory.join(name), script);
        }
        Self {
            _temp: temp,
            home,
            bin,
            offline_bin,
            npm_state,
        }
    }

    fn agent(&self, name: &str) -> PathBuf {
        let root = self.home.join("agents").join(name);
        fs::create_dir_all(root.join(".agents/skills")).unwrap();
        fs::write(
            root.join(".agents/agent.json"),
            format!(
                r#"{{"name":"{name}","slug":"{name}","description":"Test","harness":"pi","model":null,"thinking":null}}"#
            ),
        )
        .unwrap();
        fs::write(root.join(".agents/SOUL.md"), "Test").unwrap();
        root
    }

    fn release(&self) -> PathBuf {
        self.home
            .join(".lazyagents/adapters")
            .join(PACKAGE)
            .join(VERSION)
    }

    fn command(&self, root: &Path, bin: &Path, arg: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_lazyagents"));
        command
            .arg(arg)
            .env_clear()
            .current_dir(root)
            .env("HOME", &self.home)
            .env("XDG_DATA_HOME", self.home.join("data"))
            .env("FAKE_NPM_STATE", &self.npm_state)
            // Only the fake tools and the shell utilities their scripts use.
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()));
        command
    }

    fn repair(&self, root: &Path) -> Output {
        self.command(root, &self.bin, "repair").output().unwrap()
    }

    fn npm_runs(&self) -> usize {
        fs::read_to_string(self.npm_state.join("runs"))
            .map(|runs| runs.lines().count())
            .unwrap_or(0)
    }

    /// Sends one prompt in a pipe chat without `npm` on PATH.
    fn offline_chat(&self, root: &Path) -> String {
        let mut child = self
            .command(root, &self.offline_bin, "chat")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = read_all(child.stdout.take().unwrap());
        let stderr = read_all(child.stderr.take().unwrap());
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(b"Hello\n").unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut text = String::new();
        while !text.contains("Cached reply") {
            match stdout.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(chunk) => text.push_str(&chunk),
                Err(_) => {
                    let _ = child.kill();
                    let errors = stderr.try_iter().collect::<String>();
                    panic!("no reply; stdout: {text}; stderr: {errors}");
                }
            }
        }
        stdin.write_all(b"/quit\n").unwrap();
        drop(stdin);
        let status = child.wait().unwrap();
        assert!(status.success(), "{status}");
        text
    }
}

fn executable(path: &Path, script: &str) {
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn read_all(mut stream: impl Read + Send + 'static) -> mpsc::Receiver<String> {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buffer = [0; 4096];
        while let Ok(count) = stream.read(&mut buffer) {
            if count == 0
                || sender
                    .send(String::from_utf8_lossy(&buffer[..count]).into_owned())
                    .is_err()
            {
                break;
            }
        }
    });
    receiver
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn assert_clean_cache(machine: &Machine) {
    let adapters = machine.home.join(".lazyagents/adapters");
    for (path, expected) in [(&adapters, PACKAGE), (&adapters.join(PACKAGE), VERSION)] {
        let entries: Vec<_> = fs::read_dir(path)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries, [expected]);
    }
    let release = machine.release();
    assert!(release.join(".lazyagents-adapter.json").is_file());
    assert_eq!(
        fs::read_to_string(
            release
                .join("node_modules")
                .join(PACKAGE)
                .join("package.json")
        )
        .unwrap(),
        format!("{{\"version\":\"{VERSION}\"}}\n")
    );
}

#[test]
fn status_reports_the_running_release_even_if_the_cache_changes() {
    let machine = Machine::new();
    let root = machine.agent("status");
    // Simulate the cached release moving away during a repair, after launch.
    let script = AGENT.replace(
        "while IFS=",
        "mv \"$TEST_RELEASE\" \"$TEST_RELEASE.previous\" || exit 1\nwhile IFS=",
    );
    fs::write(machine.npm_state.join("agent"), script).unwrap();
    assert_success(&machine.repair(&root));
    let mut chat = machine
        .command(&root, &machine.offline_bin, "chat")
        .env("TEST_RELEASE", machine.release())
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    chat.stdin
        .take()
        .unwrap()
        .write_all(b"/status\n/quit\n")
        .unwrap();
    let output = chat.wait_with_output().unwrap();
    assert_success(&output);
    assert!(!machine.release().exists());
    let status = String::from_utf8_lossy(&output.stderr);
    assert!(
        status.contains(&format!("adapter: {PACKAGE} {VERSION}")),
        "{status}"
    );
}

#[test]
fn agents_share_one_cached_release_and_chat_offline() {
    let machine = Machine::new();
    let first = machine.agent("first");
    let second = machine.agent("second");

    let output = machine.repair(&first);
    assert_success(&output);
    assert!(
        String::from_utf8_lossy(&output.stdout).contains(&format!("adapter {VERSION} is ready"))
    );
    assert_eq!(machine.npm_runs(), 1);
    let runs = fs::read_to_string(machine.npm_state.join("runs")).unwrap();
    assert!(runs.starts_with(&format!("{PACKAGE}@{VERSION} ")), "{runs}");
    let prefix = Path::new(runs.trim().split_once(' ').unwrap().1);
    let workspace = prefix.parent().unwrap();
    assert_eq!(workspace.parent(), Some(std::env::temp_dir().as_path()));
    assert!(!workspace.exists());
    assert_clean_cache(&machine);
    assert!(!first.join(".agents/runtime/acp-pi").exists());

    // The second agent never installed anything and chats without npm.
    assert!(machine.offline_chat(&second).contains("Cached reply"));
    assert!(machine.offline_chat(&first).contains("Cached reply"));
    assert_eq!(machine.npm_runs(), 1);
}

#[test]
fn unavailable_temp_directory_uses_a_short_lived_package_local_install() {
    let machine = Machine::new();
    let root = machine.agent("fallback");
    let output = machine
        .command(&root, &machine.bin, "repair")
        .env("TMPDIR", machine.home.join("missing-temp-dir"))
        .output()
        .unwrap();
    assert_success(&output);
    let runs = fs::read_to_string(machine.npm_state.join("runs")).unwrap();
    let workspace = Path::new(runs.trim().split_once(' ').unwrap().1)
        .parent()
        .unwrap();
    assert_eq!(workspace.parent(), machine.release().parent());
    assert!(!workspace.exists());
    assert_clean_cache(&machine);
}

#[test]
fn embedded_pi_requires_an_upgrade_to_use_the_installed_cli() {
    let machine = Machine::new();
    let root = machine.agent("legacy");
    let legacy = root.join(".agents/runtime/acp-pi");
    fs::create_dir_all(legacy.join("node_modules").join("@automatalabs/pi-acp")).unwrap();
    fs::create_dir_all(legacy.join("node_modules/.bin")).unwrap();
    executable(&legacy.join("node_modules/.bin/pi-acp"), AGENT);
    fs::write(
        legacy
            .join("node_modules")
            .join("@automatalabs/pi-acp")
            .join("package.json"),
        r#"{"version":"0.9.4"}"#,
    )
    .unwrap();

    let before = machine
        .command(&root, &machine.offline_bin, "chat")
        .output()
        .unwrap();
    assert!(!before.status.success());
    assert!(String::from_utf8_lossy(&before.stderr).contains("lazyagents repair"));
    assert_eq!(machine.npm_runs(), 0);
    assert!(!machine
        .home
        .join(".lazyagents/adapters")
        .join(PACKAGE)
        .exists());

    // Repair switches to the shared cache without removing a possibly active installation.
    assert_success(&machine.repair(&root));
    assert!(legacy.join("node_modules/.bin/pi-acp").is_file());
    assert_clean_cache(&machine);
    assert!(machine.offline_chat(&root).contains("Cached reply"));
}

#[test]
fn a_missing_adapter_in_a_pipe_asks_for_repair_without_installing() {
    let machine = Machine::new();
    let root = machine.agent("missing");
    let output = machine
        .command(&root, &machine.bin, "chat")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("lazyagents repair"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(machine.npm_runs(), 0);
}

#[test]
fn concurrent_installs_of_one_release_do_not_overlap() {
    let machine = Machine::new();
    let roots = (0..4)
        .map(|index| machine.agent(&format!("agent{index}")))
        .collect::<Vec<_>>();
    let children = roots
        .iter()
        .map(|root| {
            let temp = root.join("tmp");
            fs::create_dir(&temp).unwrap();
            machine
                .command(root, &machine.bin, "repair")
                .env("TMPDIR", temp)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect::<Vec<_>>();
    for child in children {
        assert_success(&child.wait_with_output().unwrap());
    }
    assert!(
        !machine.npm_state.join("overlap").exists(),
        "npm installs overlapped"
    );
    assert!(machine.npm_runs() >= 1);
    assert_clean_cache(&machine);
    for root in &roots {
        assert!(machine.offline_chat(root).contains("Cached reply"));
    }
}

#[test]
fn a_failed_install_keeps_the_cached_release() {
    let machine = Machine::new();
    let root = machine.agent("failing");
    assert_success(&machine.repair(&root));
    let release = machine.release();
    let marker = fs::read(release.join(".lazyagents-adapter.json")).unwrap();

    fs::write(machine.npm_state.join("fail"), "").unwrap();
    let output = machine.repair(&root);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("registry unavailable"));
    let runs = fs::read_to_string(machine.npm_state.join("runs")).unwrap();
    for run in runs.lines() {
        let prefix = Path::new(run.split_once(' ').unwrap().1);
        assert!(!prefix.parent().unwrap().exists());
    }
    assert_eq!(
        fs::read(release.join(".lazyagents-adapter.json")).unwrap(),
        marker
    );
    assert_clean_cache(&machine);
    assert!(machine.offline_chat(&root).contains("Cached reply"));
}

#[test]
fn verified_adapters_prefer_preview_and_use_installed_executables() {
    for (harness, package, version, variable) in [
        (
            "claude",
            "claude-agent-acp",
            "0.118.0",
            "CLAUDE_CODE_EXECUTABLE",
        ),
        ("codex", "codex-acp", "2.16.0", "CODEX_PATH"),
        ("codex", "codex-acp", "2.16.1", "CODEX_PATH"),
    ] {
        let machine = Machine::new();
        let root = machine.agent("preview");
        fs::write(
            root.join(".agents/agent.json"),
            format!(
                r#"{{"name":"test","slug":"test","description":"test","harness":"{harness}"}}"#
            ),
        )
        .unwrap();
        let runtime = machine.bin.join(harness);
        executable(&runtime, "#!/bin/sh\nexit 1\n");
        let modules = root.join(format!(".agents/runtime/acp-{harness}/node_modules"));
        let manifest = modules.join("@agentclientprotocol").join(package);
        fs::create_dir_all(&manifest).unwrap();
        fs::create_dir_all(modules.join(".bin")).unwrap();
        fs::write(
            manifest.join("package.json"),
            format!(r#"{{"version":"{version}"}}"#),
        )
        .unwrap();
        let adapter = r#"#!/bin/sh
printf '%s\n' "$EXECUTABLE" > selected
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' "$line" >> init
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{"sessionCapabilities":{"systemPrompt":{}}}}}' ;;
    *'"method":"session/new"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"s"}}' ;;
  esac
done
"#;
        executable(
            &modules.join(".bin").join(package),
            &adapter.replace("EXECUTABLE", variable),
        );
        for (override_version, versions) in [(None, vec![2, 1]), (Some("1"), vec![1])] {
            fs::write(root.join("init"), "").unwrap();
            let mut cmd = machine.command(&root, &machine.bin, "chat");
            cmd.env_remove("LAZYAGENTS_ACP_VERSION")
                .env_remove(variable);
            if let Some(v) = override_version {
                cmd.env("LAZYAGENTS_ACP_VERSION", v);
            }
            assert_success(&cmd.output().unwrap());
            let actual = fs::read_to_string(root.join("init"))
                .unwrap()
                .lines()
                .map(|line| {
                    serde_json::from_str::<serde_json::Value>(line).unwrap()["params"]
                        ["protocolVersion"]
                        .as_u64()
                        .unwrap()
                })
                .collect::<Vec<_>>();
            assert_eq!(actual, versions);
            assert_eq!(
                fs::read_to_string(root.join("selected")).unwrap().trim(),
                runtime.to_str().unwrap()
            );
        }
    }
}

#[test]
fn pi_inherits_extensions_and_requires_the_permission_hook() {
    let machine = Machine::new();
    let root = machine.agent("pi");
    assert_success(&machine.repair(&root));
    let owner = machine.home.join(".pi/agent");
    fs::create_dir_all(owner.join("extensions")).unwrap();
    fs::write(owner.join("extensions/proxy.ts"), "").unwrap();
    fs::write(owner.join("extensions/other.ts"), "").unwrap();
    fs::write(owner.join("settings.json"), r#"{
        "defaultProvider":"proxy","defaultModel":"m","transport":"sse",
        "skills":["personal"],"extensions":["extra.ts","-extensions/other.ts"],
        "packages":["npm:extras",{"source":"../local","skills":["personal"],"extensions":["index.ts"]}],
        "permissions":["all"]
    }"#).unwrap();
    fs::write(owner.join("auth.json"), "{}").unwrap();
    fs::write(owner.join("AGENTS.md"), "Personal rules").unwrap();
    let adapter = machine.release().join("node_modules/.bin/pi-acp");
    executable(
        &adapter,
        &AGENT.replace(
            ": > \"$LAZYAGENTS_PI_READY\"",
            "printf '%s' \"$PI_ACP_PI_COMMAND\" > selected",
        ),
    );
    let result = machine
        .command(&root, &machine.bin, "chat")
        .env_remove("PI_CODING_AGENT_DIR")
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("permission hook"));
    assert_eq!(
        fs::read_to_string(root.join("selected")).unwrap(),
        machine.bin.join("pi").to_str().unwrap()
    );
    let settings: serde_json::Value = serde_json::from_slice(
        &fs::read(root.join(".agents/runtime/pi/rpc/settings.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(settings["defaultProvider"], "proxy");
    assert_eq!(settings["defaultModel"], "m");
    let private = root.join(".agents/runtime/pi/rpc");
    let hook = private.join("lazyagents-permissions.js");
    let configured = Path::new(settings["extensions"][0].as_str().unwrap());
    assert_eq!(
        configured.canonicalize().unwrap(),
        hook.canonicalize().unwrap()
    );
    assert!(hook.is_file());
    assert!(!private.join("lazyagents-permissions.ts").exists());
    assert!(!owner.join("lazyagents-permissions.js").exists());
    assert_eq!(
        fs::read_link(private.join("auth.json")).unwrap(),
        owner.join("auth.json")
    );
    assert_eq!(
        fs::read_link(private.join("extensions")).unwrap(),
        owner.join("extensions")
    );
    assert!(private.join("extensions/proxy.ts").is_file());
    assert!(!private.join("AGENTS.md").exists());
    assert_eq!(settings["transport"], "sse");
    assert_eq!(
        settings["extensions"][1],
        owner.join("extra.ts").to_str().unwrap()
    );
    assert_eq!(settings["extensions"][2], "-extensions/other.ts");
    assert_eq!(settings["packages"][0]["source"], "npm:extras");
    assert_eq!(
        settings["packages"][1]["source"],
        owner.join("../local").to_str().unwrap()
    );
    assert_eq!(settings["packages"][1]["extensions"][0], "index.ts");
    assert_eq!(settings["packages"][1]["skills"], serde_json::json!([]));
    assert!(settings.get("permissions").is_none());
    assert!(!settings.to_string().contains("personal"));
}

#[test]
fn shared_chats_block_repair_only_until_the_last_chat_exits() {
    let machine = Machine::new();
    let first = machine.agent("first");
    let second = machine.agent("second");
    assert_success(&machine.repair(&first));
    let mut chat = machine
        .command(&first, &machine.offline_bin, "chat")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = read_all(chat.stdout.take().unwrap());
    chat.stdin.as_mut().unwrap().write_all(b"Hello\n").unwrap();
    assert!(stdout
        .recv_timeout(Duration::from_secs(10))
        .unwrap()
        .contains("Cached reply"));
    assert!(machine.offline_chat(&second).contains("Cached reply"));
    let busy = machine.repair(&second);
    assert!(!busy.status.success());
    assert!(
        String::from_utf8_lossy(&busy.stderr).contains("in use"),
        "{busy:?}"
    );
    assert_eq!(machine.npm_runs(), 1);
    chat.stdin.take().unwrap().write_all(b"/quit\n").unwrap();
    assert!(chat.wait().unwrap().success());
    assert_success(&machine.repair(&second));
}

#[test]
fn outdated_node_and_claude_are_reported_before_session_start() {
    let machine = Machine::new();
    let root = machine.agent("versions");
    assert_success(&machine.repair(&root));
    executable(&machine.bin.join("node"), "#!/bin/sh\necho v22.18.0\n");
    let output = machine
        .command(&root, &machine.bin, "chat")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("Node.js 22.18.0 is older than 22.19.0")
    );
    let modules = root.join(".agents/runtime/acp-claude/node_modules");
    let package = modules.join("@agentclientprotocol/claude-agent-acp");
    fs::create_dir_all(&package).unwrap();
    fs::create_dir_all(modules.join(".bin")).unwrap();
    fs::write(package.join("package.json"), r#"{"version":"0.118.0"}"#).unwrap();
    executable(&modules.join(".bin/claude-agent-acp"), AGENT);
    executable(
        &machine.bin.join("claude"),
        "#!/bin/sh\necho '2.1.326 (Claude Code)'\n",
    );
    let output = machine
        .command(&root, &machine.bin, "chat")
        .args(["--harness", "claude"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr)
        .contains("Claude Code 2.1.326 is older than 2.1.327"));
}

#[test]
fn failed_pi_startup_cleans_the_permission_marker() {
    let machine = Machine::new();
    let root = machine.agent("failed");
    assert_success(&machine.repair(&root));
    executable(
        &machine.release().join("node_modules/.bin/pi-acp"),
        "#!/bin/sh\n: > \"$LAZYAGENTS_PI_READY\"\nexit 1\n",
    );
    let result = machine
        .command(&root, &machine.bin, "chat")
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(!fs::read_dir(root.join(".agents/runtime/pi/rpc"))
        .unwrap()
        .flatten()
        .any(|entry| entry.file_name().to_string_lossy().starts_with(".ready-")));
}
