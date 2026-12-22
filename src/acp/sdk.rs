//! The official SDK owns the JSON-RPC envelopes and the versioned request types.
//! Keep the subprocess in Tokio so cancellation also cleans up its process group.
use agent_client_protocol::{
    v1::schema as v1, v2::schema as v2, JsonRpcMessage, RawJsonRpcMessage,
};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

pub(super) fn request(
    id: u64,
    method: &str,
    params: Value,
    preview: bool,
) -> Result<RawJsonRpcMessage> {
    // Use the SDK codecs for every standard request. Extensions keep their own
    // wire shape. Responses from older agents can omit optional setup fields.
    macro_rules! encode {
        ($schema:ident, $ty:ident) => {{
            let message = serde_json::from_value::<$schema::$ty>(params)?.to_untyped_message()?;
            (message.method, message.params)
        }};
    }
    macro_rules! versioned {
        ($ty:ident) => {
            if preview {
                encode!(v2, $ty)
            } else {
                encode!(v1, $ty)
            }
        };
    }
    let (method, params) = match method {
        "initialize" => versioned!(InitializeRequest),
        "session/new" => versioned!(NewSessionRequest),
        "session/resume" => versioned!(ResumeSessionRequest),
        "session/load" => encode!(v1, LoadSessionRequest),
        "session/options" => versioned!(SessionOptionsRequest),
        "session/set_config_option" => versioned!(SetSessionConfigOptionRequest),
        "session/prompt" => versioned!(PromptRequest),
        "session/close" => versioned!(CloseSessionRequest),
        _ => (method.to_owned(), params),
    };
    Ok(RawJsonRpcMessage::request(
        method,
        params,
        i64::try_from(id)?,
    )?)
}

pub(super) fn cancel(session: &str, preview: bool) -> Result<RawJsonRpcMessage> {
    let message = if preview {
        v2::CancelSessionNotification::new(session.to_owned()).to_untyped_message()?
    } else {
        v1::CancelNotification::new(session.to_owned()).to_untyped_message()?
    };
    Ok(RawJsonRpcMessage::notification(
        message.method,
        message.params,
    )?)
}

pub(super) fn initialize(preview: bool, interactive: bool) -> Value {
    let info = json!({"name":"lazyagents","version":env!("CARGO_PKG_VERSION")});
    let mut capabilities = if preview {
        json!({})
    } else {
        json!({"session":{"configOptions":{"boolean":{}},"notices":{},"compaction":{}}})
    };
    if interactive {
        capabilities["elicitation"] = json!({"form":{}});
    }
    if preview {
        json!({"protocolVersion":2,"info":info,"capabilities":capabilities})
    } else {
        json!({"protocolVersion":1,"clientInfo":info,"clientCapabilities":capabilities})
    }
}

pub(super) fn prepare_servers(servers: &mut [Value], capabilities: &Value) -> Result<()> {
    let mut names = std::collections::HashSet::new();
    for server in servers {
        if !names.insert(server["name"].clone()) {
            bail!("duplicate MCP server name {}", server["name"]);
        }
        if server.get("command").is_some() {
            let name = server["command"].as_str().context("invalid MCP command")?;
            let path = crate::runtime::find_command(name)
                .with_context(|| format!("cannot locate MCP command {name:?}"))?;
            server["type"] = "stdio".into();
            server["command"] = json!(std::path::absolute(path)?);
        }
        let kind = server["type"].as_str().context("missing MCP transport")?;
        if !capabilities["session"]["mcp"][kind].is_object() {
            bail!("the ACP v2 agent does not support {kind} MCP servers");
        }
    }
    Ok(())
}
