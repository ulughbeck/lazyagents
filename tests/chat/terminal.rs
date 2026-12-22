use super::{agent, sent_requests, terminal_with_env, wait_terminal, Chat};
use base64::{engine::general_purpose::STANDARD, Engine};
use std::{fs, io::Write};

fn wait(chat: &mut Chat, tty: &mut fs::File, text: &str) {
    wait_terminal(chat, tty, text)
}

#[test]
fn terminal_protocols_keep_typeahead_separate_from_responses() {
    let root = agent();
    let home = root.path();
    fs::create_dir(home.join("workspace")).unwrap();
    let picture = home.join("workspace/picture.png");
    image::DynamicImage::new_rgb8(6, 6).save(&picture).unwrap();
    let png = STANDARD.encode(fs::read(&picture).unwrap());
    let adapter = home.join("bin/opencode");
    let script = fs::read_to_string(&adapter)
        .unwrap()
        .replace(
            r#""agentCapabilities":{"#,
            r#""agentCapabilities":{"promptCapabilities":{"image":true},"#,
        )
        .replace(
            "prompts=0",
            "test -z \"$OSC7577_TOKEN\" || exit 8\nprompts=0",
        )
        .replace(
            r#"Before\n\n"#,
            r#"[Example](https://example.org) ![pic](picture.png)\n\n~~~rust\nlet x = 3;\n~~~\n\n"#,
        );
    let marker = "      prompts=$((prompts + 1))";
    let image = serde_json::json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"test","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"image","mimeType":"image/png","data":png}}}});
    fs::write(
        adapter,
        script.replace(marker, &format!("{marker}\n      printf '%s\\n' '{image}'")),
    )
    .unwrap();
    let token = "dummy-token-replace-me";
    let (mut chat, mut tty, _slave) = terminal_with_env(
        home,
        80,
        24,
        "chat",
        &[("TERM_PROGRAM", "ghostty"), ("OSC7577_TOKEN", token)],
    );
    wait(
        &mut chat,
        &mut tty,
        "\x1b_Gi=31,a=q,t=d,f=24,s=1,v=1;AAAA\x1b\\",
    );
    tty.write_all(b"early\x1b]10;rgb:0000/0000/0000\x1b\\\x1b]11;rgb:ff/ff/ff\x07\x1b]7501;?\x1b\\\x1b_Gi=31;OK\x1b\\").unwrap();
    wait(&mut chat, &mut tty, "early");
    assert!(chat.text.contains("\x1b[38;5;238mharness: "));
    assert!(chat.text.contains("\x1b[>1u"));
    assert!(chat.text.contains("\x1b[?1004h"));
    assert!(chat.text.contains("\x1b]7;file:///"));
    assert!(chat.text.contains("/workspace\x1b\\"));
    assert!(chat.text.contains("\x1b]7577;pid="));
    assert!(!chat.text.contains(token));
    tty.write_all(b"\x1b[13;2u@picture.png\x1b[O\x1b[I\r")
        .unwrap();
    wait(&mut chat, &mut tty, "After\r\n");
    wait(&mut chat, &mut tty, "> ");
    let requests = sent_requests(home);
    let prompt = &requests
        .iter()
        .find(|r| r["method"] == "session/prompt")
        .unwrap()["params"]["prompt"];
    assert_eq!(prompt[0]["text"], "early\n@picture.png");
    assert_eq!(prompt[1]["type"], "image");
    assert_eq!(chat.text.matches("\x1b_Ga=T").count(), 3);
    assert!(chat.text.contains("\x1b]8;;https://example.org\x1b\\"));
    assert!(chat.text.contains("/picture.png\x1b\\"));
    assert!(!chat.text.contains("\x1b]9;4;"));
    assert_eq!(chat.text.matches("\x1b]7577;pid=").count(), 2);
    assert!(chat.text.contains(&STANDARD.encode("--resume")));
    assert!(!chat.text.contains("\x1b]52;"));
    tty.write_all(b"\x0f").unwrap();
    wait(&mut chat, &mut tty, "Sent last reply");
    tty.write_all(b"\x1bo").unwrap();
    wait(&mut chat, &mut tty, "Sent last code block");
    let copies = chat
        .text
        .split("\x1b]52;c;")
        .skip(1)
        .map(|part| {
            let data = part.split_once("\x1b\\").unwrap().0;
            String::from_utf8(STANDARD.decode(data).unwrap()).unwrap()
        })
        .collect::<Vec<_>>();
    assert_eq!(copies.len(), 2);
    assert!(copies[0].contains("[Example](https://example.org)"));
    assert!(!copies[0].contains("File contents"));
    assert_eq!(copies[1], "let x = 3;\n");
    tty.write_all(b"/new\r").unwrap();
    wait(&mut chat, &mut tty, "New session started");
    wait(&mut chat, &mut tty, "> ");
    assert_eq!(chat.text.matches("\x1b]7577;pid=").count(), 3);
    tty.write_all(b"\x0f").unwrap();
    wait(&mut chat, &mut tty, "No reply to copy.");
    tty.write_all(b"/quit\r").unwrap();
    wait(&mut chat, &mut tty, "\x1b[23;0t");
    chat.wait_for_exit();
    assert!(chat.text.contains(":clear=1:mac="));
    assert_eq!(
        chat.text.matches("\x1b[?1004h").count(),
        chat.text.matches("\x1b[?1004l").count()
    );
    assert_eq!(
        chat.text.matches("\x1b[>1u").count(),
        chat.text.matches("\x1b[<1u").count()
    );
    for file in fs::read_dir(home.join(".agents/sessions")).unwrap() {
        let path = file.unwrap().path();
        if path.extension().is_some_and(|e| e == "jsonl") {
            assert!(!fs::read_to_string(path).unwrap().contains(&png));
        }
    }
}

#[test]
fn progress_stays_alive_and_clears_on_cancel() {
    let root = agent();
    let (mut chat, mut tty, _slave) = terminal_with_env(
        root.path(),
        80,
        24,
        "chat",
        &[
            ("TERM_PROGRAM", "ghostty"),
            ("OSC7577_TOKEN", "dummy-token-replace-me"),
        ],
    );
    wait(&mut chat, &mut tty, "> ");
    tty.write_all(b"Wait\r").unwrap();
    wait(&mut chat, &mut tty, "Waiting\r\n");
    wait(&mut chat, &mut tty, "\x1b]9;4;3\x07");
    assert!(chat.text.matches("\x1b]9;4;3\x07").count() >= 2);
    tty.write_all(b"\x03").unwrap();
    wait(&mut chat, &mut tty, "Turn cancelled.");
    wait(&mut chat, &mut tty, "> ");
    tty.write_all(b"/quit\r").unwrap();
    wait(&mut chat, &mut tty, "\x1b[23;0t");
    chat.wait_for_exit();
    assert_eq!(chat.text.matches("\x1b]9;4;0\x07").count(), 1);
    assert!(chat.text.contains("\x1b]7577;pid="));
}

#[test]
fn late_probe_replies_do_not_reach_the_draft_or_prompt() {
    let root = agent();
    let (mut chat, mut tty, _slave) =
        terminal_with_env(root.path(), 80, 24, "chat", &[("TERM_PROGRAM", "WezTerm")]);
    wait(&mut chat, &mut tty, "> ");
    tty.write_all(b"example\x1b]11;rgb:1e1e/2222/4444\x1b\\\x1b]10;rgb:fff/fff/fff\x07\x1b]7501;?\x1b\\\x1b_Gi=31;OK\x1b\\ end\r").unwrap();
    wait(&mut chat, &mut tty, "After\r\n");
    wait(&mut chat, &mut tty, "> ");
    tty.write_all(b"/quit\r").unwrap();
    chat.wait_for_exit();
    assert!(!chat.text.contains("\x1b]9;4;"));
    let requests = sent_requests(root.path());
    let prompt = requests
        .iter()
        .find(|r| r["method"] == "session/prompt")
        .unwrap();
    assert_eq!(prompt["params"]["prompt"][0]["text"], "example end");
}
