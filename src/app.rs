mod blind;
mod memory;
use crate::markdown::MathMode;
use crate::model::{
    DiscoveredSession, HandoffRequest, Member, MessageTarget, PermissionMode, ProviderKind, Room,
    StreamEvent,
};
use crate::models::{discover_models_for_member, ModelOption};
use crate::provider::{build_incremental_prompt, PromptContext, TurnRequest};
use crate::sessions::{discover_all_sessions, same_dir};
use crate::store::RoomStore;
use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::collections::{HashMap, VecDeque};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

const QUIT_GRACE: Duration = Duration::from_secs(3);
const CANCEL_GRACE: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopState {
    Running,
    AfterSpeaker,
    Quitting(Instant),
    CancellingForExit(Instant),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum DispatchMode {
    Parallel,
    Sequential,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ActiveTurn {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blind_round: Option<usize>,
    pub alias: String,
    pub provider: ProviderKind,
    pub text: String,
    pub status: String,
    pub tools: Vec<String>,
    pub sent_seqs: Vec<usize>,
    pub target: MessageTarget,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct AutoDiscussion {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blind_topic: Option<usize>,
    pub current_round: usize,
    pub total_rounds: usize,
    pub order: Vec<String>,
    pub queue: VecDeque<String>,
    pub converged_in_round: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Modal {
    None,
    Help,
    Attach {
        loading: bool,
        selected: usize,
        provider_filter: Option<ProviderKind>,
        cwd_only: bool,
    },
    Rooms {
        selected: usize,
    },
    ModelPicker {
        member_idx: usize,
        selected: usize,
        effort_idx: usize,
        loading: bool,
    },
}

pub struct App {
    pub store: RoomStore,
    memory: memory::RoomMemory,
    pub providers: crate::provider::Pool,
    pub workers: Option<crate::remote::Workers>,
    pub connected: bool,
    pub room: Room,
    /// Changes even when reloading a different snapshot of the same room.
    pub room_generation: u64,
    pub dispatch_mode: DispatchMode,
    pub math_mode: MathMode,
    pub input: String,
    pub cursor_byte: usize,
    pub history: Vec<String>,
    pub history_idx: Option<usize>,

    pub scroll_from_bottom: u16,
    pub auto_scroll: bool,
    pub tick: usize,

    pub active_turns: HashMap<String, ActiveTurn>,
    pub cancel_txs: HashMap<String, oneshot::Sender<()>>,
    pub pending_seq_queue: VecDeque<(String, MessageTarget)>,
    pub auto_discussion: Option<AutoDiscussion>,
    pub pending_handoff: Option<HandoffRequest>,

    pub modal: Modal,
    pub discovered_sessions: Vec<DiscoveredSession>,
    pub model_catalog: HashMap<String, Vec<ModelOption>>,
    pub saved_rooms: Vec<Room>,
    pub status_notice: Option<String>,
    /// Chronological system notes anchored after a specific message `seq` (0 = before first msg).
    pub system_notes: Vec<(usize, String)>,
    stop: StopState,

    pub event_tx: mpsc::UnboundedSender<StreamEvent>,
    pub sessions_tx: mpsc::UnboundedSender<Vec<DiscoveredSession>>,
    pub models_tx: mpsc::UnboundedSender<(String, Vec<ModelOption>)>,
}

impl App {
    pub fn new(
        store: RoomStore,
        room: Room,
        event_tx: mpsc::UnboundedSender<StreamEvent>,
        sessions_tx: mpsc::UnboundedSender<Vec<DiscoveredSession>>,
        models_tx: mpsc::UnboundedSender<(String, Vec<ModelOption>)>,
    ) -> Self {
        Self {
            store,
            memory: Default::default(),
            providers: Default::default(),
            workers: None,
            connected: false,
            room,
            room_generation: 0,
            dispatch_mode: DispatchMode::Parallel,
            math_mode: MathMode::Unicode,
            input: String::new(),
            cursor_byte: 0,
            history: Vec::new(),
            history_idx: None,
            scroll_from_bottom: 0,
            auto_scroll: true,
            tick: 0,
            active_turns: HashMap::new(),
            cancel_txs: HashMap::new(),
            pending_seq_queue: VecDeque::new(),
            auto_discussion: None,
            pending_handoff: None,
            modal: Modal::None,
            discovered_sessions: Vec::new(),
            model_catalog: HashMap::new(),
            saved_rooms: Vec::new(),
            status_notice: None,
            system_notes: Vec::new(),
            stop: StopState::Running,
            event_tx,
            sessions_tx,
            models_tx,
        }
    }

    fn replace_room(&mut self, room: Room) {
        self.room = room;
        self.memory = Default::default();
        self.room_generation = self.room_generation.wrapping_add(1);
        self.system_notes.clear();
        self.scroll_to_bottom();
    }

    pub fn is_busy(&self) -> bool {
        !self.active_turns.is_empty()
            || !self.pending_seq_queue.is_empty()
            || self.auto_discussion.is_some()
    }

    fn current_last_seq(&self) -> usize {
        self.room.messages.last().map(|m| m.seq).unwrap_or(0)
    }

    pub fn push_system_note(&mut self, text: String) {
        let after_seq = self.current_last_seq();
        self.system_notes.push((after_seq, text));
        self.scroll_to_bottom();
    }

    pub fn open_attach_modal(&mut self) {
        self.modal = Modal::Attach {
            loading: true,
            selected: 0,
            provider_filter: None,
            cwd_only: false,
        };
        let cwd = self.room.cwd.clone();
        let mut acp_cmds: Vec<Vec<String>> = Vec::new();
        for m in &self.room.members {
            if m.provider == ProviderKind::Acp {
                if let Some(cmd) = &m.acp_command {
                    if !acp_cmds.contains(cmd) {
                        acp_cmds.push(cmd.clone());
                    }
                }
            }
        }
        let tx = self.sessions_tx.clone();
        tokio::task::spawn_blocking(move || {
            let list = discover_all_sessions(&cwd, &acp_cmds);
            let _ = tx.send(list);
        });
    }

    pub fn open_rooms_modal(&mut self) {
        let _ = self.store.save(&self.room);
        self.saved_rooms = self.store.list().unwrap_or_default();
        self.modal = Modal::Rooms { selected: 0 };
    }

    pub fn open_model_picker(&mut self, member_idx: usize) {
        if self.room.members.is_empty() {
            self.status_notice = Some("No members in room. Use /add <codex|agy> first.".into());
            return;
        }
        let idx = member_idx.min(self.room.members.len() - 1);
        let member = self.room.members[idx].clone();
        let catalog_key = member.model_catalog_key();
        let cached = self.model_catalog.contains_key(&catalog_key);

        let (selected, effort_idx) = if cached {
            self.initial_model_selection(idx)
        } else {
            (0, 0)
        };

        self.modal = Modal::ModelPicker {
            member_idx: idx,
            selected,
            effort_idx,
            loading: !cached,
        };

        if !cached {
            self.fetch_models_for(&member);
        }
    }

    fn fetch_models_for(&self, member: &Member) {
        let tx = self.models_tx.clone();
        let key = member.model_catalog_key();
        let provider = member.provider;
        let acp_cmd = member.acp_command.clone();
        let cwd = self.room.cwd.clone();
        tokio::task::spawn_blocking(move || {
            let list = discover_models_for_member(provider, acp_cmd.as_deref(), &cwd);
            let _ = tx.send((key, list));
        });
    }

    fn initial_model_selection(&self, member_idx: usize) -> (usize, usize) {
        let Some(member) = self.room.members.get(member_idx) else {
            return (0, 0);
        };
        let key = member.model_catalog_key();
        let Some(opts) = self.model_catalog.get(&key) else {
            return (0, 0);
        };
        let target_model = member.model.as_deref().unwrap_or("default");
        let selected = opts
            .iter()
            .position(|o| o.id.eq_ignore_ascii_case(target_model))
            .unwrap_or(0);
        let target_effort = member.effort.as_deref().unwrap_or("default");
        let effort_idx = opts
            .get(selected)
            .and_then(|o| {
                o.efforts
                    .iter()
                    .position(|e| e.eq_ignore_ascii_case(target_effort))
            })
            .unwrap_or(0);
        (selected, effort_idx)
    }

    pub fn set_discovered_models(&mut self, catalog_key: String, list: Vec<ModelOption>) {
        self.model_catalog.insert(catalog_key.clone(), list);
        if let Modal::ModelPicker { member_idx, .. } = self.modal {
            if self
                .room
                .members
                .get(member_idx)
                .map(|m| m.model_catalog_key() == catalog_key)
                .unwrap_or(false)
            {
                let (selected, effort_idx) = self.initial_model_selection(member_idx);
                self.modal = Modal::ModelPicker {
                    member_idx,
                    selected,
                    effort_idx,
                    loading: false,
                };
            }
        }
    }

    pub fn set_discovered_sessions(&mut self, list: Vec<DiscoveredSession>) {
        self.discovered_sessions = list;
        if let Modal::Attach {
            loading, selected, ..
        } = &mut self.modal
        {
            *loading = false;
            *selected = 0;
        }
    }

    pub fn filtered_sessions(&self) -> Vec<&DiscoveredSession> {
        let (provider_filter, cwd_only) = match &self.modal {
            Modal::Attach {
                provider_filter,
                cwd_only,
                ..
            } => (*provider_filter, *cwd_only),
            _ => (None, false),
        };
        self.discovered_sessions
            .iter()
            .filter(|s| {
                if let Some(pf) = provider_filter {
                    if s.provider != pf {
                        return false;
                    }
                }
                if cwd_only {
                    return s
                        .cwd
                        .as_deref()
                        .map(|p| same_dir(p, &self.room.cwd))
                        .unwrap_or(false);
                }
                true
            })
            .collect()
    }

    pub fn on_tick(&mut self) {
        self.tick = self.tick.wrapping_add(1);
    }

    pub fn scroll_up(&mut self, lines: u16) {
        self.auto_scroll = false;
        self.scroll_from_bottom = self.scroll_from_bottom.saturating_add(lines);
    }

    pub fn scroll_down(&mut self, lines: u16) {
        self.scroll_from_bottom = self.scroll_from_bottom.saturating_sub(lines);
        if self.scroll_from_bottom == 0 {
            self.auto_scroll = true;
        }
    }

    pub fn scroll_to_bottom(&mut self) {
        self.scroll_from_bottom = 0;
        self.auto_scroll = true;
    }

    pub fn handle_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let quit = ctrl && key.code == KeyCode::Char('q');
        let interrupt = ctrl && key.code == KeyCode::Char('c');
        let escape = key.code == KeyCode::Esc;
        if key.kind == KeyEventKind::Repeat && (quit || interrupt || escape) {
            return;
        }
        if matches!(
            self.stop,
            StopState::Quitting(_) | StopState::CancellingForExit(_)
        ) {
            if (quit || interrupt || escape) && matches!(self.stop, StopState::Quitting(_)) {
                self.force_quit(Instant::now());
            }
            return;
        }
        if quit || (interrupt && !self.is_busy()) {
            self.request_quit();
            return;
        }
        if interrupt {
            self.cancel_all_turns();
            self.status_notice = Some("Cancellation requested.".into());
            return;
        }

        match self.modal.clone() {
            Modal::None => self.handle_main_key(key),
            Modal::Help => {
                if matches!(key.code, KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q')) {
                    self.modal = Modal::None;
                }
            }
            Modal::Attach { .. } => self.handle_attach_key(key),
            Modal::Rooms { .. } => self.handle_rooms_key(key),
            Modal::ModelPicker { .. } => self.handle_model_picker_key(key),
        }
    }

    fn handle_model_picker_key(&mut self, key: KeyEvent) {
        let Modal::ModelPicker {
            member_idx,
            selected,
            effort_idx,
            loading,
        } = self.modal
        else {
            return;
        };

        let Some(member) = self.room.members.get(member_idx).cloned() else {
            self.modal = Modal::None;
            return;
        };
        let catalog_key = member.model_catalog_key();

        match key.code {
            KeyCode::Esc => {
                self.modal = Modal::None;
            }
            KeyCode::Tab | KeyCode::BackTab => {
                let len = self.room.members.len();
                if len > 1 {
                    let next = if key.code == KeyCode::BackTab {
                        (member_idx + len - 1) % len
                    } else {
                        (member_idx + 1) % len
                    };
                    self.open_model_picker(next);
                }
            }
            KeyCode::Char('r') => {
                self.model_catalog.remove(&catalog_key);
                self.modal = Modal::ModelPicker {
                    member_idx,
                    selected: 0,
                    effort_idx: 0,
                    loading: true,
                };
                self.fetch_models_for(&member);
            }
            _ if loading => {}
            KeyCode::Up | KeyCode::Char('k') => {
                if selected > 0 {
                    let new_sel = selected - 1;
                    let new_eff = self.clamp_effort_idx(&catalog_key, new_sel, effort_idx);
                    self.modal = Modal::ModelPicker {
                        member_idx,
                        selected: new_sel,
                        effort_idx: new_eff,
                        loading: false,
                    };
                }
            }
            KeyCode::Down | KeyCode::Char('j') => {
                let count = self
                    .model_catalog
                    .get(&catalog_key)
                    .map(|v| v.len())
                    .unwrap_or(0);
                if selected + 1 < count {
                    let new_sel = selected + 1;
                    let new_eff = self.clamp_effort_idx(&catalog_key, new_sel, effort_idx);
                    self.modal = Modal::ModelPicker {
                        member_idx,
                        selected: new_sel,
                        effort_idx: new_eff,
                        loading: false,
                    };
                }
            }
            KeyCode::Left | KeyCode::Char('h') => {
                let eff_len = self.efforts_len(&catalog_key, selected);
                if eff_len > 0 {
                    let new_eff = (effort_idx + eff_len - 1) % eff_len;
                    self.modal = Modal::ModelPicker {
                        member_idx,
                        selected,
                        effort_idx: new_eff,
                        loading: false,
                    };
                }
            }
            KeyCode::Right | KeyCode::Char('l') => {
                let eff_len = self.efforts_len(&catalog_key, selected);
                if eff_len > 0 {
                    let new_eff = (effort_idx + 1) % eff_len;
                    self.modal = Modal::ModelPicker {
                        member_idx,
                        selected,
                        effort_idx: new_eff,
                        loading: false,
                    };
                }
            }
            KeyCode::Enter | KeyCode::Char(' ') => {
                let stay_open = key.code == KeyCode::Char(' ');
                if let Some(opt) = self
                    .model_catalog
                    .get(&catalog_key)
                    .and_then(|v| v.get(selected))
                    .cloned()
                {
                    let effort_str = opt
                        .efforts
                        .get(effort_idx)
                        .map(|s| s.as_str())
                        .unwrap_or("default");

                    if let Some(m) = self.room.members.get_mut(member_idx) {
                        m.model = if opt.id == "default" {
                            None
                        } else {
                            Some(opt.id.clone())
                        };
                        m.effort = if effort_str == "default" {
                            None
                        } else {
                            Some(effort_str.to_string())
                        };
                    }
                    let _ = self.store.save(&self.room);
                    let eff_desc = if effort_str == "default" {
                        String::new()
                    } else {
                        format!(" (effort: {effort_str})")
                    };
                    self.status_notice = Some(format!(
                        "Set {} -> {}{} (applies on next turn)",
                        member.alias, opt.id, eff_desc
                    ));
                    if stay_open && self.room.members.len() > 1 {
                        let next = (member_idx + 1) % self.room.members.len();
                        self.open_model_picker(next);
                    } else {
                        self.modal = Modal::None;
                    }
                }
            }
            _ => {}
        }
    }

    fn efforts_len(&self, catalog_key: &str, selected: usize) -> usize {
        self.model_catalog
            .get(catalog_key)
            .and_then(|v| v.get(selected))
            .map(|o| o.efforts.len())
            .unwrap_or(0)
    }

    fn clamp_effort_idx(&self, catalog_key: &str, selected: usize, old_idx: usize) -> usize {
        let len = self.efforts_len(catalog_key, selected);
        if len == 0 {
            0
        } else {
            old_idx.min(len - 1)
        }
    }

    fn handle_attach_key(&mut self, key: KeyEvent) {
        let count = self.filtered_sessions().len();
        match key.code {
            KeyCode::Esc => self.modal = Modal::None,
            KeyCode::Up | KeyCode::Char('k') => {
                if let Modal::Attach { selected, .. } = &mut self.modal {
                    if *selected > 0 {
                        *selected -= 1;
                    }
                }
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if let Modal::Attach { selected, .. } = &mut self.modal {
                    if *selected + 1 < count {
                        *selected += 1;
                    }
                }
            }
            KeyCode::Tab => {
                if let Modal::Attach {
                    provider_filter,
                    selected,
                    ..
                } = &mut self.modal
                {
                    *provider_filter = match *provider_filter {
                        None => Some(ProviderKind::Codex),
                        Some(ProviderKind::Codex) => Some(ProviderKind::Agy),
                        Some(ProviderKind::Agy) => Some(ProviderKind::Claude),
                        Some(ProviderKind::Claude) => Some(ProviderKind::Acp),
                        Some(ProviderKind::Acp) => None,
                    };
                    *selected = 0;
                }
            }
            KeyCode::Char('c') => {
                if let Modal::Attach {
                    cwd_only, selected, ..
                } = &mut self.modal
                {
                    *cwd_only = !*cwd_only;
                    *selected = 0;
                }
            }
            KeyCode::Enter | KeyCode::Char('n') => {
                let add_new_slot = key.code == KeyCode::Char('n');
                let idx = match &self.modal {
                    Modal::Attach { selected, .. } => *selected,
                    _ => return,
                };
                let picked = self.filtered_sessions().get(idx).cloned().cloned();
                if let Some(sess) = picked {
                    self.attach_discovered_session(sess, add_new_slot);
                    self.modal = Modal::None;
                }
            }
            _ => {}
        }
    }

    fn attach_discovered_session(&mut self, sess: DiscoveredSession, add_new_slot: bool) {
        let short = if sess.session_id.len() > 8 {
            &sess.session_id[..8]
        } else {
            &sess.session_id
        };

        if !add_new_slot {
            if let Some(member) = self.room.members.iter_mut().find(|m| {
                m.provider == sess.provider
                    && (sess.provider != ProviderKind::Acp || m.acp_command == sess.acp_command)
            }) {
                let alias = member.alias.clone();
                member.session_id = Some(sess.session_id.clone());
                member.attached_existing = true;
                member.introduced = false;
                let _ = self.store.save(&self.room);
                self.status_notice = Some(format!(
                    "Attached {} session [{}] ({}) to '{}'",
                    sess.provider, short, sess.title, alias
                ));
                return;
            }
        }

        let base = if sess.provider == ProviderKind::Acp {
            sess.acp_command
                .as_ref()
                .and_then(|v| v.first())
                .and_then(|s| s.rsplit('/').next())
                .unwrap_or("acp")
        } else {
            sess.provider.as_str()
        };
        let mut alias = base.to_string();
        let mut n = 2usize;
        while self.room.member(&alias).is_some() {
            alias = format!("{base}-{n}");
            n += 1;
        }
        let mut member = Member::new(alias.clone(), sess.provider);
        member.acp_command = sess.acp_command;
        member.session_id = Some(sess.session_id.clone());
        member.attached_existing = true;
        self.room.add_member(member);
        let _ = self.store.save(&self.room);
        self.status_notice = Some(format!(
            "Added '{}' attached to {} session [{}]",
            alias, sess.provider, short
        ));
    }

    fn handle_rooms_key(&mut self, key: KeyEvent) {
        let count = self.saved_rooms.len();
        match key.code {
            KeyCode::Esc => self.modal = Modal::None,
            KeyCode::Up | KeyCode::Char('k') => {
                if let Modal::Rooms { selected } = &mut self.modal {
                    if *selected > 0 {
                        *selected -= 1;
                    }
                }
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if let Modal::Rooms { selected } = &mut self.modal {
                    if *selected + 1 < count {
                        *selected += 1;
                    }
                }
            }
            KeyCode::Char('n') => {
                self.cancel_all_turns();
                let _ = self.store.save(&self.room);
                let cwd = self.room.cwd.clone();
                let perm = self.room.default_permission;
                let members: Vec<Member> = self
                    .room
                    .members
                    .iter()
                    .map(|m| {
                        let mut nm = Member::new(m.alias.clone(), m.provider);
                        nm.model = m.model.clone();
                        nm.effort = m.effort.clone();
                        nm.permission = m.permission;
                        nm.acp_command = m.acp_command.clone();
                        nm
                    })
                    .collect();
                self.replace_room(Room::new(cwd, members, perm));
                self.status_notice = Some(format!("Created new room #{}", self.room.id));
                self.modal = Modal::None;
            }
            KeyCode::Enter => {
                if let Modal::Rooms { selected } = self.modal {
                    if let Some(target_room) = self.saved_rooms.get(selected).cloned() {
                        self.cancel_all_turns();
                        let _ = self.store.save(&self.room);
                        self.replace_room(target_room);
                        self.status_notice = Some(format!("Switched to room #{}", self.room.id));
                        self.modal = Modal::None;
                    }
                }
            }
            _ => {}
        }
    }

    pub(crate) fn handle_main_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => self.request_stop(),
            KeyCode::PageUp => self.scroll_up(10),
            KeyCode::PageDown => self.scroll_down(10),
            KeyCode::Up if key.modifiers.contains(KeyModifiers::ALT) => self.scroll_up(3),
            KeyCode::Down if key.modifiers.contains(KeyModifiers::ALT) => self.scroll_down(3),
            KeyCode::Enter => {
                if key.modifiers.contains(KeyModifiers::SHIFT)
                    || key.modifiers.contains(KeyModifiers::ALT)
                {
                    self.insert_char('\n');
                } else {
                    self.submit_input();
                }
            }
            KeyCode::Char('j') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.insert_char('\n');
            }
            KeyCode::Char('a') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.cursor_byte = 0;
            }
            KeyCode::Char('e') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.cursor_byte = self.input.len();
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.input.clear();
                self.cursor_byte = 0;
            }
            KeyCode::Char('w') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.delete_prev_word();
            }
            KeyCode::Home => self.cursor_byte = 0,
            KeyCode::End => self.cursor_byte = self.input.len(),
            KeyCode::Left => self.move_cursor_left(),
            KeyCode::Right => self.move_cursor_right(),
            KeyCode::Backspace => self.backspace(),
            KeyCode::Delete => self.delete_forward(),
            KeyCode::Up => self.history_prev(),
            KeyCode::Down => self.history_next(),
            KeyCode::Char(c) => {
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT)
                {
                    self.insert_char(c);
                }
            }
            _ => {}
        }
    }

    fn insert_char(&mut self, c: char) {
        self.input.insert(self.cursor_byte, c);
        self.cursor_byte += c.len_utf8();
        self.history_idx = None;
    }

    fn move_cursor_left(&mut self) {
        if self.cursor_byte == 0 {
            return;
        }
        let prev = self.input[..self.cursor_byte]
            .char_indices()
            .next_back()
            .map(|(i, _)| i)
            .unwrap_or(0);
        self.cursor_byte = prev;
    }

    fn move_cursor_right(&mut self) {
        if self.cursor_byte >= self.input.len() {
            return;
        }
        if let Some(ch) = self.input[self.cursor_byte..].chars().next() {
            self.cursor_byte += ch.len_utf8();
        }
    }

    fn backspace(&mut self) {
        if self.cursor_byte == 0 {
            return;
        }
        let prev = self.input[..self.cursor_byte]
            .char_indices()
            .next_back()
            .map(|(i, _)| i)
            .unwrap_or(0);
        self.input.drain(prev..self.cursor_byte);
        self.cursor_byte = prev;
    }

    fn delete_forward(&mut self) {
        if self.cursor_byte >= self.input.len() {
            return;
        }
        if let Some(ch) = self.input[self.cursor_byte..].chars().next() {
            self.input
                .drain(self.cursor_byte..self.cursor_byte + ch.len_utf8());
        }
    }

    fn delete_prev_word(&mut self) {
        if self.cursor_byte == 0 {
            return;
        }
        let prefix = &self.input[..self.cursor_byte];
        let trimmed_end = prefix.trim_end().len();
        let word_start = prefix[..trimmed_end]
            .rfind(char::is_whitespace)
            .map(|i| i + 1)
            .unwrap_or(0);
        self.input.drain(word_start..self.cursor_byte);
        self.cursor_byte = word_start;
    }

    fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let next_idx = match self.history_idx {
            None => self.history.len() - 1,
            Some(0) => 0,
            Some(i) => i - 1,
        };
        self.history_idx = Some(next_idx);
        self.input = self.history[next_idx].clone();
        self.cursor_byte = self.input.len();
    }

    fn history_next(&mut self) {
        let Some(idx) = self.history_idx else {
            return;
        };
        if idx + 1 >= self.history.len() {
            self.history_idx = None;
            self.input.clear();
            self.cursor_byte = 0;
        } else {
            let next = idx + 1;
            self.history_idx = Some(next);
            self.input = self.history[next].clone();
            self.cursor_byte = self.input.len();
        }
    }

    pub(crate) fn submit_input(&mut self) {
        let raw = self.input.trim().to_string();
        if raw.is_empty() {
            return;
        }
        let cmd = raw.split_whitespace().next().unwrap_or("");
        let starts_task = !cmd.starts_with('/')
            || matches!(
                cmd,
                "/discuss" | "/auto" | "/d" | "/blind" | "/exec" | "/run" | "/handoff" | "/takeover"
            );
        if !self.is_busy() && starts_task {
            match self.store.load_memory(&self.room.id) {
                Ok(text) => self.memory.refresh(&self.room, text),
                Err(e) => {
                    self.status_notice = Some(format!("Cannot load room memory: {e:#}"));
                    return;
                }
            }
        }
        self.history.push(raw.clone());
        self.history_idx = None;
        self.input.clear();
        self.cursor_byte = 0;
        self.status_notice = None;
        self.scroll_to_bottom();

        if raw.starts_with('/') {
            self.handle_slash_command(&raw);
            return;
        }

        if let Some(ad) = &mut self.auto_discussion {
            self.room.push_message(
                "You".to_string(),
                None,
                raw,
                vec![],
                MessageTarget::Discuss,
                false,
            );
            ad.converged_in_round = 0;
            let _ = self.store.save(&self.room);
            self.status_notice = Some(if ad.blind_topic.is_some() {
                "Interjection saved. No changes to prompts already sent this round.".into()
            } else {
                "Interjected — next speaker will see your message (Esc to finish after this reply).".into()
            });
            return;
        }

        if self.is_busy() {
            self.status_notice =
                Some("Wait for active turn(s) to finish or press Esc to cancel.".into());
            self.input = raw;
            self.cursor_byte = self.input.len();
            return;
        }

        let (target, text, aliases) = self.parse_target(&raw);
        if aliases.is_empty() {
            self.status_notice =
                Some("No matching members in room. Use /add <codex|agy|claude>.".into());
            return;
        }

        self.room.push_message(
            "You".to_string(),
            None,
            text,
            vec![],
            target.clone(),
            false,
        );
        let _ = self.store.save(&self.room);

        self.dispatch_to_aliases(aliases, target);
    }

    /// Parses one or more leading `@mentions` (e.g. `@codex @agy let's discuss...`).
    /// Only called on user input — mentions inside AI replies never trigger routing.
    pub fn parse_target(&self, raw: &str) -> (MessageTarget, String, Vec<String>) {
        let mut remaining = raw.trim_start();
        let mut mentioned: Vec<String> = Vec::new();
        let mut mention_all = false;

        while let Some(after_at) = remaining.strip_prefix('@') {
            let end = after_at
                .find(char::is_whitespace)
                .unwrap_or(after_at.len());
            let token = &after_at[..end];
            if token.eq_ignore_ascii_case("all") {
                mention_all = true;
                remaining = after_at[end..].trim_start();
                continue;
            }
            if let Some(m) = self.room.member(token) {
                let alias = m.alias.clone();
                if !mentioned.iter().any(|a| a == &alias) {
                    mentioned.push(alias);
                }
                remaining = after_at[end..].trim_start();
                continue;
            }
            break;
        }

        let all_aliases: Vec<String> = self.room.members.iter().map(|m| m.alias.clone()).collect();
        let body = if remaining.is_empty() {
            raw.to_string()
        } else {
            remaining.to_string()
        };

        if mention_all || mentioned.is_empty() {
            (MessageTarget::All, body, all_aliases)
        } else if mentioned.len() == 1 {
            let alias = mentioned[0].clone();
            (MessageTarget::Member(alias), body, mentioned)
        } else {
            (MessageTarget::Members(mentioned.clone()), body, mentioned)
        }
    }

    fn handle_slash_command(&mut self, raw: &str) {
        let mut parts = raw.split_whitespace();
        let cmd = parts.next().unwrap_or("");
        let rest: Vec<&str> = parts.collect();

        if self.is_busy() && matches!(cmd, "/add" | "/remove" | "/rm" | "/rooms" | "/r" | "/blind") {
            self.status_notice = Some("Wait for the current turns or press Esc to stop.".into());
            return;
        }
        match cmd {
            "/memory" | "/remember" | "/forget" => {
                self.status_notice = Some(match self.memory_command(raw) {
                    Ok(text) if text.contains('\n') => "Room memory shown above.".into(),
                    Ok(text) => text,
                    Err(e) => format!("{e:#}"),
                });
            }
            "/blind" => self.start_blind(&raw[cmd.len()..]),
            "/quit" | "/q" | "/exit" => self.request_quit(),
            "/help" | "/h" => {
                self.modal = Modal::Help;
            }
            "/attach" | "/a" => {
                if self.is_busy() {
                    self.status_notice = Some("Wait for active turn(s) before attaching.".into());
                } else {
                    self.open_attach_modal();
                }
            }
            "/rooms" | "/r" => {
                self.open_rooms_modal();
            }
            "/discuss" | "/d" | "/auto" => {
                if self.is_busy() {
                    self.status_notice =
                        Some("Turn already running; press Esc to stop first.".into());
                    return;
                }
                self.start_auto_discussion(&rest);
            }
            "/exec" | "/run" => {
                if self.is_busy() {
                    self.status_notice =
                        Some("Turn already running; press Esc to stop first.".into());
                    return;
                }
                self.start_exec_turn(&rest);
            }
            "/handoff" | "/takeover" => {
                if self.is_busy() {
                    self.status_notice =
                        Some("Wait for active turn(s) or press Esc before handoff.".into());
                    return;
                }
                self.start_handoff(&rest);
            }
            "/perm" => {
                self.handle_perm_command(&rest);
            }
            "/math" | "/tex" => match rest.first().copied() {
                Some("raw" | "tex" | "latex") => {
                    self.math_mode = MathMode::Raw;
                    self.status_notice =
                        Some("Math display: Raw LaTeX (highlighted for easy copying)".into());
                }
                Some("uni" | "unicode") => {
                    self.math_mode = MathMode::Unicode;
                    self.status_notice =
                        Some("Math display: Unicode + highlighted".into());
                }
                _ => {
                    self.math_mode = match self.math_mode {
                        MathMode::Unicode => MathMode::Raw,
                        MathMode::Raw => MathMode::Unicode,
                    };
                    self.status_notice = Some(format!(
                        "Math display switched to: {} (use /math to toggle)",
                        self.math_mode.label()
                    ));
                }
            },
            "/stop" => {
                if self.is_busy() {
                    self.request_stop();
                } else {
                    self.status_notice = Some("Nothing is running.".into());
                }
            }
            "/models" | "/m" => {
                self.open_model_picker(0);
            }
            "/model" => match rest.len() {
                0 => self.open_model_picker(0),
                1 => {
                    if let Some(idx) = self
                        .room
                        .members
                        .iter()
                        .position(|m| m.alias.eq_ignore_ascii_case(rest[0]))
                    {
                        self.open_model_picker(idx);
                    } else {
                        self.status_notice = Some(format!(
                            "Member '{}' not found. Use /model or /model <alias> <model>",
                            rest[0]
                        ));
                    }
                }
                _ => {
                    let alias = rest[0];
                    let model = rest[1].to_string();
                    if let Some(m) = self.room.member_mut(alias) {
                        m.model = if model == "default" {
                            None
                        } else {
                            Some(model.clone())
                        };
                        let _ = self.store.save(&self.room);
                        self.status_notice =
                            Some(format!("Set {alias} model = {model} (applies on next turn)"));
                    } else {
                        self.status_notice = Some(format!("Member '{alias}' not found"));
                    }
                }
            },
            "/effort" => {
                if rest.len() >= 2 {
                    let alias = rest[0];
                    let effort = rest[1].to_string();
                    if let Some(m) = self.room.member_mut(alias) {
                        m.effort = if effort == "default" {
                            None
                        } else {
                            Some(effort.clone())
                        };
                        let _ = self.store.save(&self.room);
                        self.status_notice = Some(format!(
                            "Set {alias} effort = {effort} (applies on next turn)"
                        ));
                    } else {
                        self.status_notice = Some(format!("Member '{alias}' not found"));
                    }
                } else {
                    self.status_notice =
                        Some("Usage: /effort <alias> <low|medium|high|xhigh|default>".into());
                }
            }
            "/add" => {
                if let Some(prov_str) = rest.first() {
                    if prov_str.eq_ignore_ascii_case("acp") {
                        self.handle_add_acp(&rest[1..]);
                    } else if let Some(provider) = ProviderKind::from_str_loose(prov_str) {
                        let alias = rest.get(1).map(|s| s.to_string()).unwrap_or_else(|| {
                            let base = provider.as_str();
                            if self.room.member(base).is_none() {
                                base.to_string()
                            } else {
                                let mut i = 2;
                                while self.room.member(&format!("{base}-{i}")).is_some() {
                                    i += 1;
                                }
                                format!("{base}-{i}")
                            }
                        });
                        if self.room.member(&alias).is_some() {
                            self.status_notice = Some(format!("Member '{alias}' already exists."));
                        } else {
                            self.room.add_member(Member::new(alias.clone(), provider));
                            let _ = self.store.save(&self.room);
                            self.status_notice =
                                Some(format!("Added member '{alias}' ({provider})"));
                        }
                    } else {
                        self.status_notice = Some(
                            "Unknown provider. Use: /add <codex|agy|claude> [alias] OR /add acp [alias --] <cmd...>"
                                .into(),
                        );
                    }
                } else {
                    self.status_notice = Some(
                        "Usage: /add <codex|agy|claude> [alias] OR /add acp [alias --] <cmd...>"
                            .into(),
                    );
                }
            }
            "/remove" | "/rm" => {
                if let Some(alias) = rest.first() {
                    let before = self.room.members.len();
                    self.room
                        .members
                        .retain(|m| !m.alias.eq_ignore_ascii_case(alias));
                    if self.room.members.len() < before {
                        let _ = self.store.save(&self.room);
                        self.status_notice = Some(format!("Removed '{alias}'"));
                    } else {
                        self.status_notice = Some(format!("Member '{alias}' not found"));
                    }
                } else {
                    self.status_notice = Some("Usage: /remove <alias>".into());
                }
            }
            "/mode" => match rest.first().copied() {
                Some("seq" | "sequential") => {
                    self.dispatch_mode = DispatchMode::Sequential;
                    self.status_notice =
                        Some("Dispatch mode: sequential (B sees A's reply immediately)".into());
                }
                Some("par" | "parallel") => {
                    self.dispatch_mode = DispatchMode::Parallel;
                    self.status_notice =
                        Some("Dispatch mode: parallel (all respond simultaneously)".into());
                }
                _ => {
                    self.dispatch_mode = match self.dispatch_mode {
                        DispatchMode::Parallel => DispatchMode::Sequential,
                        DispatchMode::Sequential => DispatchMode::Parallel,
                    };
                    self.status_notice = Some(format!("Dispatch mode: {:?}", self.dispatch_mode));
                }
            },
            "/ro" | "/readonly" => {
                let next = if self.room.default_permission == PermissionMode::ReadOnly {
                    PermissionMode::Workspace
                } else {
                    PermissionMode::ReadOnly
                };
                self.room.set_default_permission(next);
                let _ = self.store.save(&self.room);
                self.status_notice = Some(format!(
                    "Room default permission -> {} (use /perm <alias> <ro|workspace|auto|yolo> for per-member)",
                    next.badge()
                ));
            }
            "/sessions" | "/s" => {
                let mut lines = vec![format!(
                    "Room #{} [default: {}] ({})",
                    self.room.id,
                    self.room.default_permission.badge(),
                    self.room.cwd
                )];
                for m in &self.room.members {
                    let hint = m.resume_hint_full();
                    let model_tag = match (&m.model, &m.effort) {
                        (Some(mo), Some(ef)) => format!("{mo}/{ef}"),
                        (Some(mo), None) => mo.clone(),
                        (None, Some(ef)) => format!("default/{ef}"),
                        (None, None) => "default".to_string(),
                    };
                    let perm = self.room.effective_permission(m);
                    lines.push(format!(
                        "  {} = {} [{} · {} · {}] -> {}",
                        m.label(),
                        self.room.agent_name(&m.alias, self.room.next_seq),
                        m.provider,
                        perm.badge(),
                        model_tag,
                        hint
                    ));
                }
                self.push_system_note(lines.join("\n"));
            }
            _ => {
                self.status_notice =
                    Some(format!("Unknown command '{cmd}'. Type /help for commands."));
            }
        }
    }

    fn handle_perm_command(&mut self, args: &[&str]) {
        match args.len() {
            0 => {
                let summary: Vec<String> = self
                    .room
                    .members
                    .iter()
                    .map(|m| {
                        format!(
                            "{}={}",
                            m.alias,
                            self.room.effective_permission(m).badge()
                        )
                    })
                    .collect();
                self.status_notice = Some(format!(
                    "Permissions: room={} | {}  (use /perm <mode> or /perm <alias> <ro|workspace|auto|yolo|inherit>)",
                    self.room.default_permission.badge(),
                    summary.join(", ")
                ));
            }
            1 => {
                if let Some(perm) = PermissionMode::from_str_loose(args[0]) {
                    self.room.set_default_permission(perm);
                    let _ = self.store.save(&self.room);
                    self.status_notice = Some(format!(
                        "Room default permission set to {} ({})",
                        perm.badge(),
                        perm.as_str()
                    ));
                } else {
                    self.status_notice = Some(
                        "Usage: /perm <ro|workspace|auto|yolo> OR /perm <alias> <ro|workspace|auto|yolo|inherit>"
                            .into(),
                    );
                }
            }
            _ => {
                let alias = args[0];
                let mode_str = args[1];
                if mode_str.eq_ignore_ascii_case("inherit")
                    || mode_str.eq_ignore_ascii_case("default")
                {
                    if let Some(m) = self.room.member_mut(alias) {
                        m.permission = None;
                        let _ = self.store.save(&self.room);
                        self.status_notice = Some(format!(
                            "Reset {alias} permission to inherit room default ({})",
                            self.room.default_permission.badge()
                        ));
                    } else {
                        self.status_notice = Some(format!("Member '{alias}' not found"));
                    }
                    return;
                }
                let Some(perm) = PermissionMode::from_str_loose(mode_str) else {
                    self.status_notice = Some(
                        "Unknown permission. Use: ro, workspace, auto, yolo, or inherit".into(),
                    );
                    return;
                };
                if let Some(m) = self.room.member_mut(alias) {
                    m.permission = Some(perm);
                    let _ = self.store.save(&self.room);
                    self.status_notice =
                        Some(format!("Set {alias} permission -> {}", perm.badge()));
                } else {
                    self.status_notice = Some(format!("Member '{alias}' not found"));
                }
            }
        }
    }

    fn start_exec_turn(&mut self, args: &[&str]) {
        let Some(alias_arg) = args.first() else {
            self.status_notice =
                Some("Usage: /exec <alias> [workspace|auto|yolo] <task instruction>".into());
            return;
        };
        let Some(member) = self.room.member(alias_arg).cloned() else {
            self.status_notice = Some(format!("Member '{alias_arg}' not found."));
            return;
        };

        let (explicit_perm, task_slice) = match args
            .get(1)
            .and_then(|s| PermissionMode::from_str_loose(s))
        {
            Some(p) => (Some(p), &args[2..]),
            None => (None, &args[1..]),
        };

        let current_perm = self.room.effective_permission(&member);
        let exec_perm = explicit_perm.unwrap_or_else(|| {
            if current_perm.rank() >= PermissionMode::Workspace.rank() {
                current_perm
            } else {
                PermissionMode::Workspace
            }
        });

        let instruction = if task_slice.is_empty() {
            "Proceed to execute the agreed plan from the discussion above.".to_string()
        } else {
            task_slice.join(" ")
        };

        let target = MessageTarget::Exec {
            alias: member.alias.clone(),
            permission: exec_perm,
        };
        self.room.push_message(
            "You".to_string(),
            None,
            instruction,
            vec![],
            target.clone(),
            false,
        );
        let _ = self.store.save(&self.room);

        self.status_notice = Some(format!(
            "Delegating execution to {} [{}] — other members stay read-only",
            member.alias,
            exec_perm.badge()
        ));

        self.spawn_member_turn(
            &member.alias,
            target,
            PromptContext::Exec {
                permission: exec_perm,
            },
            Some(exec_perm),
        );
    }

    fn handle_add_acp(&mut self, args: &[&str]) {
        if args.is_empty() {
            self.status_notice = Some(
                "Usage: /add acp <alias> -- <cmd> [args...]  (e.g. /add acp opencode -- opencode acp)"
                    .into(),
            );
            return;
        }
        let (raw_alias, cmd_slice): (Option<&str>, &[&str]) =
            if let Some(sep_idx) = args.iter().position(|&s| s == "--") {
                if sep_idx == 0 || sep_idx + 1 >= args.len() {
                    self.status_notice =
                        Some("Usage: /add acp <alias> -- <cmd> [args...]".into());
                    return;
                }
                (Some(args[0]), &args[sep_idx + 1..])
            } else {
                (None, args)
            };

        let cmd: Vec<String> = cmd_slice.iter().map(|s| s.to_string()).collect();
        let base = raw_alias
            .unwrap_or_else(|| cmd[0].rsplit('/').next().unwrap_or("acp"))
            .to_string();

        let alias = if raw_alias.is_some() {
            if self.room.member(&base).is_some() {
                self.status_notice = Some(format!("Member '{base}' already exists."));
                return;
            }
            base
        } else if self.room.member(&base).is_none() {
            base
        } else {
            let mut i = 2;
            while self.room.member(&format!("{base}-{i}")).is_some() {
                i += 1;
            }
            format!("{base}-{i}")
        };

        let cmd_desc = cmd.join(" ");
        self.room.add_member(Member::new_acp(alias.clone(), cmd));
        let _ = self.store.save(&self.room);
        self.status_notice = Some(format!("Added ACP member '{alias}' (`{cmd_desc}`)"));
    }

    fn start_handoff(&mut self, args: &[&str]) {
        let alias = match args.first() {
            Some(a) => a.to_string(),
            None => match self.room.members.first() {
                Some(m) => m.alias.clone(),
                None => {
                    self.status_notice = Some("No members in room.".into());
                    return;
                }
            },
        };
        let Some(member) = self.room.member(&alias).cloned() else {
            self.status_notice = Some(format!("Member '{alias}' not found."));
            return;
        };
        if member.provider == ProviderKind::Acp {
            self.status_notice = Some(format!(
                "'{alias}' is an ACP stdio agent (no interactive TUI). Use `/exec {alias} workspace <task>` instead."
            ));
            return;
        }

        let rest_args = if args.len() > 1 { &args[1..] } else { &[] };
        let (explicit_perm, note_slice) = match rest_args
            .first()
            .and_then(|s| PermissionMode::from_str_loose(s))
        {
            Some(p) => (Some(p), &rest_args[1..]),
            None => (None, rest_args),
        };

        if !note_slice.is_empty() {
            let note = note_slice.join(" ");
            self.room.push_message(
                "You".to_string(),
                None,
                note,
                vec![],
                MessageTarget::Member(member.alias.clone()),
                false,
            );
        }

        let initial_prompt = if let Some((mut prompt, seqs)) =
            build_incremental_prompt(&self.room, &member, PromptContext::Handoff)
        {
            self.memory.prepend(&member, &mut prompt);
            if let Some(m) = self.room.member_mut(&member.alias) {
                m.seen_seqs.extend(seqs);
                m.introduced = true;
            }
            Some(prompt)
        } else {
            None
        };

        let _ = self.store.save(&self.room);

        let cur_perm = self.room.effective_permission(&member);
        let handoff_perm = explicit_perm.unwrap_or_else(|| {
            if cur_perm.is_writable() {
                cur_perm
            } else {
                PermissionMode::Workspace
            }
        });

        self.pending_handoff = Some(HandoffRequest {
            alias: member.alias,
            provider: member.provider,
            cwd: self.room.cwd.clone(),
            session_id: member.session_id,
            model: member.model,
            effort: member.effort,
            permission: handoff_perm,
            initial_prompt,
        });
    }

    pub fn finish_handoff(
        &mut self,
        alias: &str,
        new_session_id: Option<String>,
        harvested_summary: Option<String>,
        exit_note: String,
    ) {
        if let Some(sid) = new_session_id {
            if let Some(m) = self.room.member_mut(alias) {
                m.session_id = Some(sid);
                m.introduced = true;
            }
        }
        if let Some(summary) = harvested_summary {
            if let Some(prov) = self.room.member(alias).map(|m| m.provider) {
                let seq = self.room.push_message(
                    alias.to_string(),
                    Some(prov),
                    summary,
                    vec!["interactive handoff".to_string()],
                    MessageTarget::All,
                    false,
                );
                if let Some(m) = self.room.member_mut(alias) {
                    m.seen_seqs.insert(seq);
                }
            }
        }
        let _ = self.store.save(&self.room);
        self.status_notice = Some(exit_note);
        self.scroll_to_bottom();
    }

    fn start_auto_discussion(&mut self, args: &[&str]) {
        if self.room.members.is_empty() {
            self.status_notice = Some("No members in room.".into());
            return;
        }

        let (total_rounds, topic_slice) = match args.first().and_then(|s| s.parse::<usize>().ok()) {
            Some(n) if n >= 1 => (n.min(20), &args[1..]),
            _ => (1usize, args),
        };

        if !topic_slice.is_empty() {
            let topic = topic_slice.join(" ");
            self.room.push_message(
                "You".to_string(),
                None,
                topic,
                vec![],
                MessageTarget::Discuss,
                false,
            );
            let _ = self.store.save(&self.room);
        }

        let mut with_unread = Vec::new();
        let mut without_unread = Vec::new();
        for m in &self.room.members {
            if !self.room.unread_for(m).is_empty() {
                with_unread.push(m.alias.clone());
            } else {
                without_unread.push(m.alias.clone());
            }
        }

        if with_unread.is_empty() {
            self.status_notice = Some(
                "No unread messages to discuss yet. Pass a topic: /discuss 3 <your topic>".into(),
            );
            return;
        }

        let mut order = with_unread;
        order.extend(without_unread);
        let mut queue: VecDeque<String> = order.iter().cloned().collect();
        let Some(first) = queue.pop_front() else {
            return;
        };

        self.auto_discussion = Some(AutoDiscussion {
            blind_topic: None,
            current_round: 1,
            total_rounds,
            order,
            queue,
            converged_in_round: 0,
        });

        self.status_notice = Some(if total_rounds > 1 {
            format!(
                "Autonomous discussion started (Round 1/{total_rounds}) — type to interject, Esc to finish after this reply"
            )
        } else {
            "Running 1-round discussion. Esc to finish after this reply.".into()
        });

        self.spawn_member_turn(
            &first,
            MessageTarget::Discuss,
            PromptContext::Discuss {
                round: 1,
                total: total_rounds,
            },
            None,
        );
    }

    fn dispatch_to_aliases(&mut self, aliases: Vec<String>, target: MessageTarget) {
        let writable_count = aliases
            .iter()
            .filter_map(|a| self.room.member(a))
            .filter(|m| self.room.effective_permission(m).is_writable())
            .count();

        let force_seq = self.dispatch_mode == DispatchMode::Sequential || writable_count >= 2;
        if writable_count >= 2 && self.dispatch_mode == DispatchMode::Parallel {
            self.status_notice =
                Some("Multiple writable members — running sequentially to prevent file conflicts.".into());
        }

        if force_seq && aliases.len() > 1 {
            let mut iter = aliases.into_iter();
            if let Some(first) = iter.next() {
                for rest in iter {
                    self.pending_seq_queue.push_back((rest, target.clone()));
                }
                self.spawn_member_turn(&first, target, PromptContext::Normal, None);
            }
        } else {
            for alias in aliases {
                self.spawn_member_turn(&alias, target.clone(), PromptContext::Normal, None);
            }
        }
    }

    fn spawn_member_turn(
        &mut self,
        alias: &str,
        target: MessageTarget,
        ctx: PromptContext,
        perm_override: Option<PermissionMode>,
    ) {
        let Some(member) = self.room.member(alias).cloned() else {
            return;
        };
        let Some((mut prompt, sent_seqs)) = build_incremental_prompt(&self.room, &member, ctx) else {
            return;
        };

        self.memory.prepend(&member, &mut prompt);
        let permission = perm_override.unwrap_or_else(|| self.room.effective_permission(&member));

        let req = TurnRequest {
            runtime: self.providers.runtime(&self.room.id),
            alias: member.alias.clone(),
            provider: member.provider,
            cwd: member
                .worker
                .as_ref()
                .map_or(&self.room.cwd, |w| &w.cwd)
                .clone(),
            prompt,
            session_id: member.session_id.clone(),
            permission,
            model: member.model.clone(),
            effort: member.effort.clone(),
            acp_command: member.acp_command.clone(),
        };

        let (cancel_tx, cancel_rx) = oneshot::channel();
        self.cancel_txs.insert(member.alias.clone(), cancel_tx);
        self.active_turns.insert(
            member.alias.clone(),
            ActiveTurn {
                blind_round: match ctx {
                    PromptContext::Blind { round, .. } => Some(round),
                    _ => None,
                },
                alias: member.alias.clone(),
                provider: member.provider,
                text: String::new(),
                status: if permission.is_writable() {
                    format!("executing [{}]...", permission.badge())
                } else {
                    "thinking...".to_string()
                },
                tools: Vec::new(),
                sent_seqs,
                target,
            },
        );

        let tx = self.event_tx.clone();
        if let Some(binding) = member.worker {
            crate::remote::dispatch(self.workers.as_ref(), binding, req, tx, cancel_rx);
        } else {
            tokio::spawn(self.providers.clone().run(req, tx, cancel_rx));
        }
    }

    pub fn stop_hint(&self) -> Option<&'static str> {
        match self.stop {
            StopState::Running => None,
            StopState::AfterSpeaker => Some("Finishing active replies. Esc again to cancel now."),
            StopState::Quitting(_) => {
                Some("Saving and quitting in up to 3s. Esc to cancel turns now.")
            }
            StopState::CancellingForExit(_) => {
                Some("Cancelling turns and saving partial replies...")
            }
        }
    }

    fn request_stop(&mut self) {
        // Drop the schedule, keeping the speaker's process and cancellation
        // channel alive. A second request now takes the immediate path.
        if self.auto_discussion.take().is_some() && !self.active_turns.is_empty() {
            self.pending_seq_queue.clear();
            self.stop = StopState::AfterSpeaker;
            self.status_notice = None;
        } else if self.is_busy() {
            self.cancel_all_turns();
            self.status_notice = Some("Cancellation requested.".into());
        } else {
            self.status_notice = None;
        }
    }

    fn request_quit(&mut self) {
        self.modal = Modal::None;
        self.pending_seq_queue.clear();
        self.auto_discussion = None;
        self.stop = StopState::Quitting(Instant::now() + QUIT_GRACE);
    }

    fn force_quit(&mut self, now: Instant) {
        self.cancel_all_turns();
        self.stop = StopState::CancellingForExit(now + CANCEL_GRACE);
    }

    // The normal event loop keeps draining provider output during shutdown.
    // Active turns also keep the spinner clock running to enforce both deadlines.
    pub fn ready_to_quit(&mut self, now: Instant) -> bool {
        match self.stop {
            StopState::Running | StopState::AfterSpeaker => false,
            _ if self.active_turns.is_empty() => true,
            StopState::Quitting(deadline) => {
                if now >= deadline {
                    self.force_quit(now);
                }
                false
            }
            StopState::CancellingForExit(deadline) => now >= deadline,
        }
    }

    // A provider may hang or the terminal may close before Finished arrives.
    // Preserve the text already received, without scheduling another speaker.
    pub fn finish_exit(&mut self) -> Result<()> {
        self.cancel_all_turns();
        for alias in self.active_turns.keys().cloned().collect::<Vec<_>>() {
            self.handle_stream_event(StreamEvent::Finished {
                alias,
                final_text: String::new(),
                session_id: None,
                tools: vec![],
                error: Some("interrupted during exit".into()),
            });
        }
        self.save_now()
    }

    pub(crate) fn cancel_all_turns(&mut self) {
        self.stop = StopState::Running;
        self.pending_seq_queue.clear();
        self.auto_discussion = None;
        for (_, tx) in self.cancel_txs.drain() {
            let _ = tx.send(());
        }
    }

    /// Preserve provider order across agents. A completion requests an immediate
    /// draw, but later events in the same batch must still be applied.
    pub fn handle_stream_batch(&mut self, events: impl IntoIterator<Item = StreamEvent>) -> bool {
        let mut finished = false;
        for ev in events {
            finished |= matches!(ev, StreamEvent::Finished { .. });
            self.handle_stream_event(ev);
        }
        finished
    }

    fn handle_stream_event(&mut self, ev: StreamEvent) {
        match ev {
            StreamEvent::SessionId { alias, session_id } => {
                if let Some(m) = self.room.member_mut(&alias) {
                    if m.session_id.as_ref() != Some(&session_id) {
                        m.session_id = Some(session_id);
                        let _ = self.store.save(&self.room);
                    }
                }
            }
            StreamEvent::TextDelta { alias, delta } => {
                if let Some(turn) = self.active_turns.get_mut(&alias) {
                    turn.text.push_str(&delta);
                    turn.status = "replying...".to_string();
                }
            }
            StreamEvent::TextReplace { alias, text } => {
                if let Some(turn) = self.active_turns.get_mut(&alias) {
                    turn.text = text;
                    turn.status = "replying...".to_string();
                }
            }
            StreamEvent::ToolActivity { alias, summary } => {
                if let Some(turn) = self.active_turns.get_mut(&alias) {
                    turn.status = summary.clone();
                    if !turn.tools.contains(&summary) {
                        turn.tools.push(summary);
                    }
                }
            }
            StreamEvent::Thinking { alias, summary } => {
                if let Some(turn) = self.active_turns.get_mut(&alias) {
                    turn.status = format!("thinking: {summary}");
                }
            }
            StreamEvent::Finished {
                alias,
                final_text,
                session_id,
                tools,
                error,
            } => {
                self.cancel_txs.remove(&alias);
                let Some(turn) = self.active_turns.remove(&alias) else {
                    return;
                };

                if let Some(sid) = session_id {
                    if let Some(m) = self.room.member_mut(&alias) {
                        m.session_id = Some(sid);
                    }
                }

                let blind = self.auto_discussion.as_ref().is_some_and(|ad| ad.blind_topic.is_some());
                let error = if blind && error.is_none() && final_text.trim().is_empty() {
                    Some("empty blind response".to_string())
                } else {
                    error
                };
                let merged_tools = if tools.is_empty() { turn.tools } else { tools };
                // Provider status is authoritative, independent of the reply text.
                let is_err = error.is_some();
                let body = if let Some(err) = error {
                    let partial = if final_text.trim().is_empty() {
                        turn.text.trim()
                    } else {
                        final_text.trim()
                    };
                    if partial.is_empty() {
                        format!("[error] {err}")
                    } else {
                        format!("{partial}\n\n[error] {err}")
                    }
                } else if final_text.trim().is_empty() {
                    "(empty response)".to_string()
                } else {
                    final_text.trim().to_string()
                };

                let converged = !is_err && body.to_ascii_uppercase().contains("[CONVERGED]");

                let new_seq = self.room.push_message(
                    alias.clone(),
                    Some(turn.provider),
                    body,
                    merged_tools,
                    turn.target,
                    is_err,
                );

                self.room.messages.last_mut().unwrap().blind_round = turn.blind_round;

                if !is_err {
                    if let Some(m) = self.room.member_mut(&alias) {
                        m.seen_seqs.extend(turn.sent_seqs);
                        m.seen_seqs.insert(new_seq);
                        m.introduced = true;
                        self.memory.delivered(m);
                    }
                }

                let _ = self.store.save(&self.room);

                // A failure in any slot blocks the next round, even if the
                // last participant later succeeds. Let outstanding replies finish.
                if blind && is_err {
                    self.auto_discussion = None;
                    self.status_notice = Some("Blind review stopped after a failed reply.".into());
                }
                if !self.active_turns.is_empty() {
                    return;
                }

                if self.stop == StopState::AfterSpeaker {
                    self.stop = StopState::Running;
                    self.status_notice = Some(if is_err {
                        "Discussion stopped. The last reply failed.".into()
                    } else {
                        "Discussion stopped after the current replies.".into()
                    });
                    return;
                }
                if self.auto_discussion.is_some() {
                    if is_err {
                        let ad = self.auto_discussion.take().unwrap();
                        self.status_notice = Some(format!(
                            "Paused autonomous discussion (round {}/{}) due to error.",
                            ad.current_round, ad.total_rounds
                        ));
                        return;
                    }
                    self.advance_auto_discussion(converged);
                    return;
                }

                if let Some((next_alias, next_target)) = self.pending_seq_queue.pop_front() {
                    self.spawn_member_turn(&next_alias, next_target, PromptContext::Normal, None);
                }
            }
        }
    }

    fn advance_auto_discussion(&mut self, last_converged: bool) {
        let Some(mut ad) = self.auto_discussion.take() else {
            return;
        };
        if ad.blind_topic.is_some() {
            return self.advance_blind(ad);
        }
        if last_converged {
            ad.converged_in_round += 1;
        }

        while let Some(next_alias) = ad.queue.pop_front() {
            let has_unread = self
                .room
                .member(&next_alias)
                .map(|m| !self.room.unread_for(m).is_empty())
                .unwrap_or(false);
            if has_unread {
                let r = ad.current_round;
                let t = ad.total_rounds;
                self.auto_discussion = Some(ad);
                self.spawn_member_turn(
                    &next_alias,
                    MessageTarget::Discuss,
                    PromptContext::Discuss { round: r, total: t },
                    None,
                );
                return;
            }
        }

        let member_count = ad.order.len().max(1);
        if ad.total_rounds > 1 && ad.converged_in_round >= member_count {
            self.status_notice = Some(format!(
                "Autonomous discussion converged early at round {}/{}.",
                ad.current_round, ad.total_rounds
            ));
            return;
        }

        if ad.current_round < ad.total_rounds {
            ad.current_round += 1;
            ad.converged_in_round = 0;
            ad.queue = ad.order.iter().cloned().collect();
            let r = ad.current_round;
            let t = ad.total_rounds;
            while let Some(next_alias) = ad.queue.pop_front() {
                let has_unread = self
                    .room
                    .member(&next_alias)
                    .map(|m| !self.room.unread_for(m).is_empty())
                    .unwrap_or(false);
                if has_unread {
                    self.auto_discussion = Some(ad);
                    self.status_notice = Some(format!(
                        "Autonomous discussion Round {r}/{t} — type to interject, Esc to finish after this reply"
                    ));
                    self.spawn_member_turn(
                        &next_alias,
                        MessageTarget::Discuss,
                        PromptContext::Discuss { round: r, total: t },
                        None,
                    );
                    return;
                }
            }
        }

        self.status_notice = Some(format!(
            "Autonomous discussion finished ({}/{} rounds).",
            ad.current_round, ad.total_rounds
        ));
    }

    pub fn save_now(&self) -> Result<()> {
        if !self.room.messages.is_empty()
            || self.room.members.iter().any(|m| m.session_id.is_some())
        {
            self.store.save(&self.room)?;
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn test_app() -> App {
        let dir = std::env::temp_dir().join(format!("mbs_app_{}", uuid::Uuid::new_v4()));
        let store = RoomStore::new(dir).unwrap();
        let room = Room::new(
            "/tmp/test".into(),
            vec![
                Member::new("codex".into(), ProviderKind::Codex),
                Member::new("agy".into(), ProviderKind::Agy),
            ],
            PermissionMode::ReadOnly,
        );
        let (etx, _) = mpsc::unbounded_channel();
        let (stx, _) = mpsc::unbounded_channel();
        let (mtx, _) = mpsc::unbounded_channel();
        App::new(store, room, etx, stx, mtx)
    }

    fn discussion() -> (App, oneshot::Receiver<()>) {
        let mut app = test_app();
        let seq = app.room.push_message(
            "You".into(),
            None,
            "topic".into(),
            vec![],
            MessageTarget::Discuss,
            false,
        );
        app.auto_discussion = Some(AutoDiscussion {
            blind_topic: None,
            current_round: 1,
            total_rounds: 3,
            order: vec!["codex".into(), "agy".into()],
            queue: VecDeque::from(["agy".into()]),
            converged_in_round: 0,
        });
        let (tx, rx) = oneshot::channel();
        app.cancel_txs.insert("codex".into(), tx);
        app.active_turns.insert(
            "codex".into(),
            ActiveTurn {
                blind_round: None,
                alias: "codex".into(),
                provider: ProviderKind::Codex,
                text: "draft".into(),
                status: "replying".into(),
                tools: vec![],
                sent_seqs: vec![seq],
                target: MessageTarget::Discuss,
            },
        );
        (app, rx)
    }

    fn finish(text: &str, error: Option<&str>) -> StreamEvent {
        StreamEvent::Finished {
            alias: "codex".into(),
            final_text: text.into(),
            session_id: Some("session".into()),
            tools: vec![],
            error: error.map(str::to_owned),
        }
    }

    #[test]
    fn first_esc_finishes_only_this_speaker_and_syncs_the_reply() {
        let (mut app, mut rx) = discussion();
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(rx.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        assert!(app.auto_discussion.is_none() && app.is_busy());
        assert_eq!(app.stop, StopState::AfterSpeaker);
        app.handle_stream_event(finish("[error] is a literal example", None));
        assert!(!app.is_busy());
        assert_eq!(app.stop, StopState::Running);
        let room = app.store.load(&app.room.id).unwrap();
        assert!(!room.messages[1].is_error);
        assert_eq!(room.member("codex").unwrap().seen_seqs.len(), 2);
        assert_eq!(room.unread_for(room.member("agy").unwrap()).len(), 2);
    }

    #[test]
    fn second_stop_interrupts_and_excludes_partial_reply_from_peer_context() {
        let (mut app, mut rx) = discussion();
        app.handle_slash_command("/stop");
        app.handle_key(KeyEvent::new_with_kind(
            KeyCode::Esc,
            KeyModifiers::NONE,
            KeyEventKind::Repeat,
        ));
        assert_eq!(rx.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(rx.try_recv(), Ok(()));
        app.handle_stream_event(finish("partial [CONVERGED]", Some("cancelled by user")));
        let room = app.store.load(&app.room.id).unwrap();
        let draft = &room.messages[1];
        assert!(draft.is_error && draft.text.contains("partial"));
        let codex = room.member("codex").unwrap();
        assert_eq!(codex.session_id.as_deref(), Some("session"));
        assert!(codex.seen_seqs.is_empty() && !codex.introduced);
        let (prompt, seqs) = build_incremental_prompt(
            &room,
            room.member("agy").unwrap(),
            PromptContext::Discuss { round: 1, total: 3 },
        )
        .unwrap();
        assert_eq!(seqs, vec![1]);
        assert!(!prompt.contains("partial"));
        assert!(prompt.contains("initial take"));
        assert!(!app.is_busy());
    }

    #[test]
    fn provider_error_stops_discussion_even_after_streaming_text() {
        let (mut app, _) = discussion();
        app.handle_stream_event(finish("", Some("read error")));
        assert!(!app.is_busy());
        let msg = &app.room.messages[1];
        assert!(msg.is_error && msg.text.contains("draft"));
        assert!(app.status_notice.unwrap().contains("error"));
    }

    #[test]
    fn ordinary_turn_still_cancels_on_first_escape() {
        let (mut app, mut rx) = discussion();
        app.auto_discussion = None;
        app.active_turns.get_mut("codex").unwrap().target = MessageTarget::All;
        app.pending_seq_queue
            .push_back(("agy".into(), MessageTarget::All));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(rx.try_recv(), Ok(()));
        assert!(app.pending_seq_queue.is_empty());
    }

    #[test]
    fn quit_accepts_normal_completion_before_timeout() {
        let (mut app, mut rx) = discussion();
        app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL));
        assert!(!app.ready_to_quit(Instant::now()));
        assert_eq!(rx.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        assert!(app.auto_discussion.is_none());
        app.handle_stream_event(finish("complete", None));
        assert!(app.ready_to_quit(Instant::now()));
        app.finish_exit().unwrap();
        let room = app.store.load(&app.room.id).unwrap();
        assert_eq!(room.messages.len(), 2);
        assert!(!room.messages[1].is_error);
    }

    #[test]
    fn quit_timeout_cancels_then_saves_draft_even_without_finished_event() {
        let (mut app, mut rx) = discussion();
        app.handle_stream_event(StreamEvent::SessionId {
            alias: "codex".into(),
            session_id: "native".into(),
        });
        app.handle_slash_command("/quit");
        let timeout = Instant::now() + QUIT_GRACE;
        assert!(!app.ready_to_quit(timeout));
        assert_eq!(rx.try_recv(), Ok(()));
        assert!(app.ready_to_quit(timeout + CANCEL_GRACE));
        app.finish_exit().unwrap();
        let room = app.store.load(&app.room.id).unwrap();
        assert!(room.messages[1].is_error && room.messages[1].text.contains("draft"));
        assert_eq!(
            room.member("codex").unwrap().session_id.as_deref(),
            Some("native")
        );
    }

    #[test]
    fn stream_batch_keeps_updates_after_another_agent_finishes() {
        let mut app = test_app();
        for member in &app.room.members {
            app.active_turns.insert(
                member.alias.clone(),
                ActiveTurn {
                    blind_round: None,
                    alias: member.alias.clone(),
                    provider: member.provider,
                    text: String::new(),
                    status: String::new(),
                    tools: vec![],
                    sent_seqs: vec![],
                    target: MessageTarget::All,
                },
            );
        }
        let delta = |s: &str| StreamEvent::TextDelta {
            alias: "agy".into(),
            delta: s.into(),
        };
        assert!(!app.handle_stream_batch([delta("one"), delta("two")]));
        assert_eq!(app.active_turns["agy"].text, "onetwo");
        assert!(app.handle_stream_batch([
            StreamEvent::TextReplace {
                alias: "agy".into(),
                text: "new".into()
            },
            StreamEvent::Finished {
                alias: "codex".into(),
                final_text: "done".into(),
                session_id: None,
                tools: vec![],
                error: None,
            },
            delta(" text"),
        ]));
        assert_eq!(app.active_turns["agy"].text, "new text");
        assert_eq!(app.room.messages[0].text, "done");
    }

    #[test]
    fn parses_multiple_leading_mentions() {
        let app = test_app();
        let (target, text, aliases) =
            app.parse_target("@codex @agy let's discuss architecture and caching");
        assert_eq!(aliases, vec!["codex", "agy"]);
        assert_eq!(text, "let's discuss architecture and caching");
        assert_eq!(
            target,
            MessageTarget::Members(vec!["codex".into(), "agy".into()])
        );
    }

    #[test]
    fn ignores_unknown_at_tokens_as_normal_text() {
        let app = test_app();
        let (target, text, aliases) = app.parse_target("@someone_else check this");
        assert_eq!(target, MessageTarget::All);
        assert_eq!(aliases, vec!["codex", "agy"]);
        assert_eq!(text, "@someone_else check this");
    }
}
