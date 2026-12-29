use crate::model::{PermissionMode, StreamEvent};
use crate::provider::TurnRequest;
use serde_json::Value;
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot};

pub async fn run(
    req: TurnRequest,
    tx: mpsc::UnboundedSender<StreamEvent>,
    mut cancel_rx: oneshot::Receiver<()>,
) {
    let mut cmd = Command::new("agy");
    cmd.current_dir(&req.cwd);

    match req.permission {
        PermissionMode::ReadOnly => {
            cmd.args(["--mode", "plan"]);
        }
        PermissionMode::Workspace => {
            cmd.args(["--mode", "accept-edits", "--sandbox"]);
        }
        PermissionMode::Auto => {
            cmd.args(["--mode", "auto"]);
        }
        PermissionMode::Yolo => {
            cmd.arg("--dangerously-skip-permissions");
        }
    }
    cmd.args(["--output-format", "stream-json"]);

    if let Some(sid) = &req.session_id {
        cmd.args(["--resume", sid]);
    }
    if let Some(model) = &req.model {
        cmd.args(["--model", model]);
    }
    if let Some(effort) = &req.effort {
        cmd.args(["--effort", effort]);
    }

    // Attach prompt with '=' so prompts starting with '-' are never parsed as flags.
    cmd.arg(format!("-p={}", req.prompt));

    cmd.stdin(Stdio::null())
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
                error: Some(format!("failed to launch agy: {e}")),
            });
            return;
        }
    };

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
    let mut accumulated = String::new();
    let mut authoritative_response: Option<String> = None;
    let mut tools: Vec<String> = Vec::new();
    let mut turn_error: Option<String> = None;

    loop {
        tokio::select! {
            _ = &mut cancel_rx => {
                let _ = child.kill().await;
                let _ = tx.send(StreamEvent::Finished {
                    alias: req.alias,
                    final_text: authoritative_response.unwrap_or(accumulated),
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
                            handle_agy_event(
                                &req.alias,
                                &val,
                                &tx,
                                &mut session_id,
                                &mut accumulated,
                                &mut authoritative_response,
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
    let final_text = authoritative_response
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(accumulated)
        .trim()
        .to_string();

    if turn_error.is_none() {
        if let Ok(st) = status {
            if !st.success() && final_text.is_empty() {
                let detail = stderr_text
                    .lines()
                    .rev()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("non-zero exit");
                turn_error = Some(format!("agy exited ({}): {}", st, detail));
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
fn handle_agy_event(
    alias: &str,
    val: &Value,
    tx: &mpsc::UnboundedSender<StreamEvent>,
    session_id: &mut Option<String>,
    accumulated: &mut String,
    authoritative_response: &mut Option<String>,
    tools: &mut Vec<String>,
    turn_error: &mut Option<String>,
) {
    let event = val.get("event").and_then(|v| v.as_str()).unwrap_or("");
    match event {
        "init" => {
            if let Some(cid) = val.get("conversation_id").and_then(|v| v.as_str()) {
                *session_id = Some(cid.to_string());
                let _ = tx.send(StreamEvent::SessionId {
                    alias: alias.to_string(),
                    session_id: cid.to_string(),
                });
            }
        }
        "step_update" => {
            let Some(su) = val.get("step_update") else {
                return;
            };
            if session_id.is_none() {
                if let Some(cid) = su.get("conversation_id").and_then(|v| v.as_str()) {
                    *session_id = Some(cid.to_string());
                    let _ = tx.send(StreamEvent::SessionId {
                        alias: alias.to_string(),
                        session_id: cid.to_string(),
                    });
                }
            }
            let step_type = su.get("step_type").and_then(|v| v.as_str()).unwrap_or("");
            let state = su.get("state").and_then(|v| v.as_str()).unwrap_or("");

            match step_type {
                "agent_response" => {
                    if let Some(delta) = su.get("text_delta").and_then(|v| v.as_str()) {
                        if !delta.is_empty() {
                            accumulated.push_str(delta);
                            let _ = tx.send(StreamEvent::TextDelta {
                                alias: alias.to_string(),
                                delta: delta.to_string(),
                            });
                        }
                    }
                }
                "user_input" | "system_message" => {}
                other if !other.is_empty() => {
                    let detail = su
                        .get("tool_name")
                        .or_else(|| su.get("title"))
                        .or_else(|| su.get("summary"))
                        .and_then(|v| v.as_str())
                        .unwrap_or(other);
                    let summary = detail.chars().take(54).collect::<String>();
                    if state == "DONE" && !tools.contains(&summary) {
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
        "result" => {
            if let Some(res) = val.get("result") {
                if let Some(cid) = res.get("conversation_id").and_then(|v| v.as_str()) {
                    *session_id = Some(cid.to_string());
                    let _ = tx.send(StreamEvent::SessionId {
                        alias: alias.to_string(),
                        session_id: cid.to_string(),
                    });
                }
                if let Some(resp) = res.get("response").and_then(|v| v.as_str()) {
                    *authoritative_response = Some(resp.to_string());
                    let _ = tx.send(StreamEvent::TextReplace {
                        alias: alias.to_string(),
                        text: resp.trim().to_string(),
                    });
                }
                let status = res.get("status").and_then(|v| v.as_str()).unwrap_or("SUCCESS");
                if status != "SUCCESS" {
                    let msg = res
                        .get("error")
                        .and_then(|v| v.as_str())
                        .unwrap_or(status);
                    *turn_error = Some(format!("agy status: {msg}"));
                }
            }
        }
        "error" => {
            let msg = val
                .get("error")
                .or_else(|| val.get("message"))
                .and_then(|v| v.as_str())
                .unwrap_or("agy stream error");
            *turn_error = Some(msg.to_string());
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_agy_stream_json_events() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut sid = None;
        let mut acc = String::new();
        let mut auth = None;
        let mut tools = Vec::new();
        let mut err = None;

        let e1: Value = serde_json::from_str(
            r#"{"event":"init","conversation_id":"00000000-0000-4000-8000-000000000002","init":{"cwd":"/tmp"}}"#,
        )
        .unwrap();
        let e2: Value = serde_json::from_str(
            r#"{"event":"step_update","step_update":{"conversation_id":"00000000-0000-4000-8000-000000000002","step_index":1,"state":"ACTIVE","step_type":"agent_response","text_delta":"PING"}}"#,
        )
        .unwrap();
        let e3: Value = serde_json::from_str(
            r#"{"event":"result","result":{"conversation_id":"00000000-0000-4000-8000-000000000002","status":"SUCCESS","response":"PING\n"}}"#,
        )
        .unwrap();

        handle_agy_event("agy", &e1, &tx, &mut sid, &mut acc, &mut auth, &mut tools, &mut err);
        handle_agy_event("agy", &e2, &tx, &mut sid, &mut acc, &mut auth, &mut tools, &mut err);
        handle_agy_event("agy", &e3, &tx, &mut sid, &mut acc, &mut auth, &mut tools, &mut err);

        assert_eq!(sid.as_deref(), Some("00000000-0000-4000-8000-000000000002"));
        assert_eq!(acc, "PING");
        assert_eq!(auth.as_deref(), Some("PING\n"));
        assert!(err.is_none());
        assert!(matches!(rx.try_recv(), Ok(StreamEvent::SessionId { .. })));
        assert!(matches!(rx.try_recv(), Ok(StreamEvent::TextDelta { delta, .. }) if delta == "PING"));
    }
}
