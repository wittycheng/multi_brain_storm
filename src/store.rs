mod memory;
mod journal;
use crate::model::Room;
use anyhow::{Context, Result};
pub use journal::Summary;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Clone)]
pub struct RoomStore {
    rooms_dir: PathBuf,
    // Only the live server instance for a single room uses a journal.
    journal: Option<Arc<Mutex<journal::Journal>>>,
}

impl RoomStore {
    pub fn home() -> Result<PathBuf> {
        let base = if let Ok(custom) = std::env::var("MBS_HOME") {
            PathBuf::from(custom)
        } else {
            dirs::home_dir()
                .context("cannot determine home directory")?
                .join(".mbs")
        };
        Ok(base)
    }

    pub fn default_store() -> Result<Self> {
        Self::new(Self::home()?.join("rooms"))
    }

    pub fn new(rooms_dir: PathBuf) -> Result<Self> {
        fs::create_dir_all(&rooms_dir)
            .with_context(|| format!("failed to create rooms dir {}", rooms_dir.display()))?;
        Ok(Self {
            rooms_dir,
            journal: None,
        })
    }

    pub fn room_path(&self, id: &str) -> PathBuf {
        self.rooms_dir.join(format!("{id}.json"))
    }

    pub fn save(&self, room: &Room) -> Result<PathBuf> {
        if let Some(journal) = &self.journal {
            return journal.lock().unwrap().save(room);
        }
        let target = self.room_path(&room.id);
        let tmp = self.rooms_dir.join(format!(".{}.json.tmp", room.id));
        let json = serde_json::to_string_pretty(room)?;
        fs::write(&tmp, json).with_context(|| format!("failed to write {}", tmp.display()))?;
        fs::rename(&tmp, &target).with_context(|| {
            format!("failed to rename {} -> {}", tmp.display(), target.display())
        })?;
        Ok(target)
    }

    pub fn load(&self, id_or_prefix: &str) -> Result<Room> {
        let exact = self.room_path(id_or_prefix);
        if exact.exists() {
            return read_room(&exact);
        }
        let rooms = self.list()?;
        let matches: Vec<Room> = rooms
            .into_iter()
            .filter(|r| r.id.starts_with(id_or_prefix))
            .collect();
        match matches.len() {
            1 => Ok(matches.into_iter().next().unwrap()),
            0 => anyhow::bail!("room not found: {id_or_prefix}"),
            _ => anyhow::bail!("ambiguous room prefix: {id_or_prefix}"),
        }
    }

    pub fn list(&self) -> Result<Vec<Room>> {
        let mut rooms = Vec::new();
        if !self.rooms_dir.exists() {
            return Ok(rooms);
        }
        for entry in fs::read_dir(&self.rooms_dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            if path
                .file_name()
                .and_then(|s| s.to_str())
                .map(|s| s.starts_with('.'))
                .unwrap_or(false)
            {
                continue;
            }
            if let Ok(room) = read_room(&path) {
                rooms.push(room);
            }
        }
        rooms.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        Ok(rooms)
    }
}

fn read_room(path: &Path) -> Result<Room> {
    let content =
        fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))?;
    let room: Room = serde_json::from_str(&content)
        .with_context(|| format!("failed to parse {}", path.display()))?;
    Ok(room)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Member, MessageTarget, ProviderKind};

    #[test]
    fn roundtrip_save_and_load() {
        let dir = std::env::temp_dir().join(format!("mbs_test_{}", uuid::Uuid::new_v4()));
        let store = RoomStore::new(dir.clone()).unwrap();
        let mut room = Room::new(
            "/tmp/demo".into(),
            vec![
                Member::new("codex".into(), ProviderKind::Codex),
                Member::new("agy".into(), ProviderKind::Agy),
            ],
            crate::model::PermissionMode::ReadOnly,
        );
        room.push_message(
            "You".into(),
            None,
            "Compare two designs".into(),
            vec![],
            MessageTarget::All,
            false,
        );
        store.save(&room).unwrap();

        let loaded = store.load(&room.id).unwrap();
        assert_eq!(loaded.id, room.id);
        assert_eq!(loaded.title, "Compare two designs");
        assert_eq!(loaded.messages.len(), 1);
        assert_eq!(store.list().unwrap().len(), 1);

        let _ = fs::remove_dir_all(dir);
    }
}
