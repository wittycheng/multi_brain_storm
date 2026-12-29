//! Server persistence. A pre-upgrade JSON room is an immutable prefix. The
//! atomically replaced state file commits an exact byte prefix of the log.
use super::{read_room, RoomStore};
use crate::model::{Member, Message, Room, WorkerBinding};
use anyhow::{ensure, Context, Result};
use chrono::{DateTime, Utc};
use serde::{
    de::{SeqAccess, Visitor},
    Deserialize, Deserializer, Serialize,
};
use std::{
    collections::{BTreeSet, HashSet},
    fmt,
    fs::{self, File, OpenOptions},
    io::{BufReader, Read, Seek, SeekFrom, Write},
    path::PathBuf,
    sync::{Arc, Mutex},
};

#[derive(Clone, Serialize, Deserialize)]
pub struct Summary {
    pub id: String,
    pub title: String,
    pub members: Vec<String>,
    pub messages: usize,
    pub status: String,
    pub updated: DateTime<Utc>,
}

impl Summary {
    pub fn from_room(room: &Room, status: String) -> Self {
        Self {
            id: room.id.clone(),
            title: room.title.clone(),
            members: room.members.iter().map(Member::label).collect(),
            messages: room.messages.len(),
            status,
            updated: room.updated_at,
        }
    }
}

fn idle_status(error: bool) -> String {
    if error { "error" } else { "idle" }.into()
}

// Read a legacy room's listing without allocating its message bodies or seen sets.
#[derive(Deserialize)]
struct LegacyHeader {
    id: String,
    title: String,
    updated_at: DateTime<Utc>,
    members: Vec<Label>,
    #[serde(deserialize_with = "message_stats")]
    messages: (usize, bool),
}
#[derive(Deserialize)]
struct Label {
    alias: String,
    worker: Option<WorkerBinding>,
}

fn message_stats<'de, D: Deserializer<'de>>(d: D) -> Result<(usize, bool), D::Error> {
    #[derive(Deserialize)]
    struct Flag {
        #[serde(default)]
        is_error: bool,
    }
    struct Stats;
    impl<'de> Visitor<'de> for Stats {
        type Value = (usize, bool);
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("room messages")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut stats = (0, false);
            while let Some(m) = seq.next_element::<Flag>()? {
                stats = (stats.0 + 1, m.is_error);
            }
            Ok(stats)
        }
    }
    d.deserialize_seq(Stats)
}

#[derive(Serialize, Deserialize)]
struct State {
    version: u8,
    base: usize,
    count: usize,
    bytes: u64,
    last_error: bool,
    room: Room,
    seen: Vec<Vec<(usize, usize)>>,
}

fn ranges(seen: &BTreeSet<usize>) -> Vec<(usize, usize)> {
    let mut spans: Vec<(usize, usize)> = Vec::new();
    for &n in seen {
        match spans.last_mut() {
            Some((_, end)) if end.checked_add(1) == Some(n) => *end = n,
            _ => spans.push((n, n)),
        }
    }
    spans
}

pub(super) struct Journal {
    path: PathBuf,
    id: String,
    base: usize,
    count: usize,
    bytes: u64,
    last: Vec<u8>,
    dirty: bool,
}

impl Journal {
    pub(super) fn save(&mut self, room: &Room) -> Result<PathBuf> {
        self.dirty = true;
        ensure!(
            self.id == room.id
                && room.messages.len() >= self.count
                && room.next_seq == room.messages.len() + 1,
            "server transcript is append-only"
        );
        let mut delta = Vec::new();
        for (i, m) in room.messages.iter().enumerate().skip(self.count) {
            ensure!(m.seq == i + 1, "invalid message sequence");
            serde_json::to_writer(&mut delta, m)?;
            delta.push(b'\n');
        }
        let state = State {
            version: 1,
            base: self.base,
            count: room.messages.len(),
            bytes: self.bytes + delta.len() as u64,
            last_error: room.messages.last().is_some_and(|m| m.is_error),
            room: room.journal_metadata(),
            seen: room.members.iter().map(|m| ranges(&m.seen_seqs)).collect(),
        };
        let next = serde_json::to_vec(&state)?;
        if next != self.last {
            if !delta.is_empty() {
                let mut log = OpenOptions::new()
                    .create(self.bytes == 0)
                    .write(true)
                    .truncate(false)
                    .open(self.path.with_extension("jsonl"))?;
                let len = log.metadata()?.len();
                ensure!(len >= self.bytes, "truncated server message log");
                // A failed write or crash before the state rename can leave an uncommitted tail.
                if len > self.bytes {
                    log.set_len(self.bytes)?;
                }
                log.seek(SeekFrom::Start(self.bytes))?;
                log.write_all(&delta)?;
                log.sync_data()?;
            }
            let tmp = self.path.with_extension("state.tmp");
            let mut f = File::create(&tmp)?;
            f.write_all(&next)?;
            f.sync_all()?;
            fs::rename(tmp, &self.path)?;
            self.last = next;
            self.count = state.count;
            self.bytes = state.bytes;
        }
        self.dirty = false;
        Ok(self.path.clone())
    }
}

impl RoomStore {
    pub fn unsaved(&self) -> bool {
        self.journal
            .as_ref()
            .is_some_and(|j| j.lock().unwrap().dirty)
    }

    pub fn server_ids(&self) -> Result<HashSet<String>> {
        let mut ids = HashSet::new();
        for entry in fs::read_dir(&self.rooms_dir)? {
            let path = entry?.path();
            if matches!(
                path.extension().and_then(|s| s.to_str()),
                Some("json" | "state")
            ) {
                if let Some(id) = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .filter(|s| !s.starts_with('.'))
                {
                    ids.insert(id.to_owned());
                }
            }
        }
        Ok(ids)
    }

    fn state(&self, id: &str) -> Result<Option<(State, Vec<u8>)>> {
        let path = self.room_path(id).with_extension("state");
        let bytes = match fs::read(&path) {
            Ok(data) => data,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let state: State = serde_json::from_slice(&bytes)
            .with_context(|| format!("invalid {}", path.display()))?;
        ensure!(
            state.version == 1
                && state.room.id == id
                && state.room.messages.is_empty()
                && state.base <= state.count
                && state.room.members.len() == state.seen.len(),
            "invalid room state for {id}"
        );
        Ok(Some((state, bytes)))
    }

    pub fn server_summary(&self, id: &str) -> Result<Summary> {
        if let Some((s, _)) = self.state(id)? {
            let mut summary = Summary::from_room(&s.room, idle_status(s.last_error));
            summary.messages = s.count;
            return Ok(summary);
        }
        let h: LegacyHeader =
            serde_json::from_reader(BufReader::new(File::open(self.room_path(id))?))?;
        ensure!(h.id == id, "room ID mismatch");
        Ok(Summary {
            id: h.id,
            title: h.title,
            members: h
                .members
                .into_iter()
                .map(|m| match m.worker {
                    Some(w) => format!("{}@{}", m.alias, w.name),
                    None => m.alias,
                })
                .collect(),
            messages: h.messages.0,
            status: idle_status(h.messages.1),
            updated: h.updated_at,
        })
    }

    fn bind(&self, id: &str, base: usize, count: usize, bytes: u64, last: Vec<u8>) -> Self {
        let journal = Journal {
            path: self.room_path(id).with_extension("state"),
            id: id.to_string(),
            base,
            count,
            bytes,
            last,
            dirty: false,
        };
        Self {
            rooms_dir: self.rooms_dir.clone(),
            journal: Some(Arc::new(Mutex::new(journal))),
        }
    }

    pub fn create_server_room(&self, room: &Room) -> Result<Self> {
        let bound = self.bind(&room.id, 0, 0, 0, Vec::new());
        bound.save(room)?;
        Ok(bound)
    }

    pub fn load_server_room(&self, id: &str) -> Result<(Self, Room)> {
        let path = self.room_path(id);
        let Some((s, last)) = self.state(id)? else {
            let room = read_room(&path)?;
            ensure!(room.id == id, "room ID mismatch");
            let n = room.messages.len();
            return Ok((self.bind(id, n, n, 0, Vec::new()), room));
        };
        let mut room = s.room;
        if s.base > 0 {
            let original = read_room(&path)?;
            ensure!(
                original.id == id && original.messages.len() == s.base,
                "server room base changed"
            );
            room.messages = original.messages;
        }
        if s.bytes > 0 {
            let log = File::open(path.with_extension("jsonl"))?;
            ensure!(
                log.metadata()?.len() >= s.bytes,
                "truncated server message log"
            );
            let input = BufReader::new(log.take(s.bytes));
            for msg in serde_json::Deserializer::from_reader(input).into_iter::<Message>() {
                let msg = msg?;
                ensure!(msg.seq == room.messages.len() + 1, "invalid log sequence");
                room.messages.push(msg);
            }
        }
        ensure!(
            room.messages.len() == s.count && room.next_seq == room.messages.len() + 1,
            "incomplete room transcript"
        );
        for (m, spans) in room.members.iter_mut().zip(s.seen) {
            let mut previous = 0;
            for (start, end) in spans {
                ensure!(
                    previous < start && start <= end && end <= s.count,
                    "invalid seen range"
                );
                m.seen_seqs.extend(start..=end);
                previous = end;
            }
        }
        room.upgrade_agent_slots();
        Ok((self.bind(id, s.base, s.count, s.bytes, last), room))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{MessageTarget, PermissionMode, ProviderKind};

    fn fixture() -> (RoomStore, Room) {
        let dir = std::env::temp_dir().join(format!("mbs-journal-{}", uuid::Uuid::new_v4()));
        let room = Room::new(
            "/tmp".into(),
            vec![Member::new("codex".into(), ProviderKind::Codex)],
            PermissionMode::ReadOnly,
        );
        (RoomStore::new(dir).unwrap(), room)
    }

    fn append(room: &mut Room, text: &str, error: bool) {
        room.push_message(
            "You".into(),
            None,
            text.into(),
            vec![],
            MessageTarget::All,
            error,
        );
    }

    #[test]
    fn legacy_base_is_immutable_and_delivery_gaps_survive_reload() {
        let (store, mut room) = fixture();
        append(&mut room, "讨论\nstart", false);
        append(&mut room, "partial", true);
        room.members[0].seen_seqs.insert(1);
        let path = store.save(&room).unwrap();
        let original = fs::read(&path).unwrap();
        let id = room.id.clone();
        let summary = store.server_summary(&id).unwrap();
        assert_eq!(summary.messages, 2);
        assert_eq!(summary.status, "error");
        let (bound, mut room) = store.load_server_room(&id).unwrap();
        append(&mut room, "added", false);
        room.members[0].seen_seqs.insert(3);
        bound.save(&room).unwrap();
        let log = path.with_extension("jsonl");
        let bytes = fs::read(&log).unwrap();
        assert_eq!(bytes.iter().filter(|&&b| b == b'\n').count(), 1);
        room.members[0].session_id = Some("native-id".into());
        bound.save(&room).unwrap();
        bound.save(&room).unwrap();
        assert_eq!(fs::read(&log).unwrap(), bytes);
        assert_eq!(fs::read(&path).unwrap(), original);
        assert_eq!(store.server_ids().unwrap().len(), 1);
        let summary = store.server_summary(&id).unwrap();
        assert_eq!(summary.messages, 3);
        assert_eq!(summary.status, "idle");
        let (_, loaded) = store.load_server_room(&id).unwrap();
        assert_eq!(
            serde_json::to_value(loaded).unwrap(),
            serde_json::to_value(room).unwrap()
        );
        fs::remove_dir_all(store.rooms_dir).unwrap();
    }

    #[test]
    fn incomplete_append_is_ignored_then_replaced_and_truncation_is_rejected() {
        let (store, mut room) = fixture();
        let bound = store.create_server_room(&room).unwrap();
        append(&mut room, "first", false);
        bound.save(&room).unwrap();
        let id = room.id.clone();
        let log = store.room_path(&id).with_extension("jsonl");
        let bytes = fs::read(&log).unwrap();
        OpenOptions::new()
            .append(true)
            .open(&log)
            .unwrap()
            .write_all(b"{\"seq\":2")
            .unwrap();
        let (reloaded, mut restored) = store.load_server_room(&id).unwrap();
        assert_eq!(restored.messages.len(), 1);
        append(&mut restored, "second", false);
        reloaded.save(&restored).unwrap();
        assert!(fs::read(&log).unwrap().starts_with(&bytes));
        assert_eq!(
            store.load_server_room(&id).unwrap().1.messages[1].text,
            "second"
        );
        fs::write(&log, bytes).unwrap();
        assert!(store.load_server_room(&id).is_err());
        append(&mut restored, "third", false);
        assert!(reloaded.save(&restored).is_err());
        assert!(reloaded.unsaved());
        fs::remove_dir_all(store.rooms_dir).unwrap();
    }

    #[test]
    fn failed_state_commit_can_be_retried_without_duplicates() {
        let (store, mut room) = fixture();
        let bound = store.create_server_room(&room).unwrap();
        let tmp = store.room_path(&room.id).with_extension("state.tmp");
        fs::create_dir(&tmp).unwrap();
        append(&mut room, "pending", false);
        assert!(bound.save(&room).is_err());
        assert!(bound.unsaved());
        assert!(store
            .load_server_room(&room.id)
            .unwrap()
            .1
            .messages
            .is_empty());
        fs::remove_dir(tmp).unwrap();
        bound.save(&room).unwrap();
        assert!(!bound.unsaved());
        assert_eq!(
            store.load_server_room(&room.id).unwrap().1.messages.len(),
            1
        );
        fs::remove_dir_all(store.rooms_dir).unwrap();
    }
}
