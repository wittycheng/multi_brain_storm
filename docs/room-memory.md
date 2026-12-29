# Room memory

Keep a short Markdown reference for a room, following the idea of [AGENTS.md](https://developers.openai.com/codex/guides/agents-md/). Each room has its own file. Two rooms in the same checkout can have different instructions and research notes. MBS leaves project and global agent configuration alone.

## Example

```text
/remember rule Report uncertainty and cite the experiment ID.
/remember decision Keep the optimizer fixed across ablations.
/remember rejected Run 7 had train/test leakage.
/remember question Does the effect survive a new seed?
/blind Which experiment should we run next?
/memory
```

To pin a particular reply, read its message number in the transcript. For example, `/remember evidence #3` copies message 3 with its author and source number. The file and `/memory` retain the display alias, for example `(Einstein #3)`. In the prompt MBS renders that citation as `(Agent-A #3)` using the author at the time of the reply. Names in the reply itself remain unchanged. MBS rejects failed or interrupted replies. It flattens a pinned reply to one line. Check the text before pinning it. If a reply includes speculation or code, write a short note in your own words instead.

The categories are `rule`, `decision`, `rejected`, `evidence`, `question` and `note`. Unlabelled text becomes a note. Only explicit changes persist. MBS makes no extra model calls to choose memories.

## Manage the file

- `/memory` prints the current file with line numbers. `/forget 3` removes the bullet on **file line 3**. Check the numbers again after editing. Deletion leaves earlier transcripts, displayed notes and native session history intact.
- `/memory path` prints the path. The first note creates the file. Use `/memory init` to create it before editing. You can add Markdown sections by hand. Keep it under 8192 UTF-8 bytes. MBS rejects oversized updates and refuses to send a task if it cannot read the current file.
- Standalone files live at `$MBS_HOME/rooms/ID.AGENTS.md`. Server rooms use `$MBS_HOME/server/rooms/ID.AGENTS.md` on the coordinator. The default base is `~/.mbs`. Back up the file alongside the room. Edit while idle and use one writer at a time.

For a server room, the TUI commands work directly. A headless client can use `mbs remote send ROOM '/memory'` and `mbs remote send ROOM '/remember decision Use seed 42'`.

## Delivery and privacy

MBS reads the file at the start of each new task. It freezes the snapshot for the whole discussion, including all blind rounds. Edits on disk apply to the next task. In-app edits require an idle room. Notes are common background even during blind review, so keep prior opinions out of the file when independence matters.

The first successful delivery to a member's native session is remembered in the running room. Unchanged notes are skipped on later turns, including the second round of a blind review. Changed notes, a new session, a room reload or a server restart trigger fresh delivery. Failed turns do not acknowledge new notes. Agents without native session IDs receive the snapshot on every turn. The ordinary unread transcript still applies.

All room members can receive these notes, including remote workers. Notes are stored as plaintext and can become part of provider history. Keep secrets out of the file. A note cannot grant CLI permissions.
