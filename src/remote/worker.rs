use super::{wire::*, Worker};
use crate::model::{PermissionMode, ProviderKind, StreamEvent, WorkerBinding};
use crate::provider::{Pool, TurnRequest};
use anyhow::{bail, ensure, Context, Result};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{mpsc, oneshot};

pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_-.".contains(&c))
}

struct Slot {
    alias: String,
    tx: mpsc::UnboundedSender<StreamEvent>,
    done: bool,
}
impl Slot {
    fn fail(&mut self, reason: String) {
        if !self.done {
            self.done = true;
            let _ = self.tx.send(StreamEvent::Finished {
                alias: self.alias.clone(),
                final_text: String::new(),
                tools: vec![],
                session_id: None,
                error: Some(reason),
            });
        }
    }
}
impl Drop for Slot {
    fn drop(&mut self) {
        self.fail("worker disconnected; check the native session before retrying".into());
    }
}

enum Work {
    Run(String, Box<TurnRequest>, Slot),
    Cancel(String),
}
type Peer = (Host, mpsc::UnboundedSender<Work>);
#[derive(Clone, Default)]
pub struct Workers(Arc<Mutex<HashMap<String, Peer>>>);

impl Workers {
    pub fn list(&self) -> Vec<Host> {
        self.0
            .lock()
            .unwrap()
            .values()
            .map(|(host, _)| host.clone())
            .collect()
    }

    pub fn bind(&self, name: &str, provider: ProviderKind) -> Result<WorkerBinding> {
        let map = self.0.lock().unwrap();
        let (host, _) = map
            .get(name)
            .with_context(|| format!("worker '{name}' is offline; use /workers"))?;
        ensure!(
            host.agents.contains(&provider),
            "worker '{name}' does not offer {provider}"
        );
        Ok(WorkerBinding {
            name: name.into(),
            cwd: host.cwd.clone(),
        })
    }

    // Only the connection owning a job can emit events for it. Failure drops
    // both pending and active slots, so a room never waits for a lost worker.
    pub async fn accept(&self, host: Host, wire: &mut Wire) -> Result<()> {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let name = host.name.clone();
        let registered = {
            let mut map = self.0.lock().unwrap();
            if valid_name(&name) && !map.contains_key(&name) {
                map.insert(name.clone(), (host, tx));
                true
            } else {
                false
            }
        };
        if !registered {
            wire.send(&Reply::Error(
                "invalid or already registered worker name".into(),
            ))
            .await?;
            return Ok(());
        }
        let result = async {
            wire.send(&Reply::Ack(name.clone())).await?;
            let mut jobs: HashMap<String, Slot> = HashMap::new();
            // SSH can leave an orphaned relay on the server when a laptop sleeps.
            // Expire that registration so the worker can reclaim its name.
            let mut heartbeat = tokio::time::interval(Duration::from_secs(10));
            let mut last_seen = tokio::time::Instant::now();
            loop {
                tokio::select! {
                    _ = heartbeat.tick() => {
                        ensure!(last_seen.elapsed() < Duration::from_secs(45), "worker timed out");
                        wire.send(&Reply::Ping).await?;
                    }
                    Some(work) = rx.recv() => match work {
                        Work::Run(job, turn, slot) => {
                            jobs.insert(job.clone(), slot);
                            wire.send(&Reply::Run { job, turn }).await?;
                        }
                        Work::Cancel(job) => {
                            if jobs.contains_key(&job) {
                                wire.send(&Reply::Cancel { job }).await?;
                            }
                        }
                    },
                    msg = wire.recv::<Request>() => {
                        let msg = msg?;
                        last_seen = tokio::time::Instant::now();
                        if matches!(msg, Request::Pong) { continue; }
                        let Request::Event { job, event } = msg else { bail!("expected worker event") };
                        let slot = jobs.get_mut(&job).context("unknown worker job")?;
                        let alias = match &event {
                            StreamEvent::SessionId { alias, .. } | StreamEvent::TextDelta { alias, .. } |
                            StreamEvent::TextReplace { alias, .. } | StreamEvent::ToolActivity { alias, .. } |
                            StreamEvent::Thinking { alias, .. } | StreamEvent::Finished { alias, .. } => alias,
                        };
                        ensure!(&slot.alias == alias, "worker alias mismatch");
                        slot.done = matches!(event, StreamEvent::Finished { .. });
                        let _ = slot.tx.send(event);
                        if slot.done { jobs.remove(&job); }
                    }
                }
            }
        }
        .await;
        self.0.lock().unwrap().remove(&name);
        result
    }
}

fn allowed(host: &Host, req: &TurnRequest) -> Result<()> {
    ensure!(
        host.cwd == req.cwd,
        "worker directory changed; re-add the member explicitly"
    );
    ensure!(
        req.provider != ProviderKind::Acp
            && req.acp_command.is_none()
            && host.agents.contains(&req.provider),
        "CLI not offered by this worker"
    );
    ensure!(
        req.permission.rank() <= host.max_perm.rank(),
        "worker '{}' allows up to {}",
        host.name,
        host.max_perm
    );
    Ok(())
}

pub fn dispatch(
    workers: Option<&Workers>,
    binding: WorkerBinding,
    req: TurnRequest,
    tx: mpsc::UnboundedSender<StreamEvent>,
    cancel: oneshot::Receiver<()>,
) {
    let mut slot = Slot {
        alias: req.alias.clone(),
        tx,
        done: false,
    };
    let Some((host, queue)) =
        workers.and_then(|pool| pool.0.lock().unwrap().get(&binding.name).cloned())
    else {
        slot.fail(format!(
            "worker '{}' offline; turn was not run locally",
            binding.name
        ));
        return;
    };
    if let Err(e) = allowed(&host, &req) {
        slot.fail(e.to_string());
        return;
    }
    let id = uuid::Uuid::new_v4().to_string();
    if queue
        .send(Work::Run(id.clone(), Box::new(req), slot))
        .is_ok()
    {
        tokio::spawn(async move {
            if cancel.await.is_ok() {
                let _ = queue.send(Work::Cancel(id));
            }
        });
    }
}

pub fn native(s: &str) -> Result<ProviderKind> {
    ProviderKind::from_str_loose(s)
        .filter(|p| *p != ProviderKind::Acp)
        .context("expected codex, agy or claude")
}

pub async fn worker(opts: Worker) -> Result<()> {
    ensure!(
        valid_name(&opts.name),
        "use letters, numbers, dot, dash or underscore for worker name"
    );
    let agents = if opts.agents.is_empty() {
        [ProviderKind::Codex, ProviderKind::Agy, ProviderKind::Claude]
            .into_iter()
            .filter(|p| crate::is_binary_on_path(p.as_str()))
            .collect()
    } else {
        opts.agents
            .iter()
            .map(|s| native(s))
            .collect::<Result<Vec<_>>>()?
    };
    ensure!(!agents.is_empty(), "no supported native CLI found");
    for p in &agents {
        ensure!(crate::is_binary_on_path(p.as_str()), "{p} is not on PATH");
    }
    let cwd = std::fs::canonicalize(&opts.cwd)?;
    ensure!(cwd.is_dir(), "worker path is not a directory");
    let host = Host {
        name: opts.name,
        cwd: cwd.to_string_lossy().into_owned(),
        agents,
        max_perm: PermissionMode::from_str_loose(&opts.max_perm).unwrap(),
    };
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        res = maintain(host, opts.endpoint) => res,
        _ = tokio::signal::ctrl_c() => Ok(()),
        _ = term.recv() => Ok(()),
    }
}
async fn maintain(host: Host, endpoint: super::Endpoint) -> Result<()> {
    let mut backoff = 1;
    let mut connected_once = false;
    loop {
        let registration = async {
            let mut wire = Wire::connect(&endpoint).await?;
            wire.send(&Request::Register(host.clone())).await?;
            let reply = wire.recv::<Reply>().await?;
            Ok::<_, anyhow::Error>((wire, reply))
        };
        match tokio::time::timeout(Duration::from_secs(25), registration).await {
            Ok(Ok((mut wire, Reply::Ack(_)))) => {
                eprintln!(
                    "Worker {} ready in {} ({})",
                    host.name, host.cwd, host.max_perm
                );
                connected_once = true;
                backoff = 1;
                if let Err(e) = run(&host, &mut wire).await {
                    eprintln!("worker disconnected: {e}");
                }
            }
            Ok(Ok((_, Reply::Error(e)))) if connected_once => {
                eprintln!("worker waiting to reconnect: {e}")
            }
            Ok(Ok((_, Reply::Error(e)))) => bail!("{e}"),
            Ok(Ok(_)) => bail!("unexpected registration reply"),
            Ok(Err(e)) => eprintln!("worker connection failed: {e:#}"),
            Err(_) => eprintln!("worker registration timed out"),
        }
        tokio::time::sleep(Duration::from_secs(backoff)).await;
        backoff = (backoff * 2).min(15);
    }
}

// Only execute native CLIs in the explicitly offered directory. Dropping
// the connection closes all the cancellation senders. Never replay a job.
async fn run(host: &Host, wire: &mut Wire) -> Result<()> {
    let providers = Pool::default();
    let mut turns: HashMap<String, oneshot::Sender<()>> = HashMap::new();
    let (out, mut events) = mpsc::channel::<(String, StreamEvent)>(128);
    let mut last_seen = tokio::time::Instant::now();
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(last_seen + Duration::from_secs(45)) => {
                bail!("server heartbeat timed out");
            }
            msg = wire.recv::<Reply>() => {
                last_seen = tokio::time::Instant::now();
                match msg? {
                    Reply::Ping => wire.send(&Request::Pong).await?,
                    Reply::Run { job, turn } => {
                        ensure!(!turns.contains_key(&job), "duplicate worker job");
                        allowed(host, &turn)?;
                        let (cancel, rx) = oneshot::channel();
                        turns.insert(job.clone(), cancel);
                        let out = out.clone();
                        let providers = providers.clone();
                        tokio::spawn(async move {
                            let (tx, mut stream) = mpsc::unbounded_channel();
                            tokio::spawn(providers.run(*turn, tx, rx));
                            while let Some(ev) = stream.recv().await {
                                if out.send((job.clone(), ev)).await.is_err() { break; }
                            }
                        });
                    }
                    Reply::Cancel { job } => {
                        if let Some(cancel) = turns.remove(&job) {
                            let _ = cancel.send(());
                        }
                    }
                    _ => bail!("unexpected worker command"),
                }
            }
            Some((job, event)) = events.recv() => {
                if matches!(event, StreamEvent::Finished { .. }) { turns.remove(&job); }
                wire.send(&Request::Event { job, event }).await?;
            }
        }
    }
}
