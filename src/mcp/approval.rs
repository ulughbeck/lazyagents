//! Some adapters execute MCP calls without an ACP permission request. For
//! those adapters only, bring sensitive calls back to the active chat's UI.
//! Each connection authorizes one operation. Nothing listens on the network.
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::time::{timeout, Duration};

const MAX_REQUEST: usize = 128 * 1024;

pub struct Approvals {
    folder: tempfile::TempDir,
}

#[derive(Serialize, Deserialize)]
pub struct Call {
    pub name: String,
    pub args: serde_json::Value,
}

impl Approvals {
    pub fn new() -> Result<Self> {
        // Unix socket paths are limited to 104 bytes on macOS.
        let folder = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in("/tmp")?;
        Ok(Self { folder })
    }

    pub fn path(&self) -> std::path::PathBuf {
        self.folder.path().join("ask")
    }

    // A listening socket queues connections even while no task is accepting.
    // Give each foreground prompt its own queue, including on interruption.
    pub fn listen(&self) -> Result<Listener> {
        let path = self.path();
        Ok(Listener {
            listener: UnixListener::bind(&path)?,
            path,
        })
    }
}

pub struct Listener {
    listener: UnixListener,
    path: std::path::PathBuf,
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

impl Listener {
    pub async fn accept(source: Option<&Self>) -> std::io::Result<UnixStream> {
        match source {
            Some(source) => Ok(source.listener.accept().await?.0),
            None => std::future::pending().await,
        }
    }
}

pub async fn receive(stream: &mut UnixStream) -> Result<Call> {
    let mut bytes = Vec::new();
    timeout(
        Duration::from_secs(2),
        (&mut *stream)
            .take(MAX_REQUEST as u64 + 1)
            .read_to_end(&mut bytes),
    )
    .await??;
    ensure!(bytes.len() <= MAX_REQUEST, "Approval request too large");
    let call: Call = serde_json::from_slice(&bytes)?;
    ensure!(
        matches!(
            call.name.as_str(),
            "memory_add"
                | "memory_edit"
                | "skill_create"
                | "skill_edit"
                | "session_search"
                | "session_read"
        ),
        "Unknown tool"
    );
    Ok(call)
}

pub async fn check(socket: Option<&Path>, name: &str, args: &impl Serialize) -> Result<(), String> {
    let Some(socket) = socket else { return Ok(()) };
    let request = serde_json::to_vec(&serde_json::json!({"name":name, "args":args}))
        .map_err(|e| e.to_string())?;
    if request.len() > MAX_REQUEST {
        return Err("Approval request too large.".into());
    }
    let approval = async {
        let mut stream = UnixStream::connect(socket).await?;
        stream.write_all(&request).await?;
        stream.shutdown().await?;
        stream.read_u8().await
    };
    match approval.await {
        Ok(1) => Ok(()),
        _ => Err(
            "Permission denied or unavailable. Do not retry or use another tool to bypass it."
                .into(),
        ),
    }
}
