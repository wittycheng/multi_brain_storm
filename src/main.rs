mod app;
mod markdown;
mod model;
mod models;
mod provider;
mod remote;
mod sessions;
mod store;
mod ui;

use crate::app::App;
use crate::model::{HandoffRequest, Member, PermissionMode, ProviderKind, Room};
use crate::models::discover_models;
use crate::provider::acp::probe_acp;
use crate::provider::{execute_turn, TurnRequest, DEFAULT_AGENT_IDLE_SECS, MAX_AGENT_IDLE_SECS};
use crate::sessions::{
    discover_agy_sessions, discover_all_sessions, discover_codex_sessions,
    latest_agy_assistant_message, latest_codex_assistant_message,
};
use crate::store::RoomStore;
use anyhow::Result;
use clap::{Parser, Subcommand};
use crossterm::event::{
    DisableMouseCapture, EnableMouseCapture, Event, EventStream, KeyEventKind, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use futures::StreamExt;
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;
use std::collections::HashSet;
use std::io;
use std::process::Command as StdCommand;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::{self, Instant, MissedTickBehavior};

const STREAM_FRAME: Duration = Duration::from_millis(33);
const STREAM_BATCH: usize = 128;

#[derive(Parser, Debug)]
#[command(
    name = "mbs",
    version,
    about = "Lightweight terminal TUI for multi-agent collaborative discussion with native session reuse"
)]
struct Cli {
    /// Resume a saved room by ID/prefix, or open the room picker if no ID is passed
    #[arg(short = 'r', long = "resume", num_args = 0..=1, default_missing_value = "")]
    resume: Option<String>,

    /// Open the existing-session attach picker immediately on launch
    #[arg(short = 'a', long = "attach")]
    attach: bool,

    /// Open the interactive model & effort picker immediately on launch
    #[arg(short = 'm', long = "models")]
    pick_models: bool,

    /// Comma-separated initial providers (e.g. codex,claude or codex,agy; omit to auto-detect installed CLIs, pass "" to use only --acp)
    #[arg(long = "agents")]
    agents: Option<String>,

    /// Add any ACP-compatible agent CLI (repeatable), e.g. --acp "opencode=opencode acp" or --acp "dsh=dsh --acp"
    #[arg(long = "acp")]
    acp_agents: Vec<String>,

    /// Room default permission mode: ro, workspace, auto, yolo (default: ro)
    #[arg(long = "perm")]
    perm: Option<String>,

    /// Directly attach an existing Codex session UUID
    #[arg(long = "codex")]
    codex_session: Option<String>,

    /// Initial model override for Codex (e.g. gpt-5.4)
    #[arg(long = "codex-model")]
    codex_model: Option<String>,

    /// Initial reasoning effort for Codex (e.g. low, medium, high, xhigh, max)
    #[arg(long = "codex-effort")]
    codex_effort: Option<String>,

    /// Per-member permission override for Codex (ro, workspace, auto, yolo)
    #[arg(long = "codex-perm")]
    codex_perm: Option<String>,

    /// Directly attach an existing Agy conversation UUID
    #[arg(long = "agy")]
    agy_session: Option<String>,

    /// Initial model override for Agy (e.g. gemini-2.5-pro)
    #[arg(long = "agy-model")]
    agy_model: Option<String>,

    /// Initial reasoning effort for Agy
    #[arg(long = "agy-effort")]
    agy_effort: Option<String>,

    /// Per-member permission override for Agy (ro, workspace, auto, yolo)
    #[arg(long = "agy-perm")]
    agy_perm: Option<String>,

    /// Directly attach an existing Claude session UUID
    #[arg(long = "claude")]
    claude_session: Option<String>,

    /// Initial model override for Claude
    #[arg(long = "claude-model")]
    claude_model: Option<String>,

    /// Initial reasoning effort for Claude
    #[arg(long = "claude-effort")]
    claude_effort: Option<String>,

    /// Per-member permission override for Claude (ro, workspace, auto, yolo)
    #[arg(long = "claude-perm")]
    claude_perm: Option<String>,

    /// Working directory for the collaborative room (defaults to current directory)
    #[arg(short = 'C', long = "cwd")]
    cwd: Option<String>,

    /// Shortcut for --perm workspace (backward compatibility)
    #[arg(long = "allow-write")]
    allow_write: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Run a private, single-user room server in the foreground
    Server {
        /// Number of recent rooms to cache. Open and running rooms stay pinned.
        #[arg(long, default_value_t = 4)]
        cache_rooms: usize,
        /// Idle seconds after each read-only Codex/Agy turn (default 55 minutes). Zero disables reuse.
        #[arg(long, default_value_t = DEFAULT_AGENT_IDLE_SECS,
              value_parser = clap::value_parser!(u64).range(0..=MAX_AGENT_IDLE_SECS))]
        agent_idle_secs: u64,
    },
    /// Open the local TUI against a server on this machine or an SSH host
    Connect(remote::Connect),
    /// List, create, inspect or control server rooms without a terminal
    Remote(remote::Control),
    /// Offer native agents from this machine to a trusted room server
    Worker(remote::Worker),
    /// Relay standard I/O to the local private server socket (SSH transport)
    #[command(hide = true)]
    Bridge,
    /// List saved collaborative rooms and their bound native sessions
    Rooms,
    /// List discoverable native Codex / Agy / Claude sessions
    Sessions {
        /// Filter by provider (codex, agy, claude)
        #[arg(short, long)]
        provider: Option<String>,
        /// Maximum sessions to show
        #[arg(short, long, default_value_t = 25)]
        limit: usize,
    },
    /// List available models discovered from local Codex cache and `agy models`
    Models {
        /// Filter by provider (codex, agy, claude)
        #[arg(short, long)]
        provider: Option<String>,
    },
    /// Check installed CLI providers (codex, agy, claude)
    Doctor,
    /// Test any ACP stdio server (handshake, models, modes, sessions, optional live prompt)
    AcpTest {
        /// Optional one-shot prompt to send after handshake
        #[arg(short, long)]
        prompt: Option<String>,
        /// Command and arguments to start the ACP server (e.g. `mbs acp-test -- opencode acp`)
        #[arg(required = true, trailing_var_arg = true)]
        cmd: Vec<String>,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    // Each SSH client has its own relay. Avoid a runtime per CPU on large hosts.
    if matches!(cli.command, Some(Commands::Bridge)) {
        return remote::bridge();
    }
    run(cli)
}

#[tokio::main]
async fn run(cli: Cli) -> Result<()> {
    let store = RoomStore::default_store()?;
    let cwd = match &cli.cwd {
        Some(dir) => dir.clone(),
        None => std::env::current_dir()?.to_string_lossy().to_string(),
    };

    if let Some(cmd) = cli.command {
        match cmd {
            Commands::Server {
                cache_rooms,
                agent_idle_secs,
            } => return remote::serve(&cwd, cache_rooms, agent_idle_secs).await,
            Commands::Bridge => unreachable!(),
            Commands::Connect(opts) => return remote::connect(opts, store).await,
            Commands::Remote(opts) => return remote::control(opts).await,
            Commands::Worker(opts) => return remote::worker(opts).await,
            Commands::Rooms => {
                let rooms = store.list()?;
                if rooms.is_empty() {
                    println!("No saved rooms yet. Run `mbs` to start one.");
                    return Ok(());
                }
                for r in rooms {
                    let members: Vec<String> = r
                        .members
                        .iter()
                        .map(|m| format!("{}:{}", m.alias, m.short_session()))
                        .collect();
                    println!(
                        "{}  {}  ({} msgs)  [{}]  {}",
                        r.id,
                        r.updated_at
                            .with_timezone(&chrono::Local)
                            .format("%Y-%m-%d %H:%M"),
                        r.messages.len(),
                        members.join(", "),
                        r.title
                    );
                }
                return Ok(());
            }
            Commands::Sessions { provider, limit } => {
                let pf = provider
                    .as_deref()
                    .and_then(ProviderKind::from_str_loose);
                let acp_cmds: Vec<Vec<String>> = cli
                    .acp_agents
                    .iter()
                    .filter_map(|s| parse_acp_spec(s).map(|(_, c)| c))
                    .collect();
                let list = discover_all_sessions(&cwd, &acp_cmds);
                let mut shown = 0;
                for s in list {
                    if let Some(filter) = pf {
                        if s.provider != filter {
                            continue;
                        }
                    }
                    let cwd_s = s.cwd.as_deref().unwrap_or("-");
                    println!(
                        "{:6}  {}  {}  {}  ({})",
                        s.provider.as_str(),
                        s.updated_label,
                        s.session_id,
                        s.title,
                        cwd_s
                    );
                    shown += 1;
                    if shown >= limit {
                        break;
                    }
                }
                if shown == 0 {
                    println!("No native sessions found.");
                }
                return Ok(());
            }
            Commands::Models { provider } => {
                let targets: Vec<ProviderKind> = match provider
                    .as_deref()
                    .and_then(ProviderKind::from_str_loose)
                {
                    Some(p) => vec![p],
                    None => {
                        let mut detected = Vec::new();
                        if is_binary_on_path("codex") {
                            detected.push(ProviderKind::Codex);
                        }
                        if is_binary_on_path("agy") {
                            detected.push(ProviderKind::Agy);
                        }
                        if is_binary_on_path("claude") {
                            detected.push(ProviderKind::Claude);
                        }
                        if detected.is_empty() {
                            vec![ProviderKind::Codex, ProviderKind::Agy, ProviderKind::Claude]
                        } else {
                            detected
                        }
                    }
                };
                for p in targets {
                    println!("=== {} ===", p.display_name());
                    for opt in discover_models(p) {
                        if opt.id == "default" {
                            continue;
                        }
                        println!("  {:<32}  {}", opt.id, opt.display_name);
                    }
                }
                return Ok(());
            }
            Commands::Doctor => {
                for bin in ["codex", "agy", "claude", "opencode", "dsh", "gemini"] {
                    match StdCommand::new(bin).arg("--version").output() {
                        Ok(out) if out.status.success() => {
                            let ver = String::from_utf8_lossy(&out.stdout)
                                .lines()
                                .next()
                                .unwrap_or("ok")
                                .trim()
                                .to_string();
                            println!("{bin:10} OK  ({ver})");
                        }
                        _ => println!("{bin:10} MISSING"),
                    }
                }
                return Ok(());
            }
            Commands::AcpTest { prompt, cmd } => {
                println!("Probing ACP server: {}", cmd.join(" "));
                let info = probe_acp(&cmd, &cwd).await.map_err(anyhow::Error::msg)?;
                println!("  protocolVersion : {}", info.protocol_version);
                println!("  modes           : {}", info.modes.join(", "));
                let model_count = info.models.len().saturating_sub(1);
                println!("  models          : {model_count} available");
                for m in info.models.iter().skip(1).take(6) {
                    println!("    - {:<30} {}", m.id, m.display_name);
                }
                if model_count > 6 {
                    println!("    ... (+{} more)", model_count - 6);
                }
                println!("  saved sessions  : {}", info.sessions.len());
                if let Some(p) = prompt {
                    println!("Sending test prompt...");
                    let (tx, mut rx) = mpsc::unbounded_channel();
                    let (_cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
                    let req = TurnRequest {
                        runtime: None,
                        alias: "acp-test".into(),
                        provider: ProviderKind::Acp,
                        cwd: cwd.clone(),
                        prompt: p,
                        session_id: None,
                        permission: PermissionMode::ReadOnly,
                        model: None,
                        effort: None,
                        acp_command: Some(cmd),
                    };
                    tokio::spawn(async move {
                        execute_turn(req, tx, cancel_rx).await;
                    });
                    while let Some(ev) = rx.recv().await {
                        match ev {
                            crate::model::StreamEvent::SessionId { session_id, .. } => {
                                println!("  sessionId       : {session_id}");
                            }
                            crate::model::StreamEvent::Finished {
                                final_text, error, ..
                            } => {
                                if let Some(e) = error {
                                    eprintln!("  error           : {e}");
                                    std::process::exit(1);
                                }
                                println!("  response        : {final_text}");
                                break;
                            }
                            _ => {}
                        }
                    }
                }
                return Ok(());
            }
        }
    }

    let mut open_rooms_on_start = false;
    let mut startup_note: Option<String> = None;
    let mut room = match cli.resume {
        Some(ref id) if !id.is_empty() => store.load(id)?,
        Some(_) => {
            open_rooms_on_start = true;
            let (r, note) = build_new_room(&cli, &cwd);
            startup_note = note;
            r
        }
        None => {
            let (r, note) = build_new_room(&cli, &cwd);
            startup_note = note;
            r
        }
    };

    if let Some(perm_str) = cli.perm.as_deref() {
        if let Some(perm) = PermissionMode::from_str_loose(perm_str) {
            room.set_default_permission(perm);
        }
    } else if cli.allow_write {
        room.set_default_permission(PermissionMode::Workspace);
    }

    apply_member_overrides(
        &mut room.members,
        ProviderKind::Codex,
        cli.codex_model.as_deref(),
        cli.codex_effort.as_deref(),
        cli.codex_perm.as_deref(),
    );
    apply_member_overrides(
        &mut room.members,
        ProviderKind::Agy,
        cli.agy_model.as_deref(),
        cli.agy_effort.as_deref(),
        cli.agy_perm.as_deref(),
    );
    apply_member_overrides(
        &mut room.members,
        ProviderKind::Claude,
        cli.claude_model.as_deref(),
        cli.claude_effort.as_deref(),
        cli.claude_perm.as_deref(),
    );

    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let (sessions_tx, mut sessions_rx) = mpsc::unbounded_channel();
    let (models_tx, mut models_rx) = mpsc::unbounded_channel();
    let mut app = App::new(store, room, event_tx, sessions_tx, models_tx);

    if let Some(note) = startup_note {
        app.push_system_note(note);
    }

    if open_rooms_on_start {
        app.open_rooms_modal();
    } else if cli.pick_models {
        app.open_model_picker(0);
    } else if cli.attach {
        app.open_attach_modal();
    }

    let orig_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen, DisableMouseCapture);
        orig_hook(info);
    }));

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut term_events = EventStream::new();
    let mut history = ui::TranscriptCache::default();
    let mut ticker = time::interval(Duration::from_millis(100));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut events = Vec::with_capacity(STREAM_BATCH);

    let run_res: Result<()> = 'run: loop {
        // Handle interactive CLI handoff (/handoff <alias>) by cleanly suspending TUI.
        if let Some(req) = app.pending_handoff.take() {
            drop(term_events);
            disable_raw_mode()?;
            execute!(
                terminal.backend_mut(),
                LeaveAlternateScreen,
                DisableMouseCapture
            )?;
            terminal.show_cursor()?;

            let (new_sid, summary, note) = run_interactive_handoff(&req);
            app.finish_handoff(&req.alias, new_sid, summary, note);

            enable_raw_mode()?;
            execute!(
                terminal.backend_mut(),
                EnterAlternateScreen,
                EnableMouseCapture
            )?;
            terminal.clear()?;
            term_events = EventStream::new();
        }

        let stream_deadline = Instant::now() + STREAM_FRAME;
        if let Err(e) = terminal.draw(|f| ui::render(f, &app, &mut history)) {
            break Err(e.into());
        }
        if app.ready_to_quit(Instant::now()) {
            break Ok(());
        }

        // Wait for a visible change. Never postpone the deadline when another
        // chunk arrives, or a continuous stream could starve the renderer.
        let mut stream_dirty = false;
        loop {
            tokio::select! {
                _ = ticker.tick(), if !app.active_turns.is_empty() => app.on_tick(),
                _ = time::sleep_until(stream_deadline), if stream_dirty => {}
                count = event_rx.recv_many(&mut events, STREAM_BATCH) => {
                    if count == 0 {
                        break 'run Ok(());
                    }
                    // Bound each batch so keyboard input and cancellation get a turn.
                    let finished = app.handle_stream_batch(events.drain(..));
                    if !finished && Instant::now() < stream_deadline {
                        stream_dirty = true;
                        continue;
                    }
                }
                Some(list) = sessions_rx.recv() => app.set_discovered_sessions(list),
                Some((provider, list)) = models_rx.recv() => {
                    app.set_discovered_models(provider, list);
                }
                maybe_term = term_events.next() => {
                    match maybe_term {
                        Some(Ok(Event::Key(key))) if key.kind != KeyEventKind::Release => {
                            app.handle_key(key);
                        }
                        Some(Ok(Event::Mouse(mouse))) => match mouse.kind {
                            MouseEventKind::ScrollUp => app.scroll_up(3),
                            MouseEventKind::ScrollDown => app.scroll_down(3),
                            _ => continue,
                        },
                        Some(Ok(Event::Resize(_, _))) => {}
                        Some(Err(e)) => break 'run Err(e.into()),
                        None => break 'run Ok(()),
                        _ => continue,
                    }
                }
            }
            break;
        }
    };

    let saved = app.finish_exit();
    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    )?;
    terminal.show_cursor()?;

    saved?;
    print_exit_summary(&app.room);

    run_res
}

fn run_interactive_handoff(req: &HandoffRequest) -> (Option<String>, Option<String>, String) {
    println!(
        "\n── Handing off to interactive {} [{}] (exit CLI to return to mbs) ──\n",
        req.alias,
        req.permission.badge()
    );

    let before_session_ids: HashSet<String> = if req.session_id.is_none() {
        match req.provider {
            ProviderKind::Codex => discover_codex_sessions()
                .into_iter()
                .map(|s| s.session_id)
                .collect(),
            ProviderKind::Agy => discover_agy_sessions()
                .into_iter()
                .map(|s| s.session_id)
                .collect(),
            ProviderKind::Claude | ProviderKind::Acp => HashSet::new(),
        }
    } else {
        HashSet::new()
    };

    let prev_assistant_msg = match req.provider {
        ProviderKind::Codex => req
            .session_id
            .as_deref()
            .and_then(latest_codex_assistant_message),
        ProviderKind::Agy => req
            .session_id
            .as_deref()
            .and_then(latest_agy_assistant_message),
        ProviderKind::Claude | ProviderKind::Acp => None,
    };

    let mut cmd = match req.provider {
        ProviderKind::Codex => {
            let mut c = StdCommand::new("codex");
            c.current_dir(&req.cwd);
            match req.permission {
                PermissionMode::ReadOnly => {
                    c.args(["-s", "read-only"]);
                }
                PermissionMode::Workspace => {
                    c.args(["-s", "workspace-write"]);
                }
                PermissionMode::Auto => {
                    c.args(["-s", "danger-full-access"]);
                }
                PermissionMode::Yolo => {
                    c.arg("--dangerously-bypass-approvals-and-sandbox");
                }
            }
            if let Some(model) = &req.model {
                c.args(["-m", model]);
            }
            if let Some(effort) = &req.effort {
                c.args(["-c", &format!("model_reasoning_effort=\"{effort}\"")]);
            }
            if let Some(sid) = &req.session_id {
                c.args(["resume", sid]);
            }
            if let Some(prompt) = &req.initial_prompt {
                c.arg(prompt);
            }
            c
        }
        ProviderKind::Agy => {
            let mut c = StdCommand::new("agy");
            c.current_dir(&req.cwd);
            match req.permission {
                PermissionMode::ReadOnly => {
                    c.args(["--mode", "plan"]);
                }
                PermissionMode::Workspace => {
                    c.args(["--mode", "accept-edits", "--sandbox"]);
                }
                PermissionMode::Auto => {
                    c.args(["--mode", "auto"]);
                }
                PermissionMode::Yolo => {
                    c.arg("--dangerously-skip-permissions");
                }
            }
            if let Some(model) = &req.model {
                c.args(["--model", model]);
            }
            if let Some(effort) = &req.effort {
                c.args(["--effort", effort]);
            }
            if let Some(sid) = &req.session_id {
                c.args(["--resume", sid]);
            }
            if let Some(prompt) = &req.initial_prompt {
                c.arg(format!("-i={prompt}"));
            }
            c
        }
        ProviderKind::Claude => {
            let mut c = StdCommand::new("claude");
            c.current_dir(&req.cwd);
            match req.permission {
                PermissionMode::ReadOnly => {
                    c.args(["--permission-mode", "plan"]);
                }
                PermissionMode::Workspace => {
                    c.args(["--permission-mode", "acceptEdits"]);
                }
                PermissionMode::Auto => {
                    c.args(["--permission-mode", "auto"]);
                }
                PermissionMode::Yolo => {
                    c.arg("--dangerously-skip-permissions");
                }
            }
            if let Some(model) = &req.model {
                c.args(["--model", model]);
            }
            if let Some(effort) = &req.effort {
                c.args(["--effort", effort]);
            }
            if let Some(sid) = &req.session_id {
                c.args(["--resume", sid]);
            }
            if let Some(prompt) = &req.initial_prompt {
                c.arg(prompt);
            }
            c
        }
        ProviderKind::Acp => {
            return (
                None,
                None,
                "ACP agents do not support interactive terminal handoff; use /exec instead."
                    .to_string(),
            );
        }
    };

    let status = cmd.status();

    let mut new_sid: Option<String> = None;
    let mut harvested: Option<String> = None;

    match req.provider {
        ProviderKind::Codex => {
            let effective_sid = if let Some(sid) = &req.session_id {
                Some(sid.clone())
            } else {
                let created = discover_codex_sessions()
                    .into_iter()
                    .find(|s| !before_session_ids.contains(&s.session_id))
                    .map(|s| s.session_id);
                new_sid = created.clone();
                created
            };
            if let Some(sid) = effective_sid {
                if let Some(latest) = latest_codex_assistant_message(&sid) {
                    if prev_assistant_msg.as_deref() != Some(latest.as_str()) {
                        harvested = Some(latest);
                    }
                }
            }
        }
        ProviderKind::Agy => {
            let effective_sid = if let Some(sid) = &req.session_id {
                Some(sid.clone())
            } else {
                let created = discover_agy_sessions()
                    .into_iter()
                    .find(|s| !before_session_ids.contains(&s.session_id))
                    .map(|s| s.session_id);
                new_sid = created.clone();
                created
            };
            if let Some(sid) = effective_sid {
                if let Some(latest) = latest_agy_assistant_message(&sid) {
                    if prev_assistant_msg.as_deref() != Some(latest.as_str()) {
                        harvested = Some(latest);
                    }
                }
            }
        }
        ProviderKind::Claude | ProviderKind::Acp => {}
    }

    let note = match status {
        Ok(st) => {
            if harvested.is_some() {
                format!(
                    "Returned from {} handoff ({st}) — synced latest summary into room.",
                    req.alias
                )
            } else {
                format!("Returned from {} interactive handoff ({st}).", req.alias)
            }
        }
        Err(e) => format!("Failed to launch interactive {}: {e}", req.alias),
    };

    (new_sid, harvested, note)
}

fn build_new_room(cli: &Cli, cwd: &str) -> (Room, Option<String>) {
    build_new_room_with_detector(cli, cwd, is_binary_on_path)
}

fn build_new_room_with_detector<F>(cli: &Cli, cwd: &str, has_bin: F) -> (Room, Option<String>)
where
    F: Fn(&str) -> bool,
{
    let mut acp_members: Vec<Member> = Vec::new();
    for spec in &cli.acp_agents {
        if let Some((alias, cmd)) = parse_acp_spec(spec) {
            let unique = unique_alias(&acp_members, &alias);
            acp_members.push(Member::new_acp(unique, cmd));
        }
    }

    let mut members: Vec<Member> = Vec::new();
    let mut startup_note: Option<String> = None;

    if let Some(raw_agents) = cli.agents.as_deref() {
        for p in raw_agents
            .split(',')
            .filter_map(ProviderKind::from_str_loose)
            .filter(|&p| p != ProviderKind::Acp)
        {
            if !members.iter().any(|m| m.provider == p) {
                members.push(Member::new(p.as_str().to_string(), p));
            }
        }
        for mut am in acp_members {
            am.alias = unique_alias(&members, &am.alias);
            members.push(am);
        }
    } else {
        // Explicit --codex / --agy / --claude session flags imply those providers first.
        attach_cli_session(&mut members, ProviderKind::Codex, cli.codex_session.as_deref());
        attach_cli_session(&mut members, ProviderKind::Agy, cli.agy_session.as_deref());
        attach_cli_session(
            &mut members,
            ProviderKind::Claude,
            cli.claude_session.as_deref(),
        );

        let had_explicit_sessions = !members.is_empty();
        let target_base_count = 2usize;

        if members.len() < target_base_count {
            let detected = select_auto_members(&has_bin, &members, &acp_members, target_base_count - members.len());
            members.extend(detected);
        }

        for mut am in acp_members {
            am.alias = unique_alias(&members, &am.alias);
            members.push(am);
        }

        if members.is_empty() {
            members.push(Member::new("codex".into(), ProviderKind::Codex));
            members.push(Member::new("claude".into(), ProviderKind::Claude));
            startup_note = Some(
                "No supported agent CLI found on PATH. Run `mbs doctor` to check installations, or add an ACP agent with `--acp \"opencode=opencode acp\"` / `/add acp`."
                    .to_string(),
            );
        } else if members.len() == 1 && !had_explicit_sessions && cli.acp_agents.is_empty() {
            startup_note = Some(format!(
                "Auto-detected 1 installed agent ({}). Add another via `--agents`, `--acp`, or `/add`.",
                members[0].alias
            ));
        }
    }

    if members.is_empty() {
        members.push(Member::new("codex".into(), ProviderKind::Codex));
        members.push(Member::new("claude".into(), ProviderKind::Claude));
    }

    attach_cli_session(&mut members, ProviderKind::Codex, cli.codex_session.as_deref());
    attach_cli_session(&mut members, ProviderKind::Agy, cli.agy_session.as_deref());
    attach_cli_session(
        &mut members,
        ProviderKind::Claude,
        cli.claude_session.as_deref(),
    );

    let default_perm = cli
        .perm
        .as_deref()
        .and_then(PermissionMode::from_str_loose)
        .unwrap_or_else(|| {
            if cli.allow_write {
                PermissionMode::Workspace
            } else {
                PermissionMode::ReadOnly
            }
        });

    (Room::new(cwd.to_string(), members, default_perm), startup_note)
}

fn is_binary_on_path(bin: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(bin);
        if let Ok(meta) = std::fs::metadata(&candidate) {
            if meta.is_file() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if meta.permissions().mode() & 0o111 != 0 {
                        return true;
                    }
                }
                #[cfg(not(unix))]
                {
                    return true;
                }
            }
        }
    }
    false
}

fn select_auto_members<F>(
    has_bin: &F,
    existing: &[Member],
    explicit_acp: &[Member],
    limit: usize,
) -> Vec<Member>
where
    F: Fn(&str) -> bool,
{
    enum Candidate {
        Native(&'static str, ProviderKind),
        Acp(&'static str, &'static [&'static str]),
    }

    let pool = [
        Candidate::Native("codex", ProviderKind::Codex),
        Candidate::Native("agy", ProviderKind::Agy),
        Candidate::Native("claude", ProviderKind::Claude),
        Candidate::Acp("opencode", &["opencode", "acp"]),
        Candidate::Acp("dsh", &["dsh", "--acp"]),
        Candidate::Acp("gemini", &["gemini", "--experimental-acp"]),
    ];

    let mut chosen = Vec::new();
    for cand in pool {
        if chosen.len() >= limit {
            break;
        }
        match cand {
            Candidate::Native(bin, provider) => {
                if existing.iter().any(|m| m.provider == provider) {
                    continue;
                }
                if has_bin(bin) {
                    chosen.push(Member::new(provider.as_str().to_string(), provider));
                }
            }
            Candidate::Acp(bin, args) => {
                let already_present = existing.iter().chain(explicit_acp.iter()).any(|m| {
                    m.alias.eq_ignore_ascii_case(bin)
                        || m.acp_command
                            .as_ref()
                            .and_then(|c| c.first())
                            .map(|first| first.rsplit('/').next().unwrap_or(first) == bin)
                            .unwrap_or(false)
                });
                if already_present {
                    continue;
                }
                if has_bin(bin) {
                    chosen.push(Member::new_acp(
                        bin.to_string(),
                        args.iter().map(|s| s.to_string()).collect(),
                    ));
                }
            }
        }
    }
    chosen
}

fn attach_cli_session(members: &mut Vec<Member>, provider: ProviderKind, sid: Option<&str>) {
    let Some(sid) = sid else {
        return;
    };
    if let Some(m) = members.iter_mut().find(|m| m.provider == provider) {
        m.session_id = Some(sid.to_string());
        m.attached_existing = true;
    } else {
        let mut m = Member::new(provider.as_str().to_string(), provider);
        m.session_id = Some(sid.to_string());
        m.attached_existing = true;
        members.push(m);
    }
}

fn apply_member_overrides(
    members: &mut [Member],
    provider: ProviderKind,
    model: Option<&str>,
    effort: Option<&str>,
    perm: Option<&str>,
) {
    if model.is_none() && effort.is_none() && perm.is_none() {
        return;
    }
    for m in members.iter_mut() {
        if m.provider == provider {
            if let Some(mo) = model {
                m.model = if mo == "default" {
                    None
                } else {
                    Some(mo.to_string())
                };
            }
            if let Some(ef) = effort {
                m.effort = if ef == "default" {
                    None
                } else {
                    Some(ef.to_string())
                };
            }
            if let Some(p_str) = perm {
                if p_str.eq_ignore_ascii_case("inherit") || p_str.eq_ignore_ascii_case("default") {
                    m.permission = None;
                } else if let Some(p) = PermissionMode::from_str_loose(p_str) {
                    m.permission = Some(p);
                }
            }
        }
    }
}

fn parse_acp_spec(spec: &str) -> Option<(String, Vec<String>)> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (explicit_alias, cmd_str) = if let Some((left, right)) = trimmed.split_once('=') {
        let a = left.trim();
        let c = right.trim();
        if !a.is_empty() && !a.contains(char::is_whitespace) && !c.is_empty() {
            (Some(a.to_string()), c)
        } else {
            (None, trimmed)
        }
    } else {
        (None, trimmed)
    };
    let parts: Vec<String> = cmd_str.split_whitespace().map(String::from).collect();
    if parts.is_empty() {
        return None;
    }
    let alias = explicit_alias.unwrap_or_else(|| {
        parts[0]
            .rsplit('/')
            .next()
            .unwrap_or("acp")
            .to_string()
    });
    Some((alias, parts))
}

fn unique_alias(members: &[Member], base: &str) -> String {
    if !members.iter().any(|m| m.alias.eq_ignore_ascii_case(base)) {
        return base.to_string();
    }
    let mut i = 2usize;
    while members
        .iter()
        .any(|m| m.alias.eq_ignore_ascii_case(&format!("{base}-{i}")))
    {
        i += 1;
    }
    format!("{base}-{i}")
}

fn print_exit_summary(room: &Room) {
    if room.messages.is_empty() && room.members.iter().all(|m| m.session_id.is_none()) {
        return;
    }
    println!();
    println!("Room saved: {} (#{})", room.title, room.id);
    println!("  Reopen room : mbs --resume {}", room.id);
    let active: Vec<&Member> = room
        .members
        .iter()
        .filter(|m| m.session_id.is_some())
        .collect();
    if !active.is_empty() {
        println!();
        println!("Continue directly in native CLIs (full discussion stays in context):");
        for m in active {
            println!("  {:8} -> {}", m.alias, m.resume_hint_full());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_agent_idle_default_and_limits() {
        for (args, expected) in [
            (vec![], 3300),
            (vec!["--agent-idle-secs", "0"], 0),
            (vec!["--agent-idle-secs", "3600"], 3600),
        ] {
            let cli = Cli::try_parse_from(["mbs", "server"].into_iter().chain(args)).unwrap();
            assert!(
                matches!(cli.command, Some(Commands::Server { agent_idle_secs, .. }) if agent_idle_secs == expected)
            );
        }
        assert!(Cli::try_parse_from(["mbs", "server", "--agent-idle-secs", "3601"]).is_err());
    }

    #[test]
    fn auto_detects_installed_clis_in_priority_order() {
        let cli = Cli::parse_from(["mbs"]);

        let (room1, note1) = build_new_room_with_detector(&cli, "/tmp", |bin| {
            matches!(bin, "codex" | "claude")
        });
        let aliases1: Vec<&str> = room1.members.iter().map(|m| m.alias.as_str()).collect();
        assert_eq!(aliases1, vec!["codex", "claude"]);
        assert!(note1.is_none());

        let (room2, note2) = build_new_room_with_detector(&cli, "/tmp", |bin| {
            matches!(bin, "claude" | "opencode")
        });
        let aliases2: Vec<&str> = room2.members.iter().map(|m| m.alias.as_str()).collect();
        assert_eq!(aliases2, vec!["claude", "opencode"]);
        assert_eq!(room2.members[1].provider, ProviderKind::Acp);
        assert!(note2.is_none());

        let (room3, note3) = build_new_room_with_detector(&cli, "/tmp", |bin| bin == "codex");
        let aliases3: Vec<&str> = room3.members.iter().map(|m| m.alias.as_str()).collect();
        assert_eq!(aliases3, vec!["codex"]);
        assert!(note3.is_some());

        let (room4, note4) = build_new_room_with_detector(&cli, "/tmp", |_| false);
        assert_eq!(room4.members.len(), 2);
        assert!(note4.is_some());
    }

    #[test]
    fn respects_explicit_agents_and_acp_deduplication() {
        let cli_acp_only =
            Cli::parse_from(["mbs", "--agents", "", "--acp", "opencode=opencode acp"]);
        let (room, _) = build_new_room_with_detector(&cli_acp_only, "/tmp", |_| true);
        let aliases: Vec<&str> = room.members.iter().map(|m| m.alias.as_str()).collect();
        assert_eq!(aliases, vec!["opencode"]);

        let cli_add_acp = Cli::parse_from(["mbs", "--acp", "opencode=opencode acp"]);
        let (room2, _) = build_new_room_with_detector(&cli_add_acp, "/tmp", |bin| {
            matches!(bin, "codex" | "opencode")
        });
        let aliases2: Vec<&str> = room2.members.iter().map(|m| m.alias.as_str()).collect();
        assert_eq!(aliases2, vec!["codex", "opencode"]);
    }
}
