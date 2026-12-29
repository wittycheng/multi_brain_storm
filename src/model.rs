use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    Codex,
    Agy,
    Claude,
    Acp,
}

impl ProviderKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            ProviderKind::Codex => "codex",
            ProviderKind::Agy => "agy",
            ProviderKind::Claude => "claude",
            ProviderKind::Acp => "acp",
        }
    }

    pub fn display_name(&self) -> &'static str {
        match self {
            ProviderKind::Codex => "Codex",
            ProviderKind::Agy => "Agy",
            ProviderKind::Claude => "Claude",
            ProviderKind::Acp => "ACP",
        }
    }

    pub fn from_str_loose(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "codex" => Some(ProviderKind::Codex),
            "agy" | "antigravity" => Some(ProviderKind::Agy),
            "claude" | "claude-code" => Some(ProviderKind::Claude),
            "acp" => Some(ProviderKind::Acp),
            _ => None,
        }
    }

    pub fn resume_hint(&self, session_id: &str) -> String {
        match self {
            ProviderKind::Codex => format!("codex resume {session_id}"),
            ProviderKind::Agy => format!("agy -r {session_id}"),
            ProviderKind::Claude => format!("claude --resume {session_id}"),
            ProviderKind::Acp => format!("acp session {session_id}"),
        }
    }
}

impl fmt::Display for ProviderKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PermissionMode {
    #[default]
    ReadOnly,
    Workspace,
    Auto,
    Yolo,
}

impl PermissionMode {
    pub fn from_str_loose(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "ro" | "read-only" | "readonly" | "plan" => Some(PermissionMode::ReadOnly),
            "ws" | "work" | "workspace" | "workspace-write" | "edit" | "write" => {
                Some(PermissionMode::Workspace)
            }
            "auto" | "full" => Some(PermissionMode::Auto),
            "yolo" | "danger" | "bypass" => Some(PermissionMode::Yolo),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            PermissionMode::ReadOnly => "ro",
            PermissionMode::Workspace => "workspace",
            PermissionMode::Auto => "auto",
            PermissionMode::Yolo => "yolo",
        }
    }

    pub fn badge(&self) -> &'static str {
        match self {
            PermissionMode::ReadOnly => "RO",
            PermissionMode::Workspace => "WORK",
            PermissionMode::Auto => "AUTO",
            PermissionMode::Yolo => "YOLO",
        }
    }

    pub fn is_writable(&self) -> bool {
        !matches!(self, PermissionMode::ReadOnly)
    }

    pub fn rank(&self) -> u8 {
        match self {
            PermissionMode::ReadOnly => 0,
            PermissionMode::Workspace => 1,
            PermissionMode::Auto => 2,
            PermissionMode::Yolo => 3,
        }
    }
}

impl fmt::Display for PermissionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerBinding {
    pub name: String,
    pub cwd: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Member {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<WorkerBinding>,
    pub alias: String,
    pub provider: ProviderKind,
    pub session_id: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    #[serde(default)]
    pub permission: Option<PermissionMode>,
    /// Launch command for generic ACP agents (e.g. `["opencode", "acp"]` or `["dsh", "--acp"]`).
    #[serde(default)]
    pub acp_command: Option<Vec<String>>,
    #[serde(default)]
    pub seen_seqs: BTreeSet<usize>,
    #[serde(default)]
    pub introduced: bool,
    #[serde(default)]
    pub attached_existing: bool,
}

impl Member {
    pub fn new(alias: String, provider: ProviderKind) -> Self {
        Self {
            alias,
            worker: None,
            provider,
            session_id: None,
            model: None,
            effort: None,
            permission: None,
            acp_command: None,
            seen_seqs: BTreeSet::new(),
            introduced: false,
            attached_existing: false,
        }
    }

    pub fn new_acp(alias: String, cmd: Vec<String>) -> Self {
        let mut m = Self::new(alias, ProviderKind::Acp);
        m.acp_command = Some(cmd);
        m
    }

    pub fn model_catalog_key(&self) -> String {
        match self.provider {
            ProviderKind::Acp => {
                let cmd = self
                    .acp_command
                    .as_ref()
                    .map(|v| v.join(" "))
                    .unwrap_or_default();
                format!("acp:{cmd}")
            }
            other => other.as_str().to_string(),
        }
    }

    pub fn resume_hint_full(&self) -> String {
        match (&self.session_id, self.provider) {
            (Some(sid), ProviderKind::Acp) => {
                let cmd = self
                    .acp_command
                    .as_ref()
                    .map(|v| v.join(" "))
                    .unwrap_or_else(|| "acp".to_string());
                format!("mbs --acp \"{}={cmd}\"  (session {sid})", self.alias)
            }
            (Some(sid), p) => p.resume_hint(sid),
            (None, _) => "(not started yet)".to_string(),
        }
    }

    /// Both server snapshots and network frames handle delivery history separately.
    pub fn without_seen(&self) -> Self {
        Self {
            worker: self.worker.clone(),
            alias: self.alias.clone(),
            provider: self.provider,
            session_id: self.session_id.clone(),
            model: self.model.clone(),
            effort: self.effort.clone(),
            permission: self.permission,
            acp_command: self.acp_command.clone(),
            seen_seqs: BTreeSet::new(),
            introduced: self.introduced,
            attached_existing: self.attached_existing,
        }
    }

    pub fn label(&self) -> String {
        match &self.worker {
            Some(w) => format!("{}@{}", self.alias, w.name),
            None => self.alias.clone(),
        }
    }

    pub fn short_session(&self) -> String {
        match &self.session_id {
            Some(id) if id.len() > 8 => id.chars().take(8).collect(),
            Some(id) => id.clone(),
            None => "new".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum MessageTarget {
    All,
    Member(String),
    Members(Vec<String>),
    Discuss,
    Exec {
        alias: String,
        permission: PermissionMode,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blind_round: Option<usize>,
    pub seq: usize,
    pub sender: String,
    pub provider: Option<ProviderKind>,
    pub text: String,
    #[serde(default)]
    pub tools: Vec<String>,
    pub target: MessageTarget,
    pub timestamp: DateTime<Utc>,
    #[serde(default)]
    pub is_error: bool,
}

fn default_true() -> bool {
    true
}

/// Append-only so removal never renumbers a peer. A reused display alias
/// starts a new slot without changing the attribution of earlier replies.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct AgentSlot {
    alias: String,
    first_seq: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Room {
    pub id: String,
    pub title: String,
    pub cwd: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// Legacy v0.1 boolean kept for backward-compatible room loading.
    #[serde(default = "default_true")]
    pub read_only: bool,
    #[serde(default)]
    pub default_permission: PermissionMode,
    pub members: Vec<Member>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    agent_slots: Vec<AgentSlot>,
    pub messages: Vec<Message>,
    pub next_seq: usize,
}

impl Room {
    pub fn new(cwd: String, members: Vec<Member>, default_permission: PermissionMode) -> Self {
        let now = Utc::now();
        let id = uuid::Uuid::new_v4().to_string()[..8].to_string();
        let mut room = Self {
            id,
            title: "New Discussion".to_string(),
            cwd,
            created_at: now,
            updated_at: now,
            read_only: !default_permission.is_writable(),
            default_permission,
            agent_slots: Vec::new(),
            members: Vec::new(),
            messages: Vec::new(),
            next_seq: 1,
        };
        for member in members {
            room.add_member(member);
        }
        room
    }

    pub fn add_member(&mut self, member: Member) {
        self.agent_slots.push(AgentSlot {
            alias: member.alias.clone(),
            first_seq: self.next_seq,
        });
        self.members.push(member);
    }

    /// Rooms saved before anonymous labels have only aliases. Include past
    /// senders and introduce the new names without resetting native sessions.
    pub fn upgrade_agent_slots(&mut self) {
        if !self.agent_slots.is_empty() {
            return;
        }
        for member in &mut self.members {
            member.introduced = false;
            self.agent_slots.push(AgentSlot {
                alias: member.alias.clone(),
                first_seq: 1,
            });
        }
        for msg in &self.messages {
            if msg.provider.is_some()
                && !self
                    .agent_slots
                    .iter()
                    .any(|s| s.alias.eq_ignore_ascii_case(&msg.sender))
            {
                self.agent_slots.push(AgentSlot {
                    alias: msg.sender.clone(),
                    first_seq: 1,
                });
            }
        }
    }

    pub fn agent_name(&self, alias: &str, seq: usize) -> String {
        let Some(mut index) = self
            .agent_slots
            .iter()
            .rposition(|slot| slot.first_seq <= seq && slot.alias.eq_ignore_ascii_case(alias))
        else {
            // Incomplete historical metadata must never expose a display name.
            return "Agent".into();
        };
        // A..Z, AA..AZ, BA...
        let mut letters = String::new();
        loop {
            letters.insert(0, (b'A' + (index % 26) as u8) as char);
            if index < 26 {
                break;
            }
            index = index / 26 - 1;
        }
        format!("Agent-{letters}")
    }

    pub fn prompt_sender(&self, msg: &Message) -> String {
        if msg.provider.is_some() {
            self.agent_name(&msg.sender, msg.seq)
        } else {
            "User".into()
        }
    }

    // Slot history is needed on disk but not in every streaming UI update.
    pub fn journal_metadata(&self) -> Self {
        Self {
            agent_slots: self.agent_slots.clone(),
            ..self.metadata()
        }
    }

    pub fn metadata(&self) -> Self {
        Self {
            id: self.id.clone(),
            title: self.title.clone(),
            cwd: self.cwd.clone(),
            created_at: self.created_at,
            updated_at: self.updated_at,
            read_only: self.read_only,
            default_permission: self.default_permission,
            members: self.members.iter().map(Member::without_seen).collect(),
            agent_slots: Vec::new(),
            messages: Vec::new(),
            next_seq: self.next_seq,
        }
    }

    pub fn set_default_permission(&mut self, perm: PermissionMode) {
        self.default_permission = perm;
        self.read_only = !perm.is_writable();
    }

    pub fn effective_permission(&self, member: &Member) -> PermissionMode {
        member.permission.unwrap_or_else(|| {
            if self.default_permission == PermissionMode::ReadOnly && !self.read_only {
                PermissionMode::Workspace
            } else {
                self.default_permission
            }
        })
    }

    pub fn push_message(
        &mut self,
        sender: String,
        provider: Option<ProviderKind>,
        text: String,
        tools: Vec<String>,
        target: MessageTarget,
        is_error: bool,
    ) -> usize {
        let seq = self.next_seq;
        self.next_seq += 1;
        if self.title == "New Discussion" && sender == "You" && !text.trim().is_empty() {
            let clean: String = text
                .trim()
                .lines()
                .next()
                .unwrap_or("")
                .chars()
                .take(48)
                .collect();
            if !clean.is_empty() {
                self.title = clean;
            }
        }
        self.updated_at = Utc::now();
        self.messages.push(Message {
            blind_round: None,
            seq,
            sender,
            provider,
            text,
            tools,
            target,
            timestamp: self.updated_at,
            is_error,
        });
        seq
    }

    pub fn unread_for(&self, member: &Member) -> Vec<&Message> {
        self.messages
            .iter()
            .filter(|m| !m.is_error && !member.seen_seqs.contains(&m.seq))
            .collect()
    }

    pub fn member_mut(&mut self, alias: &str) -> Option<&mut Member> {
        self.members
            .iter_mut()
            .find(|m| m.alias.eq_ignore_ascii_case(alias))
    }

    pub fn member(&self, alias: &str) -> Option<&Member> {
        self.members
            .iter()
            .find(|m| m.alias.eq_ignore_ascii_case(alias))
    }
}

#[derive(Debug, Clone)]
pub struct DiscoveredSession {
    pub provider: ProviderKind,
    pub session_id: String,
    pub cwd: Option<String>,
    pub title: String,
    pub updated_label: String,
    pub sort_key: i64,
    pub acp_command: Option<Vec<String>>,
}

#[derive(Debug, Clone)]
pub struct HandoffRequest {
    pub alias: String,
    pub provider: ProviderKind,
    pub cwd: String,
    pub session_id: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub permission: PermissionMode,
    pub initial_prompt: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum StreamEvent {
    SessionId {
        alias: String,
        session_id: String,
    },
    TextDelta {
        alias: String,
        delta: String,
    },
    TextReplace {
        alias: String,
        text: String,
    },
    ToolActivity {
        alias: String,
        summary: String,
    },
    Thinking {
        alias: String,
        summary: String,
    },
    Finished {
        alias: String,
        final_text: String,
        session_id: Option<String>,
        tools: Vec<String>,
        error: Option<String>,
    },
}
