//! Only idle children are shared. A turn owns its child until a terminal event.
//! Setup may fall back to exec. Once writing a prompt starts, never replay it.
mod codex;
use super::{agy, execute_turn, TurnRequest};
use crate::model::{PermissionMode, ProviderKind, StreamEvent};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::{mpsc::UnboundedSender, oneshot},
    time::{timeout, Instant},
};

type Events = UnboundedSender<StreamEvent>;
type Key = (String, String);

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Runtime {
    room: String,
    idle_secs: u64,
}

#[derive(Default, Clone)]
pub struct Pool {
    idle_secs: u64,
    idle: Arc<Mutex<HashMap<Key, Idle>>>,
}

struct Idle {
    since: Instant,
    process: Process,
}

impl Pool {
    pub fn new(idle_secs: u64) -> Self {
        Self {
            idle_secs,
            ..Self::default()
        }
    }

    pub fn runtime(&self, room: &str) -> Option<Runtime> {
        (self.idle_secs > 0).then(|| Runtime {
            room: room.into(),
            idle_secs: self.idle_secs,
        })
    }

    fn park(&self, key: Key, process: Process, secs: u64) {
        let since = Instant::now();
        let mut idle = self.idle.lock().unwrap();
        // Bound the number of expensive idle CLIs independently of the room cache.
        if idle.len() >= 8 {
            let oldest = idle.iter().min_by_key(|(_, v)| v.since).unwrap().0.clone();
            idle.remove(&oldest);
        }
        idle.insert(key.clone(), Idle { since, process });
        let weak = Arc::downgrade(&self.idle);
        tokio::spawn(async move {
            tokio::time::sleep_until(since + Duration::from_secs(secs.min(3600))).await;
            if let Some(pool) = weak.upgrade() {
                let mut idle = pool.lock().unwrap();
                if idle.get(&key).is_some_and(|v| v.since == since) {
                    idle.remove(&key);
                }
            }
        });
    }

    pub async fn run(self, req: TurnRequest, tx: Events, mut cancel: oneshot::Receiver<()>) {
        let Some(runtime) = &req.runtime else {
            return execute_turn(req, tx, cancel).await;
        };
        let key = (runtime.room.clone(), req.alias.clone());
        let cached = self.idle.lock().unwrap().remove(&key);
        if req.permission != PermissionMode::ReadOnly
            || !matches!(req.provider, ProviderKind::Agy | ProviderKind::Codex)
        {
            drop(cached);
            return execute_turn(req, tx, cancel).await;
        }
        let mut out = Output::default();
        let mut process = match cached
            .map(|c| c.process)
            .filter(|p| p.compatible(&req))
            .and_then(|mut p| matches!(p.child.try_wait(), Ok(None)).then_some(p))
        {
            Some(p) => {
                eprintln!(
                    "mbs {} reuse pid={}",
                    req.provider,
                    p.child.id().unwrap_or_default()
                );
                p
            }
            None => {
                let setup = tokio::select! {
                    biased;
                    _ = &mut cancel => return out.finish(&req, &tx, Some("cancelled by user".into())),
                    r = timeout(Duration::from_secs(60), Process::start(&req)) => {
                        r.context("handshake timeout").and_then(|r| r)
                    }
                };
                match setup {
                    Ok(p) => {
                        eprintln!(
                            "mbs {} started pid={}",
                            req.provider,
                            p.child.id().unwrap_or_default()
                        );
                        p
                    }
                    Err(e) => {
                        eprintln!(
                            "mbs {} setup failed ({e}), using one-shot CLI",
                            req.provider
                        );
                        return execute_turn(req, tx, cancel).await;
                    }
                }
            }
        };
        let _ = tx.send(StreamEvent::SessionId {
            alias: req.alias.clone(),
            session_id: process.session.clone(),
        });
        let result = tokio::select! {
            biased;
            _ = &mut cancel => {
                let _ = timeout(Duration::from_millis(800), process.interrupt()).await;
                Err(anyhow::anyhow!("cancelled by user"))
            }
            result = process.turn(&req, &tx, &mut out) => result,
        };
        if result.is_ok() {
            self.park(key, process, runtime.idle_secs);
        } else {
            drop(process);
        }
        out.finish(&req, &tx, result.err().map(|e| format!("{e:#}")));
    }
}

#[derive(Default)]
struct Output {
    text: String,
    tools: Vec<String>,
}
impl Output {
    fn finish(self, req: &TurnRequest, tx: &Events, error: Option<String>) {
        let _ = tx.send(StreamEvent::Finished {
            alias: req.alias.clone(),
            final_text: self.text,
            session_id: None,
            tools: self.tools,
            error,
        });
    }
}

struct Process {
    child: Child,
    input: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
    provider: ProviderKind,
    cwd: String,
    model: Option<String>,
    effort: Option<String>,
    session: String,
    turn_id: Option<String>,
    rpc_id: u64,
}

impl Process {
    fn compatible(&self, req: &TurnRequest) -> bool {
        self.provider == req.provider
            && self.cwd == req.cwd
            && self.model == req.model
            && self.effort == req.effort
            && Some(&self.session) == req.session_id.as_ref()
    }

    async fn start(req: &TurnRequest) -> Result<Self> {
        let mut cmd = match req.provider {
            ProviderKind::Agy => {
                let mut c = agy::command(req);
                c.args(["--input-format", "stream-json"]);
                c
            }
            ProviderKind::Codex => {
                let mut c = Command::new("codex");
                c.current_dir(&req.cwd).args(["app-server", "--stdio"]);
                c
            }
            _ => unreachable!(),
        };
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let mut p = Self {
            input: child.stdin.take().unwrap(),
            lines: BufReader::new(child.stdout.take().unwrap()).lines(),
            child,
            provider: req.provider,
            cwd: req.cwd.clone(),
            model: req.model.clone(),
            effort: req.effort.clone(),
            session: String::new(),
            turn_id: None,
            rpc_id: 0,
        };
        p.session = if req.provider == ProviderKind::Codex {
            p.initialize_codex(req).await?
        } else {
            let init = p.read().await?;
            ensure!(init["event"] == "init", "missing agy init");
            init["conversation_id"]
                .as_str()
                .context("missing conversation id")?
                .to_owned()
        };
        ensure!(
            !p.session.is_empty() && req.session_id.as_ref().is_none_or(|id| id == &p.session),
            "unexpected native session"
        );
        Ok(p)
    }

    async fn write(&mut self, value: Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(&value)?;
        bytes.push(b'\n');
        self.input.write_all(&bytes).await?;
        Ok(())
    }
    async fn read(&mut self) -> Result<Value> {
        let line = self
            .lines
            .next_line()
            .await?
            .context("provider closed its stream")?;
        Ok(serde_json::from_str(&line)?)
    }

    async fn interrupt(&mut self) -> Result<()> {
        if self.provider == ProviderKind::Codex {
            if let Some(id) = self.turn_id.clone() {
                self.rpc(
                    "turn/interrupt",
                    json!({"threadId":self.session,"turnId":id}),
                )
                .await?;
            }
        } else {
            use rustix::process::{kill_process, Pid, Signal};
            if let Some(pid) = self.child.id().and_then(|id| Pid::from_raw(id as i32)) {
                kill_process(pid, Signal::Int)?;
                self.child.wait().await?;
            }
        }
        Ok(())
    }

    async fn turn(&mut self, req: &TurnRequest, tx: &Events, out: &mut Output) -> Result<()> {
        if self.provider == ProviderKind::Codex {
            return self.codex_turn(req, tx, out).await;
        }
        self.write(json!({"event":"user","message":{"content":req.prompt}}))
            .await?;
        let mut sid = Some(self.session.clone());
        let mut response = None;
        let mut error = None;
        loop {
            let val = self.read().await?;
            let event = val["event"].as_str().context("missing agy event")?;
            ensure!(event != "init", "unexpected agy restart");
            if let Some(id) = val[event]["conversation_id"].as_str() {
                ensure!(id == self.session, "unexpected agy conversation");
            }
            agy::handle_agy_event(
                &req.alias,
                &val,
                tx,
                &mut sid,
                &mut out.text,
                &mut response,
                &mut out.tools,
                &mut error,
            );
            if let Some(msg) = error {
                bail!("{msg}")
            }
            if event == "result" {
                ensure!(val["result"]["status"] == "SUCCESS", "invalid agy result");
                if let Some(text) = response.filter(|s| !s.trim().is_empty()) {
                    out.text = text;
                }
                return Ok(());
            }
        }
    }
}
