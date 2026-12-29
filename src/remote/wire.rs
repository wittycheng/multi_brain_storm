use super::{Endpoint, Spec};
use crate::app::{ActiveTurn, AutoDiscussion, DispatchMode};
use crate::model::{PermissionMode, ProviderKind, Room, StreamEvent};
use crate::provider::TurnRequest;
use crate::store::RoomStore;
use anyhow::{bail, ensure, Context, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::collections::HashMap;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::PathBuf;
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, Lines};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};

pub const PROTOCOL: u32 = 1;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Host {
    pub name: String,
    pub cwd: String,
    pub agents: Vec<ProviderKind>,
    pub max_perm: PermissionMode,
}

#[derive(Serialize, Deserialize)]
pub enum Request {
    List,
    Workers,
    Open {
        id: Option<String>,
        new: Option<Spec>,
    },
    Send {
        id: String,
        line: String,
    },
    Register(Host),
    Pong,
    Event {
        job: String,
        event: StreamEvent,
    },
}

#[derive(Serialize, Deserialize)]
pub enum Reply {
    Hello(u32),
    Ping,
    Rooms(Vec<Summary>),
    Workers(Vec<Host>),
    View(Box<Frame>),
    Ack(String),
    Error(String),
    Run { job: String, turn: TurnRequest },
    Cancel { job: String },
}

#[derive(Serialize, Deserialize)]
pub struct Summary {
    pub id: String,
    pub title: String,
    pub members: Vec<String>,
    pub messages: usize,
    pub status: String,
    pub updated: chrono::DateTime<chrono::Utc>,
}

/// First frame replaces local state. Subsequent frames carry only appended
/// history, plus live text suffixes and small current control state.
#[derive(Serialize, Deserialize)]
pub struct Frame {
    pub reset: bool,
    pub room: Room,
    pub active: HashMap<String, ActiveTurn>,
    pub prefixes: HashMap<String, usize>,
    pub notes: Vec<(usize, String)>,
    pub discussion: Option<AutoDiscussion>,
    pub mode: DispatchMode,
    pub notice: Option<String>,
}

pub fn directory() -> Result<PathBuf> {
    let dir = RoomStore::home()?.join("server");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    let meta = dir.symlink_metadata()?;
    ensure!(
        meta.is_dir()
            && meta.uid() == rustix::process::geteuid().as_raw()
            && meta.permissions().mode() & 0o077 == 0,
        "{} must be a private directory owned by you (mode 0700)",
        dir.display()
    );
    Ok(dir)
}

pub fn socket() -> Result<PathBuf> {
    Ok(directory()?.join("mbs.sock"))
}

/// SSH runs this small relay, never the server itself. An EOF on either side
/// ends the bridge without waiting for a blocked terminal read.
pub fn bridge() -> Result<()> {
    use std::os::unix::net::UnixStream;
    let mut stream =
        UnixStream::connect(socket()?).context("start mbs server on this host first")?;
    let mut to_server = stream.try_clone()?;
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut std::io::stdin().lock(), &mut to_server);
        let _ = to_server.shutdown(std::net::Shutdown::Write);
    });
    std::io::copy(&mut stream, &mut std::io::stdout().lock())?;
    Ok(())
}

pub struct Wire {
    input: Lines<BufReader<Box<dyn AsyncRead + Send + Unpin>>>,
    output: Box<dyn AsyncWrite + Send + Unpin>,
    _ssh: Option<Child>,
}

impl Wire {
    pub fn local(s: UnixStream) -> Self {
        let (r, w) = s.into_split();
        Self {
            input: BufReader::new(Box::new(r) as Box<dyn AsyncRead + Send + Unpin>).lines(),
            output: Box::new(w),
            _ssh: None,
        }
    }

    pub async fn connect(ep: &Endpoint) -> Result<Self> {
        Self::dial(ep, false).await
    }

    pub async fn dial(ep: &Endpoint, quiet: bool) -> Result<Self> {
        let mut wire = if let Some(host) = &ep.host {
            ensure!(
                !host.is_empty()
                    && !host.starts_with('-')
                    && !host.chars().any(|c| c.is_whitespace() || c.is_control()),
                "invalid SSH destination"
            );
            let cmd = match &ep.remote_bin {
                Some(path) => {
                    let safe = !path.is_empty() && !path.starts_with('-') && path.bytes()
                        .all(|b|b.is_ascii_alphanumeric() || b"/._-".contains(&b));
                    ensure!(safe, "use an absolute or home-relative executable path without shell characters");
                    format!("exec {path} bridge")
                }
                None => r#"if command -v mbs >/dev/null; then exec mbs bridge; else exec "$HOME/.local/bin/mbs" bridge; fi"#.into(),
            };
            let mut ssh = Command::new("ssh");
            ssh.args([
                "-T",
                "-x",
                "-a",
                "-o",
                "LogLevel=ERROR",
                "-o",
                "BatchMode=yes",
                "-o",
                "ClearAllForwardings=yes",
                "-o",
                "ConnectTimeout=10",
                "-o",
                "ServerAliveInterval=10",
                "-o",
                "ServerAliveCountMax=3",
                "--",
                host,
                &cmd,
            ])
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
            if quiet {
                // An SSH error printed into the alternate screen corrupts the TUI.
                ssh.stderr(Stdio::null());
            }
            let mut child = ssh.spawn().context("could not start ssh")?;
            let r = child.stdout.take().unwrap();
            let w = child.stdin.take().unwrap();
            Self {
                input: BufReader::new(Box::new(r) as Box<dyn AsyncRead + Send + Unpin>).lines(),
                output: Box::new(w),
                _ssh: Some(child),
            }
        } else {
            ensure!(ep.remote_bin.is_none(), "--remote-bin requires an SSH host");
            Self::local(
                UnixStream::connect(socket()?)
                    .await
                    .context("cannot reach local server; run mbs server first")?,
            )
        };
        let hello = tokio::time::timeout(std::time::Duration::from_secs(15), wire.recv::<Reply>())
            .await
            .context("server handshake timed out")?
            .context("no mbs greeting; check SSH access, remote binary and running server")?;
        ensure!(
            matches!(hello, Reply::Hello(PROTOCOL)),
            "incompatible mbs protocol; update both binaries"
        );
        Ok(wire)
    }

    pub async fn send(&mut self, msg: &impl Serialize) -> Result<()> {
        let mut data = serde_json::to_vec(msg)?;
        data.push(b'\n');
        // A stalled SSH channel must not hold a worker registration forever.
        // The caller drops the link on timeout, including partially written frames.
        tokio::time::timeout(std::time::Duration::from_secs(45), async {
            self.output.write_all(&data).await?;
            self.output.flush().await
        })
        .await
        .context("mbs write timed out")??;
        Ok(())
    }

    // next_line is cancellation safe across select! branches.
    pub async fn recv<T: DeserializeOwned>(&mut self) -> Result<T> {
        let Some(line) = self.input.next_line().await? else {
            bail!("connection closed")
        };
        serde_json::from_str(&line).context("invalid mbs protocol message")
    }
}
