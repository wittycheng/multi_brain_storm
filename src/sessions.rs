use crate::model::{DiscoveredSession, ProviderKind};
use crate::provider::acp::probe_acp_blocking;
use chrono::{DateTime, Local, NaiveDateTime, TimeZone};
use serde_json::Value;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::Command;

pub fn discover_all_sessions(cwd: &str, acp_commands: &[Vec<String>]) -> Vec<DiscoveredSession> {
    let mut all = Vec::new();
    all.extend(discover_codex_sessions());
    all.extend(discover_agy_sessions());
    all.extend(discover_claude_sessions());

    for cmd in acp_commands {
        if let Ok(info) = probe_acp_blocking(cmd, cwd) {
            all.extend(info.sessions);
        }
    }

    // Sort: current cwd matches first, then newest first.
    all.sort_by(|a, b| {
        let a_match = a.cwd.as_deref().map(|p| same_dir(p, cwd)).unwrap_or(false);
        let b_match = b.cwd.as_deref().map(|p| same_dir(p, cwd)).unwrap_or(false);
        b_match.cmp(&a_match).then_with(|| b.sort_key.cmp(&a.sort_key))
    });
    all
}

pub fn same_dir(a: &str, b: &str) -> bool {
    let pa = a.trim_end_matches('/');
    let pb = b.trim_end_matches('/');
    pa == pb
}

pub fn discover_codex_sessions() -> Vec<DiscoveredSession> {
    let base = if let Ok(custom) = std::env::var("CODEX_HOME") {
        PathBuf::from(custom).join("sessions")
    } else if let Some(home) = dirs::home_dir() {
        home.join(".codex").join("sessions")
    } else {
        return Vec::new();
    };

    if !base.exists() {
        return Vec::new();
    }

    let mut files = Vec::new();
    collect_jsonl(&base, &mut files, 4);

    // Sort files by mtime descending first so we only parse the most recent 60 files.
    files.sort_by_key(|p| {
        fs::metadata(p)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| std::cmp::Reverse(d.as_secs()))
            .unwrap_or(std::cmp::Reverse(0))
    });
    files.truncate(60);

    let mut sessions = Vec::new();
    for path in files {
        if let Some(s) = parse_codex_session_file(&path) {
            sessions.push(s);
        }
    }
    sessions
}

fn collect_jsonl(dir: &Path, out: &mut Vec<PathBuf>, depth: usize) {
    if depth == 0 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_jsonl(&path, out, depth - 1);
        } else if path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
            out.push(path);
        }
    }
}

fn parse_codex_session_file(path: &Path) -> Option<DiscoveredSession> {
    let file = File::open(path).ok()?;
    let reader = BufReader::new(file);

    let mut session_id: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut ts_str: Option<String> = None;
    let mut title: Option<String> = None;

    for (idx, line) in reader.lines().enumerate() {
        if idx > 80 {
            break;
        }
        let Ok(line) = line else {
            break;
        };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(&line) else {
            continue;
        };

        match val.get("type").and_then(|v| v.as_str()) {
            Some("session_meta") => {
                if let Some(payload) = val.get("payload") {
                    session_id = payload
                        .get("id")
                        .or_else(|| payload.get("session_id"))
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());
                    cwd = payload
                        .get("cwd")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());
                    ts_str = payload
                        .get("timestamp")
                        .or_else(|| val.get("timestamp"))
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());
                }
            }
            Some("event_msg") if title.is_none() => {
                if let Some(payload) = val.get("payload") {
                    if payload.get("type").and_then(|v| v.as_str()) == Some("user_message") {
                        if let Some(msg) = payload.get("message").and_then(|v| v.as_str()) {
                            let clean = first_useful_line(msg);
                            if !clean.is_empty() {
                                title = Some(clean);
                            }
                        }
                    }
                }
            }
            Some("response_item") if title.is_none() => {
                if let Some(payload) = val.get("payload") {
                    if payload.get("role").and_then(|v| v.as_str()) == Some("user") {
                        if let Some(arr) = payload.get("content").and_then(|v| v.as_array()) {
                            for item in arr {
                                if let Some(text) = item.get("text").and_then(|v| v.as_str()) {
                                    let trimmed = text.trim();
                                    if !trimmed.starts_with("<environment_context>")
                                        && !trimmed.starts_with("# AGENTS.md")
                                        && !trimmed.starts_with("<INSTRUCTIONS>")
                                        && !trimmed.is_empty()
                                    {
                                        let clean = first_useful_line(trimmed);
                                        if !clean.is_empty() {
                                            title = Some(clean);
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }

        if session_id.is_some() && title.is_some() {
            break;
        }
    }

    let session_id = session_id.or_else(|| extract_uuid_from_filename(path))?;
    let (sort_key, updated_label) = file_mtime_and_label(path, ts_str.as_deref());

    Some(DiscoveredSession {
        provider: ProviderKind::Codex,
        session_id,
        cwd,
        title: title.unwrap_or_else(|| "(codex session)".to_string()),
        updated_label,
        sort_key,
        acp_command: None,
    })
}

pub fn discover_agy_sessions() -> Vec<DiscoveredSession> {
    let output = Command::new("agy")
        .args(["conversations", "list", "--sort", "age", "--limit", "0"])
        .output();

    let Ok(out) = output else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }

    let text = String::from_utf8_lossy(&out.stdout);
    let mut sessions = parse_agy_conversations_output(&text);

    // Enrich with workspace cwd (and preview fallback for untitled chats) from local read-only DB.
    let meta = load_agy_summary_metadata();
    for s in &mut sessions {
        if let Some((cwd, preview)) = meta.get(&s.session_id) {
            if s.cwd.is_none() {
                s.cwd = cwd.clone();
            }
            if (s.title.is_empty() || s.title == "(untitled)") && preview.is_some() {
                if let Some(p) = preview {
                    if !p.is_empty() {
                        s.title = p.clone();
                    }
                }
            }
        }
    }
    sessions
}

/// Read-only lookup of (cwd, preview) for Agy conversations from
/// `~/.gemini/antigravity-cli/conversation_summaries.db` and `~/.gemini/antigravity/conversation_summaries.db`.
/// Uses python3's built-in sqlite3 in `?mode=ro` to keep the Rust binary 100% static/C-free and NFS-safe.
fn load_agy_summary_metadata() -> HashMap<String, (Option<String>, Option<String>)> {
    let mut map = HashMap::new();
    let Some(home) = dirs::home_dir() else {
        return map;
    };
    let db_paths = [
        home.join(".gemini/antigravity/conversation_summaries.db"),
        home.join(".gemini/antigravity-cli/conversation_summaries.db"),
    ];

    let existing: Vec<String> = db_paths
        .into_iter()
        .filter(|p| p.exists())
        .map(|p| p.to_string_lossy().to_string())
        .collect();
    if existing.is_empty() {
        return map;
    }

    let script = r#"
import json, sqlite3, sys
out = {}
for p in sys.argv[1:]:
    try:
        conn = sqlite3.connect(f"file:{p}?mode=ro", uri=True, timeout=0.5)
        for cid, uris, prev in conn.execute("SELECT conversation_id, workspace_uris, preview FROM conversation_summaries"):
            out[cid] = [uris or "", prev or ""]
        conn.close()
    except Exception:
        pass
print(json.dumps(out))
"#;

    let mut cmd = Command::new("python3");
    cmd.arg("-c").arg(script);
    for p in &existing {
        cmd.arg(p);
    }

    let Ok(out) = cmd.output() else {
        return map;
    };
    if !out.status.success() {
        return map;
    }
    let Ok(parsed) = serde_json::from_slice::<HashMap<String, Vec<String>>>(&out.stdout) else {
        return map;
    };

    for (cid, pair) in parsed {
        let uris = pair.first().map(|s| s.as_str()).unwrap_or("");
        let preview = pair.get(1).map(|s| s.as_str()).unwrap_or("");
        let cwd = parse_first_workspace_uri(uris);
        let clean_prev = first_useful_line(preview);
        let prev_opt = if clean_prev.is_empty() {
            None
        } else {
            Some(clean_prev)
        };
        map.insert(cid, (cwd, prev_opt));
    }
    map
}

pub fn parse_first_workspace_uri(uris_json: &str) -> Option<String> {
    let arr: Vec<String> = serde_json::from_str(uris_json).ok()?;
    let first = arr.into_iter().find(|u| !u.trim().is_empty())?;
    let path = first.strip_prefix("file://").unwrap_or(&first);
    Some(percent_decode_path(path))
}

fn percent_decode_path(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

pub fn parse_agy_conversations_output(text: &str) -> Vec<DiscoveredSession> {
    let mut sessions = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("ID ")
            || trimmed.starts_with("Saved conversations")
            || trimmed.starts_with("Showing ")
            || trimmed.starts_with("No saved conversations")
        {
            continue;
        }
        // Format:
        // <uuid>  <num> <unit>  <YYYY-MM-DD> <HH:MM>  <status>  <title...>
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        if parts.len() < 6 {
            continue;
        }
        let id = parts[0];
        if id.len() < 32 || !id.contains('-') {
            continue;
        }

        // Find YYYY-MM-DD token index to be resilient to size formatting (e.g. "2.1 MB" vs "512 B" vs "0B")
        let Some(date_idx) = parts
            .iter()
            .position(|p| p.len() == 10 && p.as_bytes()[4] == b'-' && p.as_bytes()[7] == b'-')
        else {
            continue;
        };
        if date_idx + 2 >= parts.len() {
            continue;
        }
        let date_str = parts[date_idx];
        let time_str = parts[date_idx + 1];
        let dt_label = format!("{date_str} {time_str}");
        let sort_key = NaiveDateTime::parse_from_str(&dt_label, "%Y-%m-%d %H:%M")
            .ok()
            .and_then(|ndt| Local.from_local_datetime(&ndt).earliest())
            .map(|dt| dt.timestamp())
            .unwrap_or(0);

        // Title starts after status token (date_idx + 2)
        let title = if date_idx + 3 < parts.len() {
            parts[date_idx + 3..].join(" ")
        } else {
            "(untitled)".to_string()
        };

        sessions.push(DiscoveredSession {
            provider: ProviderKind::Agy,
            session_id: id.to_string(),
            cwd: None,
            title,
            updated_label: dt_label,
            sort_key,
            acp_command: None,
        });
    }
    sessions.sort_by(|a, b| b.sort_key.cmp(&a.sort_key));
    sessions
}

pub fn discover_claude_sessions() -> Vec<DiscoveredSession> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    let base = home.join(".claude").join("projects");
    if !base.exists() {
        return Vec::new();
    }

    let mut files = Vec::new();
    collect_jsonl(&base, &mut files, 2);
    files.sort_by_key(|p| {
        fs::metadata(p)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| std::cmp::Reverse(d.as_secs()))
            .unwrap_or(std::cmp::Reverse(0))
    });
    files.truncate(40);

    let mut sessions = Vec::new();
    for path in files {
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if stem.len() < 32 || !stem.contains('-') {
            continue;
        }
        let Ok(file) = File::open(&path) else {
            continue;
        };
        let reader = BufReader::new(file);
        let mut cwd: Option<String> = None;
        let mut title: Option<String> = None;
        for (idx, line) in reader.lines().enumerate() {
            if idx > 40 {
                break;
            }
            let Ok(line) = line else { break };
            let Ok(val) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if cwd.is_none() {
                cwd = val.get("cwd").and_then(|v| v.as_str()).map(|s| s.to_string());
            }
            if title.is_none() && val.get("type").and_then(|v| v.as_str()) == Some("user") {
                if let Some(msg) = val
                    .get("message")
                    .and_then(|m| m.get("content"))
                    .and_then(|c| c.as_str())
                {
                    let clean = first_useful_line(msg);
                    if !clean.is_empty() {
                        title = Some(clean);
                    }
                }
            }
            if cwd.is_some() && title.is_some() {
                break;
            }
        }
        let (sort_key, updated_label) = file_mtime_and_label(&path, None);
        sessions.push(DiscoveredSession {
            provider: ProviderKind::Claude,
            session_id: stem.to_string(),
            cwd,
            title: title.unwrap_or_else(|| "(claude session)".to_string()),
            updated_label,
            sort_key,
            acp_command: None,
        });
    }
    sessions
}

fn extract_uuid_from_filename(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;
    // rollout-2026-12-25T22-17-18-<36-char-uuid>
    if stem.len() >= 36 {
        let candidate = &stem[stem.len() - 36..];
        if candidate.chars().filter(|&c| c == '-').count() == 4 {
            return Some(candidate.to_string());
        }
    }
    None
}

fn file_mtime_and_label(path: &Path, fallback_iso: Option<&str>) -> (i64, String) {
    if let Ok(meta) = fs::metadata(path) {
        if let Ok(modified) = meta.modified() {
            let dt: DateTime<Local> = modified.into();
            return (dt.timestamp(), dt.format("%Y-%m-%d %H:%M").to_string());
        }
    }
    if let Some(iso) = fallback_iso {
        if let Ok(dt) = DateTime::parse_from_rfc3339(iso) {
            let dt = dt.with_timezone(&Local);
            return (dt.timestamp(), dt.format("%Y-%m-%d %H:%M").to_string());
        }
    }
    (0, "unknown".to_string())
}

fn first_useful_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .chars()
        .take(64)
        .collect()
}

/// Read the latest assistant message from a Codex session JSONL file (for post-handoff sync).
pub fn latest_codex_assistant_message(session_id: &str) -> Option<String> {
    let base = if let Ok(custom) = std::env::var("CODEX_HOME") {
        PathBuf::from(custom).join("sessions")
    } else {
        dirs::home_dir()?.join(".codex").join("sessions")
    };
    if !base.exists() {
        return None;
    }
    let mut files = Vec::new();
    collect_jsonl(&base, &mut files, 4);
    let path = files.into_iter().find(|p| {
        p.file_name()
            .and_then(|n| n.to_str())
            .map(|n| n.contains(session_id))
            .unwrap_or(false)
    })?;

    let content = fs::read_to_string(path).ok()?;
    for line in content.lines().rev() {
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if val.get("type").and_then(|v| v.as_str()) == Some("event_msg") {
            if let Some(payload) = val.get("payload") {
                if payload.get("type").and_then(|v| v.as_str()) == Some("agent_message") {
                    if let Some(msg) = payload.get("message").and_then(|v| v.as_str()) {
                        let t = msg.trim();
                        if !t.is_empty() {
                            return Some(t.to_string());
                        }
                    }
                }
            }
        }
        if val.get("type").and_then(|v| v.as_str()) == Some("response_item") {
            if let Some(payload) = val.get("payload") {
                if payload.get("role").and_then(|v| v.as_str()) == Some("assistant") {
                    if let Some(arr) = payload.get("content").and_then(|v| v.as_array()) {
                        let texts: Vec<&str> = arr
                            .iter()
                            .filter_map(|item| item.get("text").and_then(|v| v.as_str()))
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .collect();
                        if !texts.is_empty() {
                            return Some(texts.join("\n\n"));
                        }
                    }
                }
            }
        }
    }
    None
}

/// Read the latest planner response from an Agy conversation's local JSONL transcript
/// (`~/.gemini/antigravity-cli/brain/<id>/.system_generated/logs/transcript_full.jsonl`
/// or `~/.gemini/antigravity/brain/<id>/...`) for post-handoff sync back into the room.
pub fn latest_agy_assistant_message(conversation_id: &str) -> Option<String> {
    let home = dirs::home_dir()?;
    let candidates = [
        home.join(format!(
            ".gemini/antigravity-cli/brain/{conversation_id}/.system_generated/logs/transcript_full.jsonl"
        )),
        home.join(format!(
            ".gemini/antigravity-cli/brain/{conversation_id}/.system_generated/logs/transcript.jsonl"
        )),
        home.join(format!(
            ".gemini/antigravity/brain/{conversation_id}/.system_generated/logs/transcript_full.jsonl"
        )),
        home.join(format!(
            ".gemini/antigravity/brain/{conversation_id}/.system_generated/logs/transcript.jsonl"
        )),
    ];

    for path in candidates {
        if let Ok(content) = fs::read_to_string(&path) {
            if let Some(msg) = parse_latest_agy_transcript_reply(&content) {
                return Some(msg);
            }
        }
    }
    None
}

pub fn parse_latest_agy_transcript_reply(content: &str) -> Option<String> {
    for line in content.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if val.get("type").and_then(|v| v.as_str()) == Some("PLANNER_RESPONSE") {
            if let Some(text) = val.get("content").and_then(|v| v.as_str()) {
                let t = text.trim();
                if !t.is_empty() {
                    return Some(t.to_string());
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_agy_list_newest_first() {
        let sample = "\
Saved conversations: 2 (total 20.7 MB)

ID                                    SIZE     MODIFIED          STATUS  TITLE
11111111-1111-4111-8111-111111111111  2.1 MB   2026-11-30 00:13  idle    Refactor API layer
22222222-2222-4222-8222-222222222222  18.6 MB  2026-12-02 17:27  idle    (untitled)

Showing 2 of 2 conversations.
";
        let list = parse_agy_conversations_output(sample);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].session_id, "22222222-2222-4222-8222-222222222222");
        assert_eq!(list[0].title, "(untitled)");
        assert_eq!(list[1].session_id, "11111111-1111-4111-8111-111111111111");
        assert_eq!(list[1].title, "Refactor API layer");
    }

    #[test]
    fn parses_agy_workspace_uri_and_transcript_reply() {
        assert_eq!(
            parse_first_workspace_uri(r#"["file:///Users/alice/my%20proj"]"#).as_deref(),
            Some("/Users/alice/my proj")
        );
        let transcript = r#"{"step_index":0,"type":"USER_INPUT","content":"hi"}
{"step_index":1,"type":"PLANNER_RESPONSE","content":"first reply"}
{"step_index":2,"type":"PLANNER_RESPONSE","content":"final handoff summary"}"#;
        assert_eq!(
            parse_latest_agy_transcript_reply(transcript).as_deref(),
            Some("final handoff summary")
        );
    }
}
