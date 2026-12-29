use super::{wire::*, Action, Connect, Control, Endpoint, Spec};
use crate::{
    app::{App, Modal},
    store::RoomStore,
    ui,
};
use anyhow::{bail, ensure, Context, Result};
use crossterm::{
    event::{
        DisableMouseCapture, EnableMouseCapture, Event, EventStream, KeyCode, KeyEvent,
        KeyEventKind, KeyModifiers, MouseEventKind,
    },
    execute, terminal,
};
use futures::StreamExt;
use ratatui::{
    backend::CrosstermBackend,
    style::{Color, Modifier, Style},
    widgets::{Block, Borders, Clear, List, ListItem},
    Terminal,
};
use std::{io, time::Duration};
use tokio::{sync::mpsc, time};

pub async fn control(opts: Control) -> Result<()> {
    let mut w = Wire::connect(&opts.endpoint).await?;
    let new = matches!(opts.action, Action::New(_));
    let msg = match opts.action {
        Action::List => Request::List,
        Action::Workers => Request::Workers,
        Action::New(spec) => Request::Open {
            id: None,
            new: Some(spec),
        },
        Action::Show { room } => Request::Open {
            id: Some(room),
            new: None,
        },
        Action::Send { room, message } => Request::Send {
            id: room,
            line: message,
        },
        Action::Stop { room, now } => Request::Send {
            id: room,
            line: if now { "/interrupt" } else { "/stop" }.into(),
        },
    };
    w.send(&msg).await?;
    match w.recv::<Reply>().await? {
        Reply::Error(e) => bail!("{e}"),
        Reply::Ack(s) => println!("{s}"),
        Reply::View(f) if new => println!("{}", f.room.id),
        Reply::View(f) => println!("{}", serde_json::to_string_pretty(&f)?),
        Reply::Rooms(rooms) => {
            for r in rooms {
                println!(
                    "{}\t{}\t{}\t{}\t{}",
                    r.id,
                    r.status,
                    r.messages,
                    r.members.join(","),
                    r.title
                );
            }
        }
        Reply::Workers(hosts) => {
            for h in hosts {
                println!(
                    "{}\t{}\t{}\t{}",
                    h.name,
                    h.max_perm,
                    h.agents
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(","),
                    h.cwd
                );
            }
        }
        _ => bail!("unexpected server reply"),
    }
    Ok(())
}

async fn open(
    ep: &Endpoint,
    id: Option<String>,
    new: Option<Spec>,
    quiet: bool,
) -> Result<(Wire, Box<Frame>)> {
    let mut w = Wire::dial(ep, quiet).await?;
    w.send(&Request::Open { id, new }).await?;
    match w.recv().await? {
        Reply::View(f) => Ok((w, f)),
        Reply::Error(e) => bail!("{e}"),
        _ => bail!("expected room snapshot"),
    }
}

fn apply(app: &mut App, mut f: Frame) -> Result<()> {
    if f.reset {
        app.room_generation = app.room_generation.wrapping_add(1);
        app.system_notes.clear();
        app.scroll_to_bottom();
    } else {
        ensure!(
            app.room.id == f.room.id
                && app.room.next_seq + f.room.messages.len() == f.room.next_seq,
            "out-of-order room update"
        );
        app.room.messages.append(&mut f.room.messages);
        f.room.messages = std::mem::take(&mut app.room.messages);
        for (alias, n) in f.prefixes {
            if n == 0 {
                continue;
            }
            let prev = app
                .active_turns
                .get_mut(&alias)
                .context("missing live turn")?;
            let turn = f.active.get_mut(&alias).context("missing live delta")?;
            ensure!(prev.text.len() == n, "live text out of sync");
            prev.text.push_str(&turn.text);
            turn.text = std::mem::take(&mut prev.text);
        }
    }
    app.room = f.room;
    app.active_turns = f.active;
    app.system_notes.extend(f.notes);
    app.dispatch_mode = f.mode;
    app.auto_discussion = f.discussion;
    app.status_notice = f.notice;
    Ok(())
}

// Each link gets a fresh command channel. Reconnect by room ID only; an
// unacknowledged message might already have executed and must not be replayed.
struct Link {
    outgoing: mpsc::Sender<Request>,
    incoming: mpsc::Receiver<Reply>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Link {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl Link {
    fn start(mut wire: Wire) -> Self {
        let (outgoing, mut commands) = mpsc::channel::<Request>(32);
        let (send, incoming) = mpsc::channel::<Reply>(32);
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    Some(req) = commands.recv() => {
                        if wire.send(&req).await.is_err() { break; }
                    }
                    reply = wire.recv::<Reply>() => match reply {
                        Ok(msg) => if send.send(msg).await.is_err() { break; },
                        Err(_) => break,
                    }
                }
            }
        });
        Self {
            outgoing,
            incoming,
            task,
        }
    }

    fn submit(&self, request: Request) -> bool {
        self.outgoing.try_send(request).is_ok()
    }
}

enum Input {
    Send(Request),
    Detach,
    Local,
}
struct Picker {
    rooms: Vec<Summary>,
    selected: usize,
}

impl Picker {
    fn draw(&self, f: &mut ratatui::Frame, current: &str) {
        let area = f.area();
        let h = area.height.saturating_sub(2) as usize;
        let items = self
            .rooms
            .iter()
            .enumerate()
            .skip((self.selected + 1).saturating_sub(h))
            .take(h)
            .map(|(i, r)| {
                let marker = if r.id == current { "*" } else { " " };
                let s = format!(
                    "{marker} {}  {:12} {:4} msgs  {}  {}",
                    r.id,
                    r.status,
                    r.messages,
                    r.members.join(", "),
                    r.title
                );
                let item = ListItem::new(s);
                if i == self.selected {
                    item.style(
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::REVERSED),
                    )
                } else {
                    item
                }
            });
        f.render_widget(Clear, area);
        f.render_widget(
            List::new(items).block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(" Server rooms · Enter switch · n new · r refresh · Esc close "),
            ),
            area,
        );
    }
}

fn key(app: &mut App, picker: &mut Option<Picker>, k: KeyEvent) -> Input {
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    if k.kind == KeyEventKind::Release
        || (k.kind == KeyEventKind::Repeat && (ctrl || k.code == KeyCode::Esc))
    {
        return Input::Local;
    }
    if ctrl && k.code == KeyCode::Char('q') {
        return Input::Detach;
    }
    let id = app.room.id.clone();
    let send = |line: &str| {
        Input::Send(Request::Send {
            id: id.clone(),
            line: line.into(),
        })
    };
    if ctrl && k.code == KeyCode::Char('c') {
        return if app.is_busy() {
            send("/interrupt")
        } else {
            Input::Detach
        };
    }
    if let Some(p) = picker {
        match k.code {
            KeyCode::Esc => *picker = None,
            KeyCode::Up | KeyCode::Char('k') => p.selected = p.selected.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                p.selected = (p.selected + 1).min(p.rooms.len().saturating_sub(1))
            }
            KeyCode::Char('r') => return Input::Send(Request::List),
            KeyCode::Char('n') => {
                *picker = None;
                return Input::Send(Request::Open {
                    id: None,
                    new: Some(Spec::default()),
                });
            }
            KeyCode::Enter => {
                if let Some(r) = p.rooms.get(p.selected) {
                    let id = r.id.clone();
                    *picker = None;
                    return Input::Send(Request::Open {
                        id: Some(id),
                        new: None,
                    });
                }
            }
            _ => {}
        }
        return Input::Local;
    }
    if app.modal == Modal::Help {
        if matches!(k.code, KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q')) {
            app.modal = Modal::None;
        }
        return Input::Local;
    }
    match k.code {
        KeyCode::Esc if app.is_busy() => return send("/stop"),
        KeyCode::Esc => app.status_notice = None,
        KeyCode::Enter
            if !k
                .modifiers
                .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) =>
        {
            let line = app.input.trim().to_owned();
            let Some(cmd) = line.split_whitespace().next() else {
                return Input::Local;
            };
            if matches!(cmd, "/quit" | "/exit" | "/q" | "/detach") {
                return Input::Detach;
            }
            if matches!(cmd, "/help" | "/h" | "/math" | "/tex") {
                app.submit_input();
                return Input::Local;
            }
            if !cmd.starts_with('/') && app.is_busy() && app.auto_discussion.is_none() {
                app.status_notice = Some("Wait for the active turn or press Esc.".into());
                return Input::Local;
            }
            let rest = line[cmd.len()..].trim();
            let request = match cmd {
                "/rooms" | "/r" => Request::List,
                "/switch" => Request::Open {
                    id: Some(rest.into()),
                    new: None,
                },
                "/new" => Request::Open {
                    id: None,
                    new: Some(Spec {
                        agents: (!rest.is_empty()).then(|| rest.into()),
                        cwd: None,
                    }),
                },
                "/workers" => Request::Workers,
                _ => Request::Send {
                    id,
                    line: line.clone(),
                },
            };
            app.history.push(line);
            app.input.clear();
            app.cursor_byte = 0;
            app.history_idx = None;
            app.scroll_to_bottom();
            return Input::Send(request);
        }
        // Only editing, history and scrolling reach the local key handler.
        // Never dispatch a provider or load a machine-local room here.
        _ => app.handle_main_key(k),
    }
    Input::Local
}

async fn reconnect(ep: &Endpoint, id: String) -> (Wire, Box<Frame>) {
    let mut delay = 1;
    loop {
        time::sleep(Duration::from_secs(delay)).await;
        if let Ok(pair) = open(ep, Some(id.clone()), None, true).await {
            return pair;
        }
        delay = (delay * 2).min(10);
    }
}

fn handle_reply(app: &mut App, picker: &mut Option<Picker>, reply: Reply) -> Result<()> {
    match reply {
        Reply::View(f) => apply(app, *f)?,
        Reply::Error(e) => app.status_notice = Some(e),
        Reply::Rooms(rooms) => {
            let selected = rooms.iter().position(|r| r.id == app.room.id).unwrap_or(0);
            *picker = Some(Picker { rooms, selected });
        }
        Reply::Workers(hosts) => {
            let names = hosts
                .into_iter()
                .map(|h| format!("{} ({}) {}", h.name, h.max_perm, h.cwd))
                .collect::<Vec<_>>();
            app.status_notice = Some(if names.is_empty() {
                "No workers connected".into()
            } else {
                names.join(" · ")
            });
        }
        _ => bail!("unexpected server event"),
    }
    Ok(())
}

struct Screen;
impl Drop for Screen {
    fn drop(&mut self) {
        let _ = terminal::disable_raw_mode();
        let _ = execute!(
            io::stdout(),
            terminal::LeaveAlternateScreen,
            DisableMouseCapture,
            crossterm::cursor::Show
        );
    }
}

pub async fn connect(opts: Connect, store: RoomStore) -> Result<()> {
    let ep = Endpoint {
        host: opts.host,
        remote_bin: opts.remote_bin,
    };
    let new = opts.new || opts.spec.agents.is_some() || opts.spec.cwd.is_some();
    ensure!(
        !new || opts.room.is_none(),
        "--room cannot be used with --agents or -C"
    );
    let (wire, first) = open(&ep, opts.room, new.then_some(opts.spec), false).await?;
    let mut app = App::new(
        store,
        first.room.clone(),
        mpsc::unbounded_channel().0,
        mpsc::unbounded_channel().0,
        mpsc::unbounded_channel().0,
    );
    app.connected = true;
    apply(&mut app, *first)?;
    let mut link = Link::start(wire);
    let mut picker: Option<Picker> = None;
    terminal::enable_raw_mode()?;
    let _screen = Screen;
    execute!(
        io::stdout(),
        terminal::EnterAlternateScreen,
        EnableMouseCapture
    )?;
    let mut term = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let mut events = EventStream::new();
    let mut history = ui::TranscriptCache::default();
    let mut ticker = time::interval(Duration::from_millis(100));
    ticker.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    let mut retry = None;
    let mut pending = 0usize;
    let mut uncertain = false;
    loop {
        let offline = retry.is_some();
        if offline {
            app.status_notice = Some(
                "Disconnected. Reconnecting… Ctrl+Q detaches. Check history before resending."
                    .into(),
            );
        }
        term.draw(|f| {
            ui::render(f, &app, &mut history);
            if let Some(p) = &picker {
                p.draw(f, &app.room.id);
            }
        })?;
        tokio::select! {
            _ = ticker.tick(), if !offline && !app.active_turns.is_empty() => app.on_tick(),
            msg = link.incoming.recv(), if !offline => match msg {
                None => {
                    uncertain |= pending > 0;
                    pending = 0;
                    picker = None;
                    retry = Some(Box::pin(reconnect(&ep, app.room.id.clone())));
                }
                Some(reply) => {
                    // Deltas can arrive between commands and their acknowledgements.
                    if !matches!(&reply, Reply::View(f) if !f.reset) {
                        pending = pending.saturating_sub(1);
                    }
                    if matches!(reply, Reply::Ack(_)) { continue; }
                    handle_reply(&mut app, &mut picker, reply)?;
                }
            },
            event = events.next() => match event.transpose()? {
                None => break,
                Some(Event::Key(k)) => match key(&mut app, &mut picker, k) {
                    Input::Detach => break,
                    Input::Local => {}
                    Input::Send(req) => {
                        if offline || !link.submit(req) {
                            app.status_notice = Some("Not sent. Recall with ↑ to retry.".into());
                        } else {
                            pending += 1;
                        }
                    }
                }
                Some(Event::Mouse(m)) if m.kind == MouseEventKind::ScrollUp => app.scroll_up(3),
                Some(Event::Mouse(m)) if m.kind == MouseEventKind::ScrollDown => app.scroll_down(3),
                Some(Event::Resize(..)) => {}
                _ => continue,
            },
            (wire, frame) = async { retry.as_mut().unwrap().await }, if offline => {
                apply(&mut app, *frame)?;
                link = Link::start(wire);
                retry = None;
                if uncertain {
                    app.status_notice = Some("Reconnected. Check history before resending an unconfirmed command.".into());
                }
            }
        }
    }
    // Enter immediately followed by Ctrl+Q must not discard queued messages.
    // A missing confirmation is ambiguous. Never automatically replay a turn.
    let mut errors = Vec::new();
    let _ = time::timeout(Duration::from_secs(2), async {
        while pending > 0 {
            match link.incoming.recv().await {
                None => break,
                Some(Reply::View(f)) if !f.reset => continue,
                Some(Reply::Error(e)) => errors.push(e),
                _ => {}
            }
            pending -= 1;
        }
    })
    .await;
    drop(_screen);
    for error in errors {
        eprintln!("{error}");
    }
    if pending > 0 || uncertain {
        eprintln!("Some commands were not confirmed. Check the room before resending.");
    }
    println!("Detached from room {}. Server turns continue.", app.room.id);
    Ok(())
}
