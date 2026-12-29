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
    let mut cmd = Command::new("claude");
    cmd.current_dir(&req.cwd);
    cmd.args([
        "-p",
        "--output-format",
        "stream-json",
        "--verbose",
        "--include-partial-messages",
    ]);

    match req.permission {
        PermissionMode::ReadOnly => {
            cmd.args(["--permission-mode", "plan"]);
        }
        PermissionMode::Workspace => {
            cmd.args(["--permission-mode", "acceptEdits"]);
        }
        PermissionMode::Auto => {
            cmd.args(["--permission-mode", "auto"]);
        }
        PermissionMode::Yolo => {
            cmd.arg("--dangerously-skip-permissions");
        }
    }
    if let Some(sid) = &req.session_id {
        cmd.args(["--resume", sid]);
    }
    if let Some(model) = &req.model {
        cmd.args(["--model", model]);
    }
    if let Some(effort) = &req.effort {
        cmd.args(["--effort", effort]);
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
                error: Some(format!("failed to launch claude: {e}")),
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
    let mut accumulated = String::new();
    let mut result_text: Option<String> = None;
    let mut tools: Vec<String> = Vec::new();
    let mut turn_error: Option<String> = None;

    loop {
        tokio::select! {
            _ = &mut cancel_rx => {
                let _ = child.kill().await;
                let _ = tx.send(StreamEvent::Finished {
                    alias: req.alias,
                    final_text: result_text.unwrap_or(accumulated),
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
                            if let Some(sid) = val.get("session_id").and_then(|v| v.as_str()) {
                                if session_id.as_deref() != Some(sid) {
                                    session_id = Some(sid.to_string());
                                    let _ = tx.send(StreamEvent::SessionId {
                                        alias: req.alias.clone(),
                                        session_id: sid.to_string(),
                                    });
                                }
                            }
                            match val.get("type").and_then(|v| v.as_str()).unwrap_or("") {
                                "stream_event" => {
                                    if let Some(delta) = val
                                        .pointer("/event/delta/text")
                                        .and_then(|v| v.as_str())
                                    {
                                        accumulated.push_str(delta);
                                        let _ = tx.send(StreamEvent::TextDelta {
                                            alias: req.alias.clone(),
                                            delta: delta.to_string(),
                                        });
                                    }
                                }
                                "assistant" => {
                                    if let Some(blocks) = val
                                        .pointer("/message/content")
                                        .and_then(|v| v.as_array())
                                    {
                                        for block in blocks {
                                            if block.get("type").and_then(|v| v.as_str()) == Some("tool_use") {
                                                if let Some(name) = block.get("name").and_then(|v| v.as_str()) {
                                                    let summary = format!("tool: {name}");
                                                    if !tools.contains(&summary) {
                                                        tools.push(summary.clone());
                                                    }
                                                    let _ = tx.send(StreamEvent::ToolActivity {
                                                        alias: req.alias.clone(),
                                                        summary,
                                                    });
                                                }
                                            }
                                        }
                                    }
                                }
                                "result" => {
                                    if val.get("is_error").and_then(|v| v.as_bool()).unwrap_or(false) {
                                        turn_error = val
                                            .get("result")
                                            .and_then(|v| v.as_str())
                                            .map(|s| s.to_string())
                                            .or_else(|| Some("claude returned error".to_string()));
                                    } else if let Some(r) = val.get("result").and_then(|v| v.as_str()) {
                                        result_text = Some(r.to_string());
                                        let _ = tx.send(StreamEvent::TextReplace {
                                            alias: req.alias.clone(),
                                            text: r.trim().to_string(),
                                        });
                                    }
                                }
                                _ => {}
                            }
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
    let final_text = result_text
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
                turn_error = Some(format!("claude exited ({}): {}", st, detail));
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
