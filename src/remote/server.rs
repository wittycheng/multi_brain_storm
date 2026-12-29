use super::{
    wire::*,
    worker::{native, valid_name},
    Spec, Workers,
};
use crate::{
    app::App,
    model::{Member, PermissionMode, Room},
    store::RoomStore,
};
use anyhow::{bail, ensure, Context, Result};
use std::os::unix::fs::FileTypeExt;
use std::{
    collections::{BTreeMap, HashMap},
    path::Path,
    sync::{Arc, Mutex},
};
use tokio::{
    net::UnixListener,
    sync::{mpsc, watch},
};

#[derive(Clone)]
struct Live {
    app: Arc<Mutex<App>>,
    updates: watch::Sender<()>,
}

impl Live {
    fn start(room: Room, hub: &Hub) -> Self {
        let (tx, mut events) = mpsc::unbounded_channel();
        let mut app = App::new(
            hub.store.clone(),
            room,
            tx,
            mpsc::unbounded_channel().0,
            mpsc::unbounded_channel().0,
        );
        app.workers = Some(hub.workers.clone());
        let live = Self {
            app: Arc::new(Mutex::new(app)),
            updates: watch::channel(()).0,
        };
        let app = Arc::downgrade(&live.app);
        let changes = live.updates.clone();
        tokio::spawn(async move {
            let mut batch = Vec::with_capacity(crate::STREAM_BATCH);
            while events.recv_many(&mut batch, crate::STREAM_BATCH).await > 0 {
                let Some(app) = app.upgrade() else { break };
                app.lock().unwrap().handle_stream_batch(batch.drain(..));
                changes.send_replace(());
            }
        });
        live
    }

    fn summary(&self) -> Summary {
        let a = self.app.lock().unwrap();
        let r = &a.room;
        let status = if a.stop_hint().is_some() {
            "stopping".into()
        } else if let Some(d) = &a.auto_discussion {
            format!("round {}/{}", d.current_round, d.total_rounds)
        } else if a.is_busy() {
            "running".into()
        } else if r.messages.last().is_some_and(|m| m.is_error) {
            "error".into()
        } else {
            "idle".into()
        };
        Summary {
            id: r.id.clone(),
            title: r.title.clone(),
            members: r.members.iter().map(Member::label).collect(),
            messages: r.messages.len(),
            status,
            updated: r.updated_at,
        }
    }

    fn send(&self, line: &str) -> Result<String> {
        let mut app = self.app.lock().unwrap();
        let line = line.trim();
        ensure!(!line.is_empty(), "message cannot be empty");
        let mut words = line.split_whitespace();
        let cmd = words.next().unwrap();
        let args: Vec<_> = if cmd.starts_with('/') {
            words.collect()
        } else {
            Vec::new()
        };
        match cmd {
            "/interrupt" => {
                app.cancel_all_turns();
                app.status_notice = Some("Cancellation requested.".into());
            }
            "/add" if args.first() != Some(&"acp") => {
                ensure!(!app.is_busy(), "wait for the current turn to finish");
                ensure!(
                    (1..=2).contains(&args.len()),
                    "use /add codex@worker [alias]"
                );
                let spec = if args.len() == 2 {
                    format!("{}={}", args[1], args[0])
                } else {
                    args[0].into()
                };
                let m = parse_member(&spec, app.workers.as_ref().unwrap())?;
                ensure!(
                    app.room.member(&m.alias).is_none(),
                    "alias already used; provide a different alias"
                );
                app.status_notice = Some(format!("Added {}", m.label()));
                app.room.members.push(m);
            }
            "/attach" | "/a" => {
                ensure!(
                    !app.is_busy() && args.len() == 2,
                    "use /attach <alias> <native-session-id> while idle"
                );
                ensure!(!args[1].starts_with('-'), "invalid session ID");
                let m = app.room.member_mut(args[0]).context("unknown member")?;
                ensure!(
                    m.session_id.is_none() && m.seen_seqs.is_empty(),
                    "add a fresh alias to attach another session"
                );
                m.session_id = Some(args[1].into());
                m.attached_existing = true;
                app.status_notice = Some("Native session attached.".into());
            }
            _ => {
                if cmd.starts_with('/') {
                    match cmd {
                        "/stop" | "/sessions" | "/s" | "/discuss" | "/d" | "/auto" | "/exec"
                        | "/run" | "/mode" | "/perm" | "/effort" => {}
                        "/model" => ensure!(args.len() >= 2, "use /model <alias> <model>"),
                        "/add" | "/remove" | "/rm" => {
                            ensure!(!app.is_busy(), "wait for the current turn to finish")
                        }
                        _ => bail!("unsupported server command: {cmd}; use /help in the client"),
                    }
                }
                if app.is_busy()
                    && (matches!(cmd, "/d" | "/auto" | "/discuss" | "/exec" | "/run")
                        || (!cmd.starts_with('/') && app.auto_discussion.is_none()))
                {
                    bail!("turn already running; wait or use /stop");
                }
                let before = app.room.messages.len();
                app.input = line.into();
                app.submit_input();
                app.history.clear();
                app.input.clear();
                if (!cmd.starts_with('/') || matches!(cmd, "/exec" | "/run"))
                    && app.room.messages.len() == before
                {
                    bail!(
                        "{}",
                        app.status_notice
                            .as_deref()
                            .unwrap_or("message not accepted")
                    );
                }
            }
        }
        self.updates.send_replace(());
        app.store.save(&app.room)?;
        Ok(app
            .stop_hint()
            .or(app.status_notice.as_deref())
            .unwrap_or("accepted")
            .to_string())
    }
}

fn parse_member(spec: &str, workers: &Workers) -> Result<Member> {
    let (alias, agent) = spec
        .split_once('=')
        .map_or((None, spec), |(a, b)| (Some(a), b));
    let (provider, worker) = agent
        .split_once('@')
        .map_or((agent, None), |(a, b)| (a, Some(b)));
    let provider = native(provider)?;
    let alias = alias.unwrap_or(provider.as_str());
    ensure!(valid_name(alias), "invalid member alias");
    let mut member = Member::new(alias.into(), provider);
    if let Some(name) = worker {
        member.worker = Some(workers.bind(name, provider)?);
    }
    Ok(member)
}

struct Hub {
    rooms: Mutex<BTreeMap<String, Live>>,
    workers: Workers,
    store: RoomStore,
    cwd: String,
}

impl Hub {
    fn list(&self) -> Vec<Summary> {
        let mut list: Vec<_> = self
            .rooms
            .lock()
            .unwrap()
            .values()
            .map(Live::summary)
            .collect();
        list.sort_by_key(|r| std::cmp::Reverse(r.updated));
        list
    }

    fn find(&self, id: &str) -> Result<Live> {
        ensure!(!id.is_empty(), "specify a room ID");
        let rooms = self.rooms.lock().unwrap();
        let mut it = rooms.iter().filter(|(k, _)| k.starts_with(id));
        let (_, live) = it.next().context("room not found")?;
        ensure!(it.next().is_none(), "ambiguous room id");
        Ok(live.clone())
    }

    fn open(&self, id: Option<String>, new: Option<Spec>) -> Result<Live> {
        if let Some(id) = id {
            return self.find(&id);
        }
        if new.is_none() {
            if let Some(first) = self.list().first() {
                return self.find(&first.id);
            }
        }
        let spec = new.unwrap_or_default();
        let path = Path::new(&self.cwd)
            .join(spec.cwd.unwrap_or_default())
            .canonicalize()?;
        ensure!(path.is_dir(), "invalid server directory");
        let cwd = path.to_string_lossy().into_owned();
        let room = if let Some(agents) = spec.agents {
            let mut room = Room::new(cwd, vec![], PermissionMode::ReadOnly);
            for token in agents.split(',') {
                let m = parse_member(token.trim(), &self.workers)?;
                ensure!(
                    room.member(&m.alias).is_none(),
                    "duplicate alias; use alias=provider@worker"
                );
                room.members.push(m);
            }
            room
        } else {
            use clap::Parser;
            crate::build_new_room(&crate::Cli::parse_from(["mbs"]), &cwd).0
        };
        let mut rooms = self.rooms.lock().unwrap();
        ensure!(!rooms.contains_key(&room.id), "room id collision; retry");
        self.store.save(&room)?;
        let id = room.id.clone();
        let live = Live::start(room, self);
        rooms.insert(id, live.clone());
        Ok(live)
    }
}

// A slow viewer can skip any number of notifications. Its own cursor always
// starts at the last delivered prefix, independent of every other viewer.
struct Subscription {
    live: Live,
    changes: watch::Receiver<()>,
    messages: usize,
    notes: usize,
    texts: HashMap<String, String>,
}

impl Subscription {
    fn new(live: Live) -> Self {
        Self {
            changes: live.updates.subscribe(),
            live,
            messages: 0,
            notes: 0,
            texts: HashMap::new(),
        }
    }
    fn frame(&mut self, reset: bool) -> Reply {
        self.changes.borrow_and_update();
        let a = self.live.app.lock().unwrap();
        let r = &a.room;
        let mut members = r.members.clone();
        for m in &mut members {
            m.seen_seqs.clear();
        }
        let room = Room {
            id: r.id.clone(),
            title: r.title.clone(),
            cwd: r.cwd.clone(),
            created_at: r.created_at,
            updated_at: r.updated_at,
            read_only: r.read_only,
            default_permission: r.default_permission,
            members,
            messages: r.messages[self.messages..].to_vec(),
            next_seq: r.next_seq,
        };
        self.messages = r.messages.len();
        let notes = a.system_notes[self.notes..].to_vec();
        self.notes = a.system_notes.len();
        let mut active = HashMap::new();
        let mut prefixes = HashMap::new();
        self.texts.retain(|k, _| a.active_turns.contains_key(k));
        for (alias, turn) in &a.active_turns {
            let prev = self.texts.entry(alias.clone()).or_default();
            if !turn.text.starts_with(prev.as_str()) {
                // Some providers replace provisional output with authoritative text.
                prev.clear();
            }
            let suffix = &turn.text[prev.len()..];
            prefixes.insert(alias.clone(), prev.len());
            prev.push_str(suffix);
            active.insert(
                alias.clone(),
                crate::app::ActiveTurn {
                    alias: alias.clone(),
                    provider: turn.provider,
                    text: suffix.into(),
                    status: turn.status.clone(),
                    tools: turn.tools.clone(),
                    sent_seqs: Vec::new(),
                    target: turn.target.clone(),
                },
            );
        }
        Reply::View(Box::new(Frame {
            reset,
            room,
            active,
            prefixes,
            notes,
            discussion: a.auto_discussion.clone(),
            mode: a.dispatch_mode,
            notice: a
                .stop_hint()
                .or(a.status_notice.as_deref())
                .map(str::to_owned),
        }))
    }
}

async fn session(hub: Arc<Hub>, mut wire: Wire) -> Result<()> {
    wire.send(&Reply::Hello(PROTOCOL)).await?;
    let mut sub: Option<Subscription> = None;
    let mut next = tokio::time::Instant::now();
    loop {
        let response = tokio::select! {
            msg = wire.recv::<Request>() => match msg? {
                Request::Register(host) if sub.is_none() => {
                    return hub.workers.accept(host, &mut wire).await;
                }
                Request::Open { id, new } => hub.open(id, new).map(|room| {
                    let mut opened = Subscription::new(room);
                    let reply = opened.frame(true);
                    sub = Some(opened);
                    reply
                }),
                Request::List => Ok(Reply::Rooms(hub.list())),
                Request::Workers => Ok(Reply::Workers(hub.workers.list())),
                Request::Send { id, line } => hub.find(&id).and_then(|r| r.send(&line)).map(Reply::Ack),
                _ => bail!("unexpected request"),
            },
            _ = async {
                let s = sub.as_mut().unwrap();
                tokio::time::sleep_until(next).await;
                let _ = s.changes.changed().await;
            }, if sub.is_some() => {
                next = tokio::time::Instant::now() + crate::STREAM_FRAME;
                Ok(sub.as_mut().unwrap().frame(false))
            }
        };
        let msg = response.unwrap_or_else(|e| Reply::Error(e.to_string()));
        wire.send(&msg).await?;
    }
}

pub async fn serve(cwd: &str) -> Result<()> {
    let dir = directory()?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("server.lock"))?;
    rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive)
        .context("another mbs server owns this home")?;
    let path = socket()?;
    if let Ok(meta) = path.symlink_metadata() {
        ensure!(
            meta.file_type().is_socket(),
            "refusing to replace a non-socket"
        );
        std::fs::remove_file(&path)?;
    }
    let cwd = Path::new(cwd).canonicalize()?;
    ensure!(cwd.is_dir(), "invalid server directory");
    let hub = Arc::new(Hub {
        rooms: Mutex::default(),
        workers: Workers::default(),
        store: RoomStore::new(dir.join("rooms"))?,
        cwd: cwd.to_string_lossy().into_owned(),
    });
    for r in hub.store.list()? {
        hub.rooms
            .lock()
            .unwrap()
            .insert(r.id.clone(), Live::start(r, &hub));
    }
    let listener = UnixListener::bind(&path)
        .context("bind private server socket (use a shorter MBS_HOME if necessary)")?;
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    eprintln!(
        "mbs server ready at {} ({} rooms)",
        path.display(),
        hub.list().len()
    );
    loop {
        tokio::select! {
            _ = term.recv() => break,
            _ = tokio::signal::ctrl_c() => break,
            stream = listener.accept() => {
                let (stream, _) = stream?;
                let hub = hub.clone();
                tokio::spawn(async move {
                    if let Err(e) = session(hub, Wire::local(stream)).await {
                        if e.to_string() != "connection closed" {
                            eprintln!("mbs connection: {e}");
                        }
                    }
                });
            }
        }
    }
    drop(listener);
    let _ = std::fs::remove_file(&path);
    for live in hub.rooms.lock().unwrap().values() {
        live.app.lock().unwrap().finish_exit()?;
    }
    Ok(())
}
