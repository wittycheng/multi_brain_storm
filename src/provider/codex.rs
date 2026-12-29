use crate::model::{PermissionMode, StreamEvent};
use crate::provider::TurnRequest;
use serde_json::Value;
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot};

pub async fn run(
    req: TurnRequest,
    tx: mpsc::UnboundedSender<StreamEvent>,
    mut cancel_rx: oneshot::Receiver<()>,
) {
    let mut cmd = Command::new("codex");
    cmd.arg("exec");

    match req.permission {
        PermissionMode::ReadOnly => {
            cmd.args(["-s", "read-only"]);
        }
        PermissionMode::Workspace => {
            cmd.arg("--approve-for-me");
        }
        PermissionMode::Auto => {
            cmd.args(["-s", "danger-full-access"]);
        }
        PermissionMode::Yolo => {
            cmd.arg("--dangerously-bypass-approvals-and-sandbox");
        }
    }
    cmd.arg("--skip-git-repo-check");
    cmd.args(["-C", &req.cwd]);

    if let Some(model) = &req.model {
        cmd.args(["-m", model]);
    }
    if let Some(effort) = &req.effort {
        // `-c model_reasoning_effort=...` works across both `codex exec` and `codex exec resume`
        // across codex-cli 0.179+ versions.
        cmd.args(["-c", &format!("model_reasoning_effort=\"{effort}\"")]);
    }

    if let Some(sid) = &req.session_id {
        cmd.args(["resume", "--json", sid, "-"]);
    } else {
        cmd.args(["--json", "-"]);
    }

    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = tx.send(StreamEvent::Finished {
                alias: req.alias,
                final_text: String::new(),
                session_id: req.session_id,
                tools: vec![],
                error: Some(format!("failed to launch codex: {e}")),
            });
            return;
        }
    };

    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(req.prompt.as_bytes()).await;
        let _ = stdin.shutdown().await;
    }

    let stdout = child.stdout.take().expect("stdout piped");
    let stderr = child.stderr.take().expect("stderr piped");

    let stderr_handle = tokio::spawn(async move {
        let mut reader = BufReader::new(stderr).lines();
        let mut buf = Vec::new();
        while let Ok(Some(line)) = reader.next_line().await {
            if buf.len() < 30 {
                buf.push(line);
            }
        }
        buf.join("\n")
    });

    let mut lines = BufReader::new(stdout).lines();
    let mut session_id = req.session_id.clone();
    let mut message_order: Vec<String> = Vec::new();
    let mut messages_by_id: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    let mut tools: Vec<String> = Vec::new();
    let mut turn_error: Option<String> = None;

    loop {
        tokio::select! {
            _ = &mut cancel_rx => {
                let _ = child.kill().await;
                let _ = tx.send(StreamEvent::Finished {
                    alias: req.alias,
                    final_text: join_messages(&message_order, &messages_by_id),
                    session_id,
                    tools,
                    error: Some("cancelled by user".to_string()),
                });
                return;
            }
            next = lines.next_line() => {
                match next {
                    Ok(Some(line)) => {
                        let trimmed = line.trim();
                        if !trimmed.starts_with('{') {
                            continue;
                        }
                        if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
                            handle_codex_event(
                                &req.alias,
                                &val,
                                &tx,
                                &mut session_id,
                                &mut message_order,
                                &mut messages_by_id,
                                &mut tools,
                                &mut turn_error,
                            );
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        turn_error = Some(format!("read error: {e}"));
                        break;
                    }
                }
            }
        }
    }

    let status = child.wait().await;
    let stderr_text = stderr_handle.await.unwrap_or_default();
    let final_text = join_messages(&message_order, &messages_by_id);

    if turn_error.is_none() {
        if let Ok(st) = status {
            if !st.success() && final_text.trim().is_empty() {
                let detail = stderr_text
                    .lines()
                    .rev()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("non-zero exit");
                turn_error = Some(format!("codex exited ({}): {}", st, detail));
            }
        }
    }

    let _ = tx.send(StreamEvent::Finished {
        alias: req.alias,
        final_text,
        session_id,
        tools,
        error: turn_error,
    });
}

#[allow(clippy::too_many_arguments)]
fn handle_codex_event(
    alias: &str,
    val: &Value,
    tx: &mpsc::UnboundedSender<StreamEvent>,
    session_id: &mut Option<String>,
    message_order: &mut Vec<String>,
    messages_by_id: &mut std::collections::HashMap<String, String>,
    tools: &mut Vec<String>,
    turn_error: &mut Option<String>,
) {
    let event_type = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
    match event_type {
        "thread.started" => {
            if let Some(tid) = val.get("thread_id").and_then(|v| v.as_str()) {
                *session_id = Some(tid.to_string());
                let _ = tx.send(StreamEvent::SessionId {
                    alias: alias.to_string(),
                    session_id: tid.to_string(),
                });
            }
        }
        "item.started" | "item.updated" | "item.completed" => {
            let Some(item) = val.get("item") else {
                return;
            };
            let item_type = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
            let item_id = item
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or("msg")
                .to_string();

            match item_type {
                "agent_message" => {
                    if let Some(text) = item.get("text").and_then(|v| v.as_str()) {
                        if !messages_by_id.contains_key(&item_id) {
                            message_order.push(item_id.clone());
                        }
                        messages_by_id.insert(item_id, text.to_string());
                        let combined = join_messages(message_order, messages_by_id);
                        let _ = tx.send(StreamEvent::TextReplace {
                            alias: alias.to_string(),
                            text: combined,
                        });
                    }
                }
                "reasoning" => {
                    if let Some(text) = item.get("text").and_then(|v| v.as_str()) {
                        let snippet: String = text
                            .lines()
                            .next()
                            .unwrap_or("")
                            .chars()
                            .take(60)
                            .collect();
                        if !snippet.is_empty() {
                            let _ = tx.send(StreamEvent::Thinking {
                                alias: alias.to_string(),
                                summary: snippet,
                            });
                        }
                    }
                }
                "command_execution" => {
                    if event_type == "item.started" || event_type == "item.completed" {
                        let cmd_str = item
                            .get("command")
                            .and_then(|v| v.as_str())
                            .unwrap_or("shell");
                        let summary = format!("cmd: {}", truncate(cmd_str, 52));
                        if event_type == "item.completed" && !tools.contains(&summary) {
                            tools.push(summary.clone());
                        }
                        let _ = tx.send(StreamEvent::ToolActivity {
                            alias: alias.to_string(),
                            summary,
                        });
                    }
                }
                "mcp_tool_call" | "web_search" | "file_change" => {
                    let detail = item
                        .get("tool")
                        .or_else(|| item.get("query"))
                        .and_then(|v| v.as_str())
                        .unwrap_or(item_type);
                    let summary = format!("{item_type}: {}", truncate(detail, 48));
                    if event_type == "item.completed" && !tools.contains(&summary) {
                        tools.push(summary.clone());
                    }
                    let _ = tx.send(StreamEvent::ToolActivity {
                        alias: alias.to_string(),
                        summary,
                    });
                }
                _ => {}
            }
        }
        "turn.failed" => {
            let msg = val
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(|v| v.as_str())
                .unwrap_or("codex turn failed");
            *turn_error = Some(msg.to_string());
        }
        "error" => {
            let msg = val
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("codex error");
            *turn_error = Some(msg.to_string());
        }
        _ => {}
    }
}

fn join_messages(
    order: &[String],
    map: &std::collections::HashMap<String, String>,
) -> String {
    order
        .iter()
        .filter_map(|id| map.get(id))
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn truncate(s: &str, max: usize) -> String {
    let single: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if single.chars().count() > max {
        let mut out: String = single.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    } else {
        single
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_codex_jsonl_events() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut sid = None;
        let mut order = Vec::new();
        let mut by_id = std::collections::HashMap::new();
        let mut tools = Vec::new();
        let mut err = None;

        let e1: Value = serde_json::from_str(
            r#"{"type":"thread.started","thread_id":"00000000-0000-4000-8000-000000000001"}"#,
        )
        .unwrap();
        let e2: Value = serde_json::from_str(
            r#"{"type":"item.completed","item":{"id":"item_0","type":"agent_message","text":"PING","phase":"final_answer"}}"#,
        )
        .unwrap();

        handle_codex_event("codex", &e1, &tx, &mut sid, &mut order, &mut by_id, &mut tools, &mut err);
        handle_codex_event("codex", &e2, &tx, &mut sid, &mut order, &mut by_id, &mut tools, &mut err);

        assert_eq!(sid.as_deref(), Some("00000000-0000-4000-8000-000000000001"));
        assert_eq!(join_messages(&order, &by_id), "PING");
        assert!(err.is_none());
        assert!(matches!(rx.try_recv(), Ok(StreamEvent::SessionId { .. })));
        assert!(matches!(rx.try_recv(), Ok(StreamEvent::TextReplace { text, .. }) if text == "PING"));
    }
}
