//! Exercise the packaged stdio server over the wire, including concurrent clients.
#![cfg(unix)]
use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::{Child, ChildStdout, Command, Stdio};
use tempfile::{tempdir, TempDir};

struct Server {
    child: Child,
    output: BufReader<ChildStdout>,
    id: usize,
}

fn agent() -> TempDir {
    let root = tempdir().unwrap();
    let state = root.path().join(".agents");
    fs::create_dir(&state).unwrap();
    fs::write(
        state.join("agent.json"),
        r#"{"name":"test","slug":"test","description":"test","harness":"pi"}"#,
    )
    .unwrap();
    fs::write(state.join("MEMORY.md"), "# Memory\n").unwrap();
    root
}

impl Server {
    fn start(root: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_lazyagents"))
            .args(["mcp", "--agent"])
            .arg(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut server = Self {
            output: BufReader::new(child.stdout.take().unwrap()),
            child,
            id: 0,
        };
        let init = server.request(
            "initialize",
            json!({
                "protocolVersion":"2025-06-18", "capabilities":{},
                "clientInfo":{"name":"test","version":"1"}
            }),
        );
        assert_eq!(init["result"]["serverInfo"]["name"], "lazyagents");
        writeln!(
            server.child.stdin.as_mut().unwrap(),
            "{}",
            json!({"jsonrpc":"2.0","method":"notifications/initialized"})
        )
        .unwrap();
        server
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        writeln!(
            self.child.stdin.as_mut().unwrap(),
            "{}",
            json!({"jsonrpc":"2.0","id":self.id,"method":method,"params":params})
        )
        .unwrap();
        let mut line = String::new();
        self.output.read_line(&mut line).unwrap();
        let response: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(response["id"], self.id);
        response
    }

    fn call(&mut self, name: &str, args: Value) -> Result<String, String> {
        let result = self.request("tools/call", json!({"name":name,"arguments":args}));
        if !result["error"].is_null() {
            return Err(result["error"].to_string());
        }
        let text = result["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_owned();
        if result["result"]["isError"] == true {
            Err(text)
        } else {
            Ok(text)
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}

#[test]
fn exposes_only_the_nine_agent_tools() {
    let root = agent();
    let mut server = Server::start(root.path());
    let list = server.request("tools/list", json!({}));
    let tools = list["result"]["tools"].as_array().unwrap();
    let mut names: Vec<_> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    names.sort();
    assert_eq!(
        names,
        [
            "memory_add",
            "memory_edit",
            "memory_read",
            "session_read",
            "session_search",
            "skill_create",
            "skill_edit",
            "skill_list",
            "skill_read"
        ]
    );
    assert!(server
        .call("memory_add", json!({"text":"test","path":"/tmp/elsewhere"}))
        .is_err());
    assert!(server.call("unknown", json!({})).is_err());
}

#[test]
fn markdown_survives_restarts_and_ambiguous_or_stale_edits_fail() {
    let root = agent();
    let memory = root.path().join(".agents/MEMORY.md");
    fs::write(&memory, "# Notes\n\nHand edited.").unwrap();
    let mut server = Server::start(root.path());
    for text in ["Likes apples", "Likes apples", "Likes pears"] {
        server.call("memory_add", json!({"text":text})).unwrap();
    }
    assert_eq!(
        fs::read_to_string(&memory).unwrap(),
        "# Notes\n\nHand edited.\n- Likes apples\n- Likes pears\n"
    );
    for old in ["Likes", "unknown", ""] {
        assert!(server
            .call("memory_edit", json!({"old":old,"new":"other"}))
            .is_err());
    }
    server
        .call("memory_edit", json!({"old":"apples","new":"🍎"}))
        .unwrap();
    server
        .call("memory_edit", json!({"old":"Likes pears","new":""}))
        .unwrap();
    drop(server);
    let mut server = Server::start(root.path());
    let expected = "# Notes\n\nHand edited.\n- Likes 🍎\n";
    assert_eq!(server.call("memory_read", json!({})).unwrap(), expected);
    assert!(server
        .call("memory_add", json!({"text":"x".repeat(16384)}))
        .is_err());
    assert_eq!(fs::read_to_string(&memory).unwrap(), expected);
}

#[test]
fn concurrent_servers_preserve_each_others_notes() {
    let root = agent();
    std::thread::scope(|scope| {
        for n in 0..3 {
            let root = root.path();
            scope.spawn(move || {
                let mut server = Server::start(root);
                for i in 0..8 {
                    server
                        .call("memory_add", json!({"text":format!("Item {n}-{i}")}))
                        .unwrap();
                }
            });
        }
    });
    assert_eq!(
        fs::read_to_string(root.path().join(".agents/MEMORY.md"))
            .unwrap()
            .lines()
            .count(),
        25
    );
}

#[test]
fn creates_valid_markdown_skills_without_overwrite_or_traversal() {
    let root = agent();
    let mut server = Server::start(root.path());
    let create = |name: &str| json!({"name":name,"description":"Test: \"ABC\"","instructions":"Do a thing."});
    for name in ["bad/skill", "..", "a--b", "-bad", "../../other", ""] {
        assert!(server.call("skill_create", create(name)).is_err());
    }
    server
        .call("skill_create", create("weekly-digest"))
        .unwrap();
    assert!(server
        .call("skill_create", create("weekly-digest"))
        .is_err());
    assert_eq!(
        server.call("skill_list", json!({})).unwrap(),
        json!([{"name":"weekly-digest","description":"Test: \"ABC\""}]).to_string()
    );
    let text = server
        .call("skill_read", json!({"name":"weekly-digest"}))
        .unwrap();
    assert_eq!(
        text,
        "---\nname: weekly-digest\ndescription: \"Test: \\\"ABC\\\"\"\n---\n\nDo a thing.\n"
    );
    assert!(server
        .call("skill_read", json!({"name":"../weekly-digest"}))
        .is_err());
}

#[test]
fn links_cannot_redirect_tools_to_another_agents_state() {
    let root = agent();
    let other = agent();
    let state = root.path().join(".agents");
    let target = other.path().join(".agents");
    fs::remove_file(state.join("MEMORY.md")).unwrap();
    symlink(target.join("MEMORY.md"), state.join("MEMORY.md")).unwrap();
    symlink(&target, state.join("skills")).unwrap();
    symlink(&target, state.join("sessions")).unwrap();
    let mut server = Server::start(root.path());
    assert!(server.call("memory_read", json!({})).is_err());
    assert!(server.call("memory_add", json!({"text":"change"})).is_err());
    assert!(server
        .call(
            "skill_create",
            json!({"name":"unsafe","description":"hi","instructions":"x"})
        )
        .is_err());
    assert!(server.call("session_search", json!({})).is_err());
    assert!(!target.join("unsafe").exists());
    assert_eq!(
        fs::read_to_string(target.join("MEMORY.md")).unwrap(),
        "# Memory\n"
    );
}

#[test]
fn paged_history_spans_harnesses_without_exposing_private_events() {
    let root = agent();
    let sessions = root.path().join(".agents/sessions");
    fs::create_dir(&sessions).unwrap();
    let long = "🪻".repeat(2200);
    let first = [
        json!({"type":"session","conversation_id":"a","segment":1,"acp_session_id":"native","harness":"pi"}),
        json!({"type":"message","role":"user","content":long}),
        json!({"type":"stream","event":{"event":"reasoning","data":"private"}}),
        json!({"type":"tool_result","output":"private"}),
        json!({"type":"error","message":"private"}),
    ];
    let second = [
        json!({"type":"session","conversation_id":"a","segment":2,"acp_session_id":"native","harness":"codex"}),
        json!({"type":"stream","event":{"event":"assistant","data":"blue"}}),
        json!({"type":"stream","event":{"event":"assistant","data":"bird"}}),
    ];
    for (name, records) in [("two", &second[..]), ("one", &first[..])] {
        let text = records.iter().map(|v| format!("{v}\n")).collect::<String>();
        fs::write(sessions.join(format!("{name}.jsonl")), text).unwrap();
    }
    let mut server = Server::start(root.path());
    let results: Value = serde_json::from_str(
        &server
            .call("session_search", json!({"query":"Pi BLUEbird"}))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(results["sessions"][0]["id"], "a");
    let mut output = String::new();
    let mut offset = 0;
    loop {
        let page: Value = serde_json::from_str(
            &server
                .call("session_read", json!({"id":"a","offset":offset}))
                .unwrap(),
        )
        .unwrap();
        output.push_str(page["text"].as_str().unwrap());
        let Some(next) = page["next_offset"].as_u64() else {
            break;
        };
        assert!(next > offset);
        offset = next;
    }
    assert!(offset > 0);
    assert_eq!(
        output,
        format!("\n[user / pi] {long}\n[assistant / codex] bluebird")
    );
    assert!(server
        .call("session_read", json!({"id":"../agent.json"}))
        .is_err());
}

#[test]
fn skill_search_reads_yaml_and_matches_words_across_fields() {
    let root = agent();
    let directory = root.path().join(".agents/skills");
    for (name, content) in [
        ("reports", "---\r\nname: reports\r\ndescription: >-\r\n  Weekly summaries\r\n  for staff\r\n---\r\n\r\nInclude invoices."),
        ("travel", "---\nname: travel\ndescription: 'Travel: itineraries'\n---\nBook a train."),
        ("plain", "# Plain skill\n\nNo front matter."),
    ] {
        fs::create_dir_all(directory.join(name)).unwrap();
        fs::write(directory.join(name).join("SKILL.md"),content).unwrap();
    }
    let mut server = Server::start(root.path());
    let mut list = |query: &str| -> Value {
        serde_json::from_str(&server.call("skill_list", json!({"query":query})).unwrap()).unwrap()
    };
    assert_eq!(
        list("WEEKLY reports invoices"),
        json!([{"name":"reports","description":"Weekly summaries for staff"}])
    );
    assert_eq!(list("travel")[0]["description"], "Travel: itineraries");
    assert_eq!(list("front matter")[0]["name"], "plain");
    assert_eq!(list("weekly train"), json!([]));
}

#[test]
fn supporting_files_are_text_only_and_confined_to_one_skill() {
    let root = agent();
    let dir = root.path().join(".agents/skills/compass");
    fs::create_dir_all(dir.join("references/maps")).unwrap();
    fs::write(dir.join("SKILL.md"), "Read references/maps/test.md").unwrap();
    fs::write(dir.join("references/maps/test.md"), "Find north.").unwrap();
    fs::write(dir.join("run.sh"), "exit 1").unwrap();
    fs::write(dir.join("binary"), b"a\0b").unwrap();
    fs::write(dir.join("oversize"), "a".repeat(32769)).unwrap();
    fs::write(dir.join("auth.json"), "private").unwrap();
    symlink(root.path().join(".agents"), dir.join("link")).unwrap();
    symlink(root.path().join(".agents/MEMORY.md"), dir.join("memory")).unwrap();
    fs::hard_link(root.path().join(".agents/MEMORY.md"), dir.join("hard")).unwrap();
    let mut server = Server::start(root.path());
    let mut read = |path: &str| server.call("skill_read", json!({"name":"compass","path":path}));
    assert_eq!(read("references/maps/test.md").unwrap(), "Find north.");
    assert_eq!(read("run.sh").unwrap(), "exit 1");
    for path in [
        "",
        "../compass/SKILL.md",
        "/etc/hosts",
        "references/../SKILL.md",
        "binary",
        "oversize",
        "auth.json",
        "memory",
        "hard",
        "link/MEMORY.md",
        "references/maps",
        "./SKILL.md",
    ] {
        assert!(read(path).is_err(), "{path}");
    }
    assert!(server
        .call(
            "skill_read",
            json!({"name":"compass/..","path":"compass/SKILL.md"})
        )
        .is_err());
}

#[test]
fn skill_edits_require_unique_current_text_and_preserve_front_matter() {
    let root = agent();
    let dir = root.path().join(".agents/skills/chart");
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("SKILL.md");
    let original="---\nname: chart\ndescription: 'Plot sales'\nmetadata:\n  color: blue\n---\n\nPlot sales by region.";
    fs::write(&file, original).unwrap();
    let mut server = Server::start(root.path());
    let mut edit = |old: &str, new: &str| {
        server.call("skill_edit", json!({"name":"chart","old":old,"new":new}))
    };
    for (old, new) in [
        ("Plot sales", "Replace"),
        ("old", "changed"),
        ("name: chart", "name: other"),
        ("blue", "red"),
        ("Plot sales by region.", ""),
        ("description: 'Plot sales'", "description: ["),
        ("", "text"),
    ] {
        assert!(edit(old, new).is_err(), "{old:?} to {new:?}");
        assert_eq!(fs::read_to_string(&file).unwrap(), original);
    }
    edit("by region", "by quarter").unwrap();
    assert!(edit("by region", "by country").is_err());
    edit("'Plot sales'", "'Plot sales by quarter'").unwrap();
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        original
            .replace("by region", "by quarter")
            .replace("'Plot sales'", "'Plot sales by quarter'")
    );
    let summaries = server.call("skill_list", json!({})).unwrap();
    assert!(summaries.contains("Plot sales by quarter"));
}

#[test]
fn competing_edits_never_overwrite_each_other() {
    let root = agent();
    let dir = root.path().join(".agents/skills/compass");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("SKILL.md");
    fs::write(&path, "Use north.").unwrap();
    let barrier = std::sync::Barrier::new(2);
    let replace = |direction: &str| {
        let mut server = Server::start(root.path());
        barrier.wait();
        server
            .call(
                "skill_edit",
                json!({"name":"compass","old":"north","new":direction}),
            )
            .is_ok()
    };
    std::thread::scope(|scope| {
        let a = scope.spawn(|| replace("west"));
        let b = scope.spawn(|| replace("east"));
        assert_ne!(a.join().unwrap(), b.join().unwrap());
    });
    assert!(matches!(
        fs::read_to_string(path).unwrap().as_str(),
        "Use west." | "Use east."
    ));
}
