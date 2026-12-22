use super::{agent, logged_records, sent_requests, Chat};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;

fn edit(root: &Path, from: &str, to: &str) {
    let path = root.join("bin/opencode");
    let script = fs::read_to_string(&path).unwrap();
    assert!(script.contains(from));
    fs::write(path, script.replace(from, to)).unwrap();
}

fn config(root: &Path, change: impl FnOnce(&mut Value)) {
    let path = root.join(".agents/agent.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    change(&mut config);
    fs::write(path, config.to_string()).unwrap();
}

#[test]
fn incomplete_turns_preserve_partial_output_and_fail_pipes() {
    for (reply, reason) in [
        (r#""result":{"stopReason":"max_tokens"}"#, "token limit"),
        (
            r#""result":{"stopReason":"max_turn_requests"}"#,
            "request limit",
        ),
        (r#""result":{"stopReason":"refusal"}"#, "refused"),
        (r#""result":{"stopReason":"cancelled"}"#, "cancelled"),
        (
            r#""error":{"code":-32800,"message":"Request cancelled"}"#,
            "cancelled",
        ),
        (r#""result":{}"#, "unsupported ACP stop reason"),
        (
            r#""result":{"stopReason":"future"}"#,
            "unsupported ACP stop reason",
        ),
    ] {
        let root = agent();
        edit(root.path(), r#""result":{"stopReason":"end_turn"}"#, reply);
        let mut chat = Chat::start(root.path(), false);
        chat.send("One\nTwo\n");
        chat.wait_for("After\n\n");
        chat.wait_for_status(false);
        let log = logged_records(root.path());
        assert_eq!(log.last().unwrap()["type"], "turn_end");
        if reason == "cancelled" {
            assert_eq!(log.last().unwrap()["accepted"], true);
        }
        let error = log.iter().find(|r| r["type"] == "error").unwrap();
        assert!(
            error["message"].as_str().unwrap().contains(reason),
            "{error}"
        );
        assert!(!log.iter().any(|r| r["content"] == "Two"));
    }
}

#[test]
fn terminal_returns_to_idle_when_the_harness_cancels() {
    for reply in [
        r#""result":{"stopReason":"cancelled"}"#,
        r#""error":{"code":-32800,"message":"Request cancelled"}"#,
    ] {
        use super::{program_states, terminal_chat, wait_terminal};
        use std::io::Write;

        let root = agent();
        edit(root.path(), r#""result":{"stopReason":"end_turn"}"#, reply);
        let (mut chat, mut terminal, _slave) = terminal_chat(root.path(), 80, 24);
        wait_terminal(&mut chat, &mut terminal, "> ");
        terminal.write_all(b"One\r").unwrap();
        wait_terminal(&mut chat, &mut terminal, "Turn cancelled.");
        wait_terminal(&mut chat, &mut terminal, "> ");
        assert_eq!(program_states(&chat), ["idle", "working", "idle"]);
        terminal.write_all(b"/quit\r").unwrap();
        chat.wait_for_exit();
    }
}

#[test]
fn preview_negotiation_restarts_old_peers_before_opening_a_session() {
    let root = agent();
    let mut chat = Chat::start_protocol(root.path(), false, &[], "2");
    chat.send("/status\n/quit\n");
    chat.wait_status("ACP: v1");
    chat.wait_for_exit();
    let requests = sent_requests(root.path());
    assert_eq!(requests[0]["params"]["protocolVersion"], 2);
    assert_eq!(requests[1]["params"]["protocolVersion"], 1);
    assert_eq!(requests[2]["method"], "session/new");
}

#[test]
fn preview_waits_for_root_idle_and_ack_in_either_order() {
    for early_ack in [true, false] {
        let root = agent();
        edit(
            root.path(),
            r#"{"agentCapabilities":{"sessionCapabilities":{"resume":{},"close":{}}}}"#,
            r#"{"protocolVersion":2,"capabilities":{"session":{}}}"#,
        );
        let ack = r#"printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"messageId":"u"}}'"#;
        let mut script = String::from(
            r#"printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"test","update":{"sessionUpdate":"state_update","state":"idle","stopReason":"end_turn"}}}'
"#,
        );
        if early_ack {
            script.push_str(ack);
            script.push('\n');
        }
        for (session, update) in [
            (
                "test",
                json!({"sessionUpdate":"state_update","state":"running"}),
            ),
            (
                "child",
                json!({"sessionUpdate":"state_update","state":"idle","stopReason":"end_turn"}),
            ),
            (
                "test",
                json!({"sessionUpdate":"agent_message_chunk","messageId":"a","content":{"type":"text","text":"First"}}),
            ),
            (
                "test",
                json!({"sessionUpdate":"agent_message","messageId":"a","content":[{"type":"text","text":"First answer\n\n"}]}),
            ),
            (
                "test",
                json!({"sessionUpdate":"state_update","state":"idle","stopReason":"error","error":{"code":-32603,"message":"test failure"}}),
            ),
        ] {
            let notice = json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":session,"update":update}});
            script.push_str(&format!("printf '%s\\n' '{notice}'\n"));
        }
        if !early_ack {
            script.push_str(ack);
            script.push('\n');
        }
        script.push_str("continue");
        edit(root.path(), "prompts=$((prompts + 1))", &script);
        let mut chat = Chat::start_protocol(root.path(), false, &[], "2");
        chat.send("Hello\n");
        chat.wait_for_status(false);
        chat.wait_for("answer\n\n");
        assert_eq!(chat.text, "First answer\n\n");
        chat.wait_status("test failure");
        assert_eq!(
            logged_records(root.path()).last().unwrap()["accepted"],
            true
        );
    }
}

#[test]
fn preflight_sends_valid_speed_and_model_settings_in_agent_order() {
    for version in ["1", "2"] {
        let root = agent();
        let root = root.path();
        config(root, |c| {
            c["model"] = "deep".into();
            c["model_config"] = json!({"speed-id":"fast","toggle":true});
        });
        let result = if version == "1" {
            json!({"protocolVersion":1,"agentCapabilities":{"sessionCapabilities":{"options":{}}}})
        } else {
            json!({"protocolVersion":2,"capabilities":{"session":{"options":{}}}})
        };
        edit(
            root,
            r#"{"agentCapabilities":{"sessionCapabilities":{"resume":{},"close":{}}}}"#,
            &result.to_string(),
        );
        let options = json!({"configOptions":[
            {"id":"model","type":"select","category":"model","currentValue":"fast","options":[{"value":"fast"},{"value":"deep"}]},
            {"id":"toggle","type":"boolean","category":"model_config","currentValue":false},
            {"id":"speed-id","name":"Speed","type":"select","category":"speed","currentValue":"standard","options":[{"group":"tiers","options":[{"value":"standard"},{"value":"fast","name":"Fast"}]}]}
        ]});
        edit(
            root,
            "    *'\"method\":\"session/new\"'*",
            &format!(
                r#"    *'"method":"session/options"'*)
      printf '%s\n' '{{"jsonrpc":"2.0","id":2,"result":{options}}}'
      ;;
    *'"method":"session/new"'*"#
            ),
        );
        edit(
            root,
            r#""id":2,"result":{"sessionId":"test","configOptions":["#,
            r#""id":3,"result":{"sessionId":"test","configOptions":[{"id":"speed-id","name":"Speed","type":"select","category":"speed","currentValue":"fast","options":[{"value":"fast","name":"Fast"}]},"#,
        );
        let mut chat = Chat::start_protocol(root, false, &[], version);
        chat.send("/status\n/quit\n");
        chat.wait_status("speed: Fast");
        chat.wait_for_exit();
        let requests = sent_requests(root);
        let values = &requests[2]["params"]["configOptions"];
        assert_eq!(values[0]["value"], "deep", "{requests:?}");
        assert_eq!(
            values[1],
            json!({"configId":"toggle","type":"boolean","value":true})
        );
        assert_eq!(values[2]["configId"], "speed-id");
        assert_eq!(values[2]["value"], "fast");
        if version == "2" {
            assert_eq!(values[2]["type"], "id");
        }
    }
}

#[test]
fn session_name_survives_reindex_and_agent_title_updates() {
    let root = agent();
    let root = root.path();
    super::with_session_title(root, "Moon landing");
    let mut chat = Chat::start(root, false);
    chat.send("One\n/sessions MOON opencode\n/quit\n");
    chat.wait_status("opencode  Moon landing");
    chat.wait_for_exit();
    let sessions = root.join(".agents/sessions");
    edit(root, "Moon landing", "New suggestion");
    fs::remove_file(sessions.join("index.json")).unwrap();
    let mut resumed = Chat::start_with_args(root, false, &["-r", "moon Landing"]);
    resumed.send("Two\n/status\n/quit\n");
    resumed.wait_status("name: Moon landing");
    resumed.wait_for_exit();
    assert!(sent_requests(root)
        .iter()
        .any(|r| r["method"] == "session/resume" && r["params"]["sessionId"] == "test"));
}

#[test]
fn sends_typed_attachments_without_copying_contents_into_history() {
    let root = agent();
    let root = root.path();
    fs::create_dir(root.join("workspace")).unwrap();
    fs::write(root.join("workspace/one.txt"), "Only in the request").unwrap();
    fs::write(root.join("workspace/two.png"), b"\x89PNG\r\n\x1a\n").unwrap();
    edit(
        root,
        r#""agentCapabilities":{"#,
        r#""agentCapabilities":{"promptCapabilities":{"embeddedContext":true,"image":true},"#,
    );
    let mut chat = Chat::start(root, false);
    chat.send("compare @one.txt and @two.png\n/quit\n");
    chat.wait_for_exit();
    let prompt = &sent_requests(root)[2]["params"]["prompt"];
    assert_eq!(prompt[0]["text"], "compare @one.txt and @two.png");
    assert_eq!(prompt[1]["resource"]["text"], "Only in the request");
    assert_eq!(prompt[2]["mimeType"], "image/png");
    let log = json!(logged_records(root)).to_string();
    assert!(log.contains("compare @one.txt and @two.png"));
    assert!(!log.contains("Only in the request"));
    assert!(!log.contains(prompt[2]["data"].as_str().unwrap()));
}

#[test]
fn harness_switch_preserves_defaults_memory_and_the_original_session() {
    let root = agent();
    let root = root.path();
    let settings = root.join(".agents/agent.json");
    config(root, |c| {
        c["model"] = "deep".into();
        c["unknown"] = 42.into();
    });
    let original = fs::read_to_string(root.join("bin/opencode")).unwrap();
    let agy = root.join("bin/agy");
    fs::copy(root.join("bin/opencode"), &agy).unwrap();
    fs::write(
        &agy,
        original
            .replace(
                "#!/bin/sh",
                "#!/bin/sh\nif [ \"$1\" = --version ]; then echo '1.5.15'; exit; fi",
            )
            .replace("\"sessionId\":\"test\"", "\"sessionId\":\"second\""),
    )
    .unwrap();
    fs::write(
        root.join(".agents/.gitignore"),
        "agent.json\nSOUL.md\nmcps.json\nruntime/\nsessions/\n",
    )
    .unwrap();
    let mut chat = Chat::start(root, false);
    chat.wait_status("> ");
    let memory = root.join(".agents/MEMORY.md");
    assert_eq!(fs::read_to_string(&memory).unwrap(), "# Memory\n");
    fs::write(&memory, "a lasting preference").unwrap();
    chat.send("hello\n/harness antigravity\nsecond prompt\n/new\n/quit\n");
    chat.wait_for_exit();
    let id = first_conversation_id(root);
    let mut chat = Chat::start_with_args(root, false, &["--resume", &id]);
    chat.send("/status\n/harness opencode\nthird prompt\n/status\n/quit\n");
    chat.wait_status("harness: antigravity");
    chat.wait_status("harness: opencode");
    chat.wait_for_exit();
    let saved: Value = serde_json::from_slice(&fs::read(settings).unwrap()).unwrap();
    assert_eq!(saved["harness"], "opencode");
    assert_eq!(saved["unknown"], 42);
    assert_eq!(saved["model"], "deep");
    assert!(saved["harness_settings"]["antigravity"]["model"].is_null());
    assert_eq!(fs::read_to_string(memory).unwrap(), "a lasting preference");
    assert!(fs::read_to_string(root.join(".agents/.gitignore"))
        .unwrap()
        .contains("MEMORY.md"));
    let requests = sent_requests(root);
    let prompts: Vec<_> = requests
        .iter()
        .filter(|r| r["method"] == "session/prompt")
        .map(|r| &r["params"]["prompt"])
        .collect();
    assert_eq!(prompts.len(), 3);
    assert_eq!(prompts[0].as_array().unwrap().len(), 1);
    assert!(prompts[1][0]["text"].as_str().unwrap().contains("hello"));
    assert_eq!(prompts[1][1]["text"], "second prompt");
    let delta = prompts[2][0]["text"].as_str().unwrap();
    assert!(delta.contains("second prompt"));
    assert!(!delta.contains("hello"));
    assert_eq!(prompts[2][1]["text"], "third prompt");
    let logs = conversation_logs(root);
    assert_eq!(logs.len(), 3);
    for log in &logs {
        assert_eq!(log[0]["conversation_id"], logs[0][0]["conversation_id"]);
        assert!(!json!(log)
            .to_string()
            .contains("Conversation history from Lazyagents"));
    }
    assert!(requests
        .iter()
        .any(|r| r["method"] == "session/resume" && r["params"]["sessionId"] == "second"));
    assert!(requests.iter().any(
        |r| r["params"]["_meta"]["antigravity"]["systemPrompt"]["append"]
            .as_str()
            .is_some_and(|s| s.contains(".agents/MEMORY.md"))
    ));
    assert_eq!(
        requests
            .iter()
            .filter(|r| r["method"] == "session/set_config_option")
            .count(),
        1
    );
    assert!(requests
        .iter()
        .any(|r| r["method"] == "session/resume" && r["params"]["sessionId"] == "test"));
}

#[test]
fn interrupted_pipe_fails_on_eof_and_keeps_late_updates() {
    let root = agent();
    let mut chat = Chat::start(root.path(), false);
    chat.send("Wait\n");
    chat.child.stdin.take();
    chat.wait_for("Waiting\n\n");
    unsafe {
        libc::kill(chat.child.id() as libc::pid_t, libc::SIGINT);
    }
    chat.wait_status("Turn cancelled.");
    chat.wait_for_status(false);
    let log = logged_records(root.path());
    assert!(json!(log).to_string().contains("Saved before stopping"));
    assert_eq!(log.last().unwrap()["type"], "turn_end");
    assert_eq!(log.last().unwrap()["accepted"], true);
    let mut resumed = Chat::start(root.path(), true);
    resumed.send("Continue\n/quit\n");
    resumed.wait_for_exit();
    assert!(sent_requests(root.path())
        .iter()
        .any(|r| r["method"] == "session/resume"));
}

#[test]
fn preview_cancellation_drains_root_idle_after_acknowledgement() {
    let root = agent();
    let root = root.path();
    edit(
        root,
        r#"{"agentCapabilities":{"sessionCapabilities":{"resume":{},"close":{}}}}"#,
        r#"{"protocolVersion":2,"capabilities":{"session":{}}}"#,
    );
    edit(
        root,
        "prompts=$((prompts + 1))",
        r#"printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"messageId":"u"}}'
        printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"test","update":{"sessionUpdate":"state_update","state":"running"}}}'"#,
    );
    edit(
        root,
        r#"printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"cancelled"}}\n' "$response_id""#,
        r#"printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"test","update":{"sessionUpdate":"state_update","state":"idle"}}}'"#,
    );
    let mut chat = Chat::start_protocol(root, false, &[], "2");
    chat.send("Wait\n");
    chat.wait_for("Waiting\n\n");
    unsafe {
        libc::kill(chat.child.id() as libc::pid_t, libc::SIGINT);
    }
    chat.wait_status("Turn cancelled.");
    chat.send("/quit\n");
    chat.wait_for_status(false);
    let requests = sent_requests(root);
    let cancel = requests
        .iter()
        .find(|r| r["method"] == "session/cancel")
        .unwrap();
    assert!(cancel.get("id").is_none());
    assert_eq!(cancel["params"]["sessionId"], "test");
    let log = logged_records(root);
    assert!(json!(log).to_string().contains("Saved before stopping"));
    assert_eq!(log.last().unwrap()["type"], "turn_end");
}

#[test]
fn failed_switch_keeps_the_previous_harness_and_preferences() {
    let root = agent();
    let root = root.path();
    config(root, |cfg| cfg["model"] = "deep".into());
    let config_path = root.join(".agents/agent.json");
    let original = fs::read(&config_path).unwrap();
    let agy = root.join("bin/agy");
    fs::copy(root.join("bin/opencode"), &agy).unwrap();
    fs::write(agy, "#!/bin/sh\nexit 1\n").unwrap();
    let mut chat = Chat::start(root, false);
    chat.send("/harness antigravity\n");
    chat.wait_for_status(false);
    assert_eq!(fs::read(&config_path).unwrap(), original);
}

fn use_antigravity(root: &Path) {
    config(root, |c| c["harness"] = "antigravity".into());
    edit(
        root,
        "#!/bin/sh",
        "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 1.5.15; exit; fi",
    );
    fs::copy(root.join("bin/opencode"), root.join("bin/agy")).unwrap();
}

#[test]
fn antigravity_resume_restores_session_settings_even_after_reindex() {
    let root = agent();
    let root = root.path();
    use_antigravity(root);
    config(root, |c| {
        c["model"] = "deep".into();
        c["thinking"] = "high".into();
    });
    let mut chat = Chat::start(root, false);
    chat.send("hello\n/quit\n");
    chat.wait_for_exit();
    config(root, |c| {
        c["model"] = "fast".into();
        c["thinking"] = "low".into();
    });
    fs::write(root.join(".agents/sessions/index.json"), "{}").unwrap();
    fs::write(root.join("requests.jsonl"), "").unwrap();
    let mut chat = Chat::start(root, true);
    chat.send("/status\n/quit\n");
    chat.wait_status("model: deep");
    chat.wait_status("reasoning: High");
    chat.wait_for_exit();
    let requests = sent_requests(root);
    assert_eq!(requests[1]["method"], "session/resume");
    assert_eq!(requests[2]["params"]["value"], "deep");
    assert_eq!(requests[3]["params"]["value"], "high");
}

#[test]
fn antigravity_cancels_retries_for_an_unserved_model_without_waiting_for_timeout() {
    let root = agent();
    let root = root.path();
    use_antigravity(root);
    let mut chat = Chat::start(root, false);
    chat.send("Wait\n");
    chat.wait_for("Waiting\n\n");
    let logs = root.join(
        ".agents/runtime/antigravity/gemini/antigravity-cli/brain/test/.system_generated/logs",
    );
    fs::create_dir_all(&logs).unwrap();
    fs::write(logs.join("transcript.jsonl"), concat!(
        r#"{"source":"SYSTEM","type":"ERROR_MESSAGE","error":"API error (attempt 1): Error 503, Message: no saved account serves some-model, key=redacted"}"#,
        "\n"
    )).unwrap();
    chat.wait_status("HTTP 503");
    chat.wait_for_status(false);
    let requests = sent_requests(root);
    assert!(requests.iter().any(|r| r["method"] == "session/cancel"));
    let log = json!(logged_records(root)).to_string();
    assert!(log.contains("No saved account"));
    assert!(!log.contains("redacted"));
}

#[test]
fn antigravity_executor_error_is_not_a_successful_answer() {
    let root = agent();
    let root = root.path();
    edit(
        root,
        "Before\\n\\n",
        r#"\n⚠ agent executor error: generating and executing: Error 503, Message: No capacity available for model gemini-4-hydrogen-low on the server, Status: UNAVAILABLE, Details: [private-details]"#,
    );
    use_antigravity(root);
    let mut chat = Chat::start(root, false);
    chat.send("test\n/quit\n");
    chat.wait_status("HTTP 503");
    chat.wait_for_status(false);
    let log = json!(logged_records(root)).to_string();
    assert!(log.contains("No capacity"));
    assert!(!log.contains("private-details"));
    assert!(log.contains("After"));
}

fn conversation_logs(root: &Path) -> Vec<Vec<Value>> {
    let mut paths = fs::read_dir(root.join(".agents/sessions"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|s| s == "jsonl"))
        .collect::<Vec<_>>();
    paths.sort();
    paths
        .iter()
        .map(|p| {
            fs::read_to_string(p)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        })
        .collect()
}

fn first_conversation_id(root: &Path) -> String {
    conversation_logs(root)[0][0]["conversation_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn second_harness(root: &Path) {
    // Deliberately return the same native ID as OpenCode.
    use_antigravity(root);
    config(root, |c| c["harness"] = "opencode".into());
}

fn prompts(root: &Path) -> Vec<Value> {
    sent_requests(root)
        .into_iter()
        .filter(|v| v["method"] == "session/prompt")
        .map(|v| v["params"]["prompt"].clone())
        .collect()
}

#[test]
fn empty_switches_are_free_and_fresh_or_new_starts_an_unrelated_conversation() {
    let root = agent();
    let root = root.path();
    second_harness(root);
    let mut chat = Chat::start(root, false);
    chat.send("initial\n/harness antigravity\n/harness opencode\nhello again\n/harness antigravity --fresh\nsecret\n/new\nclean\n/quit\n");
    chat.wait_for_exit();
    let prompts = prompts(root);
    assert_eq!(prompts.len(), 4);
    assert!(prompts.iter().all(|p| p.as_array().unwrap().len() == 1));
    let logs = conversation_logs(root);
    let ids: std::collections::HashSet<_> = logs
        .iter()
        .map(|log| log[0]["conversation_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids.len(), 3);
    let resume_requests: Vec<_> = sent_requests(root)
        .into_iter()
        .filter(|r| r["method"] == "session/resume")
        .collect();
    assert_eq!(resume_requests.len(), 1);
}

#[test]
fn unavailable_native_session_rebuilds_without_resending_old_files_or_repeating_context() {
    let root = agent();
    let root = root.path();
    fs::write(root.join("note.txt"), "old confidential data").unwrap();
    let mut first = Chat::start(root, false);
    first.send("@note.txt find cornflowers\n/quit\n");
    first.wait_for_exit();
    fs::write(root.join("note.txt"), "new confidential data").unwrap();
    edit(
        root,
        r#"    *'"method":"session/new"'*|*'"method":"session/resume"'*)"#,
        r#"    *'"method":"session/resume"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":2,"error":{"code":-32602,"message":"Session not found"}}'
      ;;
    *'"method":"session/new"'*)"#,
    );
    let mut resumed = Chat::start(root, true);
    resumed.send("what color\ncontinue\n/quit\n");
    resumed.wait_status("Native session unavailable");
    resumed.wait_for_exit();
    let requests = prompts(root);
    assert_eq!(requests.len(), 3);
    let history = requests[1][0]["text"].as_str().unwrap();
    assert!(history.contains("find cornflowers") && history.contains("note.txt"));
    assert!(!history.contains("confidential") && !history.contains("File contents"));
    assert_eq!(requests[1][1]["text"], "what color");
    assert_eq!(requests[2], json!([{"type":"text","text":"continue"}]));
    let logs = conversation_logs(root);
    assert_eq!(logs[0][0]["conversation_id"], logs[1][0]["conversation_id"]);
}

#[test]
fn a_refused_handoff_is_recovered_on_restart_without_replaying_the_request() {
    let tmp = agent();
    let root = tmp.path();
    second_harness(root);
    let mut chat = Chat::start(root, false);
    chat.send("remember apples\n/harness antigravity\nFail\n");
    chat.wait_for_status(false);
    let logs = conversation_logs(root);
    assert_eq!(logs[1].last().unwrap()["accepted"], false);
    let id = logs[0][0]["conversation_id"].as_str().unwrap();
    let mut resumed = Chat::start_with_args(root, false, &["-r", id]);
    resumed.send("next request\n/quit\n");
    resumed.wait_for_exit();
    let requests = prompts(root);
    assert_eq!(requests.len(), 3);
    assert!(requests[2][0]["text"]
        .as_str()
        .unwrap()
        .contains("remember apples"));
    assert_eq!(requests[2][1]["text"], "next request");
    assert!(!sent_requests(root)
        .iter()
        .any(|v| v["method"] == "session/resume"));
}

#[test]
fn explicit_resume_harness_works_without_original_executable_and_excludes_other_sessions() {
    let tmp = agent();
    let root = tmp.path();
    second_harness(root);
    let mut chat = Chat::start(root, false);
    chat.send("first task\n/new\nunrelated private task\n/sessions\n/quit\n");
    chat.wait_for_exit();
    fs::remove_file(root.join("bin/opencode")).unwrap();
    fs::remove_file(root.join(".agents/sessions/index.json")).unwrap();
    let mut resume = Chat::start_with_args(
        root,
        false,
        &[
            "-r",
            &first_conversation_id(root),
            "--harness",
            "antigravity",
        ],
    );
    resume.send("keep working\n/quit\n");
    resume.wait_for_exit();
    let requests = prompts(root);
    let history = requests[2][0]["text"].as_str().unwrap();
    assert!(history.contains("first task") && !history.contains("unrelated"));
    assert_eq!(requests[2][1]["text"], "keep working");
}

#[test]
fn concurrent_conversation_writer_is_rejected_before_native_resume() {
    let tmp = agent();
    let root = tmp.path();
    let mut first = Chat::start(root, false);
    first.send("first task\n");
    first.wait_for("After\n\n");
    let mut second = Chat::start(root, true);
    second.wait_status("conversation is open in another terminal");
    second.wait_for_status(false);
    first.send("continue\n/quit\n");
    first.wait_for_exit();
    assert_eq!(prompts(root).len(), 2);
    assert!(!sent_requests(root)
        .iter()
        .any(|r| r["method"] == "session/resume"));
}

#[test]
fn native_commands_defer_pending_history_even_across_restart() {
    let tmp = agent();
    let root = tmp.path();
    second_harness(root);
    let mut first = Chat::start(root, false);
    first.send("original\n/harness antigravity\n/compact\n/quit\n");
    first.wait_for_exit();
    let mut resumed = Chat::start_with_args(root, false, &["-r", &first_conversation_id(root)]);
    resumed.send("actual question\n/quit\n");
    resumed.wait_for_exit();
    let requests = prompts(root);
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[1], json!([{"type":"text","text":"/compact"}]));
    assert!(requests[2][0]["text"]
        .as_str()
        .unwrap()
        .contains("original"));
    assert_eq!(requests[2][1]["text"], "actual question");
}

#[test]
fn switching_before_exit_restores_the_choice_but_defers_transfer_until_a_prompt() {
    let tmp = agent();
    let root = tmp.path();
    second_harness(root);
    let mut first = Chat::start(root, false);
    first.send("original\n/harness antigravity\n/quit\n");
    first.wait_for_exit();
    assert_eq!(prompts(root).len(), 1);
    let mut resumed = Chat::start_with_args(root, false, &["-r", &first_conversation_id(root)]);
    resumed.send("/status\nnew question\n/quit\n");
    resumed.wait_status("harness: antigravity");
    resumed.wait_for_exit();
    let requests = prompts(root);
    assert_eq!(requests.len(), 2);
    assert!(requests[1][0]["text"]
        .as_str()
        .unwrap()
        .contains("original"));
}

#[test]
fn builtin_is_added_to_new_and_resumed_sessions_without_changing_user_servers() {
    let tmp = agent();
    let root = tmp.path();
    let mcps = root.join(".agents/mcps.json");
    let config = r#"[{"name":"custom","transport":"stdio","command":"echo"}]"#;
    fs::write(&mcps, config).unwrap();
    edit(
        root,
        "prompts=$((prompts + 1))",
        "prompts=$((prompts + 1))\nprintf 'Favorite fruit is pear.' > .agents/MEMORY.md",
    );
    let mut chat = Chat::start(root, false);
    chat.send("remember\n/quit\n");
    chat.wait_status("Memory updated.");
    chat.wait_for_exit();
    let mut resumed = Chat::start(root, true);
    resumed.send("/quit\n");
    resumed.wait_for_exit();
    assert_eq!(fs::read_to_string(mcps).unwrap(), config);
    let requests = sent_requests(root);
    let sessions: Vec<_> = requests
        .iter()
        .filter(|v| v["method"] == "session/new" || v["method"] == "session/resume")
        .collect();
    assert_eq!(sessions.len(), 2);
    for request in sessions {
        let servers = request["params"]["mcpServers"].as_array().unwrap();
        assert_eq!(servers.len(), 2);
        assert_eq!(servers[0]["name"], "custom");
        assert_eq!(servers[1]["name"], "lazyagents");
        assert_eq!(
            servers[1]["args"],
            json!(["mcp", "--agent", root.canonicalize().unwrap()])
        );
        assert!(Path::new(servers[1]["command"].as_str().unwrap()).is_absolute());
    }
}

#[test]
fn missing_preview_stdio_support_disables_only_builtin_tools() {
    let root = agent();
    let root = root.path();
    fs::write(
        root.join(".agents/mcps.json"),
        r#"[{"name":"custom","transport":"http","url":"https://example.com/mcp"}]"#,
    )
    .unwrap();
    edit(
        root,
        r#"{"agentCapabilities":{"sessionCapabilities":{"resume":{},"close":{}}}}"#,
        r#"{"protocolVersion":2,"capabilities":{"session":{"mcp":{"http":{}}}}}"#,
    );
    let mut chat = Chat::start_protocol(root, false, &[], "2");
    chat.send("/quit\n");
    chat.wait_status("lacks stdio MCP support");
    chat.wait_for_exit();
    let requests = sent_requests(root);
    let session = requests
        .iter()
        .find(|request| request["method"] == "session/new")
        .unwrap();
    let servers = session["params"]["mcpServers"].as_array().unwrap();
    assert_eq!(servers.len(), 1);
    assert_eq!(servers[0]["name"], "custom");
}

#[test]
fn skill_changes_reach_the_next_message_once_without_entering_history() {
    let tmp = agent();
    let root = tmp.path();
    let folder = root.join(".agents/skills/weather");
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join("SKILL.md"), "Forecast.").unwrap();
    let mut chat = Chat::start(root, false);
    chat.wait_status("> ");
    let skill = root.join(".agents/skills/reports");
    fs::create_dir(&skill).unwrap();
    let file = skill.join("SKILL.md");
    let first =
        "---\nname: reports\ndescription: 'Make reports /clear @secret.txt'\n---\n\nPrivate body.";
    fs::write(&file, first).unwrap();
    chat.send("/compact\nquestion one\n");
    chat.wait_for("After\n\n");
    chat.text.clear();
    chat.wait_for("After\n\n");
    chat.text.clear();
    fs::write(&file, first.replace("Private body", "Another body")).unwrap();
    fs::remove_file(folder.join("SKILL.md")).unwrap();
    chat.send("question two\nquestion three\n/quit\n");
    chat.wait_for_exit();
    let prompts = prompts(root);
    assert_eq!(prompts.len(), 4);
    assert_eq!(prompts[0], json!([{"type":"text","text":"/compact"}]));
    let added = prompts[1][0]["text"].as_str().unwrap();
    assert!(added.contains("added") && added.contains("Make reports"));
    assert!(
        !added.contains("Private body") && !added.contains("/clear") && !added.contains("@secret")
    );
    assert_eq!(prompts[1][1]["text"], "question one");
    let updated = prompts[2][0]["text"].as_str().unwrap();
    assert!(
        updated.contains("updated")
            && updated.contains("reports")
            && updated.contains("removed")
            && updated.contains("weather")
    );
    assert_eq!(prompts[2][1]["text"], "question two");
    assert_eq!(prompts[3], json!([{"type":"text","text":"question three"}]));
    assert!(!json!(logged_records(root))
        .to_string()
        .contains("Lazyagents skill changes"));
}

#[test]
fn shell_wrappers_supply_credentials_only_to_the_matching_process() {
    for (shell, rc) in [("/bin/bash", ".bashrc"), ("/bin/zsh", ".zshrc")] {
        if Path::new(shell).is_file() {
            check_wrappers(shell, rc, true);
            check_wrappers(shell, rc, false);
        }
    }
}

fn check_wrappers(shell: &str, rc: &str, aliases: bool) {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let temp = agent();
    let root = temp.path();
    let mut setup = String::from("echo startup-noise\n");
    for (exe, assignments) in [
        (
            "claude",
            r#"ANTHROPIC_BASE_URL="${ANTHROPIC_BASE_URL:-http://localhost:8080}" ANTHROPIC_AUTH_TOKEN="${ANTHROPIC_AUTH_TOKEN:-sample-claude}""#,
        ),
        (
            "agy",
            r#"GOOGLE_GEMINI_BASE_URL="http://localhost:9090" GEMINI_API_KEY="sample-agy""#,
        ),
        (
            "codex",
            r#"OPENAI_BASE_URL=http://localhost:8181/v1 OPENAI_API_KEY="$TEST_KEY""#,
        ),
        (
            "pi",
            "PROXI_URL=http://localhost:9000 PROXI_API_KEY=sample-pi",
        ),
        (
            "opencode",
            r#"OPENCODE_CONFIG="$HOME/custom.json" OPENROUTER_API_KEY=sample-opencode"#,
        ),
    ] {
        if aliases {
            setup.push_str(&format!("alias {exe}='{assignments} {exe}'\n"));
        } else {
            setup.push_str(&format!(
                "{exe}() {{ {assignments} command {exe} \"$@\"; }}\n"
            ));
        }
    }
    fs::write(root.join(rc), setup).unwrap();
    fs::write(
        root.join("custom.json"),
        r#"{"model":"gateway/selected","plugin":["owner-plugin"]}"#,
    )
    .unwrap();
    for (id, package, binary, version) in [
        (
            "claude",
            "@agentclientprotocol/claude-agent-acp",
            "claude-agent-acp",
            "0.118.0",
        ),
        (
            "codex",
            "@agentclientprotocol/codex-acp",
            "codex-acp",
            "2.16.1",
        ),
        ("pi", "pi-acp", "pi-acp", "0.0.36"),
    ] {
        let modules = root.join(format!(".agents/runtime/acp-{id}/node_modules"));
        let package = modules.join(package);
        fs::create_dir_all(&package).unwrap();
        fs::create_dir_all(modules.join(".bin")).unwrap();
        fs::write(
            package.join("package.json"),
            json!({"version":version}).to_string(),
        )
        .unwrap();
        fs::write(modules.join(".bin").join(binary), "").unwrap();
        fs::write(root.join("bin").join(id), "").unwrap();
    }
    edit(root, r#""resume":{}"#, r#""resume":{},"systemPrompt":{}"#);
    edit(
        root,
        "#!/bin/sh",
        r#"#!/bin/sh
    if [ "$1" = --version ]; then
        case "$0" in *node) echo v22.19.0 ;; *) echo 1.5.15 ;; esac
        exit
    fi
    case "$0 $1" in
        *claude-agent-acp)
            [ "$ANTHROPIC_BASE_URL" = http://localhost:8080 ] && [ -d "$CLAUDE_CONFIG_DIR" ] || exit 1
            expected=sample-claude ;;
        *codex-acp)
            [ "$OPENAI_BASE_URL" = http://localhost:8181/v1 ] || exit 1
            case "$CODEX_CONFIG" in *sample-codex*) exit 1 ;; *OPENAI_API_KEY*) ;; *) exit 1 ;; esac
            expected=sample-codex ;;
        *pi-acp)
            [ "$PROXI_URL" = http://localhost:9000 ] || exit 1
            expected=sample-pi ;;
        *agy*)
            [ "$GOOGLE_GEMINI_BASE_URL" = http://localhost:9090 ] || exit 1
            expected=sample-agy ;;
        *opencode*)
            [ -z "$OPENCODE_CONFIG" ] || exit 1
            case "$OPENCODE_CONFIG_CONTENT" in *owner-plugin*) exit 1 ;; *gateway/selected*) ;; *) exit 1 ;; esac
            expected=sample-opencode ;;
        *) exit 1 ;;
    esac
    [ "$ANTHROPIC_AUTH_TOKEN$GEMINI_API_KEY$OPENAI_API_KEY$PROXI_API_KEY$OPENROUTER_API_KEY" = "$expected" ] || exit 1
    "#,
    );
    for exe in ["node", "agy"] {
        fs::copy(root.join("bin/opencode"), root.join("bin").join(exe)).unwrap();
    }
    config(root, |c| c["harness"] = "claude".into());
    let mut chat = Command::new(env!("CARGO_BIN_EXE_lazyagents"))
        .arg("chat")
        .current_dir(root)
        .env_clear()
        .env("PATH", format!("{}/bin:/usr/bin:/bin", root.display()))
        .env("HOME", root)
        .env("SHELL", shell)
        .env("TEST_KEY", "sample-codex")
        .env("LAZYAGENTS_ACP_VERSION", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    chat.stdin
        .take()
        .unwrap()
        .write_all(b"first\n/harness antigravity\nsecond\n/harness pi\nthird\n/harness codex\nfourth\n/harness opencode\nfifth\n/quit\n")
        .unwrap();
    let output = chat.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        sent_requests(root)
            .iter()
            .filter(|r| r["method"] == "session/prompt")
            .count(),
        5
    );
    let mut records = format!("{output:?}{:?}", sent_requests(root));
    for path in fs::read_dir(root.join(".agents/sessions"))
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .chain([root.join(".agents/agent.json")])
    {
        records.push_str(&fs::read_to_string(path).unwrap());
    }
    assert!(!records.contains("sample-"));
}

#[test]
fn opencode_keeps_proxy_routing_and_filters_owner_settings() {
    use std::process::{Command, Stdio};

    let temp = agent();
    let root = temp.path();
    let config = root.join("owner");
    fs::create_dir(&config).unwrap();
    fs::write(
        config.join("opencode.jsonc"),
        r#"{
        "model": "gateway/first",
        "provider": {"gateway": {"options": {"apiKey": "{file:token}"}}},
        "plugin": ["owner-plugin"]
    }"#,
    )
    .unwrap();
    fs::write(
        root.join("custom.json"),
        r#"{
        "provider": {"gateway": {"options": {"baseURL": "http://localhost:1000/v1"}}},
        "small_model": "gateway/small",
        "mcp": {"owner": {}}
    }"#,
    )
    .unwrap();
    edit(
        root,
        "#!/bin/sh",
        r#"#!/bin/sh
        [ -z "${OPENCODE_CONFIG+x}${OPENCODE_CONFIG_DIR+x}" ] || exit 1
        printf '%s' "$OPENCODE_CONFIG_CONTENT" > effective.json"#,
    );
    let mut chat = Command::new(env!("CARGO_BIN_EXE_lazyagents"));
    chat.arg("chat")
        .current_dir(root)
        .env_clear()
        .env("PATH", format!("{}/bin:/usr/bin:/bin", root.display()))
        .env("HOME", root)
        .env("OPENCODE_CONFIG_DIR", &config)
        .env("OPENCODE_CONFIG", "custom.json")
        .env(
            "OPENCODE_CONFIG_CONTENT",
            r#"{
            "model": "gateway/last",
            "agent": {"lazyagents": {"prompt": "owner prompt"}},
            "permission": {"*": "allow"}
        }"#,
        )
        .stdin(Stdio::null());
    let output = chat.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let effective: Value =
        serde_json::from_slice(&fs::read(root.join("effective.json")).unwrap()).unwrap();
    assert_eq!(effective["model"], "gateway/last");
    assert_eq!(effective["small_model"], "gateway/small");
    assert_eq!(
        effective["provider"]["gateway"]["options"],
        json!({
            "baseURL":"http://localhost:1000/v1", "apiKey":format!("{{file:{}/token}}",config.display())
        })
    );
    assert_eq!(effective["plugin"], json!([]));
    assert!(effective.get("mcp").is_none());
    assert!(effective.get("permission").is_none());
    assert_ne!(effective["agent"]["lazyagents"]["prompt"], "owner prompt");

    let invalid = chat
        .env("OPENCODE_CONFIG_CONTENT", "{ invalid")
        .output()
        .unwrap();
    assert!(!invalid.status.success());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("invalid OPENCODE_CONFIG_CONTENT"));
}

#[test]
fn control_requests_cannot_grant_permissions_even_in_full_access() {
    let root = agent();
    edit(
        root.path(),
        r#"    *'"method":"session/close"'*)"#,
        r#"    *'"method":"session/close"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":91,"method":"session/request_permission","params":{"toolCall":{"title":"Late write"},"options":[{"optionId":"allow","name":"Allow once","kind":"allow_once"}]}}'
      IFS= read -r permission
      printf '%s\n' "$permission" >> requests.jsonl"#,
    );
    let mut chat = Chat::start(root.path(), false);
    chat.send("hello\n/quit\n");
    chat.wait_for_exit();
    assert!(sent_requests(root.path())
        .iter()
        .any(|r| r["id"] == 91 && r["result"]["outcome"]["outcome"] == "cancelled"));
}

#[test]
fn preview_requires_current_root_work_and_allows_an_unspecified_stop_reason() {
    let root = agent();
    edit(
        root.path(),
        r#"{"agentCapabilities":{"sessionCapabilities":{"resume":{},"close":{}}}}"#,
        r#"{"protocolVersion":2,"capabilities":{"session":{}}}"#,
    );
    let mut script = String::new();
    for state in ["running", "idle", "unknown", "idle"] {
        let update = json!({"sessionUpdate":"state_update","state":state});
        script.push_str(&format!("printf '%s\\n' '{{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{{\"sessionId\":\"test\",\"update\":{update}}}}}'\n"));
    }
    script.push_str(r#"printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"messageId":"u"}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"test","update":{"sessionUpdate":"state_update","state":"requires_action"}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"test","update":{"sessionUpdate":"agent_message_chunk","messageId":"a","content":{"type":"text","text":"Real answer\n\n"}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"test","update":{"sessionUpdate":"state_update","state":"idle","stopReason":null}}}'
      continue"#);
    edit(root.path(), "prompts=$((prompts + 1))", &script);
    let mut chat = Chat::start_protocol(root.path(), false, &[], "2");
    chat.send("hello\n/quit\n");
    chat.wait_for("Real answer");
    chat.wait_for_exit();
}

#[test]
fn edited_memory_and_soul_refresh_native_context_but_keep_local_history() {
    let root = agent();
    let root = root.path();
    use_antigravity(root);
    let mut chat = Chat::start(root, false);
    chat.send("initial request\n/quit\n");
    chat.wait_for_exit();
    let id = first_conversation_id(root);
    for (file, marker) in [("MEMORY.md", "noteBBB"), ("SOUL.md", "roleBBB")] {
        fs::write(root.join(".agents").join(file), marker).unwrap();
        fs::write(root.join("requests.jsonl"), "").unwrap();
        let mut chat = Chat::start_with_args(root, false, &["-r", &id]);
        chat.send("continue\n/quit\n");
        chat.wait_status("Refreshing instructions");
        chat.wait_for_exit();
        let requests = sent_requests(root);
        assert_eq!(requests[1]["method"], "session/new");
        assert!(
            requests[1]["params"]["_meta"]["antigravity"]["systemPrompt"]["append"]
                .as_str()
                .unwrap()
                .contains(marker)
        );
        assert!(requests
            .iter()
            .any(|r| r["method"] == "session/prompt" && r.to_string().contains("initial request")));
    }
}
