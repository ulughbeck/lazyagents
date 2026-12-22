#![cfg(unix)]

use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

#[path = "chat/protocol.rs"]
mod protocol;
#[path = "chat/terminal.rs"]
mod terminal;

struct Chat {
    child: Child,
    output: mpsc::Receiver<u8>,
    status: mpsc::Receiver<u8>,
    text: String,
    status_text: String,
}

impl Chat {
    fn start(root: &std::path::Path, resume: bool) -> Self {
        Self::start_with_args(root, resume, &[])
    }

    fn start_with_args(root: &std::path::Path, resume: bool, args: &[&str]) -> Self {
        Self::start_protocol(root, resume, args, "1")
    }

    fn start_protocol(root: &std::path::Path, resume: bool, args: &[&str], version: &str) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_lazyagents"));
        command.env_clear().env("LAZYAGENTS_ACP_VERSION", version);
        command.arg("chat").args(args);
        if resume {
            command.args(["--resume", "test"]);
        }
        let mut child = command
            .current_dir(root)
            .env("HOME", root)
            .env("XDG_DATA_HOME", root.join("data"))
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    root.join("bin").display(),
                    std::env::var("PATH").unwrap()
                ),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let output = read_output(child.stdout.take().unwrap());
        let status = read_output(child.stderr.take().unwrap());
        Self {
            child,
            output,
            status,
            text: String::new(),
            status_text: String::new(),
        }
    }

    fn wait_for(&mut self, text: &str) {
        wait_for(&self.output, &mut self.text, text);
    }

    fn wait_status(&mut self, text: &str) {
        wait_for(&self.status, &mut self.status_text, text);
    }

    fn send(&mut self, text: &str) {
        self.child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
    }

    fn wait_for_exit(&mut self) {
        self.wait_for_status(true);
    }

    fn wait_for_status(&mut self, success: bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert_eq!(status.success(), success, "{status}");
                return;
            }
            assert!(
                Instant::now() < deadline,
                "chat did not exit with stdin still open"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Chat {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn read_output(mut stream: impl Read + Send + 'static) -> mpsc::Receiver<u8> {
    let (sender, output) = mpsc::channel();
    std::thread::spawn(move || {
        let mut byte = [0];
        while stream.read(&mut byte).unwrap_or(0) != 0 {
            if sender.send(byte[0]).is_err() {
                break;
            }
        }
    });
    output
}

fn wait_for(output: &mpsc::Receiver<u8>, captured: &mut String, text: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !captured.ends_with(text) {
        let byte = output
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|error| panic!("waiting for {text:?}: {error}; output: {captured}"));
        captured.push(char::from(byte));
    }
}

fn agent() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir(root.path().join(".agents")).unwrap();
    fs::create_dir(root.path().join("bin")).unwrap();
    fs::write(root.path().join(".agents/agent.json"), r#"{"name":"Test","slug":"test","description":"Test","harness":"opencode","model":null,"thinking":null}"#).unwrap();
    fs::write(root.path().join(".agents/SOUL.md"), "Test").unwrap();
    let adapter = root.path().join("bin/opencode");
    fs::write(&adapter, r#"#!/bin/sh
if [ -n "$LAZYAGENTS_PI_READY" ]; then : > "$LAZYAGENTS_PI_READY"; fi
prompts=0
while IFS= read -r line; do
  printf '%s\n' "$line" >> requests.jsonl
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"agentCapabilities":{"sessionCapabilities":{"resume":{},"close":{}}}}}'
      ;;
    *'"method":"session/new"'*|*'"method":"session/resume"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"test","configOptions":[{"id":"model","type":"select","category":"model","currentValue":"fast","options":[{"value":"fast","name":"Fast"},{"value":"deep","name":"Deep"}]},{"id":"effort","type":"select","category":"thought_level","currentValue":"low","options":[{"value":"low","name":"Low"},{"value":"high","name":"High"}]}]}}'
      ;;
    *'"method":"session/set_config_option"'*)
      request_id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$request_id"
      ;;
    *'"method":"session/prompt"'*)
      prompts=$((prompts + 1))
      response_id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      case "$line" in
        *'"text":"Permission"'*)
          printf '%s\n' '{"jsonrpc":"2.0","id":78,"method":"session/request_permission","params":{"toolCall":{"title":"bash","kind":"execute","rawInput":{"command":"pwd"}},"options":[{"optionId":"allow","name":"Allow once","kind":"allow_once"},{"optionId":"always","name":"Always allow bash","kind":"allow_always"}]}}'
          IFS= read -r permission
          printf '%s\n' "$permission" >> requests.jsonl
          ;;
        *'"text":"Wait"'*)
          printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"Waiting\n\n"}}}}'
          continue
          ;;
        *'"text":"Fail"'*)
          printf '%s\n' '{"jsonrpc":"2.0","id":3,"error":{"code":-32603,"message":"test configuration failure"}}'
          continue
          ;;
      esac
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"Before\n\n"}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"tool_call","toolCallId":"1","title":"Read file","status":"pending"}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"tool_call_update","toolCallId":"1","status":"completed","rawOutput":"File contents"}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"After\n\n"}}}}'
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$response_id"
      ;;
    *'"method":"session/cancel"'*)
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"tool_call_update","toolCallId":"late","title":"Late result","status":"completed","rawOutput":"Saved before stopping"}}}'
      printf '%s\n' '{"jsonrpc":"2.0","id":77,"method":"session/request_permission","params":{"toolCall":{"title":"Late permission"},"options":[{"optionId":"allow","name":"Allow once","kind":"allow_once"}]}}'
      IFS= read -r permission
      case "$permission" in
        *'"outcome":"cancelled"'*) ;;
        *) exit 2 ;;
      esac
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"cancelled"}}\n' "$response_id"
      ;;
    *'"method":"session/close"'*)
      exit 0
      ;;
  esac
done
"#).unwrap();
    fs::set_permissions(adapter, fs::Permissions::from_mode(0o755)).unwrap();
    root
}

#[test]
fn ctrl_c_exits_with_stdin_open() {
    let root = agent();
    let mut chat = Chat::start(root.path(), false);
    chat.wait_status("> ");
    std::thread::sleep(Duration::from_millis(50));
    // The signal handler must release the process without another stdin read.
    unsafe {
        libc::kill(chat.child.id() as libc::pid_t, libc::SIGINT);
    }
    chat.wait_for_exit();
}

#[test]
fn replays_assistant_and_tool_events_in_original_order() {
    let root = agent();
    let mut chat = Chat::start(root.path(), false);
    chat.wait_status("> ");
    chat.send("Hello\n");
    chat.wait_for("After\n\n");
    chat.wait_status("> ");
    assert_eq!(chat.text, "Before\n\nAfter\n\n");
    chat.send("/quit\n");
    chat.wait_for_exit();

    let mut resumed = Chat::start(root.path(), true);
    resumed.wait_status("> ");
    let before = resumed.status_text.find("Before").unwrap();
    let tool = resumed.status_text.find("read file:").unwrap();
    let after = resumed.status_text.find("After").unwrap();
    assert!(before < tool && tool < after, "{}", resumed.status_text);
    assert_eq!(resumed.status_text.matches("Before").count(), 1);
    resumed.send("/quit\n");
    resumed.wait_for_exit();
    assert!(resumed.output.recv_timeout(Duration::from_secs(1)).is_err());
}

#[test]
fn preserves_protocol_error_details_in_the_session_log() {
    let root = agent();
    let mut chat = Chat::start(root.path(), false);
    chat.wait_status("> ");
    chat.send("Fail\nHello\n");
    chat.wait_for_status(false);
    let log = fs::read_dir(root.path().join(".agents/sessions"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let contents = fs::read_to_string(log).unwrap();
    assert!(!contents.contains("Hello"));
    let error = contents
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .find(|record| record["type"] == "error")
        .unwrap();
    assert!(error["detail"]
        .as_str()
        .unwrap()
        .contains("ACP error -32603: test configuration failure"));
    assert_eq!(
        error["message"],
        "OpenCode could not complete the request. Try again."
    );
}

#[test]
fn ctrl_c_stops_the_turn_and_accepts_another_prompt() {
    let root = agent();
    let mut chat = Chat::start(root.path(), false);
    chat.wait_status("> ");
    chat.send("Wait\n");
    chat.wait_for("Waiting\n\n");
    std::thread::sleep(Duration::from_millis(50));
    unsafe {
        libc::kill(chat.child.id() as libc::pid_t, libc::SIGINT);
    }
    chat.wait_status("Turn cancelled.\n");
    chat.wait_status("> ");
    let log = fs::read_dir(root.path().join(".agents/sessions"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let contents = fs::read_to_string(log).unwrap();
    assert!(contents.contains("Saved before stopping"));
    assert!(contents.contains("\"cancelled\":true"));
    chat.send("Continue\n");
    chat.wait_for("After\n\n");
    chat.wait_status("> ");
    chat.send("/quit\n");
    chat.wait_for_exit();
}

#[test]
fn piped_timeout_returns_failure_after_preserving_late_events() {
    let root = agent();
    let path = root.path().join(".agents/agent.json");
    let mut config: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    config["idle_timeout"] = 1.into();
    fs::write(path, serde_json::to_vec(&config).unwrap()).unwrap();
    let mut chat = Chat::start(root.path(), false);
    chat.wait_status("> ");
    chat.send("Wait\nHello\n");
    chat.wait_for_status(false);
    let path = fs::read_dir(root.path().join(".agents/sessions"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let log = fs::read_to_string(path).unwrap();
    assert!(log.contains("Saved before stopping"));
    assert!(!log.contains("Hello"));
}

#[test]
fn only_new_sessions_apply_agent_model_and_thinking_settings() {
    for (resume, model, thinking) in [
        (false, "deep", "high"),
        (true, "deep", "high"),
        (false, "fast", "low"),
    ] {
        let root = agent();
        let config_path = root.path().join(".agents/agent.json");
        let mut config: serde_json::Value =
            serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
        config["model"] = model.into();
        config["thinking"] = thinking.into();
        fs::write(config_path, serde_json::to_vec(&config).unwrap()).unwrap();
        if resume {
            fs::create_dir(root.path().join(".agents/sessions")).unwrap();
            fs::write(root.path().join(".agents/sessions/01.jsonl"),
                "{\"acp_session_id\":\"test\",\"harness\":\"opencode\"}\n{\"type\":\"message\",\"role\":\"user\",\"content\":\"Old prompt\"}\n").unwrap();
        }
        let mut chat = Chat::start(root.path(), resume);
        chat.wait_status("> ");
        chat.send("/quit\n");
        chat.wait_for_exit();
        let calls = fs::read_to_string(root.path().join("requests.jsonl")).unwrap();
        let settings: Vec<serde_json::Value> = calls
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .filter(|call| call["method"] == "session/set_config_option")
            .collect();
        if resume || model == "fast" {
            assert!(settings.is_empty());
            assert!(chat.status_text.contains("model: fast (Low)"));
        } else {
            assert_eq!(settings.len(), 2);
            assert_eq!(settings[0]["params"]["value"], "deep");
            assert_eq!(settings[1]["params"]["value"], "high");
        }
    }
}

#[test]
fn missing_harness_is_reported_before_missing_adapter() {
    let root = agent();
    let config_path = root.path().join(".agents/agent.json");
    let mut config: serde_json::Value =
        serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    config["harness"] = "claude".into();
    fs::write(config_path, serde_json::to_vec(&config).unwrap()).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_lazyagents"))
        .arg("chat")
        .current_dir(root.path())
        .env("PATH", root.path().join("bin"))
        .output()
        .unwrap();
    assert!(!output.status.success());
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(
        error.contains("Claude Code is not installed or is not on PATH"),
        "{error}"
    );
    assert!(!error.contains("adapter"));
    assert!(!root.path().join(".agents/runtime").exists());
}

#[test]
fn default_full_access_approves_active_requests_without_saving_grants() {
    let root = agent();
    let mut chat = Chat::start(root.path(), false);
    chat.send("/status\nPermission\n/quit\n");
    chat.wait_status("permissions: full access");
    chat.wait_for_exit();
    let decisions = answers(root.path(), 78);
    assert_eq!(decisions.len(), 1);
    assert_eq!(decisions[0]["outcome"]["optionId"], "allow");
    let config: serde_json::Value =
        serde_json::from_slice(&fs::read(root.path().join(".agents/agent.json")).unwrap()).unwrap();
    assert!(config.get("permissions").is_none());
}

#[test]
fn terminal_formats_submitted_prompts_and_shows_waiting_before_output() {
    let root = agent();
    let config_path = root.path().join(".agents/agent.json");
    let mut initial_config: serde_json::Value =
        serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    initial_config["draft"] = "recovered draft".into();
    initial_config["permission_mode"] = "ask".into();
    fs::write(&config_path, initial_config.to_string()).unwrap();

    let adapter = root.path().join("bin/opencode");
    let source = fs::read_to_string(&adapter).unwrap();
    let marker = "      printf '%s\\n' '{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{\"update\":{\"sessionUpdate\":\"agent_message_chunk\",\"content\":{\"text\":\"Before\\n\\n\"}}}}'";
    assert!(source.contains(marker));
    fs::write(&adapter, source.replace(marker, &format!(r#"      sleep 0.2
      printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"update":{{"sessionUpdate":"agent_thought_chunk","content":{{"text":"\n\n"}}}}}}}}'
      printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"update":{{"sessionUpdate":"agent_thought_chunk","content":{{"text":"**Checking weather**"}}}}}}}}'
{marker}"#))).unwrap();

    let update = |update: serde_json::Value| {
        format!(
            "      printf '%s\\n' '{}'\n",
            serde_json::json!({
                "jsonrpc": "2.0", "method": "session/update", "params": {"update": update}
            })
        )
    };
    let mut events = update(serde_json::json!({
        "sessionUpdate": "agent_message_chunk", "content": {"text": format!("```text\n{}", "x".repeat(600))}
    }));
    events.push_str("      sleep 0.2\n");
    events.push_str(&update(serde_json::json!({
        "sessionUpdate": "agent_message_chunk", "content": {"text": "tail"}
    })));
    events.push_str("      sleep 0.2\n");
    events.push_str(&update(serde_json::json!({
        "sessionUpdate": "agent_message_chunk", "content": {"text": "\n```\n"}
    })));
    for id in ["A", "B"] {
        events.push_str(&update(serde_json::json!({
            "sessionUpdate": "tool_call", "toolCallId": id, "title": format!("Tool {id}"), "status": "in_progress"
        })));
    }
    for id in ["B", "A"] {
        events.push_str("      sleep 0.1\n");
        events.push_str(&update(serde_json::json!({
            "sessionUpdate": "tool_call_update", "toolCallId": id, "status": "completed", "rawOutput": "Result"
        })));
    }
    let source = fs::read_to_string(&adapter).unwrap();
    fs::write(
        &adapter,
        source.replace(marker, &format!("{events}{marker}")),
    )
    .unwrap();

    let (mut chat, mut terminal, _slave) = terminal_chat(root.path(), 40, 24);
    wait_terminal(&mut chat, &mut terminal, "recovered draft");
    wait_terminal(&mut chat, &mut terminal, "\r\x1b[17C");
    assert!(chat.text.contains("harness: "));
    assert!(!chat.text.contains("ask for approval"));
    let rule = "─".repeat(40).bytes().map(char::from).collect::<String>();
    let first_input = chat.text.rsplit(" commands").next().unwrap();
    assert_eq!(
        first_input.matches(&rule).count(),
        0,
        "input must have no borders: {first_input:?}"
    );
    fn resize_input(chat: &mut Chat, terminal: &mut fs::File, columns: u16, cursor: &str) {
        use std::os::fd::AsRawFd;
        let size = libc::winsize {
            ws_row: 24,
            ws_col: columns,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let start = chat.text.len();
        assert_eq!(
            unsafe { libc::ioctl(terminal.as_raw_fd(), libc::TIOCSWINSZ as _, &size) },
            0
        );
        // TIOCSWINSZ already sends SIGWINCH to the foreground process group.
        // A duplicate signal can make the next resize consume a stale frame.
        wait_terminal(chat, terminal, "\x1b[?2026h");
        wait_terminal(chat, terminal, cursor);
        let rule = "─"
            .repeat(usize::from(columns))
            .bytes()
            .map(char::from)
            .collect::<String>();
        if cursor == "\r\x1b[17C" {
            assert!(chat.text[start..].contains("> \x1b[0mrecovered draft"));
            assert_eq!(chat.text[start..].matches("Test").count(), 0);
            assert!(
                chat.text[start..].contains("\x1b8\r\x1b[J"),
                "resize must clear the reflowed editor from its saved start"
            );
        }
        assert_eq!(
            chat.text[start..].matches(&rule).count(),
            0,
            "resized input must not draw borders at {columns} columns: {:?}",
            &chat.text[start..]
        );
    }
    for columns in [100, 24, 40] {
        resize_input(&mut chat, &mut terminal, columns, "\r\x1b[17C");
    }
    terminal.write_all(b"\x03draft to save").unwrap();
    wait_terminal(&mut chat, &mut terminal, "draft to save");
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let config: serde_json::Value =
            serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
        if config["draft"] == "draft to save" {
            break;
        }
        assert!(Instant::now() < deadline, "draft was not saved: {config}");
        std::thread::sleep(Duration::from_millis(20));
    }
    terminal.write_all(b"\x03").unwrap();
    wait_terminal(&mut chat, &mut terminal, "> ");
    let input_start = chat.text.len();
    terminal.write_all(b"\x03\x03discard me").unwrap();
    wait_terminal(&mut chat, &mut terminal, "discard me");
    terminal.write_all(b"\x03escape this").unwrap();
    wait_terminal(&mut chat, &mut terminal, "escape this");
    terminal.write_all(b"\x1b").unwrap();
    wait_terminal(&mut chat, &mut terminal, "> ");
    assert!(
        !chat.text[input_start..].contains("\x1b[?2004l"),
        "input cancellation restarted the editor: {:?}",
        &chat.text[input_start..]
    );
    terminal.write_all(b"Hello\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "After\r\n");
    assert!(
        chat.text
            .contains("\x1b[0;97m| \x1b[0m\x1b[0;1;97mHello\x1b[0m"),
        "{:?}",
        chat.text
    );
    assert!(chat.text.find("Thinking for ").unwrap() < chat.text.find("Checking weather").unwrap());
    assert!(!chat.text.contains("**Checking weather**"));
    assert!(chat.text.contains("\x1b[38;5;242mChecking weather\r\n"));
    let code_start = chat.text.find(&"x".repeat(512)).unwrap();
    let code_end = chat.text[code_start..].find("tail").unwrap() + code_start;
    assert!(!chat.text[code_start..code_end].contains("Thinking for "));
    assert!(!chat.text[code_start..code_end].contains("Running:"));
    let terminal_bytes = chat
        .text
        .chars()
        .map(|character| character as u8)
        .collect::<Vec<_>>();
    let terminal_text = String::from_utf8(terminal_bytes).unwrap();
    assert!(
        !terminal_text.contains("○ tool a:\r\n"),
        "{terminal_text:?}"
    );
    for id in ["A", "B"] {
        assert_eq!(
            terminal_text
                .matches(&format!(
                    "\x1b[32m✓ \x1b[0m\x1b[38;5;250mtool {}:\r\n",
                    id.to_lowercase()
                ))
                .count(),
            1
        );
    }
    let next_input_start = chat.text.len();
    wait_terminal(&mut chat, &mut terminal, "> ");
    wait_terminal(&mut chat, &mut terminal, "\r\x1b[2C");
    assert_eq!(chat.text[next_input_start..].matches(&rule).count(), 0);
    let multiline_start = chat.text.len();
    terminal
        .write_all(
            b"\x1b[200~first line\nsecond line which wraps beyond forty columns here\x1b[201~\r",
        )
        .unwrap();
    wait_terminal(&mut chat, &mut terminal, "After\r\n");
    assert!(
        chat.text.contains(
            "\x1b[0;97m| \x1b[0m\x1b[0;1;97mfirst line\r\nsecond line which wraps beyond forty columns here\x1b[0m"
        ),
        "{:?}",
        chat.text
    );
    // The dedicated editor clears its region and writes the message at its top.
    // It no longer needs Rustyline's delete-line repair after submission.
    assert!(chat.text[multiline_start..].contains("\x1b[?7h\x1b[0;97m| "));
    let final_redraw = chat.text[multiline_start..]
        .split("\x1b[?2004l")
        .next()
        .unwrap()
        .rsplit("\x1b[K")
        .next()
        .unwrap();
    assert!(
        !final_redraw.contains(&rule),
        "submitted message kept an input border: {final_redraw:?}"
    );
    wait_terminal(&mut chat, &mut terminal, "> ");
    terminal.write_all(b"Wait\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "Waiting\r\n");
    terminal.write_all(b"\x1b[D").unwrap();
    std::thread::sleep(Duration::from_millis(100));
    assert!(!fs::read_to_string(root.path().join("requests.jsonl"))
        .unwrap()
        .contains("session/cancel"));
    terminal.write_all(b"\x1b").unwrap();
    wait_terminal(&mut chat, &mut terminal, "Turn cancelled.\r\n");
    wait_terminal(&mut chat, &mut terminal, "> ");
    terminal.write_all(b"Permission\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "always allow");
    terminal.write_all(b"\x1b[B\x1b[B\x1b[B\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "After\r\n");
    wait_terminal(&mut chat, &mut terminal, "> ");
    terminal.write_all(b"/model\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "Select model");
    terminal.write_all(b"\x1b[B\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "Select reasoning level");
    terminal.write_all(b"\x1b[B\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "Reasoning: High");
    wait_terminal(&mut chat, &mut terminal, "> ");
    terminal.write_all(b"/model\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "> deep");
    terminal.write_all(b"\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "> High");
    terminal.write_all(b"\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "Reasoning: High");
    wait_terminal(&mut chat, &mut terminal, "> ");
    terminal.write_all(b"/status\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "permissions: ask for approval");
    wait_terminal(&mut chat, &mut terminal, "> ");
    let config: serde_json::Value =
        serde_json::from_slice(&fs::read(root.path().join(".agents/agent.json")).unwrap()).unwrap();
    assert_eq!(config["permission_mode"], "ask");
    assert_eq!(config["model"], "deep");
    assert_eq!(config["thinking"], "high");
    assert_eq!(config["draft"], "");
    assert_eq!(config["permissions"].as_array().unwrap().len(), 1);
    terminal.write_all(b"/model\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "Select model");
    terminal.write_all(b"\x1b").unwrap();
    wait_terminal(&mut chat, &mut terminal, "<canceled>");
    wait_terminal(&mut chat, &mut terminal, "> ");
    terminal.write_all(b"Still here\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "After\r\n");
    wait_terminal(&mut chat, &mut terminal, "> ");
    // The menu filters, Escape preserves the prefix, and Right never inserts menu text.
    terminal.write_all(b"/sta").unwrap();
    wait_terminal(&mut chat, &mut terminal, "\r\x1b[6C");
    terminal.write_all(b"\x1b").unwrap();
    wait_terminal(&mut chat, &mut terminal, "\r\x1b[6C");
    terminal.write_all(b"\x1b[Ctus\r").unwrap();
    wait_terminal(
        &mut chat,
        &mut terminal,
        "usage: not reported by harness\r\n",
    );
    wait_terminal(&mut chat, &mut terminal, "> ");
    // Navigate the full list in both directions and run a choice from just '/'.
    let menu_start = chat.text.len();
    terminal.write_all(b"/").unwrap();
    wait_terminal(&mut chat, &mut terminal, "\r\x1b[3C");
    let menu = &chat.text[menu_start..];
    for name in [
        "/model",
        "/new",
        "/status",
        "/quit",
        "/sessions",
        "/harness",
    ] {
        assert!(
            menu.contains(name),
            "missing {name} in command menu: {menu:?}"
        );
    }
    if std::env::var_os("NO_COLOR").is_none() {
        assert!(menu.contains("\x1b[97m> /model"));
        assert!(menu.contains("\x1b[38;5;250m  /new"));
    }
    for columns in [100, 24, 40] {
        resize_input(&mut chat, &mut terminal, columns, "\r\x1b[3C");
    }
    terminal.write_all(b"\x1b[A\x1b[B\x1b[B\x1b[B\r").unwrap();
    wait_terminal(
        &mut chat,
        &mut terminal,
        "usage: not reported by harness\r\n",
    );
    wait_terminal(&mut chat, &mut terminal, "> ");
    assert!(!chat.text[menu_start..].contains("> /status\r"));
    let completion_start = chat.text.len();
    terminal.write_all(b"/s\t").unwrap();
    wait_terminal(&mut chat, &mut terminal, "\r\x1b[9C");
    assert!(chat.text[completion_start..].contains("/status"));
    assert!(!chat.text[completion_start..].contains("usage: not reported"));
    terminal.write_all(b"\r").unwrap();
    wait_terminal(
        &mut chat,
        &mut terminal,
        "usage: not reported by harness\r\n",
    );
    wait_terminal(&mut chat, &mut terminal, "> ");
    assert!(
        chat.text[completion_start..].contains("\x1b[K"),
        "status must reclaim the hidden command and border rows: {:?}",
        &chat.text[completion_start..]
    );
    let submitted_row = chat.text[completion_start..]
        .split("\x1b[?2004l")
        .next()
        .unwrap()
        .rsplit("\x1b[K")
        .next()
        .unwrap();
    assert!(
        !submitted_row.contains("/s") && !submitted_row.contains('>'),
        "command remained after the final redraw: {submitted_row:?}"
    );
    assert!(chat.text.contains("reasoning: High"));
    let new_session_start = chat.text.len();
    terminal.write_all(b"/new\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "\r\n\r\nNew session started\r\n");
    assert!(!chat.text[new_session_start..].contains("\x1b[3J"));
    assert!(!chat.text[new_session_start..].contains("\x1b[2J"));
    let fresh_screen = chat.text.len();
    wait_terminal(&mut chat, &mut terminal, "> ");
    assert!(chat.text[fresh_screen..].contains("Test"));
    assert!(chat.text[fresh_screen..].contains("deep"));
    assert!(!chat.text[fresh_screen..].contains("New conversation."));
    terminal.write_all(b"\x1b[A").unwrap();
    wait_terminal(&mut chat, &mut terminal, "Still here");
    terminal.write_all(b"\x03Fresh start\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "After\r\n");
    wait_terminal(&mut chat, &mut terminal, "> ");
    terminal.write_all(b"/quit\r").unwrap();
    chat.wait_for_exit();
    let requests = fs::read_to_string(root.path().join("requests.jsonl")).unwrap();
    let requests = requests
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .collect::<Vec<_>>();
    let last_prompt = requests
        .iter()
        .rev()
        .find(|request| request["method"] == "session/prompt")
        .unwrap();
    assert_eq!(last_prompt["params"]["prompt"][0]["text"], "Fresh start");
    let mut plain = String::new();
    let mut ansi = 0;
    for byte in chat.text.chars().map(|c| c as u8) {
        plain_byte(&mut plain, &mut ansi, byte);
    }
    assert!(plain.contains("> permission (bash): always allow"));
    assert!(!plain.contains("? bash"));
    let permission = requests
        .iter()
        .find(|request| request["id"] == 78 && request.get("result").is_some())
        .unwrap();
    assert_eq!(permission["result"]["outcome"]["optionId"], "allow");
    let settings = requests
        .iter()
        .filter(|request| request["method"] == "session/set_config_option")
        .collect::<Vec<_>>();
    assert_eq!(settings.len(), 4);
    assert_eq!(settings[2]["params"]["value"], "deep");
    assert_eq!(settings[3]["params"]["value"], "high");
    assert_eq!(
        requests
            .iter()
            .filter(|request| request["method"] == "session/new")
            .count(),
        2
    );
    assert_eq!(settings[0]["params"]["configId"], "model");
    assert_eq!(settings[0]["params"]["value"], "deep");
    assert_eq!(settings[1]["params"]["configId"], "effort");
    assert_eq!(settings[1]["params"]["value"], "high");
    assert!(requests
        .iter()
        .filter(|request| request["method"] == "session/prompt")
        .all(|request| !matches!(
            request["params"]["prompt"][0]["text"].as_str(),
            Some("/model" | "/new" | "/status" | "/sessions" | "/harness" | "/quit")
        )));
}

fn wait_terminal(chat: &mut Chat, terminal: &mut fs::File, suffix: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut plain = String::new();
    let mut ansi = 0;
    loop {
        let byte = chat
            .output
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|error| panic!("waiting for {suffix:?}: {error}; {:?}", chat.text));
        chat.text.push(char::from(byte));
        plain_byte(&mut plain, &mut ansi, byte);
        if chat.text.ends_with("\x1b[6n") {
            terminal.write_all(b"\x1b[1;1R").unwrap();
        }
        if if suffix.contains('\x1b') {
            chat.text.ends_with(suffix)
        } else {
            plain.ends_with(suffix)
        } {
            break;
        }
    }
}

#[test]
fn model_command_asks_for_model_settings_and_new_sessions_restore_them() {
    let root = agent();
    let adapter = root.path().join("bin/opencode");
    let context = r#"{"id":"context","name":"Context","type":"select","category":"model_config","currentValue":"200k","options":[{"value":"200k","name":"200K"},{"value":"1m","name":"1M"}]}"#;
    let fast = r#"{"id":"fast-mode","name":"Fast mode","type":"boolean","category":"model_config","currentValue":false}"#;
    let effort = r#"{"id":"effort","type":"select","category":"thought_level","currentValue":"low","options":[{"value":"low","name":"Low"},{"value":"high","name":"High"}]}"#;
    let deep = r#"{"id":"model","type":"select","category":"model","currentValue":"deep","options":[{"value":"fast","name":"Fast"},{"value":"deep","name":"Deep"}]}"#;
    let source = fs::read_to_string(&adapter).unwrap();
    let new_session = r#"{"value":"high","name":"High"}]}]}}'"#;
    let generic = "    *'\"method\":\"session/set_config_option\"'*)\n";
    assert!(source.contains(new_session) && source.contains(generic));
    // Only the deep model offers fast mode, so the list changes after the first answer.
    let source = source
        .replace(
            new_session,
            &format!(r#"{{"value":"high","name":"High"}}]}},{context}]}}}}'"#),
        )
        .replace(
            generic,
            &format!(
                r#"    *'"method":"session/set_config_option"'*'"configId":"model"'*'"value":"deep"'*)
      request_id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"configOptions":[{deep},{effort},{fast},{context}]}}}}\n' "$request_id"
      ;;
{generic}"#
            ),
        );
    fs::write(&adapter, source).unwrap();

    let (mut chat, mut terminal, _slave) = terminal_chat(root.path(), 80, 24);
    wait_terminal(&mut chat, &mut terminal, "> ");
    terminal.write_all(b"/model\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "Select model");
    terminal.write_all(b"\x1b[B\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "Select reasoning level");
    terminal.write_all(b"\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "> no");
    terminal.write_all(b"\x1b[A\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "Select context");
    terminal.write_all(b"\x1b[B\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "Context: 1M\r\n");
    assert!(chat.text.contains("Reasoning: Low"));
    assert!(chat.text.contains("Fast mode: on"));
    wait_terminal(&mut chat, &mut terminal, "> ");
    terminal.write_all(b"/status\r").unwrap();
    wait_terminal(
        &mut chat,
        &mut terminal,
        "usage: not reported by harness\r\n",
    );
    wait_terminal(&mut chat, &mut terminal, "> ");
    assert!(chat.text.contains("fast mode: on\r\ncontext: 1M\r\n"));
    terminal.write_all(b"/quit\r").unwrap();
    chat.wait_for_exit();

    let settings = |root: &std::path::Path| {
        fs::read_to_string(root.join("requests.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .filter(|request| request["method"] == "session/set_config_option")
            .map(|request| request["params"].clone())
            .collect::<Vec<_>>()
    };
    let expected = [
        serde_json::json!({"sessionId": "test", "configId": "model", "value": "deep"}),
        serde_json::json!({"sessionId": "test", "configId": "fast-mode", "type": "boolean", "value": true}),
        serde_json::json!({"sessionId": "test", "configId": "context", "value": "1m"}),
    ];
    assert_eq!(settings(root.path()), expected);
    let config_path = root.path().join(".agents/agent.json");
    let mut config: serde_json::Value =
        serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(config["model"], "deep");
    assert_eq!(config["thinking"], "low");
    assert_eq!(
        config["model_config"],
        serde_json::json!({"context": "1m", "fast-mode": true})
    );

    config["model_config"]["retired"] = "x".into();
    fs::write(&config_path, config.to_string()).unwrap();
    fs::remove_file(root.path().join("requests.jsonl")).unwrap();
    let mut chat = Chat::start(root.path(), false);
    chat.wait_status("> ");
    assert!(chat
        .status_text
        .contains("warning: saved model setting \"retired\" x is unavailable; using the default"));
    chat.send("/quit\n");
    chat.wait_for_exit();
    assert_eq!(
        settings(root.path()),
        [
            expected[0].clone(),
            expected[2].clone(),
            expected[1].clone()
        ]
    );
}

fn terminal_chat(root: &std::path::Path, columns: u16, rows: u16) -> (Chat, fs::File, fs::File) {
    terminal_command(root, columns, rows, "chat")
}

fn terminal_command(
    root: &std::path::Path,
    columns: u16,
    rows: u16,
    subcommand: &str,
) -> (Chat, fs::File, fs::File) {
    terminal_with_env(root, columns, rows, subcommand, &[])
}

fn terminal_with_env(
    root: &std::path::Path,
    columns: u16,
    rows: u16,
    subcommand: &str,
    env: &[(&str, &str)],
) -> (Chat, fs::File, fs::File) {
    use std::os::fd::FromRawFd;
    use std::os::unix::process::CommandExt;
    let mut master = -1;
    let mut slave = -1;
    let mut size = libc::winsize {
        ws_row: rows,
        ws_col: columns,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // Give the editor a real terminal so wrapping and final redraws are exercised.
    assert_eq!(
        unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                // macOS takes a mutable pointer; Linux takes a const pointer.
                &raw mut size,
            )
        },
        0
    );
    let terminal = unsafe { fs::File::from_raw_fd(master) };
    let slave = unsafe { fs::File::from_raw_fd(slave) };
    let saved_slave = slave.try_clone().unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_lazyagents"));
    command
        .arg(subcommand)
        .current_dir(root)
        .env_clear()
        .env("TERM", "xterm-256color")
        .envs(env.iter().copied())
        .env("HOME", root)
        .env("XDG_DATA_HOME", root.join("data"))
        .env("LAZYAGENTS_ACP_VERSION", "1")
        .env(
            "PATH",
            format!(
                "{}:{}",
                root.join("bin").display(),
                std::env::var("PATH").unwrap()
            ),
        )
        .stdin(slave.try_clone().unwrap())
        .stdout(slave.try_clone().unwrap())
        .stderr(slave);
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let (_, status) = mpsc::channel();
    let chat = Chat {
        child: command.spawn().unwrap(),
        output: read_output(terminal.try_clone().unwrap()),
        status,
        text: String::new(),
        status_text: String::new(),
    };
    (chat, terminal, saved_slave)
}

// Feed actual PTY bytes to a screen parser, including cursor-position replies.
fn terminal_byte(chat: &mut Chat, terminal: &mut fs::File, screen: &mut vt100::Parser, byte: u8) {
    chat.text.push(char::from(byte));
    screen.process(&[byte]);
    if chat.text.ends_with("\x1b[6n") {
        let (row, column) = screen.screen().cursor_position();
        write!(terminal, "\x1b[{};{}R", row + 1, column + 1).unwrap();
    }
}

fn terminal_frame(chat: &mut Chat, terminal: &mut fs::File, screen: &mut vt100::Parser) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let byte = chat
            .output
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|error| {
                panic!("waiting for frame: {error}; {}", screen.screen().contents())
            });
        terminal_byte(chat, terminal, screen, byte);
        if chat.text.ends_with("\x1b[?2026l") {
            break;
        }
    }
    // Consume the final cursor movement and any other frames from batched keys.
    while let Ok(byte) = chat.output.recv_timeout(Duration::from_millis(30)) {
        terminal_byte(chat, terminal, screen, byte);
    }
}

#[test]
fn terminal_paste_history_resize_and_cleanup() {
    use std::os::fd::AsRawFd;
    let root = agent();
    let (mut chat, mut terminal, _slave) = terminal_chat(root.path(), 40, 24);
    let mut screen = vt100::Parser::new(24, 40, 500);
    terminal_frame(&mut chat, &mut terminal, &mut screen);
    assert!(
        chat.output
            .recv_timeout(Duration::from_millis(100))
            .is_err(),
        "idle input repainted"
    );
    // Signals can collapse a shrink/grow pair into the same final dimensions.
    unsafe {
        libc::kill(chat.child.id() as i32, libc::SIGWINCH);
    }
    terminal_frame(&mut chat, &mut terminal, &mut screen);
    let text = format!("e\u{301}👩🏽‍💻🇺🇿\n{}tail", "long line 界\n".repeat(40));
    write!(terminal, "\x1b[200~{text}\x1b[201~").unwrap();
    terminal_frame(&mut chat, &mut terminal, &mut screen);
    for (width, height) in [(8, 8), (1, 3), (2, 2), (80, 24), (24, 10), (40, 24)] {
        let size = libc::winsize {
            ws_row: height,
            ws_col: width,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        screen.screen_mut().set_size(height, width);
        assert_eq!(
            unsafe { libc::ioctl(terminal.as_raw_fd(), libc::TIOCSWINSZ as _, &size) },
            0
        );
        unsafe {
            libc::kill(chat.child.id() as i32, libc::SIGWINCH);
        }
        terminal_frame(&mut chat, &mut terminal, &mut screen);
        let (row, column) = screen.screen().cursor_position();
        assert!(row < height && column < width);
        assert!(!screen.screen().alternate_screen());
    }
    terminal.write_all(b"\r").unwrap();
    // Wait for the next editor, after the fake harness returns its answer.
    loop {
        terminal_frame(&mut chat, &mut terminal, &mut screen);
        if chat.text.contains("After\r\n") && screen.screen().contents().contains("> ") {
            break;
        }
    }
    terminal.write_all(b"\x12\x1b[200~tail\x1b[201~").unwrap();
    terminal_frame(&mut chat, &mut terminal, &mut screen);
    assert!(chat.text.contains("reverse-i-search"));
    terminal.write_all(b"\x1b").unwrap();
    terminal_frame(&mut chat, &mut terminal, &mut screen);
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let config: serde_json::Value =
            serde_json::from_slice(&fs::read(root.path().join(".agents/agent.json")).unwrap())
                .unwrap();
        if config["draft"] == text {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "history did not restore the pasted input"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    terminal.write_all(b"\x03one\x1b\rsecond\x0athird").unwrap();
    terminal_frame(&mut chat, &mut terminal, &mut screen);
    assert!(
        screen.screen().contents().contains("> one\nsecond\nthird"),
        "{}",
        screen.screen().contents()
    );
    terminal.write_all(b"\x03\x04").unwrap();
    chat.wait_for_exit();
    while let Ok(byte) = chat.output.recv_timeout(Duration::from_millis(50)) {
        terminal_byte(&mut chat, &mut terminal, &mut screen, byte);
    }
    let mut mode = std::mem::MaybeUninit::<libc::termios>::uninit();
    assert_eq!(
        unsafe { libc::tcgetattr(terminal.as_raw_fd(), mode.as_mut_ptr()) },
        0
    );
    let mode = unsafe { mode.assume_init() };
    assert_ne!(mode.c_lflag & libc::ICANON, 0);
    assert_ne!(mode.c_lflag & libc::ECHO, 0);
    assert!(chat.text.contains("\x1b[?2004l"));
    assert!(!screen.screen().hide_cursor());
    assert!(!screen.screen().bold());
    let requests = fs::read_to_string(root.path().join("requests.jsonl")).unwrap();
    let request = requests
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .find(|request| request["method"] == "session/prompt")
        .unwrap();
    assert_eq!(request["params"]["prompt"][0]["text"], text);
}

#[test]
fn terminal_restores_modes_when_draft_save_fails() {
    use std::os::fd::AsRawFd;
    let root = agent();
    let (mut chat, mut terminal, _slave) = terminal_chat(root.path(), 40, 24);
    let mut screen = vt100::Parser::new(24, 40, 100);
    terminal_frame(&mut chat, &mut terminal, &mut screen);
    // Make the config unwritable without relying on user privileges.
    let config = root.path().join(".agents/agent.json");
    fs::remove_file(&config).unwrap();
    fs::create_dir(&config).unwrap();
    terminal.write_all(b"Hello\r").unwrap();
    chat.wait_for_status(false);
    while let Ok(byte) = chat.output.recv_timeout(Duration::from_millis(50)) {
        terminal_byte(&mut chat, &mut terminal, &mut screen, byte);
    }
    let mut mode = std::mem::MaybeUninit::<libc::termios>::uninit();
    assert_eq!(
        unsafe { libc::tcgetattr(terminal.as_raw_fd(), mode.as_mut_ptr()) },
        0
    );
    let mode = unsafe { mode.assume_init() };
    assert_ne!(mode.c_lflag & libc::ICANON, 0);
    assert_ne!(mode.c_lflag & libc::ECHO, 0);
    assert!(chat.text.contains("\x1b[?2004l"));
    assert!(!screen.screen().hide_cursor());
    assert!(!screen.screen().bold());
}

#[test]
fn terminal_keeps_submitted_draft_when_session_creation_fails() {
    let root = agent();
    let (mut chat, mut terminal, _slave) = terminal_chat(root.path(), 80, 24);
    let mut screen = vt100::Parser::new(24, 80, 100);
    terminal_frame(&mut chat, &mut terminal, &mut screen);
    fs::write(root.path().join(".agents/sessions"), "blocked").unwrap();
    terminal.write_all(b"valuable unsaved prompt\r").unwrap();
    chat.wait_for_status(false);
    let config: serde_json::Value =
        serde_json::from_slice(&fs::read(root.path().join(".agents/agent.json")).unwrap()).unwrap();
    assert_eq!(config["draft"], "valuable unsaved prompt");
}

// Inquire may enable colors independently on macOS and Linux. Text waits ignore
// SGR styling; tests for editor control sequences still inspect the raw bytes.
fn plain_byte(text: &mut String, ansi: &mut u8, byte: u8) {
    match (*ansi, byte) {
        (0, 0x1b) => *ansi = 1,
        (0, _) => text.push(char::from(byte)),
        (1, b'[') => *ansi = 2,
        (1, b']') => *ansi = 3,
        (3, 7) | (4, b'\\') => *ansi = 0,
        (3, 0x1b) => *ansi = 4,
        (4, _) => *ansi = 3,
        (1, _) => *ansi = 0,
        (2, b'@'..=b'~') => *ansi = 0,
        _ => {}
    }
}

fn terminal_prompt(
    chat: &mut Chat,
    terminal: &mut fs::File,
    screen: &mut vt100::Parser,
    label: &str,
    input: &[u8],
) {
    let mut plain = String::new();
    let mut ansi = 0;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let byte = chat
            .output
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|error| panic!("waiting for {label}: {error}; {plain}"));
        terminal_byte(chat, terminal, screen, byte);
        plain_byte(&mut plain, &mut ansi, byte);
        if plain.contains(label) && chat.text.ends_with("\x1b[?25h") {
            break;
        }
    }
    terminal.write_all(input).unwrap();
}

fn preparing_agent() -> tempfile::TempDir {
    let root = agent();
    fs::remove_dir_all(root.path().join(".agents")).unwrap();
    for (name, script) in [
        ("pi", "#!/bin/sh\nexit 0\n"),
        ("node", "#!/bin/sh\nexec \"$@\"\n"),
        (
            "npm",
            r#"#!/bin/sh
set -eu
printf '%s\n' "$@" > npm-args
while [ "$#" -gt 0 ]; do
  if [ "$1" = --prefix ]; then
    shift
    prefix=$1
    break
  fi
  shift
done
printf '%s\n' "$prefix" > npm-prefix
mkdir -p "$prefix/node_modules/.bin" "$prefix/node_modules/pi-acp"
printf '%s\n' 'partial install' > "$prefix/node_modules/.bin/pi-acp"
printf '%s\n' '{"version":"0.0.0"}' > "$prefix/node_modules/pi-acp/package.json"
printf '%s\n' "$$" > npm.pid
sleep 60 &
sleeper=$!
printf '%s\n' "$sleeper" > npm-child.pid
trap 'kill "$sleeper" 2>/dev/null || true' EXIT
attempts=0
while [ ! -f finish-install ]; do
  attempts=$((attempts + 1))
  [ "$attempts" -lt 500 ] || exit 1
  sleep 0.02
done
kill "$sleeper"
wait "$sleeper" 2>/dev/null || true
cp bin/opencode "$prefix/node_modules/.bin/pi-acp"
chmod +x "$prefix/node_modules/.bin/pi-acp"
printf '%s\n' '{"version":"0.0.36"}' > "$prefix/node_modules/pi-acp/package.json"
"#,
        ),
    ] {
        let path = root.path().join("bin").join(name);
        fs::write(&path, script).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    root
}

fn existing_pi_agent() -> tempfile::TempDir {
    let root = preparing_agent();
    let runtime = root.path().join(".agents/runtime/acp-pi");
    fs::create_dir_all(runtime.join("node_modules/.bin")).unwrap();
    fs::create_dir_all(runtime.join("node_modules/pi-acp")).unwrap();
    let mut binary = fs::read(root.path().join("bin/opencode")).unwrap();
    binary.extend_from_slice(b"\n# previous adapter\n");
    let path = runtime.join("node_modules/.bin/pi-acp");
    fs::write(&path, binary).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        runtime.join("node_modules/pi-acp/package.json"),
        r#"{"version":"0.0.36"}"#,
    )
    .unwrap();
    fs::write(runtime.join("old-only"), "previous files").unwrap();
    fs::write(root.path().join(".agents/agent.json"), r#"{"name":"Test","slug":"test","description":"Test","harness":"pi","model":null,"thinking":null}"#).unwrap();
    fs::write(root.path().join(".agents/SOUL.md"), "Test").unwrap();
    root
}

fn assert_no_adapter_temporary_files(root: &std::path::Path) {
    let adapters = root.join(".lazyagents/adapters");
    assert!(!adapters.join(".staging").exists());
    assert!(!adapters.join(".locks").exists());
    if let Ok(prefix) = fs::read_to_string(root.join("npm-prefix")) {
        assert!(!std::path::Path::new(prefix.trim())
            .parent()
            .unwrap()
            .exists());
    }
    for entry in fs::read_dir(root.join(".agents/runtime")).unwrap() {
        let path = entry.unwrap().path();
        assert!(
            !path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(".acp-"),
            "adapter temporary files remain: {}",
            path.display()
        );
    }
}

fn assert_pi_chat_works(root: &std::path::Path) {
    let mut chat = Chat::start(root, false);
    chat.wait_status("> ");
    chat.send("Hello\n");
    chat.wait_for("After\n\n");
    assert_eq!(chat.text, "Before\n\nAfter\n\n");
    chat.send("/quit\n");
    chat.wait_for_exit();
}

fn terminal_progress(
    chat: &mut Chat,
    terminal: &mut fs::File,
    screen: &mut vt100::Parser,
    message: &str,
    marker: &std::path::Path,
) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !screen.screen().contents().contains(message) || !marker.exists() {
        if let Ok(byte) = chat.output.recv_timeout(Duration::from_millis(30)) {
            terminal_byte(chat, terminal, screen, byte);
        }
        assert!(
            Instant::now() < deadline,
            "waiting for {message}: {}",
            screen.screen().contents()
        );
    }
}

#[test]
fn setup_retries_invalid_text_and_cleans_up_scrolled_menus() {
    for (width, submit_model) in [(80, false), (40, false), (80, true)] {
        let root = agent();
        fs::remove_dir_all(root.path().join(".agents")).unwrap();
        let adapter = root.path().join("bin/opencode");
        let script = fs::read_to_string(&adapter).unwrap();
        let models = (0..12)
            .map(|index| serde_json::json!({"value": format!("model-{index}"), "name": format!("Model {index}")}))
            .collect::<Vec<_>>();
        fs::write(
            adapter,
            script.replace(
                r#"[{"value":"fast","name":"Fast"},{"value":"deep","name":"Deep"}]"#,
                &serde_json::to_string(&models).unwrap(),
            ),
        )
        .unwrap();
        let (mut chat, mut terminal, _slave) = terminal_command(root.path(), width, 12, "init");
        let mut screen = vt100::Parser::new(12, width, 100);
        let mut prompt = |label: &str, input: &[u8]| {
            terminal_prompt(&mut chat, &mut terminal, &mut screen, label, input);
        };
        prompt("Select harness runtime", b"OpenCode\r");
        prompt("What is your Agent name:", b"\r");
        prompt("the agent name must contain", b"   \r");
        prompt("What is your Agent name:", b" -- \r");
        prompt(
            "What is your Agent name:",
            b"\x7f\x7f\x7f\x7f\x7f\x7f\x7fBuddy\r",
        );
        prompt("Describe what your Agent does:", b"\r");
        prompt("the agent description cannot be empty", b"   \r");
        prompt("Describe what your Agent does:", b"friend\r");
        prompt(
            "Select model for your Agent:",
            if submit_model { b"\r" } else { b"\x1b" },
        );
        if submit_model {
            prompt("Select reasoning level for your Agent:", b"\x1b");
        }
        loop {
            let byte = chat.output.recv_timeout(Duration::from_secs(5)).unwrap();
            terminal_byte(&mut chat, &mut terminal, &mut screen, byte);
            if chat.text.ends_with("Setup cancelled.\r\n") {
                break;
            }
        }
        chat.wait_for_exit();
        assert!(chat.text.contains("> Agent name: \x1b[1mBuddy\x1b[0m\r\n"));
        let contents = screen.screen().contents();
        let answer = if submit_model {
            "> Model: model 0"
        } else {
            "> Agent description: friend"
        };
        assert!(
            contents.ends_with(&format!("{answer}\nSetup cancelled.")),
            "width={width}, submitted={submit_model}: {contents}"
        );
        assert!(!contents.contains("<canceled>"), "{contents}");
        assert!(!contents.contains("Select model"), "{contents}");
        assert!(!root.path().join(".agents").exists());
    }
}

#[test]
fn setup_soul_cancellation_stops_adapter_and_restores_terminal() {
    use std::os::fd::AsRawFd;
    for (key, ignore_cancel, keep_workspace) in [
        (Some("\x1b"), false, false),
        (Some("\x03"), false, true),
        (None, false, false),
        (Some("\x1b"), true, true),
    ] {
        let root = agent();
        fs::remove_dir_all(root.path().join(".agents")).unwrap();
        if keep_workspace {
            fs::create_dir(root.path().join("workspace")).unwrap();
            fs::write(root.path().join("workspace/keep.txt"), "existing work").unwrap();
        }
        let adapter = root.path().join("bin/opencode");
        let mut script = fs::read_to_string(&adapter)
            .unwrap()
            .replace("prompts=0", "prompts=0\nprintf '%s\\n' \"$$\" > adapter.pid")
            .replace(
                "      case \"$line\" in\n",
                "      case \"$line\" in\n        *'Create the system prompt for this agent.'*) continue ;;\n",
            );
        if ignore_cancel {
            script = script.replace(
                "    *'\"method\":\"session/cancel\"'*)",
                "    *'\"method\":\"session/cancel\"'*) continue ;;\n    unused)",
            );
        }
        fs::write(adapter, script).unwrap();
        let (mut chat, mut terminal, _slave) = terminal_command(root.path(), 80, 24, "init");
        let mut screen = vt100::Parser::new(24, 80, 100);
        for (label, input) in [
            ("Select harness runtime", "OpenCode\r"),
            ("What is your Agent name:", "Buddy\r"),
            ("Describe what your Agent does:", "friend\r"),
            ("Select model for your Agent:", "\r"),
            ("Select reasoning level for your Agent:", "\r"),
        ] {
            terminal_prompt(
                &mut chat,
                &mut terminal,
                &mut screen,
                label,
                input.as_bytes(),
            );
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(byte) = chat.output.recv_timeout(Duration::from_millis(30)) {
                terminal_byte(&mut chat, &mut terminal, &mut screen, byte);
            }
            if screen.screen().contents().contains("Creating SOUL.md...")
                && fs::read_to_string(root.path().join("requests.jsonl"))
                    .unwrap()
                    .contains("\"method\":\"session/prompt\"")
            {
                break;
            }
            assert!(Instant::now() < deadline, "SOUL generation did not start");
        }
        if let Some(key) = key {
            terminal.write_all(key.as_bytes()).unwrap();
        } else {
            assert_eq!(
                unsafe { libc::kill(chat.child.id() as i32, libc::SIGINT) },
                0
            );
        }
        let deadline = Instant::now() + Duration::from_secs(12);
        while !chat.text.ends_with("Setup cancelled.\r\n") {
            let byte = chat
                .output
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|error| panic!("cancelling SOUL: {error}; {:?}", chat.text));
            terminal_byte(&mut chat, &mut terminal, &mut screen, byte);
        }
        chat.wait_for_exit();
        let contents = screen.screen().contents();
        assert!(
            contents.ends_with("> Reasoning level: Low\nSetup cancelled."),
            "{contents}"
        );
        assert!(!contents.contains("Creating SOUL.md"), "{contents}");
        assert!(!contents.contains("\n\n\n"), "{contents}");
        assert!(!screen.screen().hide_cursor());
        assert!(!root.path().join(".agents").exists());
        assert!(!root.path().join("buddy").exists());
        if keep_workspace {
            assert_eq!(
                fs::read_to_string(root.path().join("workspace/keep.txt")).unwrap(),
                "existing work"
            );
        } else {
            assert!(!root.path().join("workspace").exists());
        }
        let requests = fs::read_to_string(root.path().join("requests.jsonl")).unwrap();
        assert!(requests.contains("\"method\":\"session/cancel\""));
        assert!(requests.contains("\"method\":\"session/close\""));
        let pid: i32 = fs::read_to_string(root.path().join("adapter.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(
            unsafe { libc::kill(pid, 0) },
            -1,
            "adapter is still running"
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
        let mut mode = std::mem::MaybeUninit::<libc::termios>::uninit();
        assert_eq!(
            unsafe { libc::tcgetattr(terminal.as_raw_fd(), mode.as_mut_ptr()) },
            0
        );
        let mode = unsafe { mode.assume_init() };
        assert_ne!(mode.c_lflag & libc::ICANON, 0);
        assert_ne!(mode.c_lflag & libc::ECHO, 0);
    }
}

#[test]
fn setup_preparation_cancellation_stops_npm_and_its_children() {
    for key in ["\x1b", "\x03"] {
        let root = preparing_agent();
        let (mut chat, mut terminal, _slave) = terminal_command(root.path(), 80, 24, "init");
        let mut screen = vt100::Parser::new(24, 80, 100);
        for (label, input) in [
            ("Select harness runtime", "Pi\r"),
            ("What is your Agent name:", "Buddy\r"),
            ("Describe what your Agent does:", "friend\r"),
        ] {
            terminal_prompt(
                &mut chat,
                &mut terminal,
                &mut screen,
                label,
                input.as_bytes(),
            );
        }
        terminal_progress(
            &mut chat,
            &mut terminal,
            &mut screen,
            "Preparing harness...",
            &root.path().join("npm-child.pid"),
        );
        terminal.write_all(key.as_bytes()).unwrap();
        while !chat.text.ends_with("Setup cancelled.\r\n") {
            let byte = chat.output.recv_timeout(Duration::from_secs(5)).unwrap();
            terminal_byte(&mut chat, &mut terminal, &mut screen, byte);
        }
        chat.wait_for_exit();
        let contents = screen.screen().contents();
        assert!(
            contents.ends_with("> Agent description: friend\nSetup cancelled."),
            "{contents}"
        );
        assert!(!contents.contains("Preparing harness"), "{contents}");
        assert!(!chat.text.contains("Installing "));
        assert!(!root.path().join(".agents").exists());
        assert!(!root.path().join("workspace").exists());
        for file in ["npm.pid", "npm-child.pid"] {
            let pid: i32 = fs::read_to_string(root.path().join(file))
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            while unsafe { libc::kill(pid, 0) } == 0 {
                assert!(Instant::now() < deadline, "{file} is still running");
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::ESRCH)
            );
        }
    }
}

#[test]
fn setup_preparation_cancellation_preserves_existing_adapter() {
    for key in ["\x1b", "\x03"] {
        let root = existing_pi_agent();
        let runtime = root.path().join(".agents/runtime/acp-pi");
        let binary = fs::read(runtime.join("node_modules/.bin/pi-acp")).unwrap();
        let manifest = fs::read(runtime.join("node_modules/pi-acp/package.json")).unwrap();
        let config = fs::read(root.path().join(".agents/agent.json")).unwrap();
        fs::write(root.path().join("buddy"), "old launcher").unwrap();
        let (mut chat, mut terminal, _slave) = terminal_command(root.path(), 80, 24, "init");
        let mut screen = vt100::Parser::new(24, 80, 100);
        for (label, input) in [
            ("Select harness runtime", "Pi\r"),
            ("What is your Agent name:", "Buddy\r"),
            ("Describe what your Agent does:", "friend\r"),
            ("Replace these files", "y\r"),
        ] {
            terminal_prompt(
                &mut chat,
                &mut terminal,
                &mut screen,
                label,
                input.as_bytes(),
            );
        }
        terminal_progress(
            &mut chat,
            &mut terminal,
            &mut screen,
            "Preparing harness...",
            &root.path().join("npm-child.pid"),
        );
        let prefix = std::path::PathBuf::from(
            fs::read_to_string(root.path().join("npm-prefix"))
                .unwrap()
                .trim(),
        );
        assert_eq!(
            prefix
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .canonicalize()
                .unwrap(),
            std::env::temp_dir().canonicalize().unwrap()
        );
        assert_ne!(prefix, runtime.canonicalize().unwrap());
        assert_eq!(
            fs::read_to_string(prefix.join("node_modules/.bin/pi-acp")).unwrap(),
            "partial install\n"
        );
        terminal.write_all(key.as_bytes()).unwrap();
        while !chat.text.ends_with("Setup cancelled.\r\n") {
            let byte = chat.output.recv_timeout(Duration::from_secs(5)).unwrap();
            terminal_byte(&mut chat, &mut terminal, &mut screen, byte);
        }
        chat.wait_for_exit();
        assert_eq!(
            fs::read(runtime.join("node_modules/.bin/pi-acp")).unwrap(),
            binary
        );
        assert_eq!(
            fs::read(runtime.join("node_modules/pi-acp/package.json")).unwrap(),
            manifest
        );
        assert_eq!(
            fs::read(root.path().join(".agents/agent.json")).unwrap(),
            config
        );
        assert_eq!(
            fs::read_to_string(root.path().join(".agents/SOUL.md")).unwrap(),
            "Test"
        );
        assert_eq!(
            fs::read_to_string(root.path().join("buddy")).unwrap(),
            "old launcher"
        );
        assert_eq!(
            fs::read_to_string(runtime.join("old-only")).unwrap(),
            "previous files"
        );
        assert!(!prefix.exists());
        assert_no_adapter_temporary_files(root.path());
        assert_pi_chat_works(root.path());
    }
}

#[test]
fn repair_replaces_adapter_only_after_valid_installation() {
    for (finish, error) in [
        ("exit 1\n", Some("npm could not install")),
        (
            "printf '%s\\n' '{\"version\":\"0.7.0\"}' > \"$prefix/node_modules/pi-acp/package.json\"\n",
            Some("needs 0.0.36"),
        ),
        (
            "printf '%s\\n' 'invalid' > \"$prefix/node_modules/pi-acp/package.json\"\n",
            Some("could not parse"),
        ),
        (
            "rm \"$prefix/node_modules/.bin/pi-acp\"\n",
            Some("did not install the ACP adapter binary"),
        ),
        (
            "rm \"$prefix/node_modules/.bin/pi-acp\"\nln -s missing \"$prefix/node_modules/.bin/pi-acp\"\n",
            Some("did not install the ACP adapter binary"),
        ),
        ("", None),
    ] {
        let root = existing_pi_agent();
        let runtime = root.path().join(".agents/runtime/acp-pi");
        let binary = fs::read(runtime.join("node_modules/.bin/pi-acp")).unwrap();
        let manifest =
            fs::read(runtime.join("node_modules/pi-acp/package.json")).unwrap();
        let npm = root.path().join("bin/npm");
        let script = fs::read_to_string(&npm).unwrap();
        fs::write(npm, format!("{script}{finish}")).unwrap();
        fs::write(root.path().join("finish-install"), "").unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_lazyagents"))
            .arg("repair")
            .current_dir(root.path())
            .env("HOME", root.path())
            .env("XDG_DATA_HOME", root.path().join("data"))
            .env("PATH", format!("{}:{}", root.path().join("bin").display(), std::env::var("PATH").unwrap()))
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.success(), error.is_none(), "{stderr}");
        if let Some(error) = error {
            assert!(stderr.contains(error), "{stderr}");
            assert_eq!(fs::read(runtime.join("node_modules/.bin/pi-acp")).unwrap(), binary);
            assert_eq!(
                fs::read(runtime.join("node_modules/pi-acp/package.json")).unwrap(),
                manifest
            );
            assert_eq!(fs::read_to_string(runtime.join("old-only")).unwrap(), "previous files");
        } else {
            assert!(String::from_utf8_lossy(&output.stdout).contains("adapter 0.0.36 is ready"));
            let runtime = root.path().join(".lazyagents/adapters/pi-acp/0.0.36");
            let npm_args = fs::read_to_string(root.path().join("npm-args")).unwrap();
            assert!(
                npm_args.lines().any(|arg| arg == "pi-acp@0.0.36"),
                "{npm_args}"
            );
            assert_eq!(
                fs::read(runtime.join("node_modules/.bin/pi-acp")).unwrap(),
                fs::read(root.path().join("bin/opencode")).unwrap()
            );
            assert_eq!(
                fs::read_to_string(runtime.join("node_modules/pi-acp/package.json")).unwrap(),
                "{\"version\":\"0.0.36\"}\n"
            );
            assert!(!runtime.join("old-only").exists());
        }
        assert_no_adapter_temporary_files(root.path());
        assert_pi_chat_works(root.path());
    }
}

#[test]
fn setup_confirms_replacement_and_preserves_existing_agent_data() {
    for (replace, cancel) in [(false, false), (true, true), (true, false)] {
        let root = agent();
        let state = root.path().join(".agents");
        let config = fs::read(state.join("agent.json")).unwrap();
        fs::write(root.path().join("buddy"), "old launcher").unwrap();
        fs::create_dir_all(state.join("skills/jobs")).unwrap();
        fs::write(state.join("skills/jobs/SKILL.md"), "Find jobs").unwrap();
        fs::create_dir_all(state.join("sessions")).unwrap();
        fs::write(state.join("sessions/history.jsonl"), "history").unwrap();
        fs::write(state.join("mcps.json"), "[] \n").unwrap();
        fs::write(state.join(".gitignore"), "custom\n").unwrap();
        let (mut chat, mut terminal, _slave) = terminal_command(root.path(), 80, 24, "init");
        let mut screen = vt100::Parser::new(24, 80, 100);
        for (label, input) in [
            ("Select harness runtime", "OpenCode\r"),
            ("What is your Agent name:", "Buddy\r"),
            ("Describe what your Agent does:", "friend\r"),
            ("Replace these files", if replace { "y\r" } else { "\r" }),
        ] {
            terminal_prompt(
                &mut chat,
                &mut terminal,
                &mut screen,
                label,
                input.as_bytes(),
            );
        }
        assert!(chat.text.contains("agent.json"));
        assert!(chat.text.contains("SOUL.md"));
        if replace {
            terminal_prompt(
                &mut chat,
                &mut terminal,
                &mut screen,
                "Select model for your Agent:",
                if cancel { b"\x1b" } else { b"\r" },
            );
            if !cancel {
                terminal_prompt(
                    &mut chat,
                    &mut terminal,
                    &mut screen,
                    "Select reasoning level for your Agent:",
                    b"\r",
                );
                terminal_prompt(
                    &mut chat,
                    &mut terminal,
                    &mut screen,
                    "Install a global launcher",
                    b"n\r",
                );
            }
        }
        let ending = if replace && !cancel {
            "Ready. Run ./buddy\r\n"
        } else {
            "Setup cancelled.\r\n"
        };
        while !chat.text.ends_with(ending) {
            let byte = chat.output.recv_timeout(Duration::from_secs(5)).unwrap();
            terminal_byte(&mut chat, &mut terminal, &mut screen, byte);
        }
        chat.wait_for_exit();
        if replace && !cancel {
            let config: serde_json::Value =
                serde_json::from_slice(&fs::read(state.join("agent.json")).unwrap()).unwrap();
            assert_eq!(config["name"], "Buddy");
            assert_eq!(
                fs::read_to_string(state.join("SOUL.md")).unwrap(),
                "Before\n\nAfter\n"
            );
            assert!(fs::read_to_string(root.path().join("buddy"))
                .unwrap()
                .contains("exec lazyagents chat"));
        } else {
            assert_eq!(fs::read(state.join("agent.json")).unwrap(), config);
            assert_eq!(fs::read_to_string(state.join("SOUL.md")).unwrap(), "Test");
            assert_eq!(
                fs::read_to_string(root.path().join("buddy")).unwrap(),
                "old launcher"
            );
        }
        for (path, contents) in [
            ("skills/jobs/SKILL.md", "Find jobs"),
            ("sessions/history.jsonl", "history"),
            ("mcps.json", "[] \n"),
            (".gitignore", "custom\n"),
        ] {
            assert_eq!(fs::read_to_string(state.join(path)).unwrap(), contents);
        }
    }
}

#[test]
fn setup_soul_completion_continues_to_launcher_prompt() {
    let root = preparing_agent();
    let adapter = root.path().join("bin/opencode");
    let script = fs::read_to_string(&adapter).unwrap().replace(
        "      prompts=$((prompts + 1))",
        "      touch soul-started\n      while [ ! -f finish-soul ]; do sleep 0.02; done\n      prompts=$((prompts + 1))",
    );
    fs::write(adapter, script).unwrap();
    let (mut chat, mut terminal, _slave) = terminal_command(root.path(), 80, 24, "init");
    let mut screen = vt100::Parser::new(24, 80, 100);
    for (label, input) in [
        ("Select harness runtime", "Pi\r"),
        ("What is your Agent name:", "Buddy\r"),
        ("Describe what your Agent does:", "friend\r"),
    ] {
        terminal_prompt(
            &mut chat,
            &mut terminal,
            &mut screen,
            label,
            input.as_bytes(),
        );
    }
    terminal_progress(
        &mut chat,
        &mut terminal,
        &mut screen,
        "Preparing harness...",
        &root.path().join("npm-child.pid"),
    );
    terminal.write_all(b"\r\r\r").unwrap();
    fs::write(root.path().join("finish-install"), "").unwrap();
    terminal_prompt(
        &mut chat,
        &mut terminal,
        &mut screen,
        "Select model for your Agent:",
        b"",
    );
    std::thread::sleep(Duration::from_millis(100));
    assert!(
        !fs::read_to_string(root.path().join("requests.jsonl"))
            .unwrap()
            .contains("session/set_config_option"),
        "Enter during preparation selected a model"
    );
    terminal.write_all(b"\r").unwrap();
    terminal_prompt(
        &mut chat,
        &mut terminal,
        &mut screen,
        "Select reasoning level for your Agent:",
        b"\r",
    );
    terminal_progress(
        &mut chat,
        &mut terminal,
        &mut screen,
        "Creating SOUL.md...",
        &root.path().join("soul-started"),
    );
    terminal.write_all(b"\r\r\r").unwrap();
    fs::write(root.path().join("finish-soul"), "").unwrap();
    terminal_prompt(
        &mut chat,
        &mut terminal,
        &mut screen,
        "Install a global launcher",
        b"",
    );
    std::thread::sleep(Duration::from_millis(100));
    assert!(
        chat.child.try_wait().unwrap().is_none(),
        "Enter during SOUL generation answered the launcher prompt"
    );
    terminal.write_all(b"n\r").unwrap();
    while !chat.text.ends_with("Ready. Run ./buddy\r\n") {
        let byte = chat.output.recv_timeout(Duration::from_secs(5)).unwrap();
        terminal_byte(&mut chat, &mut terminal, &mut screen, byte);
    }
    chat.wait_for_exit();
    assert_eq!(
        fs::read_to_string(root.path().join(".agents/SOUL.md")).unwrap(),
        "Before\n\nAfter\n"
    );
    assert!(root.path().join(".agents/agent.json").is_file());
    assert!(root.path().join("buddy").is_file());
    assert!(!screen.screen().contents().contains("Creating SOUL.md"));
    let requests = fs::read_to_string(root.path().join("requests.jsonl")).unwrap();
    assert!(!requests.contains("\"method\":\"session/cancel\""));
    assert!(requests.contains("\"method\":\"session/close\""));
}

#[test]
fn setup_cancel_after_resize_removes_menu_and_blank_rows() {
    use std::os::fd::AsRawFd;
    for (cancel, submit_first) in [("\x03", false), ("\x1b", false), ("\x1b", true)] {
        let root = agent();
        let (mut chat, mut terminal, _slave) = terminal_command(root.path(), 80, 30, "init");
        let mut screen = vt100::Parser::new(30, 80, 100);
        wait_for(&chat.output, &mut chat.text, "\x1b[?25h");
        // read_output stores each byte as a char, so recover the original bytes.
        screen.process(&chat.text.chars().map(|c| c as u8).collect::<Vec<_>>());
        for width in [35, 100, 45, 80] {
            screen.screen_mut().set_size(30, width);
            let size = libc::winsize {
                ws_row: 30,
                ws_col: width,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            assert_eq!(
                unsafe { libc::ioctl(terminal.as_raw_fd(), libc::TIOCSWINSZ as _, &size) },
                0
            );
            unsafe {
                libc::kill(chat.child.id() as i32, libc::SIGWINCH);
            }
            // Let Inquire consume resize signals before sending the next key.
            // Burst resize behavior is covered by the editor test above.
            std::thread::sleep(Duration::from_millis(30));
        }
        if submit_first {
            terminal.write_all(b"\r").unwrap();
            wait_for(&chat.output, &mut chat.text, "What is your Agent name:");
            wait_for(&chat.output, &mut chat.text, "\x1b[?25h");
            terminal.write_all(b"Buddy\r").unwrap();
            wait_for(
                &chat.output,
                &mut chat.text,
                "Describe what your Agent does:",
            );
            wait_for(&chat.output, &mut chat.text, "\x1b[?25h");
            // Rebuild the screen from the full capture at the final width.
            screen = vt100::Parser::new(30, 80, 100);
            screen.process(&chat.text.chars().map(|c| c as u8).collect::<Vec<_>>());
        }
        terminal.write_all(cancel.as_bytes()).unwrap();
        loop {
            let byte = chat
                .output
                .recv_timeout(Duration::from_secs(5))
                .unwrap_or_else(|error| {
                    panic!(
                        "setup cancellation {cancel:?}, submitted={submit_first}: {error}; {:?}",
                        chat.text
                    )
                });
            terminal_byte(&mut chat, &mut terminal, &mut screen, byte);
            if chat.text.ends_with("Setup cancelled.\r\n") {
                break;
            }
        }
        chat.wait_for_exit();
        let contents = screen.screen().contents();
        assert!(contents.starts_with("Create an Agent in "), "{contents}");
        if submit_first {
            assert!(contents.contains("> Harness: "), "{contents}");
            assert!(
                contents.ends_with("> Agent name: Buddy\nSetup cancelled."),
                "{contents}"
            );
        } else {
            assert!(contents.ends_with("\n\nSetup cancelled."), "{contents}");
        }
        assert!(!contents.contains("\n\n\n"), "{contents}");
        assert!(!contents.contains("Select harness runtime"), "{contents}");
        let mut mode = std::mem::MaybeUninit::<libc::termios>::uninit();
        assert_eq!(
            unsafe { libc::tcgetattr(terminal.as_raw_fd(), mode.as_mut_ptr()) },
            0
        );
        let mode = unsafe { mode.assume_init() };
        assert_ne!(mode.c_lflag & libc::ICANON, 0);
        assert_ne!(mode.c_lflag & libc::ECHO, 0);
    }
}

fn session_update(update: serde_json::Value) -> String {
    serde_json::json!({"jsonrpc": "2.0", "method": "session/update",
        "params": {"sessionId": "test", "update": update}})
    .to_string()
}

/// Makes the fake adapter send `after_session` after its session response and
/// `in_prompt` at the start of each ordinary turn. A `sleep` entry runs as is.
fn add_messages(root: &std::path::Path, after_session: &[String], in_prompt: &[String]) {
    let lines = |messages: &[String]| {
        messages
            .iter()
            .map(|message| match message.strip_prefix("sleep ") {
                Some(_) => format!("      {message}\n"),
                None => format!("      printf '%s\\n' '{message}'\n"),
            })
            .collect::<String>()
    };
    let adapter = root.join("bin/opencode");
    let source = fs::read_to_string(&adapter).unwrap();
    let session_end = "      ;;\n    *'\"method\":\"session/set_config_option\"'*)\n";
    let prompt = "      printf '%s\\n' '{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{\"update\":{\"sessionUpdate\":\"agent_message_chunk\",\"content\":{\"text\":\"Before\\n\\n\"}}}}'\n";
    assert!(source.contains(session_end) && source.contains(prompt));
    let source = source
        .replacen(
            session_end,
            &format!("{}{session_end}", lines(after_session)),
            1,
        )
        .replace(prompt, &format!("{}{prompt}", lines(in_prompt)));
    fs::write(adapter, source).unwrap();
}

fn with_session_title(root: &std::path::Path, title: &str) {
    let update = session_update(serde_json::json!({
        "sessionUpdate": "session_info_update", "title": title
    }));
    add_messages(root, &[], &[update]);
}

fn compaction(id: &str, status: &str) -> String {
    session_update(serde_json::json!({
        "sessionUpdate": "compaction_update", "compactionId": id, "status": status
    }))
}

fn notice(severity: &str, title: &str, description: Option<&str>) -> String {
    session_update(serde_json::json!({
        "sessionUpdate": "notice", "severity": severity, "title": title, "description": description
    }))
}

fn commands(commands: &[(&str, &str, Option<&str>)]) -> String {
    let commands = commands
        .iter()
        .map(|(name, description, hint)| {
            serde_json::json!({"name": name, "description": description,
                "input": hint.map(|hint| serde_json::json!({"hint": hint}))})
        })
        .collect::<Vec<_>>();
    session_update(serde_json::json!({
        "sessionUpdate": "available_commands_update", "availableCommands": commands
    }))
}

fn logged_records(root: &std::path::Path) -> Vec<serde_json::Value> {
    let path = fs::read_dir(root.join(".agents/sessions"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|ext| ext == "jsonl"))
        .unwrap();
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn sent_requests(root: &std::path::Path) -> Vec<serde_json::Value> {
    fs::read_to_string(root.join("requests.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn program_states(chat: &Chat) -> Vec<&str> {
    chat.text
        .split("\x1b]7501;")
        .skip(1)
        .filter(|s| !s.starts_with('?'))
        .map(|report| {
            report
                .split_once("\x1b\\")
                .unwrap()
                .0
                .strip_prefix("state=")
                .unwrap()
                .strip_suffix(":app=lazyagents")
                .unwrap()
        })
        .collect()
}

#[test]
fn terminal_reports_failures_recovery_and_exit_without_exposing_chat_content() {
    let root = agent();
    let (mut chat, mut terminal, _slave) = terminal_chat(root.path(), 80, 24);
    wait_terminal(&mut chat, &mut terminal, "> ");
    assert_eq!(program_states(&chat), ["idle"]);
    terminal.write_all(b"Fail\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "could not complete the request");
    wait_terminal(&mut chat, &mut terminal, "> ");
    assert_eq!(program_states(&chat), ["idle", "working", "error"]);
    // Auto-approved requests do not block on a user.
    terminal.write_all(b"Permission\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "After\r\n");
    wait_terminal(&mut chat, &mut terminal, "> ");
    terminal.write_all(b"/quit\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "\x1b[23;0t");
    chat.wait_for_exit();
    assert_eq!(
        program_states(&chat),
        ["idle", "working", "error", "working", "done", "clear"]
    );
}

#[test]
fn terminal_title_uses_the_agent_name_until_chat_exits() {
    let root = agent();
    let path = root.path().join(".agents/agent.json");
    let mut config: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    config["name"] = "My\nAgent\x07\x1b".into();
    fs::write(path, config.to_string()).unwrap();

    let (mut chat, mut terminal, _slave) = terminal_chat(root.path(), 80, 24);
    wait_terminal(&mut chat, &mut terminal, "> ");
    assert!(chat.text.contains("\x1b[22;0t\x1b]0;My Agent\x07"));
    terminal.write_all(b"/new\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "> ");
    assert!(!chat.text.contains("\x1b[23;0t"));
    terminal.write_all(b"/quit\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "\x1b[23;0t");
    chat.wait_for_exit();
    assert_eq!(chat.text.matches("\x1b[22;0t").count(), 1);
}

#[test]
fn piped_chat_keeps_notices_off_stdout_and_compaction_in_history() {
    let root = agent();
    let permission = r#"{"jsonrpc":"2.0","id":90,"method":"session/request_permission","params":{"toolCall":{"title":"Idle write"},"options":[{"optionId":"allow","name":"Allow once","kind":"allow_once"}]}}"#;
    add_messages(
        root.path(),
        &[
            notice("info", "Session notice", None),
            permission.to_owned(),
        ],
        &[
            notice("warning", "Prompt notice", Some("Details")),
            compaction("c1", "in_progress"),
            session_update(serde_json::json!({
                "sessionUpdate": "compaction_summary_chunk", "compactionId": "c1",
                "content": {"type": "text", "text": "Hidden summary"}
            })),
            compaction("c1", "completed"),
        ],
    );
    let mut chat = Chat::start(root.path(), false);
    chat.wait_status("Session notice\n");
    chat.send("/web agent client protocol\n");
    chat.wait_for("After\n\n");
    chat.send("/quit\n");
    chat.wait_for_exit();
    // The output readers stop at end of file.
    while let Ok(byte) = chat.status.recv_timeout(Duration::from_secs(2)) {
        chat.status_text.push(char::from(byte));
    }
    assert_eq!(chat.text, "Before\n\nAfter\n\n");
    assert!(!chat.status_text.contains("\x1b]0;"));
    assert!(program_states(&chat).is_empty());
    assert!(!chat.status_text.contains("\x1b]7501;"));
    assert!(chat.status_text.contains("! Prompt notice: Details\n"));
    assert!(chat.status_text.contains("Context compacted\n"));
    assert!(!chat.status_text.contains("Hidden summary"));

    let requests = sent_requests(root.path());
    let answer = requests
        .iter()
        .find(|request| request["id"] == 90 && request.get("result").is_some())
        .expect("the idle permission request has no answer");
    assert_eq!(answer["result"]["outcome"]["outcome"], "cancelled");
    let prompt = requests
        .iter()
        .find(|request| request["method"] == "session/prompt")
        .unwrap();
    assert_eq!(
        prompt["params"]["prompt"],
        serde_json::json!([{"type": "text", "text": "/web agent client protocol"}])
    );
    let records = logged_records(root.path());
    assert!(records
        .iter()
        .any(|record| record["type"] == "message"
            && record["content"] == "/web agent client protocol"));
    let compactions = records
        .iter()
        .filter(|record| record["event"]["event"] == "compaction")
        .collect::<Vec<_>>();
    assert_eq!(compactions.len(), 1);
    assert_eq!(
        compactions[0]["event"]["data"],
        serde_json::json!({"status": "completed"})
    );
    assert!(!records
        .iter()
        .any(|record| record.to_string().contains("notice")));

    let mut resumed = Chat::start(root.path(), true);
    resumed.wait_status("> ");
    let history = resumed.status_text.clone();
    resumed.send("/quit\n");
    resumed.wait_for_exit();
    let prompt = history.find("| /web agent client protocol").unwrap();
    let compacted = history.find("Context compacted").unwrap();
    let before = history.find("Before").unwrap();
    assert!(prompt < compacted && compacted < before, "{history}");
    assert!(!history.contains("Prompt notice"), "{history}");
}

#[test]
fn sessions_switches_to_a_matching_conversation_in_chat() {
    let root = agent();
    with_session_title(root.path(), "Moon landing");
    let mut first = Chat::start(root.path(), false);
    first.send("First message\n/quit\n");
    first.wait_for_exit();

    let (mut chat, mut terminal, _slave) = terminal_chat(root.path(), 80, 24);
    wait_terminal(&mut chat, &mut terminal, "> ");
    terminal.write_all(b"/sessions moon\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "Moon landing");
    terminal.write_all(b"\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "Session resumed");
    wait_terminal(&mut chat, &mut terminal, "First message");
    wait_terminal(&mut chat, &mut terminal, "> ");
    terminal.write_all(b"/quit\r").unwrap();
    chat.wait_for_exit();
}

#[test]
fn terminal_menu_ignores_harness_commands_and_still_prints_idle_notices() {
    let root = agent();
    let first = commands(&[
        ("status", "agent status", None),
        ("web", "search the web", Some("query")),
    ]);
    let later = commands(&[
        ("status", "agent status", None),
        ("web", "search the web", Some("query")),
        ("later", "arrived while typing", None),
    ]);
    add_messages(
        root.path(),
        &[
            first,
            notice("error", "Session notice", Some("Check MCP")),
            format!("sleep 0.5; printf '%s\\n' '{later}'"),
            notice("info", "Commands received", None),
        ],
        &[compaction("c1", "failed")],
    );
    let (mut chat, mut terminal, _slave) = terminal_chat(root.path(), 80, 24);
    wait_terminal(&mut chat, &mut terminal, "Session notice: Check MCP\r\n");
    // Error notices are red. The capture holds one char per byte.
    assert!(chat
        .text
        .contains("\x1b[31m\u{e2}\u{9c}\u{97} Session notice: Check MCP\x1b[0m"));
    wait_terminal(&mut chat, &mut terminal, "> ");
    let menu_start = chat.text.len();
    terminal.write_all(b"/").unwrap();
    wait_terminal(&mut chat, &mut terminal, "Commands received");
    wait_terminal(&mut chat, &mut terminal, "continue with another harness");
    let menu = &chat.text[menu_start..];
    for name in [
        "/web",
        "/later",
        "/attach",
        "/resume",
        "/rename",
        "/permissions",
        "arrived while typing",
        "search the web",
    ] {
        assert!(!menu.contains(name), "{menu:?}");
    }
    for name in [
        "/model",
        "/new",
        "/status",
        "/quit",
        "/sessions",
        "/harness",
    ] {
        assert!(menu.contains(name), "{menu:?}");
    }
    assert!(menu.contains("show session status"), "{menu:?}");
    assert!(!menu.contains("agent status"), "{menu:?}");
    terminal.write_all(b"web rust\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "Context compaction failed\r\n");
    wait_terminal(&mut chat, &mut terminal, "After\r\n");
    assert!(chat
        .text
        .contains("\x1b[0;97m| \x1b[0m\x1b[0;1;97m/web rust\x1b[0m"));
    wait_terminal(&mut chat, &mut terminal, "> ");
    terminal.write_all(b"/la\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "After\r\n");
    wait_terminal(&mut chat, &mut terminal, "> ");
    terminal.write_all(b"/status\r").unwrap();
    wait_terminal(
        &mut chat,
        &mut terminal,
        "usage: not reported by harness\r\n",
    );
    wait_terminal(&mut chat, &mut terminal, "> ");
    terminal.write_all(b"/quit\r").unwrap();
    chat.wait_for_exit();
    let prompts = sent_requests(root.path())
        .into_iter()
        .filter(|request| request["method"] == "session/prompt")
        .map(|request| request["params"]["prompt"][0]["text"].clone())
        .collect::<Vec<_>>();
    assert_eq!(prompts, ["/web rust", "/la"]);
}

const ELICITATION_FORM: &str = r#"{"jsonrpc":"2.0","id":80,"method":"elicitation/create","params":{"sessionId":"test","mode":"form","message":"Setup details","requestedSchema":{"type":"object","properties":{"name":{"type":"string","title":"Name","description":"Your full name","minLength":2,"default":"Ada"},"count":{"type":"integer","title":"Count","minimum":1,"maximum":9},"ratio":{"type":"number","title":"Ratio"},"agree":{"type":"boolean","title":"Agree","default":true},"color":{"type":"string","title":"Color","oneOf":[{"const":"red","title":"Red","description":"warm"},{"const":"blue","title":"Blue","description":"cool"}]},"tags":{"type":"array","title":"Tags","items":{"type":"string","enum":["alpha","beta"]}}},"required":["name","count","agree","color"]}}}"#;

/// Makes the fake adapter ask a form for the prompt `Form`.
/// It logs the answer and then finishes the turn.
fn elicitation_agent() -> tempfile::TempDir {
    let root = agent();
    let ask = |message: &str| {
        format!(
            "          printf '%s\\n' '{message}'\n          IFS= read -r answer\n          printf '%s\\n' \"$answer\" >> requests.jsonl\n"
        )
    };
    let cases = format!(
        "        *'\"text\":\"Form\"'*)\n{}          ;;\n",
        ask(ELICITATION_FORM)
    );
    let adapter = root.path().join("bin/opencode");
    let source = fs::read_to_string(&adapter).unwrap();
    let marker = "        *'\"text\":\"Wait\"'*)\n";
    assert!(source.contains(marker));
    fs::write(
        &adapter,
        source.replace(marker, &format!("{cases}{marker}")),
    )
    .unwrap();
    root
}

/// The results that the client sent for agent request `id`, oldest first.
fn answers(root: &std::path::Path, id: u64) -> Vec<serde_json::Value> {
    sent_requests(root)
        .into_iter()
        .filter(|message| message["id"] == id && message.get("method").is_none())
        .map(|message| {
            message
                .get("result")
                .or_else(|| message.get("error"))
                .cloned()
                .unwrap()
        })
        .collect()
}

fn terminal_text(chat: &Chat) -> String {
    String::from_utf8(chat.text.chars().map(|character| character as u8).collect()).unwrap()
}

#[test]
fn terminal_form_validates_reviews_and_sends_typed_answers() {
    let root = elicitation_agent();
    // The idle timeout must not run while the user answers.
    let config_path = root.path().join(".agents/agent.json");
    let mut config: serde_json::Value =
        serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    config["idle_timeout"] = 1.into();
    fs::write(&config_path, config.to_string()).unwrap();
    let (mut chat, mut terminal, _slave) = terminal_chat(root.path(), 80, 24);
    wait_terminal(&mut chat, &mut terminal, "> ");
    terminal.write_all(b"Form\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "Setup details");
    // The default is pre-filled.
    wait_terminal(&mut chat, &mut terminal, "Your full name");
    assert!(terminal_text(&chat).contains("name: Ada"));
    terminal.write_all(b"\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "count: ");
    terminal.write_all(b"12\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "enter 9 or less");
    terminal.write_all(b"\x7f\x7f3\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "optional, leave empty to skip");
    terminal.write_all(b"\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "type to filter");
    terminal.write_all(b"\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "cool");
    terminal.write_all(b"\x1b[B\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "space to select");
    std::thread::sleep(Duration::from_millis(1500));
    terminal.write_all(b" \x1b[B \r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "select a field to change it");
    let review = terminal_text(&chat);
    let review = &review[review.rfind("send answers?").unwrap()..];
    for line in [
        "submit",
        "name: Ada",
        "count: 3",
        "ratio: skipped",
        "agree: yes",
        "color: Blue",
        "tags: alpha, beta",
        "decline",
    ] {
        assert!(review.contains(line), "{line}: {review:?}");
    }
    // Change the count, then submit.
    terminal.write_all(b"\x1b[B\x1b[B\r").unwrap();
    // Wait past the review answer until the field prompt shows its cursor.
    wait_terminal(&mut chat, &mut terminal, "send answers? count: 3");
    wait_terminal(&mut chat, &mut terminal, "\x1b[?25h");
    terminal.write_all(b"\x7f4\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "count: 4");
    wait_terminal(&mut chat, &mut terminal, "select a field to change it");
    terminal.write_all(b"\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "answered\r\n");
    wait_terminal(&mut chat, &mut terminal, "After\r\n");
    wait_terminal(&mut chat, &mut terminal, "> ");
    terminal.write_all(b"/quit\r").unwrap();
    chat.wait_for_exit();
    assert!(!terminal_text(&chat).contains("timed out"));
    assert_eq!(
        program_states(&chat),
        [
            "idle",
            "working",
            "blocked:kind=question",
            "working",
            "done"
        ]
    );

    let requests = sent_requests(root.path());
    assert_eq!(
        requests[0]["params"]["clientCapabilities"]["elicitation"],
        serde_json::json!({"form": {}})
    );
    assert_eq!(
        answers(root.path(), 80),
        [serde_json::json!({"action": "accept", "content": {
            "name": "Ada", "count": 4, "agree": true, "color": "blue", "tags": ["alpha", "beta"]
        }})]
    );
    let records = logged_records(root.path());
    let asked = records
        .iter()
        .filter(|record| record["event"]["event"] == "elicitation")
        .collect::<Vec<_>>();
    assert_eq!(
        asked[0]["event"]["data"],
        serde_json::json!({"message": "Setup details", "outcome": "answered"})
    );
    assert_eq!(asked.len(), 1);
    assert!(!records
        .iter()
        .any(|record| record.to_string().contains("beta")));
}

#[test]
fn terminal_form_decline_escape_and_ctrl_c_answer_and_appear_in_history() {
    let root = elicitation_agent();
    let (mut chat, mut terminal, _slave) = terminal_chat(root.path(), 80, 24);
    wait_terminal(&mut chat, &mut terminal, "> ");
    terminal.write_all(b"Form\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "Your full name");
    terminal.write_all(b"\x1b").unwrap();
    wait_terminal(&mut chat, &mut terminal, "cancelled\r\n");
    wait_terminal(&mut chat, &mut terminal, "After\r\n");
    wait_terminal(&mut chat, &mut terminal, "> ");

    terminal.write_all(b"Form\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "Your full name");
    terminal.write_all(b"\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "count: ");
    terminal.write_all(b"1\r").unwrap();
    for wait in [
        "leave empty to skip",
        "type to filter",
        "cool",
        "space to select",
    ] {
        wait_terminal(&mut chat, &mut terminal, wait);
        terminal.write_all(b"\r").unwrap();
    }
    wait_terminal(&mut chat, &mut terminal, "select a field to change it");
    terminal.write_all(&b"\x1b[B".repeat(7)).unwrap();
    terminal.write_all(b"\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "declined\r\n");
    wait_terminal(&mut chat, &mut terminal, "After\r\n");
    wait_terminal(&mut chat, &mut terminal, "> ");

    terminal.write_all(b"Form\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "Your full name");
    terminal.write_all(b"\x03").unwrap();
    // This adapter returns end_turn immediately after the form answer.
    wait_terminal(
        &mut chat,
        &mut terminal,
        "Turn finished before cancellation.\r\n",
    );
    wait_terminal(&mut chat, &mut terminal, "> ");
    terminal.write_all(b"/quit\r").unwrap();
    chat.wait_for_exit();

    let cancel = serde_json::json!({"action": "cancel"});
    let decline = serde_json::json!({"action": "decline"});
    assert_eq!(
        answers(root.path(), 80),
        [cancel.clone(), decline, cancel.clone()]
    );
    // Ctrl-C answers the form before it stops the turn.
    let requests = sent_requests(root.path());
    let last_answer = requests
        .iter()
        .rposition(|message| message["id"] == 80 && message["result"] == cancel)
        .unwrap();
    let stop = requests
        .iter()
        .position(|message| message["method"] == "session/cancel")
        .unwrap();
    assert!(last_answer < stop);

    let mut resumed = Chat::start(root.path(), true);
    resumed.wait_status("> ");
    resumed.send("/quit\n");
    resumed.wait_for_exit();
    let history = String::from_utf8(
        resumed
            .status_text
            .chars()
            .map(|character| character as u8)
            .collect(),
    )
    .unwrap();
    assert_eq!(
        history.matches("⊘ Setup details · cancelled\n").count(),
        2,
        "{history}"
    );
    assert_eq!(
        history.matches("⊘ Setup details · declined\n").count(),
        1,
        "{history}"
    );
}

#[test]
fn piped_chat_rejects_forms() {
    // Piped chat does not advertise elicitation, so a request is invalid.
    let root = elicitation_agent();
    let mut chat = Chat::start(root.path(), false);
    chat.wait_status("> ");
    chat.send("Form\n");
    chat.wait_for("After\n\n");
    chat.send("/quit\n");
    chat.wait_for_exit();
    let requests = sent_requests(root.path());
    assert!(requests[0]["params"]["clientCapabilities"]
        .get("elicitation")
        .is_none());
    assert_eq!(answers(root.path(), 80)[0]["code"], -32602);
}

/// Keep the first prompt active until the test has observed the live editor.
/// The handshake is explicit so the tests don't rely on machine timing.
fn steering_agent(supported: bool) -> tempfile::TempDir {
    let root = agent();
    let adapter = root.path().join("bin/opencode");
    let mut source = fs::read_to_string(&adapter).unwrap();
    if supported {
        source = source.replacen(
            r#""result":{"agentCapabilities""#,
            r#""result":{"protocolVersion":1,"_meta":{"steering":{"supported":true}},"agentCapabilities""#,
            1,
        );
    }
    let marker = r#"        *'"text":"Wait"'*)"#;
    assert!(source.contains(marker));
    let wait = r#"        *'"text":"Start work"'*)
          printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"test","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"First chunk\n\n"}}}}'
          if [ -f steering-enabled ]; then
            IFS= read -r steer
            printf '%s\n' "$steer" >> requests.jsonl
            steer_id=$(printf '%s' "$steer" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
            if [ -f reject-steering ]; then
              printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32603,"message":"Delivery unknown"}}\n' "$steer_id"
            else
              printf '{"jsonrpc":"2.0","id":%s,"result":{"outcome":"injected"}}\n' "$steer_id"
            fi
          fi
          i=0
          while [ ! -f finish-turn ]; do
            i=$((i + 1))
            [ "$i" -lt 500 ] || exit 1
            sleep 0.02
          done
          if [ -f steering-enabled ] && [ ! -f reject-steering ]; then
            printf '%s\n' '{"jsonrpc":"2.0","id":97,"method":"session/request_permission","params":{"sessionId":"test","toolCall":{"toolCallId":"p","title":"review file"},"options":[{"optionId":"allow","name":"Allow once","kind":"allow_once"}]}}'
            IFS= read -r answer
            printf '%s\n' "$answer" >> requests.jsonl
          fi
          printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"test","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Final chunk\n\n"}}}}'
          printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$response_id"
          continue
          ;;
"#;
    fs::write(
        adapter,
        source.replacen(marker, &format!("{wait}{marker}"), 1),
    )
    .unwrap();
    if supported {
        fs::write(root.path().join("steering-enabled"), "").unwrap();
    }
    root
}

#[test]
fn terminal_steers_the_active_turn_and_returns_partial_input_to_the_prompt() {
    let root = steering_agent(true);
    let path = root.path().join(".agents/agent.json");
    let mut config: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    config["permission_mode"] = "ask".into();
    fs::write(path, config.to_string()).unwrap();
    let (mut chat, mut terminal, _slave) = terminal_chat(root.path(), 80, 24);
    wait_terminal(&mut chat, &mut terminal, "> ");
    terminal.write_all(b"Start work\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "First chunk\r\n");
    terminal.write_all(b"/harness pi\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "before switching harnesses.");
    assert!(!fs::read_to_string(root.path().join("requests.jsonl"))
        .unwrap()
        .contains("/harness"));
    terminal
        .write_all(
            b"\x1b]11;rgb:abc/def/123\x1b\\\x1b[200~use UK data\nonly\x1b[201~\runfinished draft",
        )
        .unwrap();
    wait_terminal(&mut chat, &mut terminal, "unfinished draft");
    fs::write(root.path().join("finish-turn"), "").unwrap();
    // Only the permission menu may consume keys until it has an answer.
    wait_terminal(&mut chat, &mut terminal, "allow once");
    terminal.write_all(b"\x1b[B\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "Final chunk\r\n");
    wait_terminal(&mut chat, &mut terminal, "> unfinished draft");
    assert_eq!(
        program_states(&chat),
        [
            "idle",
            "working",
            "blocked:kind=permission",
            "working",
            "done"
        ]
    );
    assert_eq!(answers(root.path(), 97)[0]["outcome"]["optionId"], "allow");
    let requests = sent_requests(root.path());
    let steer = requests
        .iter()
        .find(|request| request["method"] == "_session/steering")
        .unwrap();
    assert_eq!(steer["params"]["sessionId"], "test");
    assert_eq!(steer["params"]["prompt"][0]["text"], "use UK data\nonly");
    assert_eq!(
        steer["params"]["_meta"]["steering"]["idleBehavior"],
        "promptRequired"
    );
    assert_eq!(
        requests
            .iter()
            .filter(|r| r["method"] == "session/prompt")
            .count(),
        1
    );
    let config: serde_json::Value =
        serde_json::from_slice(&fs::read(root.path().join(".agents/agent.json")).unwrap()).unwrap();
    assert_eq!(config["draft"], "unfinished draft");
    terminal.write_all(b"\x03/quit\r").unwrap();
    chat.wait_for_exit();
}

#[test]
fn terminal_queues_a_follow_up_on_adapters_without_steering() {
    let root = steering_agent(false);
    let (mut chat, mut terminal, _slave) = terminal_chat(root.path(), 80, 24);
    wait_terminal(&mut chat, &mut terminal, "> ");
    terminal.write_all(b"Start work\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "First chunk\r\n");
    terminal.write_all(b"follow up\rnew draft").unwrap();
    wait_terminal(&mut chat, &mut terminal, "new draft");
    fs::write(root.path().join("finish-turn"), "").unwrap();
    wait_terminal(&mut chat, &mut terminal, "Final chunk\r\n");
    wait_terminal(&mut chat, &mut terminal, "After\r\n");
    wait_terminal(&mut chat, &mut terminal, "> new draft");
    assert_eq!(program_states(&chat), ["idle", "working", "done"]);
    terminal.write_all(b"\x03/quit\r").unwrap();
    chat.wait_for_exit();
    let requests = sent_requests(root.path());
    assert!(requests.iter().all(|r| r["method"] != "_session/steering"));
    let prompts: Vec<_> = requests
        .iter()
        .filter(|r| r["method"] == "session/prompt")
        .map(|r| r["params"]["prompt"][0]["text"].as_str().unwrap())
        .collect();
    assert_eq!(prompts, ["Start work", "follow up"]);
}

#[test]
fn terminal_keeps_ambiguous_steers_for_review_without_resending() {
    let root = steering_agent(true);
    fs::write(root.path().join("reject-steering"), "").unwrap();
    let (mut chat, mut terminal, _slave) = terminal_chat(root.path(), 80, 24);
    wait_terminal(&mut chat, &mut terminal, "> ");
    terminal.write_all(b"Start work\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "First chunk\r\n");
    terminal.write_all(b"review this\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "Steering was not confirmed");
    fs::write(root.path().join("finish-turn"), "").unwrap();
    wait_terminal(&mut chat, &mut terminal, "Final chunk\r\n");
    wait_terminal(&mut chat, &mut terminal, "> review this");
    terminal.write_all(b"\x03/quit\r").unwrap();
    chat.wait_for_exit();
    assert_eq!(
        sent_requests(root.path())
            .iter()
            .filter(|r| r["method"] == "session/prompt")
            .count(),
        1
    );
}

#[test]
fn terminal_esc_and_ctrl_c_cancel_a_turn_without_discarding_unsubmitted_input() {
    for key in [b'\x1b', b'\x03'] {
        let root = agent();
        let (mut chat, mut terminal, _slave) = terminal_chat(root.path(), 80, 24);
        wait_terminal(&mut chat, &mut terminal, "> ");
        terminal.write_all(b"Wait\r").unwrap();
        wait_terminal(&mut chat, &mut terminal, "Waiting\r\n");
        let start = chat.text.len();
        terminal.write_all(b"still writing").unwrap();
        wait_terminal(&mut chat, &mut terminal, "still writing");
        assert!(!chat.text[start..].contains("\x1b]133;A"));
        terminal.write_all(&[key]).unwrap();
        wait_terminal(&mut chat, &mut terminal, "Turn cancelled.\r\n");
        wait_terminal(&mut chat, &mut terminal, "> still writing");
        assert_eq!(program_states(&chat), ["idle", "working", "idle"]);
        terminal.write_all(b"\x03/quit\r").unwrap();
        chat.wait_for_exit();
        let requests = sent_requests(root.path());
        assert_eq!(
            requests
                .iter()
                .filter(|r| r["method"] == "session/cancel")
                .count(),
            1
        );
    }
}

#[test]
fn cancelling_returns_queued_input_to_the_editor() {
    let root = agent();
    let (mut chat, mut terminal, _slave) = terminal_chat(root.path(), 80, 24);
    wait_terminal(&mut chat, &mut terminal, "> ");
    terminal.write_all(b"Wait\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "Waiting\r\n");
    terminal.write_all(b"Hold this\r").unwrap();
    wait_terminal(&mut chat, &mut terminal, "Queued for the next turn.");
    terminal.write_all(b"\x03").unwrap();
    wait_terminal(&mut chat, &mut terminal, "Turn cancelled.\r\n");
    wait_terminal(&mut chat, &mut terminal, "> Hold this");
    terminal.write_all(b"\x03/quit\r").unwrap();
    chat.wait_for_exit();
    assert_eq!(
        sent_requests(root.path())
            .iter()
            .filter(|r| r["method"] == "session/prompt")
            .count(),
        1
    );
}
