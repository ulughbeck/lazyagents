mod capabilities;
mod config;
mod elicitation;
mod error;
mod events;
mod preview;
mod requests;
mod sdk;
#[cfg(test)]
mod tests;
mod transport;
mod turn;
mod usage;
pub use turn::{is_cancelled, Stopped, TurnOutcome};

use std::collections::VecDeque;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::task::JoinHandle;
use tokio::time::{timeout, timeout_at, Duration, Instant};

use crate::harness::Harness;
use crate::runtime::Launch;
use capabilities::Capabilities;
pub use config::{ConfigKind, ConfigOption, ConfigValue};
pub use elicitation::{Choice, Elicitation, ElicitationAnswer, ElicitationOutcome, Field, Input};
pub use error::{friendly_error, MissingSession, PromptTimeout, ProtocolError};
pub use events::{
    CompactionEnd, Handler, Notice, PermissionRequest, Severity, StreamEvent, ToolStatus,
};
use events::{Compactions, Updates};
pub use requests::PermissionOption;
use transport::capture_stderr;
pub use usage::{ContextUsage, Usage};

const CONTROL_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const CANCEL_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

pub struct Client {
    pub(crate) instruction_hash: Option<String>,
    cwd: std::path::PathBuf,
    harness: &'static dyn Harness,
    adapter_version: Option<String>,
    adapter_lease: Option<std::fs::File>,
    usage: Option<Usage>,
    title: Option<String>,
    context_usage: Option<ContextUsage>,
    capabilities: Capabilities,
    permissions: Option<crate::permissions::Store>,
    approvals: Option<crate::mcp::approval::Approvals>,
    /// Forms and links were advertised in `initialize`.
    elicitation: bool,
    child: Child,
    input: ChildStdin,
    output: Lines<BufReader<ChildStdout>>,
    next_id: u64,
    pending_prompt: Option<u64>,
    turn: turn::Foreground,
    preview: preview::Preview,
    session_id: String,
    config_options: Vec<ConfigOption>,
    compactions: Compactions,
    /// Notices that arrived during control requests.
    notices: Vec<Notice>,
    closed: bool,
    diagnostics: Arc<Mutex<VecDeque<String>>>,
    stderr_task: JoinHandle<()>,
}

impl Client {
    pub async fn start(
        launch: Launch,
        cwd: &Path,
        mcp_servers: Vec<Value>,
        resume_session_id: Option<&str>,
    ) -> Result<Self> {
        Self::start_configured(launch, cwd, mcp_servers, resume_session_id, None).await
    }

    async fn spawn(launch: &Launch, cwd: &Path) -> Result<Self> {
        let mut command = Command::new(&launch.program);
        command
            .args(&launch.options.args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command.process_group(0);
        for name in launch.options.remove_env {
            command.env_remove(name);
        }
        for (name, value) in &launch.options.env {
            command.env(name, value);
        }
        let mut child = command.spawn().with_context(|| {
            format!(
                "could not start ACP runtime at {}",
                launch.program.display()
            )
        })?;
        let input = child.stdin.take().context("ACP adapter has no stdin")?;
        let output =
            BufReader::new(child.stdout.take().context("ACP adapter has no stdout")?).lines();
        let stderr = child.stderr.take().context("ACP adapter has no stderr")?;
        let diagnostics = Arc::new(Mutex::new(VecDeque::new()));
        let stderr_task = capture_stderr(stderr, Arc::clone(&diagnostics));
        Ok(Self {
            cwd: cwd.to_owned(),
            harness: launch.harness,
            instruction_hash: None,
            adapter_version: launch.adapter_version.clone(),
            adapter_lease: None,
            usage: None,
            title: None,
            context_usage: None,
            capabilities: Capabilities::default(),
            permissions: None,
            approvals: None,
            elicitation: launch.elicitation,
            child,
            input,
            output,
            next_id: 1,
            pending_prompt: None,
            turn: Default::default(),
            preview: Default::default(),
            session_id: String::new(),
            config_options: Vec::new(),
            compactions: Compactions::default(),
            notices: Vec::new(),
            closed: false,
            diagnostics,
            stderr_task,
        })
    }

    pub async fn start_configured(
        mut launch: Launch,
        cwd: &Path,
        mut mcp_servers: Vec<Value>,
        resume_session_id: Option<&str>,
        defaults: Option<&crate::config::AgentConfig>,
    ) -> Result<Self> {
        // Register built-ins before a harness prepares its native MCP config.
        let approvals = defaults.and_then(|_| {
            crate::mcp::add_builtin(
                &mut mcp_servers,
                cwd,
                launch.harness.needs_builtin_approval(),
            )
            .unwrap_or_else(|error| {
                eprintln!("Lazyagents tools unavailable ({error}).");
                None
            })
        });
        launch
            .harness
            .prepare_session(&mut launch.options, &mut mcp_servers, resume_session_id)?;
        let mut client = Self::spawn(&launch, cwd).await?;
        let preview = match std::env::var("LAZYAGENTS_ACP_VERSION").as_deref() {
            Ok("1") => false,
            Ok("2") => true,
            _ => launch.prefer_preview(),
        };
        client.capabilities.preview = preview;
        let init = client
            .request("initialize", sdk::initialize(preview, launch.elicitation))
            .await;
        if preview && init.as_ref().is_ok_and(|v| v["protocolVersion"] == 2) {
            let result = init?;
            client.capabilities = Capabilities::preview(&result)?;
            if !result["capabilities"]["session"]["mcp"]["stdio"].is_object()
                && mcp_servers
                    .last()
                    .is_some_and(|s| s["name"] == "lazyagents")
            {
                mcp_servers.pop();
                eprintln!("Lazyagents tools unavailable. This adapter lacks stdio MCP support.");
            }
            sdk::prepare_servers(&mut mcp_servers, &result["capabilities"])?;
        } else {
            let result = if preview {
                // A v1 peer cannot read v2's capability fields. Negotiate again
                // on a clean connection before creating any session.
                client.close().await;
                client = Self::spawn(&launch, cwd).await?;
                client
                    .request("initialize", sdk::initialize(false, launch.elicitation))
                    .await
            } else {
                init
            }
            .context("ACP initialization failed")?;
            client.capabilities = Capabilities::parse(&result)?;
        }

        client.adapter_lease = launch.adapter_lease.take();
        client.approvals = approvals;
        let mut session_params = json!({"cwd": cwd, "mcpServers": mcp_servers});
        if let Some(meta) = &launch.options.session_meta {
            session_params["_meta"] = meta.clone();
        }
        if let Some(text) = &launch.options.system_prompt {
            // Never start a session without the agent instructions.
            if !client.capabilities.system_prompt() {
                bail!(
                    "the {} ACP adapter cannot receive the agent instructions; run `lazyagents repair` to update it",
                    launch.harness.display_name()
                );
            }
            session_params["systemPrompt"] =
                json!({"mode": "append", "content": [{"type": "text", "text": text}]});
        }
        if client.capabilities.options
            && resume_session_id.is_none()
            && defaults.is_some_and(|c| {
                c.model.is_some() || c.thinking.is_some() || !c.model_config.is_empty()
            })
        {
            let mut params = json!({"cwd":cwd});
            if let Some(meta) = session_params.get("_meta") {
                params["_meta"] = meta.clone();
            }
            match client.request("session/options", params).await {
                Ok(result) => {
                    if let (Some(options), Some(defaults)) =
                        (result["configOptions"].as_array(), defaults)
                    {
                        client.set_config_options(options);
                        let settings = client.initial_settings(defaults);
                        if !settings.is_empty() {
                            session_params["configOptions"] = settings.into();
                        }
                        client.config_options.clear();
                    }
                }
                Err(error) if error.is::<ProtocolError>() => {
                    eprintln!("warning: session options unavailable: {error}")
                }
                Err(error) => return Err(error),
            }
        }
        let response = if let Some(session_id) = resume_session_id {
            session_params["sessionId"] = Value::String(session_id.to_owned());
            let method = client
                .capabilities
                .continuation_method()
                .context(MissingSession)?;
            let response = match client.request(method, session_params.clone()).await
            {
                Ok(response) => response,
                Err(resume_error)
                    if method == "session/resume" && client.capabilities.load_session() =>
                {
                    client
                        .request("session/load", session_params)
                        .await
                        .map_err(error::resume_error)
                        .with_context(|| {
                            format!(
                                "could not resume ACP session {session_id:?}; session/resume failed: {resume_error:#}"
                            )
                        })?
                }
                Err(error) => {
                    return Err(error::resume_error(error))
                        .with_context(|| format!("could not resume ACP session {session_id:?}"));
                }
            };
            client.session_id = session_id.to_owned();
            response
        } else {
            let response = client
                .request("session/new", session_params)
                .await
                .map_err(|error| client.session_error(error))?;
            client.session_id = response
                .get("sessionId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .context("ACP session response has no sessionId")?
                .to_owned();
            response
        };
        if client.capabilities.preview {
            client.config_options.clear();
        }
        if let Some(options) = response.get("configOptions").and_then(Value::as_array) {
            client.set_config_options(options);
        }
        launch.harness.verify_startup(&launch.options)?;
        if defaults.is_some() {
            client.permissions = Some(crate::permissions::Store::new(cwd, launch.harness));
        }
        Ok(client)
    }

    pub fn adapter(&self) -> Option<(&'static str, &str)> {
        Some((
            self.harness.adapter()?.package,
            self.adapter_version.as_deref()?,
        ))
    }

    pub fn version(&self) -> u8 {
        if self.capabilities.preview {
            2
        } else {
            1
        }
    }

    pub fn attachments(&self) -> (bool, bool) {
        (self.capabilities.image, self.capabilities.embedded)
    }

    pub fn take_title(&mut self) -> Option<String> {
        self.title.take()
    }

    pub fn prompt_accepted(&self) -> bool {
        self.turn.acknowledged
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn usage(&self) -> Option<&Usage> {
        self.usage.as_ref()
    }

    pub fn context_usage(&self) -> Option<&ContextUsage> {
        self.context_usage.as_ref()
    }

    /// Stops an interrupted prompt and drains its response before another turn can start.
    pub async fn cancel_prompt(&mut self, handler: impl Handler) -> Result<TurnOutcome> {
        let response = self
            .cancel_pending_prompt(&mut Updates::new(handler))
            .await?;
        if response["stopReason"] == "cancelled"
            || (self.capabilities.preview && response["stopReason"].is_null())
        {
            return Ok(TurnOutcome::Cancelled);
        }
        turn::check_stop(&response)?;
        Ok(TurnOutcome::Finished)
    }

    async fn cancel_pending_prompt<H: Handler>(
        &mut self,
        updates: &mut Updates<H>,
    ) -> Result<Value> {
        if self.turn.acknowledged && !self.capabilities.preview {
            if let Some(completed) = self.turn.idle.take() {
                self.pending_prompt = None;
                return Ok(completed);
            }
        }
        let id = self
            .pending_prompt
            .context("the prompt was interrupted before it was sent; restart chat")?;
        let deadline = Instant::now() + CANCEL_DRAIN_TIMEOUT;
        timeout_at(deadline, async {
            self.write(&sdk::cancel(&self.session_id, self.capabilities.preview)?)
                .await?;
            self.drain_cancelled(id, updates).await
        })
        .await
        .context("the agent did not stop within five seconds; restart chat")?
    }

    pub async fn close(&mut self) {
        if self.closed {
            return;
        }
        let session_id = self.session_id.clone();
        if !session_id.is_empty() && self.capabilities.close_session() {
            let _ = timeout(
                Duration::from_secs(2),
                self.request("session/close", json!({"sessionId": session_id})),
            )
            .await;
        }
        let _ = self.input.shutdown().await;
        self.terminate_process_group(libc::SIGTERM);
        if timeout(Duration::from_secs(2), self.child.wait())
            .await
            .is_err()
        {
            self.terminate_process_group(libc::SIGKILL);
            let _ = self.child.wait().await;
        }
        self.adapter_lease.take();
        self.closed = true;
        self.stderr_task.abort();
    }

    /// Notices that arrived while no turn was active, oldest first.
    pub fn take_notices(&mut self) -> Vec<Notice> {
        std::mem::take(&mut self.notices)
    }

    pub fn diagnostics(&self) -> Vec<String> {
        self.diagnostics
            .lock()
            .map(|lines| lines.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Sends a prompt and returns the complete assistant answer.
    pub async fn prompt(&mut self, text: &str, handler: impl Handler) -> Result<String> {
        self.prompt_with_timeout(text, handler, None).await
    }

    pub async fn prompt_with_timeout(
        &mut self,
        text: &str,
        handler: impl Handler,
        inactivity_timeout: Option<Duration>,
    ) -> Result<String> {
        self.prompt_blocks(
            vec![json!({"type":"text","text":text})],
            handler,
            inactivity_timeout,
        )
        .await
    }

    pub async fn prompt_blocks(
        &mut self,
        blocks: Vec<Value>,
        handler: impl Handler,
        inactivity_timeout: Option<Duration>,
    ) -> Result<String> {
        let mut updates = Updates::new(handler);
        let mut params = json!({"sessionId":self.session_id});
        params["prompt"] = Value::Array(blocks);
        self.turn = turn::Foreground::new(self.harness.monitor(&self.cwd, &self.session_id));
        let approvals = self.approvals.as_ref().map(|a| a.listen()).transpose()?;
        let id = self.send_request("session/prompt", params).await?;
        self.pending_prompt = Some(id);
        self.preview.messages.clear();
        let response = self
            .run_prompt(id, &mut updates, inactivity_timeout, approvals)
            .await?;
        let answer = updates.finish()?;
        // ACP v2 permits an idle transition without a stop reason.
        if !self.capabilities.preview || !response["stopReason"].is_null() {
            turn::check_stop(&response)?;
        }
        if let Some(message) = self.turn.provider_error.take() {
            return Err(Stopped::Failed(message).into());
        }
        Ok(answer)
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.stderr_task.abort();
        if !self.closed {
            self.terminate_process_group(libc::SIGKILL);
            let _ = self.child.start_kill();
        }
    }
}
