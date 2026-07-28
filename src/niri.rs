use std::env;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use niri_ipc::{Action, Event, Reply, Request, Response};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

pub struct Client {
    stream: BufReader<UnixStream>,
}

impl Client {
    pub async fn connect() -> Result<Self> {
        let path = socket_path()?;
        let stream = UnixStream::connect(&path)
            .await
            .with_context(|| format!("could not connect to niri at {}", path.display()))?;
        Ok(Self {
            stream: BufReader::new(stream),
        })
    }

    pub async fn request(&mut self, request: Request) -> Result<Response> {
        let mut payload = serde_json::to_vec(&request)?;
        payload.push(b'\n');
        self.stream.get_mut().write_all(&payload).await?;
        self.stream.get_mut().flush().await?;

        let mut line = String::new();
        let count = self.stream.read_line(&mut line).await?;
        if count == 0 {
            bail!("niri closed the IPC connection without replying");
        }
        let reply: Reply = serde_json::from_str(&line).context("invalid IPC reply from niri")?;
        reply.map_err(|error| anyhow::anyhow!("niri rejected the request: {error}"))
    }

    pub async fn action(&mut self, action: Action) -> Result<()> {
        match self.request(Request::Action(action)).await? {
            Response::Handled => Ok(()),
            response => bail!("unexpected reply from niri: {response:?}"),
        }
    }
}

pub struct EventStream {
    lines: Lines<BufReader<OwnedReadHalf>>,
    _writer: OwnedWriteHalf,
}

impl EventStream {
    pub async fn connect() -> Result<Self> {
        let path = socket_path()?;
        let stream = UnixStream::connect(&path)
            .await
            .with_context(|| format!("could not connect to niri at {}", path.display()))?;
        let (reader, mut writer) = stream.into_split();
        let mut reader = BufReader::new(reader);

        let mut payload = serde_json::to_vec(&Request::EventStream)?;
        payload.push(b'\n');
        writer.write_all(&payload).await?;
        writer.flush().await?;

        let mut line = String::new();
        if reader.read_line(&mut line).await? == 0 {
            bail!("niri closed the IPC connection before starting the event stream");
        }
        let reply: Reply =
            serde_json::from_str(&line).context("invalid initial event-stream reply")?;
        match reply {
            Ok(Response::Handled) => {}
            Ok(response) => bail!("unexpected event-stream reply: {response:?}"),
            Err(error) => bail!("niri rejected the event stream: {error}"),
        }

        Ok(Self {
            lines: reader.lines(),
            _writer: writer,
        })
    }

    pub async fn next(&mut self) -> Result<Option<Event>> {
        let Some(line) = self.lines.next_line().await? else {
            return Ok(None);
        };
        Ok(Some(
            serde_json::from_str(&line).context("received an invalid JSON event from niri")?,
        ))
    }
}

fn socket_path() -> Result<PathBuf> {
    let value = env::var_os(niri_ipc::socket::SOCKET_PATH_ENV)
        .context("NIRI_SOCKET is not set; run this command inside the niri session")?;
    Ok(PathBuf::from(value))
}
