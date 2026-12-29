# Server rooms over SSH

One person can control several rooms from multiple terminals and use agents on different computers. The server owns the transcript, the order of speakers, and the active turns. The client handles typing, scrolling, Markdown and math locally. A worker lets a second computer run selected native CLIs in its own project directory.

Plain `mbs` still runs standalone. Build the same revision on every machine with `cargo build --release --locked`. The examples assume the binary is named `mbs` and is on your PATH.

## Start a server and connect

Run this in a persistent terminal on the machine where your main project and CLI sessions live. Use a host and session type where running these programs is allowed.

```sh
mbs -C /path/to/project server
```

The server runs in the foreground. Keep that process alive, for example in an existing tmux session. Start the TUI in a different terminal.

```sh
mbs connect --new --agents codex,agy            # same machine
mbs connect my-host --new --agents codex,agy    # from a laptop over SSH
```

Use one of these commands. Each creates a separate read-only room. With no agent list the server detects installed CLIs. A directory given to `mbs connect my-host -C /path` is resolved on the server and creates a new room. Relative paths start at the server's launch directory.

Try `/discuss 3 Review the latest change and identify missing tests`. Press **Ctrl+Q** to leave, then check progress and return.

```sh
mbs remote --host my-host list
mbs connect my-host                      # latest room
mbs connect my-host --room ab12          # unique ID prefix
```

The SSH account must support non-interactive commands with `BatchMode=yes`. The client launches a small `mbs bridge` process via SSH without a PTY. The bridge relays standard I/O to a private Unix socket. The client requests no TCP listener, port forwarding or SSH agent forwarding. Keep shell startup output off stdout.

The bridge looks up `mbs` on the remote PATH, then tries `$HOME/.local/bin/mbs`. To test a second build alongside an existing install, specify its absolute or home-relative path, for example `mbs connect my-host --remote-bin .local/bin/mbs-next`. The same flag works for `worker` and `remote` before the subcommand. Use a path without spaces or shell expansion.

**On a cluster** the bridge must run on the same physical node as the server, even with a shared home directory. A load-balanced login alias can select a different node on each connection. Use a stable SSH destination where permitted. If the server runs in a scheduler allocation, use the site's approved way to reach that node. The client does not allocate nodes or start services automatically.

## Run agents on two machines

Suppose Codex is on the server and Agy is on your laptop. Log in to each native CLI on the machine where it runs. With the server running, start this on the laptop and leave it running independently of the TUI.

```sh
mbs worker mac --host my-host -C "$HOME/project" --agents agy
```

From another terminal on the laptop, check the worker and create a room.

```sh
mbs remote --host my-host workers
mbs connect my-host --new --agents codex,review=agy@mac
```

Each member has the form `[alias=]provider[@worker]`. For two Codex sessions you could use `server=codex,laptop=codex@mac`. The worker name and canonical directory are saved with the member. Keep names unique and stable. An offline worker, a changed directory or a permission mismatch fails the turn. The server never runs that turn locally as a fallback.

- Use `@review` to select the laptop agent. To add it to an existing idle room, use `/add agy@mac review`.
- `/sessions` shows the mapping from display aliases to anonymous names and the native resume commands. You can also run `mbs remote --host my-host send "$room" /sessions`. Before the first turn, `/attach review SESSION_ID` binds an existing native session on that worker. Avoid concurrent writers to one native session.
- Code, files and Git state stay on their respective machines. Synchronize checkouts separately if both agents need to inspect the same revision.
- Workers support Codex, Agy and Claude. ACP commands run on the server. Worker permission defaults to `ro`. To allow workspace edits, explicitly start the worker with `--max-perm workspace` and select that permission for the relevant turn. `/exec` normally requests workspace access. Use `/exec review ro Inspect the change` for a read-only worker.
- The cap limits which native CLI permission mode mbs requests. Actual isolation depends on the CLI and its environment. Only connect workers to your own trusted server. Anyone with control of that account can send prompts and operate its agents.

## Persistent agents and fallback

Read-only server turns use a persistent Codex app-server over stdio or an Agy process with stream-json input and output. This applies on the server and on connected workers. The server still waits for each speaker to finish before handing a discussion to the next member. A client can leave between updates without interrupting either process.

By default each agent expires after 55 minutes (3300 seconds) of inactivity following its last successful turn. Checking it out cancels the timer. A running turn has no idle deadline, even when the model or a tool is silent. Clearing the transcript cache after five minutes does not expire agents.

Each server and worker keeps at most eight idle agents. Adding a ninth retires the least recently used idle process early. On expiry MBS closes the child’s stdin and allows two seconds for it to exit before forced cleanup. This applies only to processes that MBS started. Exiting the server, losing a worker connection or reaching a scheduler time limit can end processes sooner. The idle timer does not limit total process lifetime.

These processes use additional memory outside the server. A process is eligible for reuse only for the same room, alias, native session, provider, directory, model and effort. The server and each worker log starts, reuse and fallback to stderr. Only attach a native session to one active writer at a time.

Set the timeout from 0 to 3600 seconds when starting the server. Zero forces one CLI invocation per turn. The setting follows jobs to workers.

```sh
mbs server --agent-idle-secs 60
mbs server --agent-idle-secs 0
```

- Standalone mode, writable turns, Claude and ACP keep their previous execution paths. Older workers can continue to execute one turn at a time.
- A failed handshake or a 60-second setup timeout falls back to the one-shot CLI before sending any user input. After submission, an interrupted or failed stream becomes an error in the room. MBS never automatically repeats that request.
- A hard stop requests a Codex turn interrupt or signals the Agy process and retires the process after at most 800 ms of grace. An idle expiry or restart also discards the live process. The next explicit turn uses the saved native session ID if available.

## Connected controls

| Action | Key or command |
|---|---|
| Leave turns running | Ctrl+Q, `/detach`, `/quit` |
| Switch rooms | `/rooms`, then arrows and Enter, or `/switch ID` |
| Create a room | `/new` or `/new codex,review=agy@mac` |
| Show workers | `/workers` |
| [Room memory](room-memory.md) | `/memory`, `/remember decision <text>`, `/forget <line>` |
| Independent answers, then peer review | `/blind [N] <topic>` (default 2 total rounds) |
| Ask or interject | Type a message and press Enter |
| Start alternating rounds | `/discuss 3 topic` |
| Finish the current discussion reply and stop | Esc or `/stop` |
| Interrupt immediately | Esc again at the stopping prompt, or Ctrl+C while busy |
| Stop a regular turn | Esc |
| Set model or effort | `/model alias value`, `/effort alias high` |
| Inspect commands | `/help` |

Switching rooms leaves other rooms running. Ctrl+C while idle detaches. Interactive native `/handoff` and the local session and model pickers are available in standalone mode. Connected clients use explicit session IDs and model names.

## Scripts

Omit `--host my-host` to use the local socket. A successful send confirms submission. Check the resulting transcript for completion or failure.

```sh
room=$(mbs remote --host my-host new --agents codex,agy)
mbs remote --host my-host send "$room" '/discuss 3 Investigate the flaky test'
mbs remote --host my-host show "$room"       # JSON snapshot and current output
mbs remote --host my-host stop "$room"       # finish the current speaker
mbs remote --host my-host stop "$room" --now # interrupt if still running
```

## Room storage and cache

The server scans filenames at startup. Opening a room loads its full transcript. Listing rooms uses small summaries. On the first listing after a restart, older JSON files without summaries are scanned one at a time. This can take longer on a network filesystem.

By default the server caches four recent rooms. Use `mbs server --cache-rooms 2` to reduce that target. When the cache fills, it releases the least recently used eligible room first. A sweep every 15 seconds also releases rooms idle for five minutes. Connected clients, active turns, pending discussions and unsaved changes keep rooms in memory even above the target. The limit counts rooms, so a single large active transcript can still use significant memory.

Under `$MBS_HOME/server/rooms/` each room can have three files.

- `ID.json` holds the original history for rooms created by an older server. The current server leaves this file intact.
- `ID.jsonl` contains newly appended messages. Each line holds one complete transcript entry, including error flags for interrupted replies.
- `ID.AGENTS.md` holds optional, human-curated long-term notes. Include this file when moving a room.
- `ID.state` stores room metadata, native session bindings, compressed delivery ranges, and the committed length of the message log. The server flushes new messages before replacing this file atomically. After a failed write it ignores any extra bytes past the committed length and replaces them on the next append.

Stop the server before copying a backup. Keep the whole directory together. Older binaries only read the original JSON and cannot see changes stored by this version. Standalone rooms keep their original JSON format.

## Recovery and privacy

- After a connection loss the TUI retries the same room ID and loads a fresh snapshot. Between snapshots each viewer receives appended messages and changes to live output. An unconfirmed command might have reached the server. Check history before sending again.
- Workers reconnect independently. A lost worker interrupts its in-flight turns and pauses the affected discussion. Check the native session for side effects before retrying. Interrupted replies are marked as errors and excluded from later prompts.
- Stopping the server with Ctrl+C or SIGTERM cancels active turns and saves rooms. Restarting restores saved transcripts and native session bindings. A server restart or allocation expiry ends running discussions. No jobs are automatically replayed.
- The server uses `$MBS_HOME/server/mbs.sock` and `$MBS_HOME/server/rooms/`. The default base is `~/.mbs`. Standalone rooms remain under `$MBS_HOME/rooms/`. If you override the base, use the same absolute path for the server and its bridge. One server owns each base. Its `server/` directory must be private and owned by your account (mode 0700).
- All clients share the same user identity and full room access. Mentions choose who answers. Other members can receive that message as context later. Prompts, replies, tool summaries, directory names and native session IDs can cross machines. Keep credentials and sensitive data out of discussions.

## Verify a build

```sh
cargo test --locked
cargo build --release --locked
python3 tests/remote.py target/release/mbs
```

The integration tests use temporary directories, mock native CLIs, a pseudo-terminal and a local SSH shim that runs the real bridge. They need no provider credentials or network access.

For a memory comparison, supply a baseline binary followed by the new release binary.

```sh
python3 tests/server_memory.py /path/to/baseline target/release/mbs > memory.csv
```

The benchmark runs three trials in temporary homes on macOS or Linux. Each row gives the server's median resident set size across seven samples, excluding clients and child processes. The large fixture has 100 rooms with 500 messages of 2 KiB each. One client opens all 100 in order, then runs 50 turns against a mock CLI. Startup time is measured until the socket appears.
