//! Inspect the owner's shell definition, never run a wrapper in place of an
//! ACP executable. Only the selected harness's provider environment is used.
use std::collections::BTreeMap;
use std::env;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use super::{any_variable_set, probe_output};

type Variables = BTreeMap<String, String>;

const OPENAI: &[&str] = &["OPENAI_BASE_URL", "OPENAI_API_KEY", "CODEX_API_KEY"];
const ANTHROPIC: &[&str] = &[
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_API_KEY",
];
const GOOGLE: &[&str] = &["GOOGLE_GEMINI_BASE_URL", "GEMINI_API_KEY", "GOOGLE_API_KEY"];
const PROXI: &[&str] = &["PROXI_URL", "PROXI_API_KEY"];
const OPENROUTER: &[&str] = &["OPENROUTER_BASE_URL", "OPENROUTER_API_KEY"];
const OPENCODE: &[&str] = &["OPENCODE_BASE_URL", "OPENCODE_API_KEY"];

pub(crate) fn provider_env(command: &str) -> Variables {
    let Some(output) = probe(command) else {
        return Variables::new();
    };
    let Some(mut vars) = parse(&output, command) else {
        // A shell without a matching alias or function returns an empty frame.
        // Never print a definition, which may contain credentials.
        if output
            .rsplit_once("\0lazyagents:")
            .and_then(|(_, frame)| frame.split_once('\0'))
            .and_then(|(_, body)| body.split_once('\0'))
            .is_none_or(|(body, _)| !body.trim().is_empty())
        {
            eprintln!("Could not use the {command} shell definition. Export provider settings directly to use them in chat.");
        }
        return Variables::new();
    };
    // An exported endpoint or credential takes priority as a group. Don't
    // send an exported key to another endpoint or vice versa.
    for group in [OPENAI, ANTHROPIC, GOOGLE, PROXI, OPENROUTER, OPENCODE] {
        if any_variable_set(group) {
            for name in group {
                vars.remove(*name);
            }
        }
    }
    vars.retain(|name, _| !any_variable_set(&[name]));
    vars
}

fn probe(command: &str) -> Option<String> {
    let shell = env::var_os("SHELL")?;
    let shell = Path::new(&shell);
    let home = env::var_os("HOME")?;
    let home = Path::new(&home);
    if !shell.is_absolute() || !home.is_absolute() {
        return None;
    }
    let mode = match shell.file_name()?.to_str()? {
        "zsh" => {
            let dotdir = env::var_os("ZDOTDIR").map_or_else(|| home.to_owned(), Into::into);
            if !dotdir.is_absolute() {
                return None;
            }
            if dotdir.join(".zshrc").is_file() {
                "-ic"
            } else if dotdir.join(".zshenv").is_file() {
                "-c"
            } else {
                return None;
            }
        }
        "bash" if home.join(".bashrc").is_file() => "-ic",
        _ => return None,
    };
    // Ask only about this executable. Frame the definition so shell startup
    // output is never interpreted as assignments or relayed to the terminal.
    let mut child = Command::new(shell);
    // An interactive shell would otherwise take terminal job control from
    // chat, even with its stdin closed. setsid is async-signal-safe.
    unsafe {
        child.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let output = probe_output(
        child.current_dir(home).args([
            mode,
            r#"
                builtin unset HISTFILE
                if builtin alias "$1" >/dev/null 2>&1; then
                    builtin printf '\0lazyagents:alias\0'
                    builtin alias "$1"
                else
                    builtin printf '\0lazyagents:function\0'
                    builtin typeset -f "$1"
                fi
                builtin printf '\0'
            "#,
            "lazyagents",
            command,
        ]),
        Duration::from_secs(2),
    );
    if output.is_none() {
        eprintln!("Could not inspect the {command} shell definition within two seconds. Continuing without wrapper settings.");
    }
    output
}

fn parse(output: &str, command: &str) -> Option<Variables> {
    let (_, frame) = output.rsplit_once("\0lazyagents:")?;
    let (kind, text) = frame.split_once('\0')?;
    let text = text.split_once('\0')?.0.trim();
    let body = match kind {
        "alias" => {
            // Bash prefixes the quoted definition with "alias ", zsh doesn't.
            let (name, value) = text
                .strip_prefix("alias ")
                .unwrap_or(text)
                .split_once('=')?;
            let [value] = <[String; 1]>::try_from(shlex::split(value)?).ok()?;
            (name == command).then_some(value)?
        }
        "function" => {
            let (name, body) = text.split_once('{')?;
            if name.trim().strip_suffix("()")?.trim() != command {
                return None;
            }
            body.strip_suffix('}')?
                .trim()
                .strip_suffix(r#""$@""#)?
                .to_owned()
        }
        _ => return None,
    };
    if body.contains(['`', '|', '<', '>']) || body.contains("$(") || body.contains("&&") {
        return None;
    }
    let mut vars = Variables::new();
    // Both shells print each export on a separate line in typeset -f.
    let mut lines = body.trim().lines().rev();
    let invocation = lines.next()?;
    if invocation.contains(';') {
        return None;
    }
    let words = shlex::split(invocation)?;
    for line in lines {
        let export = line.trim().trim_end_matches(';');
        let args = shlex::split(export.strip_prefix("export ")?)?;
        assignments(command, &args, &mut vars)?;
    }
    let (target, args) = words.split_last()?;
    if target != command {
        return None;
    }
    // Functions must bypass recursive calls. Aliases can end in the command
    // itself because shells suppress recursive alias expansion.
    let args = if args.last().is_some_and(|arg| arg == "command") {
        &args[..args.len() - 1]
    } else if args.first().is_some_and(|arg| arg == "env") {
        &args[1..]
    } else if kind == "alias" {
        args
    } else {
        return None;
    };
    assignments(command, args, &mut vars)?;
    (!vars.is_empty()).then_some(vars)
}

fn assignments(command: &str, args: &[String], vars: &mut Variables) -> Option<()> {
    for word in args {
        let (name, raw) = word.split_once('=')?;
        if !allowed(command, name) || vars.contains_key(name) {
            return None;
        }
        let value = resolve(name, raw)?;
        vars.insert(name.to_owned(), value);
    }
    Some(())
}

fn resolve(name: &str, raw: &str) -> Option<String> {
    let value = raw
        .strip_prefix(&format!("${{{name}:-"))
        .and_then(|v| v.strip_suffix('}'))
        .unwrap_or(raw);
    if matches!(name, "OPENCODE_CONFIG" | "OPENCODE_CONFIG_DIR") {
        for prefix in ["~/", "$HOME/", "${HOME}/"] {
            if let Some(relative) = value.strip_prefix(prefix) {
                return Some(format!("{}/{}", env::var("HOME").ok()?, relative));
            }
        }
    }
    if let Some(reference) = value.strip_prefix('$') {
        let key = reference
            .strip_prefix('{')
            .and_then(|s| s.strip_suffix('}'))
            .unwrap_or(reference);
        if !key
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        {
            return None;
        }
        return env::var(key).ok().filter(|v| !v.is_empty());
    }
    if value.contains(['$', ';']) || value.is_empty() {
        return None;
    }
    Some(value.to_owned())
}

fn allowed(command: &str, name: &str) -> bool {
    if matches!(
        name,
        "HTTP_PROXY"
            | "HTTPS_PROXY"
            | "ALL_PROXY"
            | "NO_PROXY"
            | "http_proxy"
            | "https_proxy"
            | "all_proxy"
            | "no_proxy"
    ) {
        return true;
    }
    let gateway = PROXI.contains(&name) || name == "PROXI_KEY";
    let multi_provider = OPENAI.contains(&name)
        || ANTHROPIC.contains(&name)
        || GOOGLE.contains(&name)
        || OPENROUTER.contains(&name)
        || gateway;
    match command {
        "claude" => ANTHROPIC.contains(&name) || name == "CLAUDE_CODE_OAUTH_TOKEN",
        "agy" => GOOGLE.contains(&name),
        "codex" => OPENAI.contains(&name) || gateway,
        "pi" => multi_provider,
        "opencode" => {
            multi_provider
                || OPENCODE.contains(&name)
                || matches!(
                    name,
                    "OPENCODE_CONFIG" | "OPENCODE_CONFIG_DIR" | "OPENCODE_CONFIG_CONTENT"
                )
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn function(name: &str, body: &str) -> Option<Variables> {
        parse(
            &format!("noise\0lazyagents:function\0{name} () {{\n{body}\n}}\0"),
            name,
        )
    }

    #[test]
    fn rejects_commands_and_private_runtime_overrides_as_a_unit() {
        for extra in [
            "PATH=/tmp",
            "HOME=/tmp",
            "NODE_OPTIONS=--inspect",
            "PI_CODING_AGENT_DIR=/tmp",
            "PROXI_API_KEY=$(touch /tmp/should-never-run)",
            "PROXI_API_KEY=`id`",
            "PROXI_API_KEY=",
            "PROXI_URL=http://elsewhere",
            "cd /tmp &&",
            "--flag",
        ] {
            assert!(function(
                "pi",
                &format!(r#"PROXI_URL=http://local {extra} command pi "$@""#)
            )
            .is_none());
        }
        for body in [
            r#"PROXI_URL=http://local command pi --flag "$@""#,
            r#"PROXI_URL=http://local command codex "$@""#,
            r#"PROXI_URL=http://local command pi"#,
            r#"OPENCODE_CONFIG=/tmp/test command pi "$@""#,
        ] {
            assert!(function("pi", body).is_none());
        }
    }

    #[test]
    fn reads_export_and_assignment_forms_without_evaluating_them() {
        let vars = function(
            "pi",
            r#"export PROXI_URL=http://localhost:8080;
            PROXI_API_KEY=example== command pi "$@""#,
        )
        .unwrap();
        assert_eq!(vars["PROXI_URL"], "http://localhost:8080");
        assert_eq!(vars["PROXI_API_KEY"], "example==");
        assert!(parse(
            "\0lazyagents:alias\0pi='PROXI_URL=http://localhost pi --flag'\0",
            "pi"
        )
        .is_none());
        let vars = function(
            "opencode",
            r#"OPENCODE_CONFIG_CONTENT='{"model": "proxy/a"}' command opencode "$@""#,
        )
        .unwrap();
        assert_eq!(vars["OPENCODE_CONFIG_CONTENT"], r#"{"model": "proxy/a"}"#);
    }
}
