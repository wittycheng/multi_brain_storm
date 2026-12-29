# mbs — Multi-Brain Storm

[![CI](https://github.com/wittycheng/multi_brain_storm/actions/workflows/ci.yml/badge.svg)](https://github.com/wittycheng/multi_brain_storm/actions/workflows/ci.yml)
[![Release](https://github.com/wittycheng/multi_brain_storm/actions/workflows/release.yml/badge.svg)](https://github.com/wittycheng/multi_brain_storm/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

A lightweight, single-binary Rust terminal TUI for **human + multi-AI collaborative discussion** with **bidirectional native session reuse** across **Codex CLI** (`codex`), **Antigravity CLI** (`agy`), **Claude Code** (`claude`), and any **Agent Client Protocol (ACP)** coding agent (`opencode`, `dsh`, `gemini`, etc.).

Run `mbs` on its own, or use the [optional single-user room server](docs/remote.md) to keep discussions running after you disconnect. Both modes use the same binary. No web service, database, or port forwarding is required.

```sh
# On the machine hosting the project, in a persistent terminal
mbs -C /path/to/project server

# On your laptop, using your SSH configuration
mbs connect my-host --new --agents codex,agy
```

Read-only server discussions can [reuse Codex and Agy processes](docs/remote.md#persistent-agents-and-fallback) across turns for up to 55 minutes of idle time by default. Use `mbs server --agent-idle-secs 0` to launch a fresh CLI each turn.

The server loads transcripts on demand and caches four recently used rooms by default. See [room storage and cache settings](docs/remote.md#room-storage-and-cache).

Start `/discuss 3 Review the design`, then press **Ctrl+Q** to detach. Run `mbs connect my-host` to return to the latest room. You can also [bring an agent from your laptop into the room](docs/remote.md#run-agents-on-two-machines).

![mbs terminal demo](docs/demo.gif)

---

## Why `mbs`?

When you want two coding agents to debate a design or cross-check each other's work alongside you, existing tools tend to hit one of four friction points:

| Approach | Typical limitation | How `mbs` differs |
| --- | --- | --- |
| **MCP sub-agent calls** (Agent A calls Agent B) | Agent B's replies are buried inside tool calls; hard for you to join the debate or resume Agent B's session later | Every agent speaks visibly in one shared room; you can address everyone, `@mention` subsets, or interject mid-discussion |
| **Web / Electron orchestrators** (T3 Code, Orca, etc.) | Heavy runtime, web server + port forwarding over SSH, conversation history locked inside a third-party DB | Single Rust binary with standalone and server modes. SSH carries room updates over standard I/O |
| **`tmux` pane wrappers** (Claude Squad, etc.) | Each agent lives in an isolated pane with no shared context or turn coordination | Shared room transcript incrementally synced (`seen_seqs`) into each agent's native session |
| **API-key frameworks** (AutoGen, CrewAI, LangGraph) | Require raw API keys and rebuild coding harnesses from scratch | Reuses your existing CLI subscriptions, local tools, sandboxes, and native sessions |

---

## Key Features

- **Bidirectional native session reuse**:
  - **On entry**: attach existing native sessions (`/attach` or `--codex <id> --agy <id> --claude <id>`) so agents bring prior context straight into the room.
  - **On exit**: every turn runs against each CLI's real `session_id`, so you can resume completed turns with `codex resume <id>`, `agy -r <id>`, `claude --resume <id>`, or ACP `session/load`.
- **Safe read-only discussion → single-executor handoff**:
  - Rooms start in `ro` (read-only) by default. Let multiple agents debate freely, then run `/exec codex [mode] <task>` to let one agent execute alone while peers remain read-only, or `/handoff codex` to jump into the native interactive CLI and return to `mbs` with the latest summary synced back automatically.
  - Supports 4 permission levels (`ro`, `workspace`, `auto`, `yolo`) per room or per member (`/perm`), with an automatic sequential guard whenever 2+ members are writable.
- **[Long-term room memory](docs/room-memory.md)**:
  - Keep decisions, rules, evidence, rejected ideas and open questions in a room-specific Markdown file. Pin an answer with `/remember evidence #12`, review the file with `/memory`, or edit it directly. All members, including workers, receive the latest notes on their next task.
- **Blind review**:
  - `/blind What could go wrong with this migration?` asks all members independently, waits for every answer, then sends peers’ answers for a parallel review. Use `/blind 1 <topic>` for independent answers only, or specify up to 20 total rounds. Each round requests read-only access, even in a writable room.
  - You see replies live. Agents receive no same-round answers through MBS. The first round skips earlier unread room messages. Native session history and shared files still exist, so use fresh sessions for independent judgments. Interjections reach the next round. A failure prevents further rounds. Esc finishes the current round, and pressing it again interrupts outstanding work.
- **Autonomous multi-round discussion**:
  - `/discuss 3 [topic]` lets agents alternate turns responding directly to each other, with automatic `[CONVERGED]` early stopping, live human interjection (just type and press Enter), and two-stage stopping. Press `Esc` once to finish the current reply without starting another speaker. Once the stopping notice appears, press `Esc` again to interrupt immediately.
- **Live model & reasoning effort picker**:
  - Select at launch (`mbs -m` or `--codex-model` / `--codex-effort`) or switch mid-conversation with `/model` without breaking native session continuity.
- **Terminal Markdown & LaTeX math rendering**:
  - Renders headings, bold/italic/code/links, fenced code blocks, lists, blockquotes, CJK-aligned tables, and highlighted `$...$` / `$$...$$` math (Unicode rendering via `latex-to-unicode`, plus `/math` toggle to highlighted raw LaTeX).
- **Universal ACP support + auto-detection**:
  - Automatically detects installed CLIs on startup (`codex`, `agy`, `claude`, `opencode`, `dsh`, `gemini`), or plug in any ACP stdio server via `--acp "alias=cmd args"` / `/add acp`, with automatic model discovery, mode/permission mapping, and `session/list` / `session/load` reuse.

---

## Supported Agents

| Agent | Integration | Session Reuse | Model Discovery | Interactive `/handoff` | Status |
| --- | --- | --- | --- | --- | --- |
| **Codex CLI** (`codex`) | Native CLI | Bidirectional (`codex resume`) | Live (`models_cache.json`) | Yes (+ auto-sync) | Verified |
| **Antigravity CLI** (`agy`) | Native CLI & ACP | Bidirectional (`agy -r`) | Live (`agy models`) | Yes (+ auto-sync) | Verified |
| **Claude Code** (`claude`) | Native CLI | Bidirectional (`claude --resume`) | Built-in presets | Yes | Experimental (community-tested) |
| **OpenCode / DeepSeek `dsh` / Gemini CLI / Any ACP server** | Generic **ACP** (JSON-RPC 2.0 stdio) | `session/resume` / `session/load` / `session/list` | Live (`session/new`) | Use `/exec` | Verified against ACP v1 (`agy acp`) |

> **Note on Claude Code**: `src/provider/claude.rs` follows Claude Code's documented `--output-format stream-json --resume` interface and builds/passes unit checks, but has not yet been end-to-end verified against a live subscription. Bug reports and PRs from Claude Code users are very welcome.

---

## Installation

### One-line install (macOS & Linux x86_64)

```sh
curl -fsSL https://raw.githubusercontent.com/wittycheng/multi_brain_storm/main/install.sh | sh
```

Installs to `~/.local/bin/mbs` (override via `MBS_INSTALL_DIR=...`, or pin a release via `MBS_VERSION=v0.1.0`).

### Prebuilt binaries (manual download)

Download an archive directly from [GitHub Releases](https://github.com/wittycheng/multi_brain_storm/releases):

- `mbs-macos-arm64.tar.gz` (Apple Silicon macOS)
- `mbs-macos-x86_64.tar.gz` (Intel macOS)
- `mbs-linux-x86_64-musl.tar.gz` (Static Linux x86_64 binary — zero libc dependency, works on RHEL/Ubuntu/HPC nodes)

Extract `mbs` to a directory on your `PATH` (for example `~/.local/bin/mbs`).

### Build from source

Requires Rust (2021 edition, `rustc >= 1.75`):

```sh
git clone https://github.com/wittycheng/multi_brain_storm.git
cd multi_brain_storm
cargo build --release
mkdir -p ~/.local/bin
rm -f ~/.local/bin/mbs && cp target/release/mbs ~/.local/bin/mbs
```

*(On Apple Silicon macOS, remove the existing binary with `rm -f` before copying a newly compiled binary so macOS does not reuse a stale code-signature cache on the old inode.)*

### Cross-compile static Linux binary (for SSH / HPC clusters)

```sh
# From Linux (with musl-tools installed):
rustup target add x86_64-unknown-linux-musl
cargo build --release --target x86_64-unknown-linux-musl

# From macOS (using cargo-zigbuild):
cargo zigbuild --release --target x86_64-unknown-linux-musl
scp target/x86_64-unknown-linux-musl/release/mbs your-server:~/.local/bin/mbs
```

---

## Quickstart

Check which agent CLIs are available on your machine:

```sh
mbs doctor
```

Start a read-only collaborative room (auto-detects up to 2 installed CLIs):

```sh
mbs
```

Common launch options:

```sh
mbs -m                                           # Open model & reasoning effort picker on launch
mbs --agents codex,claude                        # Explicitly choose native providers
mbs --codex-perm workspace                       # Codex writable, peer stays read-only reviewer
mbs --acp "opencode=opencode acp"                # Add any ACP server alongside detected CLIs
mbs --agents "" --acp "opencode=opencode acp"    # Start with only ACP agent(s)
mbs acp-test -- opencode acp                     # Probe an ACP server's modes, models, and sessions
mbs --codex-model gpt-5.4 --codex-effort xhigh   # Override initial model and reasoning effort
mbs --attach                                     # Pick existing native sessions to attach on launch
mbs --resume [room_id]                           # Open saved room picker or resume a specific room
mbs rooms | sessions | models | doctor           # Non-TUI inspection utilities
```

---

## In-TUI Commands & Shortcuts

| Input / Command | Description |
| --- | --- |
| `<message>` | Send to all members (or interject while `/discuss` is running) |
| `@codex <msg>` / `@codex @agy <msg>` | Address one or multiple specific members |
| `/memory [show\|init\|path]` | Inspect, create or locate this room’s Markdown memory |
| `/remember [category] <text or #seq>` | Save a note or pin a successful message |
| `/forget <line>` | Remove a bullet by its line number in `/memory` |
| `/blind [N] <topic>` | Independent answers followed by peer review (default 2 total rounds) |
| `/discuss [N] [topic]` (`/d`) | Run `N` alternating agent-to-agent rounds (default `1`, stops early on `[CONVERGED]`) |
| `/exec <alias> [ro\|workspace\|auto\|yolo] <task>` (`/run`) | Single-executor task run (defaults to `workspace`) |
| `/handoff <alias> [mode] [note]` (`/takeover`) | Suspend `mbs`, open native interactive CLI, return to `mbs` on exit (auto-syncs latest reply for Codex/Agy) |
| `/perm <mode>` / `/perm <alias> <mode\|inherit>` | Set room or per-member permission (`ro`, `workspace`, `auto`, `yolo`) |
| `/model` (`/models`, `/m`) | Interactive model & effort picker (`Tab` switch member, `←/→` effort, `Space` apply+next, `Enter` apply) |
| `/attach` (`/a`) | Attach existing Codex / Agy / Claude / ACP sessions to room members |
| `/rooms` (`/r`) | Switch between saved rooms |
| `/sessions` (`/s`) | Print native CLI resume commands for every member in the current room |
| `/mode [par\|seq]` | Toggle parallel vs. sequential dispatch for multi-member turns |
| `/add <codex\|agy\|claude> [alias]` | Add a native CLI member to the room |
| `/add acp [alias --] <cmd...>` | Add any ACP agent dynamically to the room |
| `/remove <alias>` | Remove a member from the room |
| `/math` | Toggle rendered Unicode math vs. highlighted raw LaTeX |
| `/stop` / `Esc` | Stop after the current speaker in `/discuss` or the current round in `/blind`. Repeat to interrupt immediately. Outside discussion, cancel immediately. |
| `Ctrl+C` | Cancel active turns immediately, or quit if idle |
| `Ctrl+Q` / `/quit` | Stop scheduling turns, save the room and quit. Allow active replies up to 3 seconds to finish. |
| `/help` | Open help |

**Editing & navigation**: `Enter` sends, `Shift+Enter` or `Ctrl+J` inserts a newline, `PageUp`/`PageDown` or mouse wheel scrolls the transcript, `End` jumps to bottom.

---

## How It Works

1. **Incremental Room Sync (`seen_seqs`)**: Standalone room state is saved as plain JSON under `~/.mbs/rooms/<room_id>.json`. Each member tracks `seen_seqs`, so on every turn it receives only the new messages from you and other agents since its previous turn, appended directly into its own native CLI session.
2. **Per-Turn Subprocess Isolation**: Each turn runs in a separate CLI process or ACP stdio session with its own model, effort and sandbox settings. A normal stop lets the current speaker finish and save its native session.
3. **Interrupted replies**: The room keeps partial output as an error for review. It does not count toward convergence, mark messages as seen, or enter another agent’s prompt. This only controls the shared transcript. Each CLI manages its own native history.

When quitting, press `Esc` or `Ctrl+Q` again to skip the wait. After cancellation, mbs waits up to one more second for final events and saves any partial text it received. If the OS kills mbs outright, `mbs --resume` can only recover the last saved room snapshot.

---

## License

[MIT](LICENSE)
