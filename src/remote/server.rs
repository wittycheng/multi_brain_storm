use super::{
    wire::*,
    worker::{native, valid_name},
    Spec, Workers,
};
use crate::{
    app::{App, DispatchMode},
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
    time::{Duration, Instant},
};

#[derive(Clone)]
struct Live {
    app: Arc<Mutex<App>>,
    updates: watch::Sender<()>,
}

impl Live {
    fn start(room: Room, store: RoomStore, hub: &Hub, mode: DispatchMode) -> Self {
        let (tx, mut events) = mpsc::unbounded_channel();
        let mut app = App::new(
            store,
            room,
            tx,
            mpsc::unbounded_channel().0,
            mpsc::unbounded_channel().0,
        );
        app.providers = hub.providers.clone();
        app.workers = Some(hub.workers.clone());
        app.dispatch_mode = mode;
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
                let mut a = app.lock().unwrap();
                a.handle_stream_batch(batch.drain(..));
                if a.store.unsaved() {
                    a.status_notice =
                        Some("Room save failed. Keeping unsaved changes in memory.".into());
                }
                drop(a);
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
        Summary::from_room(r, status)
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
            "/memory" | "/remember" | "/forget" => {
                let result = app.memory_command(line)?;
                app.status_notice = Some(if result.contains('\n') {
                    "Room memory shown above.".into()
                } else {
                    result.clone()
                });
                self.updates.send_replace(());
                return Ok(result);
            }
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
                app.room.add_member(m);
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
                        "/stop" | "/sessions" | "/s" | "/blind" | "/discuss" | "/d" | "/auto" | "/exec"
                        | "/run" | "/mode" | "/perm" | "/effort" => {}
                        "/model" => ensure!(args.len() >= 2, "use /model <alias> <model>"),
                        "/add" | "/remove" | "/rm" => {
                            ensure!(!app.is_busy(), "wait for the current turn to finish")
                        }
                        _ => bail!("unsupported server command: {cmd}; use /help in the client"),
                    }
                }
                if app.is_busy()
                    && (matches!(cmd, "/blind" | "/d" | "/auto" | "/discuss" | "/exec" | "/run")
                        || (!cmd.starts_with('/') && app.auto_discussion.is_none()))
                {
                    bail!("turn already running; wait or use /stop");
                }
                let before = app.room.messages.len();
                app.input = line.into();
                app.submit_input();
                app.history.clear();
                let rejected = !app.input.is_empty();
                app.input.clear();
                let expects_message = !cmd.starts_with('/') || matches!(cmd, "/blind" | "/exec" | "/run");
                if rejected || (expects_message && app.room.messages.len() == before) {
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
        if matches!(cmd, "/sessions" | "/s") {
            if let Some((_, note)) = app.system_notes.last() {
                return Ok(note.clone());
            }
        }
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

const IDLE_TTL: Duration = Duration::from_secs(300);

#[derive(Default)]
struct Entry {
    summary: Option<Summary>,
    loaded: Option<Live>,
    mode: Option<DispatchMode>,
    touched: Option<Instant>,
}

impl Entry {
    fn summary(&mut self, id: &str, store: &RoomStore) -> Result<Summary> {
        if let Some(live) = &self.loaded {
            return Ok(live.summary());
        }
        if let Some(summary) = &self.summary {
            return Ok(summary.clone());
        }
        let summary = store.server_summary(id)?;
        self.summary = Some(summary.clone());
        Ok(summary)
    }

    fn evict(&mut self) -> bool {
        let Some(live) = self.loaded.as_ref() else {
            return false;
        };
        // The index owns one strong reference. Subscriptions and in-flight
        // sends own additional references. The event loop holds a Weak at rest.
        if Arc::strong_count(&live.app) != 1 {
            return false;
        }
        let app = live.app.lock().unwrap();
        if app.is_busy() || app.store.unsaved() {
            return false;
        }
        self.mode = Some(app.dispatch_mode);
        drop(app);
        self.summary = Some(live.summary());
        self.loaded = None;
        true
    }
}

struct Hub {
    rooms: Mutex<BTreeMap<String, Entry>>,
    workers: Workers,
    providers: crate::provider::Pool,
    store: RoomStore,
    cwd: String,
    limit: usize,
}

impl Hub {
    fn list(&self) -> Vec<Summary> {
        let mut rooms = self.rooms.lock().unwrap();
        let mut list: Vec<_> = rooms
            .iter_mut()
            .filter_map(|(id, entry)| match entry.summary(id, &self.store) {
                Ok(summary) => Some(summary),
                Err(e) => {
                    eprintln!("cannot list room {id}: {e:#}");
                    None
                }
            })
            .collect();
        list.sort_by_key(|r| std::cmp::Reverse(r.updated));
        list
    }

    fn trim(&self, rooms: &mut BTreeMap<String, Entry>) {
        let mut recent: Vec<_> = rooms.values_mut().filter(|e| e.loaded.is_some()).collect();
        recent.sort_unstable_by_key(|e| e.touched);
        let mut count = recent.len();
        for entry in recent {
            if count <= self.limit && entry.touched.is_some_and(|t| t.elapsed() < IDLE_TTL) {
                break;
            }
            if entry.evict() {
                count -= 1;
            }
        }
    }

    fn find(&self, id: &str) -> Result<Live> {
        ensure!(!id.is_empty(), "specify a room ID");
        let mut rooms = self.rooms.lock().unwrap();
        let mut it = rooms
            .range_mut(id.to_owned()..)
            .take_while(|(k, _)| k.starts_with(id));
        let (key, entry) = it.next().context("room not found")?;
        ensure!(it.next().is_none(), "ambiguous room id");
        entry.touched = Some(Instant::now());
        if let Some(live) = &entry.loaded {
            return Ok(live.clone());
        }
        let (store, room) = self
            .store
            .load_server_room(key)
            .with_context(|| format!("cannot load room {key}"))?;
        let live = Live::start(
            room,
            store,
            self,
            entry.mode.unwrap_or(DispatchMode::Parallel),
        );
        entry.loaded = Some(live.clone());
        self.trim(&mut rooms);
        Ok(live)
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
                room.add_member(m);
            }
            room
        } else {
            use clap::Parser;
            crate::build_new_room(&crate::Cli::parse_from(["mbs"]), &cwd).0
        };
        let mut rooms = self.rooms.lock().unwrap();
        ensure!(!rooms.contains_key(&room.id), "room id collision; retry");
        let store = self.store.create_server_room(&room)?;
        let id = room.id.clone();
        let live = Live::start(room, store, self, DispatchMode::Parallel);
        rooms.insert(
            id,
            Entry {
                loaded: Some(live.clone()),
                touched: Some(Instant::now()),
                ..Entry::default()
            },
        );
        self.trim(&mut rooms);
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
        let mut room = r.metadata();
        room.messages = r.messages[self.messages..].to_vec();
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
                    blind_round: turn.blind_round,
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
        let msg = response.unwrap_or_else(|e| Reply::Error(format!("{e:#}")));
        wire.send(&msg).await?;
    }
}

pub async fn serve(cwd: &str, cache_rooms: usize, idle_secs: u64) -> Result<()> {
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
    let store = RoomStore::new(dir.join("rooms"))?;
    let ids = store.server_ids()?;
    let count = ids.len();
    let hub = Arc::new(Hub {
        rooms: Mutex::new(ids.into_iter().map(|id| (id, Entry::default())).collect()),
        workers: Workers::default(),
        providers: crate::provider::Pool::new(idle_secs),
        store,
        limit: cache_rooms,
        cwd: cwd.to_string_lossy().into_owned(),
    });
    let listener = UnixListener::bind(&path)
        .context("bind private server socket (use a shorter MBS_HOME if necessary)")?;
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    eprintln!("mbs server ready at {} ({} rooms)", path.display(), count);
    let mut sweep = tokio::time::interval(Duration::from_secs(15));
    loop {
        tokio::select! {
            _ = sweep.tick() => hub.trim(&mut hub.rooms.lock().unwrap()),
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
    let mut result = Ok(());
    for live in hub
        .rooms
        .lock()
        .unwrap()
        .values()
        .filter_map(|e| e.loaded.as_ref())
    {
        let mut app = live.app.lock().unwrap();
        let saved = if app.is_busy() {
            app.finish_exit()
        } else if app.store.unsaved() {
            app.store.save(&app.room).map(|_| ())
        } else {
            continue;
        };
        if let Err(e) = saved {
            eprintln!("failed to save room {}: {e:#}", app.room.id);
            result = Err(e);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn lru_pins_subscribers_and_releases_expired_rooms() {
        let dir = std::env::temp_dir().join(format!("mbs-cache-{}", uuid::Uuid::new_v4()));
        let hub = Hub {
            rooms: Mutex::default(),
            workers: Workers::default(),
            providers: Default::default(),
            store: RoomStore::new(dir.clone()).unwrap(),
            cwd: dir.to_string_lossy().into_owned(),
            limit: 2,
        };
        let create = || {
            let live = hub
                .open(
                    None,
                    Some(Spec {
                        agents: Some("codex".into()),
                        cwd: None,
                    }),
                )
                .unwrap();
            live.summary().id
        };
        let loaded = |id: &str| hub.rooms.lock().unwrap()[id].loaded.is_some();
        let first = create();
        let second = create();
        hub.find(&first).unwrap().send("/mode seq").unwrap();
        let third = create();
        assert!(loaded(&first) && loaded(&third) && !loaded(&second));
        assert_eq!(hub.list().len(), 3);
        assert!(!loaded(&second));
        let sub = Subscription::new(hub.find(&second).unwrap());
        assert!(!loaded(&first));
        let reopened = hub.find(&first).unwrap();
        assert_eq!(
            reopened.app.lock().unwrap().dispatch_mode,
            DispatchMode::Sequential
        );
        drop(reopened);
        let fourth = create();
        assert!(loaded(&second) && loaded(&fourth));
        drop(sub);
        {
            let mut rooms = hub.rooms.lock().unwrap();
            for entry in rooms.values_mut() {
                entry.touched = Some(Instant::now() - IDLE_TTL);
            }
            hub.trim(&mut rooms);
            assert!(rooms.values().all(|e| e.loaded.is_none()));
        }
        assert_eq!(hub.list().len(), 4);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
