//! Shared sign-in flow for harnesses that provide a login status command.
use super::{find_command, Harness};
use crate::prompts::confirm;
use anyhow::{bail, Context, Result};
use std::process::Stdio;
use tokio::process::Command;

#[derive(Clone, Copy)]
pub struct Authentication {
    pub status_args: &'static [&'static str],
    pub login_args: &'static [&'static str],
    /// True when the shell or the owner's harness configuration already gives
    /// credentials or a custom provider, so setup does not ask to sign in.
    pub has_provider_credentials: fn() -> bool,
}

pub(crate) async fn ensure_authentication(harness: &dyn Harness) -> Result<()> {
    let Some(authentication) = harness.authentication() else {
        return Ok(());
    };
    if (authentication.has_provider_credentials)() {
        return Ok(());
    }
    let executable = find_command(harness.runtime_command())
        .with_context(|| format!("{} is no longer available", harness.display_name()))?;
    let authenticated = Command::new(&executable)
        .args(authentication.status_args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .map(|status| status.success())
        .unwrap_or(false);
    if authenticated {
        return Ok(());
    }

    if !confirm(
        &format!("{} is not signed in. Sign in now", harness.display_name()),
        true,
    )? {
        bail!("{} authentication is required", harness.display_name());
    }
    let status = Command::new(executable)
        .args(authentication.login_args)
        .status()
        .await
        .with_context(|| format!("could not start {} login", harness.display_name()))?;
    if !status.success() {
        bail!("{} login did not complete", harness.display_name());
    }
    Ok(())
}
