//! A room's notes live beside its transcript, outside the project checkout.
use super::RoomStore;
use anyhow::{ensure, Context, Result};
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;

pub(crate) const LIMIT: usize = 8192;

impl RoomStore {
    pub(crate) fn memory_path(&self, id: &str) -> Result<PathBuf> {
        ensure!(
            !id.is_empty()
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
            "invalid memory room ID"
        );
        Ok(self.rooms_dir.join(format!("{id}.AGENTS.md")))
    }

    pub(crate) fn load_memory(&self, id: &str) -> Result<Option<String>> {
        let path = self.memory_path(id)?;
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(
                (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
            )
            .open(&path)
        {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
        };
        ensure!(file.metadata()?.is_file(), "memory must be a regular file");
        let mut bytes = Vec::new();
        file.take((LIMIT + 1) as u64).read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() <= LIMIT,
            "room memory exceeds {LIMIT} bytes. Edit {}",
            path.display()
        );
        let text = String::from_utf8(bytes).context("room memory must be UTF-8")?;
        ensure!(
            !text
                .chars()
                .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t')),
            "invalid control character in room memory"
        );
        Ok(Some(text))
    }

    pub(crate) fn save_memory(&self, id: &str, before: Option<&str>, text: &str) -> Result<()> {
        ensure!(
            text.len() <= LIMIT,
            "room memory exceeds {LIMIT} bytes. Shorten the note or remove older entries."
        );
        ensure!(
            !text
                .chars()
                .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t')),
            "invalid control character in room memory"
        );
        let path = self.memory_path(id)?;
        let tmp = self
            .rooms_dir
            .join(format!(".{}.tmp", uuid::Uuid::new_v4()));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        let result = (|| -> Result<()> {
            file.write_all(text.as_bytes())?;
            file.sync_all()?;
            ensure!(
                self.load_memory(id)?.as_deref() == before,
                "room memory changed. Review /memory and retry."
            );
            fs::rename(&tmp, &path)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(tmp);
        }
        result
    }
}
