//! OSC 7577 https://www.superlogical.com/rex/docs/build/program-resume
use base64::{engine::general_purpose::STANDARD, Engine};
use sha2::{Digest, Sha256};
use std::path::Path;

/// Called before Tokio starts threads. No subprocess (including a shell
/// wrapper or agent tool) should inherit the terminal's signing token.
pub fn take_token() -> Option<String> {
    let token = std::env::var("OSC7577_TOKEN").ok();
    std::env::remove_var("OSC7577_TOKEN");
    token.filter(|s| {
        (22..=64).contains(&s.len())
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    })
}

pub struct Resume {
    token: Option<String>,
    last: Option<String>,
}

impl Resume {
    pub fn new(token: Option<String>) -> Self {
        Self {
            token: token.filter(|_| super::enabled()),
            last: None,
        }
    }

    pub fn update(&mut self, root: &Path, id: Option<&str>, harness: &str) {
        let Some(token) = &self.token else { return };
        let Some(fields) = command(root, id, harness) else {
            return self.clear();
        };
        if self.last.as_ref() == Some(&fields) {
            return;
        }
        let sequence = sign(&fields, token);
        if sequence.len() > 2048 {
            return self.clear();
        }
        super::emit(&sequence);
        self.last = Some(fields);
    }

    // Explicit quit only. On hangup or loss of the pty keep the recovery hint.
    pub fn clear(&mut self) {
        if let (Some(token), Some(_)) = (&self.token, self.last.take()) {
            super::emit(&sign("clear=1", token));
        }
    }
}

fn command(root: &Path, id: Option<&str>, harness: &str) -> Option<String> {
    let cwd = root.to_str()?;
    if !root.is_absolute() || cwd.contains(char::is_control) {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    let mut args = vec![exe.to_str()?.to_owned(), "chat".to_owned()];
    if let Some(id) = id {
        if id.starts_with('-') {
            args.push(format!("--resume={id}"));
        } else {
            args.extend(["--resume".into(), id.into()]);
        }
    }
    args.extend(["--harness".into(), harness.into()]);
    if args.iter().any(|s| s.contains(char::is_control)) {
        return None;
    }
    let argv = args
        .iter()
        .map(|arg| STANDARD.encode(arg))
        .collect::<Vec<_>>()
        .join(",");
    Some(format!("argv={argv}:cwd={}:need=cwd", STANDARD.encode(cwd)))
}

fn sign(fields: &str, token: &str) -> String {
    let body = format!(
        "pid={}:time={}:{fields}",
        std::process::id(),
        chrono::Utc::now().timestamp()
    );
    format!("\x1b]7577;{body}:mac={}\x1b\\", mac(&body, token))
}

fn mac(body: &str, token: &str) -> String {
    let hash = Sha256::new()
        .chain_update(body)
        .chain_update(b":")
        .chain_update(token)
        .finalize();
    use std::fmt::Write;
    let mut encoded = String::with_capacity(64);
    for byte in hash {
        let _ = write!(encoded, "{byte:02x}");
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn spec_clear_example() {
        assert_eq!(
            mac(
                "pid=74877:time=1795543200:clear=1",
                "dummy-token-replace-me"
            ),
            "c30603369f98fef581a4098be889175b0c74f0641e49f8b25f4326cb38f97c93"
        );
    }

    #[test]
    fn resume_uses_separate_arguments_and_requires_the_agent_folder() {
        let fields = command(Path::new("/a b"), Some("-id with spaces"), "pi").unwrap();
        let args = fields
            .strip_prefix("argv=")
            .unwrap()
            .split_once(':')
            .unwrap()
            .0
            .split(',')
            .map(|arg| String::from_utf8(STANDARD.decode(arg).unwrap()).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            args[1..],
            ["chat", "--resume=-id with spaces", "--harness", "pi"]
        );
        assert!(fields.ends_with(":cwd=L2EgYg==:need=cwd"));
        assert!(command(Path::new("/a"), Some("bad\nid"), "pi").is_none());
    }
}
