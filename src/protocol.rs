use std::env;
use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

use crate::config::Side;

#[derive(Debug, Clone, Copy, Deserialize, Serialize, ValueEnum, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StateChange {
    Toggle,
    On,
    Off,
}

impl StateChange {
    pub fn apply(self, current: bool) -> bool {
        match self {
            Self::Toggle => !current,
            Self::On => true,
            Self::Off => false,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub enum ControlCommand {
    Toggle {
        panel: String,
        output: Option<String>,
        width: Option<f64>,
        height: Option<f64>,
        margin: Option<u32>,
        side: Option<Side>,
        close_animation_ms: Option<u64>,
    },
    Show {
        panel: String,
        output: Option<String>,
        width: Option<f64>,
        height: Option<f64>,
        margin: Option<u32>,
        side: Option<Side>,
        close_animation_ms: Option<u64>,
    },
    Hide {
        output: Option<String>,
    },
    Close {
        panel: String,
    },
    Pin {
        panel: Option<String>,
        output: Option<String>,
        change: StateChange,
    },
    Dock {
        panel: Option<String>,
        output: Option<String>,
        change: StateChange,
    },
    DockWidth {
        panel: String,
        width: f64,
    },
    Expand {
        panel: Option<String>,
        output: Option<String>,
        change: StateChange,
    },
    MaximizeColumn,
    Status {
        output: Option<String>,
    },
    Reload,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ControlReply {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl ControlReply {
    pub fn ok(message: impl Into<String>) -> Self {
        Self {
            ok: true,
            message: Some(message.into()),
            data: None,
        }
    }

    pub fn data(value: Value) -> Self {
        Self {
            ok: true,
            message: None,
            data: Some(value),
        }
    }

    pub fn error(error: impl Into<String>) -> Self {
        Self {
            ok: false,
            message: Some(error.into()),
            data: None,
        }
    }
}

pub fn socket_path() -> Result<PathBuf> {
    let runtime_dir = env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?;
    Ok(PathBuf::from(runtime_dir).join("niri-side-panel.sock"))
}

pub async fn send(command: ControlCommand) -> Result<ControlReply> {
    let path = socket_path()?;
    let mut stream = UnixStream::connect(&path)
        .await
        .with_context(|| format!("could not connect to {}", path.display()))?;
    let mut payload = serde_json::to_vec(&command)?;
    payload.push(b'\n');
    stream.write_all(&payload).await?;

    let mut line = String::new();
    BufReader::new(stream)
        .read_line(&mut line)
        .await
        .context("the daemon closed the connection without replying")?;
    serde_json::from_str(&line).context("the daemon returned invalid JSON")
}
