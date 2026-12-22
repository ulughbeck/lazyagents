use std::fmt;

use super::Client;

#[derive(Debug)]
pub struct PromptTimeout {
    pub(super) connection_ready: bool,
}

impl PromptTimeout {
    pub fn connection_ready(&self) -> bool {
        self.connection_ready
    }
}

impl fmt::Display for PromptTimeout {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.connection_ready {
            formatter.write_str("agent exceeded the configured inactivity limit")
        } else {
            formatter.write_str("agent did not stop after cancellation; restart chat")
        }
    }
}

impl std::error::Error for PromptTimeout {}

#[derive(Debug)]
pub struct ProtocolError {
    pub(super) code: i64,
    pub(super) message: String,
    pub(super) unknown_session: bool,
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "ACP error {}: {}", self.code, self.message)
    }
}

impl std::error::Error for ProtocolError {}

impl Client {
    pub(super) fn session_error(&self, error: anyhow::Error) -> anyhow::Error {
        if let Some(hint) = error
            .downcast_ref::<ProtocolError>()
            .and_then(|e| self.harness.session_error_hint(e.code))
        {
            return error.context(hint);
        }
        error.context(
            "could not create an ACP session; check that the selected harness is signed in",
        )
    }

    pub fn friendly_error(&self, error: &anyhow::Error) -> String {
        friendly_error(self.harness.display_name(), error, &self.diagnostics())
    }
}

pub fn friendly_error(runtime_name: &str, error: &anyhow::Error, diagnostics: &[String]) -> String {
    if let Some(stop) = error.downcast_ref::<super::Stopped>() {
        return stop.to_string();
    }
    if super::is_cancelled(error) {
        return "Turn cancelled.".into();
    }
    let details = format!("{}\n{error:#}", diagnostics.join("\n"));
    let lowercase = details.to_ascii_lowercase();
    if lowercase.contains("usage limit") {
        if let Some(start) = lowercase.find("try again at") {
            let retry = details[start..]
                .split(['.', '\n'])
                .next()
                .unwrap_or("try again later")
                .trim();
            return format!("Usage limit reached. {}.", capitalize(retry));
        }
        return "Usage limit reached. Try again later.".to_owned();
    }
    if lowercase.contains("authentication")
        || lowercase.contains("not logged in")
        || lowercase.contains("no api key")
        || lowercase.contains("missing credential")
    {
        return format!("{runtime_name} authentication failed. Sign in and try again.");
    }
    format!("{runtime_name} could not complete the request. Try again.")
}

fn capitalize(text: &str) -> String {
    let mut characters = text.chars();
    match characters.next() {
        Some(first) => first.to_uppercase().collect::<String>() + characters.as_str(),
        None => String::new(),
    }
}

/// Only retry an explicitly missing session. A failed login, busy session or
/// lost transport should leave the original conversation and client intact.
#[derive(Debug)]
pub struct MissingSession;
impl fmt::Display for MissingSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the harness cannot resume this native session")
    }
}
impl std::error::Error for MissingSession {}

pub(super) fn resume_error(error: anyhow::Error) -> anyhow::Error {
    let Some(e) = error.downcast_ref::<ProtocolError>() else {
        return error;
    };
    let message = e.message.to_lowercase();
    if e.code == -32000
        || [
            "authentication",
            "credentials",
            "token expired",
            "in use",
            "busy",
            "unauthorized",
        ]
        .iter()
        .any(|s| message.contains(s))
    {
        return error;
    }
    let missing = ["session", "thread", "conversation", "rollout", "resume"]
        .iter()
        .any(|word| message.contains(word))
        && [
            "not found",
            "does not exist",
            "unknown session",
            "unknown thread",
            "no such",
            "missing session",
            "expired",
            "no session",
            "not supported",
            "unsupported",
            "no rollout",
            "could not find",
            "cannot find",
        ]
        .iter()
        .any(|phrase| message.contains(phrase));
    if matches!(e.code, -32601 | -32002) || e.unknown_session || missing {
        error.context(MissingSession)
    } else {
        error
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifies_provider_api_key_errors_as_authentication_errors() {
        let error = anyhow::anyhow!("No API key for openrouter");
        assert_eq!(
            friendly_error("Pi", &error, &[]),
            "Pi authentication failed. Sign in and try again."
        );
    }
    #[test]
    fn turns_usage_limit_errors_into_a_short_message() {
        let error = anyhow::anyhow!("ACP error -32603: Internal error");
        let system_error = "[SYSTEM_ERROR] Internal error\nYou've hit your usage limit. Upgrade or try again at 7:35 PM.";
        assert_eq!(
            friendly_error("Codex", &error, &[system_error.to_owned()]),
            "Usage limit reached. Try again at 7:35 PM."
        );
    }

    #[test]
    fn hides_unknown_acp_details() {
        let error = anyhow::anyhow!("ACP error -32603: Internal error");
        assert_eq!(
            friendly_error("Claude Code", &error, &["adapter details".into()]),
            "Claude Code could not complete the request. Try again."
        );
    }
}
