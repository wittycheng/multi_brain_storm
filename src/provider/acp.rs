use crate::model::{DiscoveredSession, PermissionMode, ProviderKind, StreamEvent};
use crate::models::{default_efforts, ModelOption};
use crate::provider::TurnRequest;
use chrono::{DateTime, Local};
use serde_json::{json, Value};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, oneshot};

pub async fn run(
    req: TurnRequest,
    tx: mpsc::UnboundedSender<StreamEvent>,
    mut cancel_rx: oneshot::Receiver<()>,
) {
    let Some(cmd_parts) = req.acp_command.as_ref().filter(|v| !v.is_empty()) else {
        let _ = tx.send(StreamEvent::Finished {
            alias: req.alias,
            final_text: String::new(),
            session_id: req.session_id,
            tools: vec![],
            error: Some("ACP member is missing its launch command".to_string()),
        });
        return;
    };

    let (mut child, mut stdin, stdout, stderr_handle) = match spawn_acp(cmd_parts, &req.cwd) {
        Ok(parts) => parts,
        Err(e) => {
            let _ = tx.send(StreamEvent::Finished {
                alias: req.alias,
                final_text: String::new(),
                session_id: req.session_id,
                tools: vec![],
                error: Some(e),
            });
            return;
        }
    };

    let mut lines = BufReader::new(stdout).lines();
    let mut next_id: u64 = 1;
    let mut tools: Vec<String> = Vec::new();
    let mut accumulated = String::new();
    let mut session_id = req.session_id.clone();

    // 1. Handshake: initialize
    let init_id = alloc_id(&mut next_id);
    if let Err(e) = send_rpc(
        &mut stdin,
        json!({
            "jsonrpc": "2.0",
            "id": init_id,
            "method": "initialize",
            "params": {
                "protocolVersion": 1,
                "clientCapabilities": {},
                "clientInfo": { "name": "mbs", "version": env!("CARGO_PKG_VERSION") }
            }
        }),
    )
    .await
    {
        finish_err(&tx, &req.alias, session_id, tools, format!("ACP initialize write failed: {e}"));
        let _ = child.kill().await;
        return;
    }

    let init_res = match wait_rpc_response(
        init_id,
        &mut lines,
        &mut stdin,
        &mut cancel_rx,
        req.permission,
        None,
    )
    .await
    {
        Ok(val) => val,
        Err(e) => {
            let _ = child.kill().await;
            let detail = enrich_with_stderr(e, stderr_handle).await;
            finish_err(&tx, &req.alias, session_id, tools, detail);
            return;
        }
    };

    let caps = init_res
        .get("agentCapabilities")
        .or_else(|| init_res.get("agent_capabilities"));
    let supports_resume = caps
        .and_then(|c| {
            c.pointer("/sessionCapabilities/resume")
                .or_else(|| c.pointer("/session_capabilities/resume"))
        })
        .is_some();
    let supports_load = caps
        .and_then(|c| {
            c.get("loadSession")
                .or_else(|| c.get("load_session"))
                .and_then(|v| v.as_bool())
        })
        .unwrap_or(false)
        || caps
            .and_then(|c| {
                c.pointer("/sessionCapabilities/load")
                    .or_else(|| c.pointer("/session_capabilities/load"))
            })
            .is_some();

    // 2. Establish session: resume/load existing session if present, else session/new
    let mut session_meta: Value = Value::Null;
    if let Some(existing_sid) = session_id.clone() {
        let mut loaded = false;
        let methods: Vec<&str> = if supports_resume && supports_load {
            vec!["session/resume", "session/load"]
        } else if supports_resume {
            vec!["session/resume"]
        } else if supports_load {
            vec!["session/load"]
        } else {
            vec![]
        };

        for method in methods {
            let rid = alloc_id(&mut next_id);
            if send_rpc(
                &mut stdin,
                json!({
                    "jsonrpc": "2.0",
                    "id": rid,
                    "method": method,
                    "params": {
                        "sessionId": existing_sid,
                        "cwd": req.cwd,
                        "mcpServers": []
                    }
                }),
            )
            .await
            .is_ok()
            {
                if let Ok(res) = wait_rpc_response(
                    rid,
                    &mut lines,
                    &mut stdin,
                    &mut cancel_rx,
                    req.permission,
                    None, // ignore replay notifications during session/load
                )
                .await
                {
                    session_meta = res;
                    loaded = true;
                    break;
                }
            }
        }

        if !loaded {
            // Fall back to a fresh session if agent couldn't load the old ID
            session_id = None;
        }
    }

    if session_id.is_none() {
        let new_id = alloc_id(&mut next_id);
        if let Err(e) = send_rpc(
            &mut stdin,
            json!({
                "jsonrpc": "2.0",
                "id": new_id,
                "method": "session/new",
                "params": {
                    "cwd": req.cwd,
                    "mcpServers": []
                }
            }),
        )
        .await
        {
            let _ = child.kill().await;
            finish_err(&tx, &req.alias, None, tools, format!("ACP session/new failed: {e}"));
            return;
        }

        match wait_rpc_response(
            new_id,
            &mut lines,
            &mut stdin,
            &mut cancel_rx,
            req.permission,
            None,
        )
        .await
        {
            Ok(res) => {
                if let Some(sid) = res
                    .get("sessionId")
                    .or_else(|| res.get("session_id"))
                    .and_then(|v| v.as_str())
                {
                    session_id = Some(sid.to_string());
                    let _ = tx.send(StreamEvent::SessionId {
                        alias: req.alias.clone(),
                        session_id: sid.to_string(),
                    });
                }
                session_meta = res;
            }
            Err(e) => {
                let _ = child.kill().await;
                let detail = enrich_with_stderr(e, stderr_handle).await;
                finish_err(&tx, &req.alias, None, tools, detail);
                return;
            }
        }
    }

    let Some(active_sid) = session_id.clone() else {
        let _ = child.kill().await;
        finish_err(
            &tx,
            &req.alias,
            None,
            tools,
            "ACP server returned no sessionId".to_string(),
        );
        return;
    };

    // 3. Best-effort mode selection matching PermissionMode against server's availableModes
    if let Some(mode_id) = pick_acp_mode(&session_meta, req.permission) {
        let mid = alloc_id(&mut next_id);
        if send_rpc(
            &mut stdin,
            json!({
                "jsonrpc": "2.0",
                "id": mid,
                "method": "session/set_mode",
                "params": {
                    "sessionId": active_sid,
                    "modeId": mode_id
                }
            }),
        )
        .await
        .is_ok()
        {
            let _ = wait_rpc_response(
                mid,
                &mut lines,
                &mut stdin,
                &mut cancel_rx,
                req.permission,
                None,
            )
            .await;
        }
    }

    // 4. Best-effort model override via session/set_model
    if let Some(model_id) = &req.model {
        let mod_id = alloc_id(&mut next_id);
        if send_rpc(
            &mut stdin,
            json!({
                "jsonrpc": "2.0",
                "id": mod_id,
                "method": "session/set_model",
                "params": {
                    "sessionId": active_sid,
                    "modelId": model_id
                }
            }),
        )
        .await
        .is_ok()
        {
            let _ = wait_rpc_response(
                mod_id,
                &mut lines,
                &mut stdin,
                &mut cancel_rx,
                req.permission,
                None,
            )
            .await;
        }
    }

    // 5. Send prompt turn and stream session/update notifications
    let prompt_id = alloc_id(&mut next_id);
    if let Err(e) = send_rpc(
        &mut stdin,
        json!({
            "jsonrpc": "2.0",
            "id": prompt_id,
            "method": "session/prompt",
            "params": {
                "sessionId": active_sid,
                "prompt": [{ "type": "text", "text": req.prompt }]
            }
        }),
    )
    .await
    {
        let _ = child.kill().await;
        finish_err(
            &tx,
            &req.alias,
            session_id,
            tools,
            format!("ACP session/prompt failed: {e}"),
        );
        return;
    }

    let mut stream_ctx = StreamCtx {
        alias: &req.alias,
        tx: &tx,
        accumulated: &mut accumulated,
        tools: &mut tools,
    };

    let turn_error = match wait_rpc_response(
        prompt_id,
        &mut lines,
        &mut stdin,
        &mut cancel_rx,
        req.permission,
        Some(&mut stream_ctx),
    )
    .await
    {
        Ok(result) if result.get("stopReason").and_then(Value::as_str) == Some("cancelled") => {
            Some("cancelled by agent".into())
        }
        Ok(_) => None,
        Err(e) if e == "cancelled by user" => {
            let _ = send_rpc(
                &mut stdin,
                json!({
                    "jsonrpc": "2.0",
                    "method": "session/cancel",
                    "params": { "sessionId": active_sid }
                }),
            )
            .await;
            Some(e)
        }
        Err(e) => Some(enrich_with_stderr(e, stderr_handle).await),
    };

    // Cleanly close stdin & stop the ACP subprocess
    drop(stdin);
    let _ = tokio::time::timeout(Duration::from_millis(500), child.wait()).await;
    let _ = child.kill().await;

    let _ = tx.send(StreamEvent::Finished {
        alias: req.alias,
        final_text: accumulated.trim().to_string(),
        session_id,
        tools,
        error: turn_error,
    });
}

struct StreamCtx<'a> {
    alias: &'a str,
    tx: &'a mpsc::UnboundedSender<StreamEvent>,
    accumulated: &'a mut String,
    tools: &'a mut Vec<String>,
}

fn spawn_acp(
    cmd_parts: &[String],
    cwd: &str,
) -> Result<(Child, ChildStdin, ChildStdout, tokio::task::JoinHandle<String>), String> {
    let mut cmd = Command::new(&cmd_parts[0]);
    if cmd_parts.len() > 1 {
        cmd.args(&cmd_parts[1..]);
    }
    cmd.current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to launch ACP server `{}`: {e}", cmd_parts.join(" ")))?;

    let stdin = child.stdin.take().ok_or("ACP stdin unavailable")?;
    let stdout = child.stdout.take().ok_or("ACP stdout unavailable")?;
    let stderr = child.stderr.take().ok_or("ACP stderr unavailable")?;

    let stderr_handle = tokio::spawn(async move {
        let mut reader = BufReader::new(stderr).lines();
        let mut buf = Vec::new();
        while let Ok(Some(line)) = reader.next_line().await {
            if buf.len() < 20 {
                buf.push(line);
            }
        }
        buf.join("\n")
    });

    Ok((child, stdin, stdout, stderr_handle))
}

fn alloc_id(counter: &mut u64) -> u64 {
    let id = *counter;
    *counter += 1;
    id
}

async fn send_rpc(stdin: &mut ChildStdin, payload: Value) -> Result<(), std::io::Error> {
    let mut line = serde_json::to_string(&payload).unwrap_or_default();
    line.push('\n');
    stdin.write_all(line.as_bytes()).await?;
    stdin.flush().await
}

async fn wait_rpc_response(
    target_id: u64,
    lines: &mut tokio::io::Lines<BufReader<ChildStdout>>,
    stdin: &mut ChildStdin,
    cancel_rx: &mut oneshot::Receiver<()>,
    permission: PermissionMode,
    mut stream_ctx: Option<&mut StreamCtx<'_>>,
) -> Result<Value, String> {
    loop {
        tokio::select! {
            _ = &mut *cancel_rx => {
                return Err("cancelled by user".to_string());
            }
            next = lines.next_line() => {
                match next {
                    Ok(Some(line)) => {
                        let trimmed = line.trim();
                        if !trimmed.starts_with('{') {
                            continue;
                        }
                        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                            continue;
                        };

                        // 1. Response to one of our requests
                        if let Some(id_val) = val.get("id") {
                            let is_request_from_agent = val.get("method").is_some();
                            if is_request_from_agent {
                                handle_agent_request(&val, stdin, permission).await;
                                continue;
                            }
                            if id_val.as_u64() == Some(target_id) {
                                if let Some(err) = val.get("error") {
                                    let msg = err
                                        .get("message")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("ACP JSON-RPC error");
                                    return Err(msg.to_string());
                                }
                                return Ok(val.get("result").cloned().unwrap_or(Value::Null));
                            }
                            continue;
                        }

                        // 2. Notification from agent (e.g. session/update)
                        if val.get("method").and_then(|v| v.as_str()) == Some("session/update") {
                            if let Some(ctx) = stream_ctx.as_deref_mut() {
                                handle_session_update(&val, ctx);
                            }
                        }
                    }
                    Ok(None) => return Err("ACP server closed stdout unexpectedly".to_string()),
                    Err(e) => return Err(format!("ACP read error: {e}")),
                }
            }
        }
    }
}

fn handle_session_update(val: &Value, ctx: &mut StreamCtx<'_>) {
    let Some(update) = val.pointer("/params/update") else {
        return;
    };
    let kind = update
        .get("sessionUpdate")
        .or_else(|| update.get("session_update"))
        .and_then(|v| v.as_str())
        .unwrap_or("");

    match kind {
        "agent_message_chunk" => {
            if let Some(text) = extract_content_text(update.get("content")) {
                if !text.is_empty() {
                    ctx.accumulated.push_str(text);
                    let _ = ctx.tx.send(StreamEvent::TextDelta {
                        alias: ctx.alias.to_string(),
                        delta: text.to_string(),
                    });
                }
            }
        }
        "agent_thought_chunk" => {
            if let Some(text) = extract_content_text(update.get("content")) {
                let snippet: String = text
                    .lines()
                    .next()
                    .unwrap_or("")
                    .chars()
                    .take(56)
                    .collect();
                if !snippet.is_empty() {
                    let _ = ctx.tx.send(StreamEvent::Thinking {
                        alias: ctx.alias.to_string(),
                        summary: snippet,
                    });
                }
            }
        }
        "tool_call" | "tool_call_update" => {
            let title = update
                .get("title")
                .or_else(|| update.get("kind"))
                .and_then(|v| v.as_str())
                .unwrap_or("tool");
            let summary: String = title.chars().take(54).collect();
            if !summary.is_empty() {
                if !ctx.tools.contains(&summary) {
                    ctx.tools.push(summary.clone());
                }
                let _ = ctx.tx.send(StreamEvent::ToolActivity {
                    alias: ctx.alias.to_string(),
                    summary,
                });
            }
        }
        _ => {}
    }
}

fn extract_content_text(content: Option<&Value>) -> Option<&str> {
    let c = content?;
    if let Some(t) = c.get("text").and_then(|v| v.as_str()) {
        return Some(t);
    }
    if let Some(arr) = c.as_array() {
        for item in arr {
            if let Some(t) = item.get("text").and_then(|v| v.as_str()) {
                return Some(t);
            }
        }
    }
    None
}

async fn handle_agent_request(val: &Value, stdin: &mut ChildStdin, permission: PermissionMode) {
    let id = val.get("id").cloned().unwrap_or(Value::Null);
    let method = val.get("method").and_then(|v| v.as_str()).unwrap_or("");

    if method == "session/request_permission" {
        let params = val.get("params").unwrap_or(&Value::Null);
        let outcome = decide_permission(params, permission);
        let _ = send_rpc(
            stdin,
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "outcome": outcome }
            }),
        )
        .await;
        return;
    }

    // Return clean JSON-RPC method-not-found for unsupported client capabilities (e.g. fs/terminal)
    let _ = send_rpc(
        stdin,
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": format!("mbs ACP client does not implement {method}") }
        }),
    )
    .await;
}

pub fn decide_permission(params: &Value, permission: PermissionMode) -> Value {
    let tool_kind = params
        .pointer("/toolCall/kind")
        .or_else(|| params.pointer("/tool_call/kind"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    let is_read_only_tool = matches!(
        tool_kind.as_str(),
        "read" | "search" | "fetch" | "think" | "list"
    );

    let should_allow = permission.is_writable() || is_read_only_tool;

    if let Some(options) = params.get("options").and_then(|v| v.as_array()) {
        let preferred_kinds: &[&str] = if should_allow {
            &["allow_once", "allow_always"]
        } else {
            &["reject_once", "reject_always"]
        };

        for wanted in preferred_kinds {
            for opt in options {
                let kind = opt.get("kind").and_then(|v| v.as_str()).unwrap_or("");
                if kind == *wanted {
                    if let Some(opt_id) = opt
                        .get("optionId")
                        .or_else(|| opt.get("option_id"))
                        .and_then(|v| v.as_str())
                    {
                        return json!({
                            "outcome": "selected",
                            "optionId": opt_id
                        });
                    }
                }
            }
        }
    }

    json!({ "outcome": "cancelled" })
}

pub fn pick_acp_mode(session_meta: &Value, permission: PermissionMode) -> Option<String> {
    let modes = session_meta
        .pointer("/modes/availableModes")
        .or_else(|| session_meta.pointer("/modes/available_modes"))
        .and_then(|v| v.as_array())?;

    let preferred: &[&str] = match permission {
        PermissionMode::ReadOnly => &["plan", "ask", "read-only", "readonly"],
        PermissionMode::Workspace => &["accept-edits", "acceptEdits", "code", "build", "edit"],
        PermissionMode::Auto => &["auto", "default", "build", "code"],
        PermissionMode::Yolo => &["bypassPermissions", "yolo", "auto", "build", "code"],
    };

    for want in preferred {
        for m in modes {
            if let Some(id) = m.get("id").and_then(|v| v.as_str()) {
                if id.eq_ignore_ascii_case(want) {
                    return Some(id.to_string());
                }
            }
        }
    }
    None
}

fn finish_err(
    tx: &mpsc::UnboundedSender<StreamEvent>,
    alias: &str,
    session_id: Option<String>,
    tools: Vec<String>,
    msg: String,
) {
    let _ = tx.send(StreamEvent::Finished {
        alias: alias.to_string(),
        final_text: String::new(),
        session_id,
        tools,
        error: Some(msg),
    });
}

async fn enrich_with_stderr(
    err: String,
    stderr_handle: tokio::task::JoinHandle<String>,
) -> String {
    let stderr_text = tokio::time::timeout(Duration::from_millis(300), stderr_handle)
        .await
        .ok()
        .and_then(|r| r.ok())
        .unwrap_or_default();
    if let Some(last) = stderr_text.lines().rev().find(|l| !l.trim().is_empty()) {
        format!("{err} ({last})")
    } else {
        err
    }
}

/// Summary returned by a quick one-shot ACP probe (`mbs acp-test` & `/model` & `/attach`).
#[derive(Debug, Clone)]
pub struct AcpProbeInfo {
    pub protocol_version: Value,
    pub modes: Vec<String>,
    pub models: Vec<ModelOption>,
    pub sessions: Vec<DiscoveredSession>,
}

/// Probe an ACP server asynchronously to discover its available models,
/// modes, and saved sessions (if `session/list` is supported).
pub async fn probe_acp(cmd_parts: &[String], cwd: &str) -> Result<AcpProbeInfo, String> {
    tokio::time::timeout(Duration::from_secs(12), probe_acp_async(cmd_parts, cwd))
        .await
        .map_err(|_| format!("ACP probe timed out for `{}`", cmd_parts.join(" ")))?
}

/// Safe synchronous wrapper callable from any thread (including Tokio worker / blocking threads).
pub fn probe_acp_blocking(cmd_parts: &[String], cwd: &str) -> Result<AcpProbeInfo, String> {
    let cmd_owned = cmd_parts.to_vec();
    let cwd_owned = cwd.to_string();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("runtime error: {e}"))?;
        rt.block_on(probe_acp(&cmd_owned, &cwd_owned))
    })
    .join()
    .map_err(|_| "ACP probe thread panicked".to_string())?
}

async fn probe_acp_async(cmd_parts: &[String], cwd: &str) -> Result<AcpProbeInfo, String> {
    if cmd_parts.is_empty() {
        return Err("empty ACP command".to_string());
    }
    let (mut child, mut stdin, stdout, _stderr_handle) = spawn_acp(cmd_parts, cwd)?;
    let mut lines = BufReader::new(stdout).lines();
    let (_cancel_tx, mut cancel_rx) = oneshot::channel();

    send_rpc(
        &mut stdin,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": 1,
                "clientCapabilities": {},
                "clientInfo": { "name": "mbs", "version": env!("CARGO_PKG_VERSION") }
            }
        }),
    )
    .await
    .map_err(|e| format!("initialize failed: {e}"))?;

    let init_res = wait_rpc_response(
        1,
        &mut lines,
        &mut stdin,
        &mut cancel_rx,
        PermissionMode::ReadOnly,
        None,
    )
    .await?;

    let protocol_version = init_res
        .get("protocolVersion")
        .cloned()
        .unwrap_or(json!(1));

    // Fetch models & modes via session/new
    let mut models = vec![ModelOption {
        id: "default".to_string(),
        display_name: "ACP server default".to_string(),
        efforts: default_efforts(ProviderKind::Acp),
    }];
    let mut modes = Vec::new();

    if send_rpc(
        &mut stdin,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/new",
            "params": { "cwd": cwd, "mcpServers": [] }
        }),
    )
    .await
    .is_ok()
    {
        if let Ok(new_res) = wait_rpc_response(
            2,
            &mut lines,
            &mut stdin,
            &mut cancel_rx,
            PermissionMode::ReadOnly,
            None,
        )
        .await
        {
            if let Some(arr) = new_res
                .pointer("/models/availableModels")
                .or_else(|| new_res.pointer("/models/available_models"))
                .and_then(|v| v.as_array())
            {
                for m in arr {
                    if let Some(mid) = m
                        .get("modelId")
                        .or_else(|| m.get("model_id"))
                        .or_else(|| m.get("id"))
                        .and_then(|v| v.as_str())
                    {
                        let name = m
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or(mid)
                            .to_string();
                        models.push(ModelOption {
                            id: mid.to_string(),
                            display_name: name,
                            efforts: default_efforts(ProviderKind::Acp),
                        });
                    }
                }
            }
            if let Some(arr) = new_res
                .pointer("/modes/availableModes")
                .or_else(|| new_res.pointer("/modes/available_modes"))
                .and_then(|v| v.as_array())
            {
                for m in arr {
                    if let Some(id) = m.get("id").and_then(|v| v.as_str()) {
                        modes.push(id.to_string());
                    }
                }
            }
        }
    }

    // Fetch saved sessions via session/list if advertised
    let mut sessions = Vec::new();
    let supports_list = init_res
        .pointer("/agentCapabilities/sessionCapabilities/list")
        .or_else(|| init_res.pointer("/agent_capabilities/session_capabilities/list"))
        .is_some();

    if supports_list
        && send_rpc(
            &mut stdin,
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "session/list",
                "params": {}
            }),
        )
        .await
        .is_ok()
    {
        if let Ok(list_res) = wait_rpc_response(
            3,
            &mut lines,
            &mut stdin,
            &mut cancel_rx,
            PermissionMode::ReadOnly,
            None,
        )
        .await
        {
            if let Some(arr) = list_res.get("sessions").and_then(|v| v.as_array()) {
                for s in arr {
                    let Some(sid) = s
                        .get("sessionId")
                        .or_else(|| s.get("session_id"))
                        .and_then(|v| v.as_str())
                    else {
                        continue;
                    };
                    let scwd = s.get("cwd").and_then(|v| v.as_str()).map(String::from);
                    let title = s
                        .get("title")
                        .and_then(|v| v.as_str())
                        .unwrap_or("(acp session)")
                        .chars()
                        .take(64)
                        .collect();
                    let updated_raw = s
                        .get("updatedAt")
                        .or_else(|| s.get("updated_at"))
                        .and_then(|v| v.as_str());
                    let (sort_key, updated_label) = match updated_raw
                        .and_then(|ts| DateTime::parse_from_rfc3339(ts).ok())
                    {
                        Some(dt) => {
                            let loc = dt.with_timezone(&Local);
                            (loc.timestamp(), loc.format("%Y-%m-%d %H:%M").to_string())
                        }
                        None => (0, "unknown".to_string()),
                    };
                    sessions.push(DiscoveredSession {
                        provider: ProviderKind::Acp,
                        session_id: sid.to_string(),
                        cwd: scwd,
                        title,
                        updated_label,
                        sort_key,
                        acp_command: Some(cmd_parts.to_vec()),
                    });
                }
            }
        }
    }

    drop(stdin);
    let _ = child.kill().await;

    Ok(AcpProbeInfo {
        protocol_version,
        modes,
        models,
        sessions,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_policy_allows_read_in_ro_and_rejects_edit() {
        let params = json!({
            "toolCall": { "kind": "edit", "title": "Write file" },
            "options": [
                { "optionId": "allow", "kind": "allow_once" },
                { "optionId": "deny", "kind": "reject_once" }
            ]
        });
        assert_eq!(
            decide_permission(&params, PermissionMode::ReadOnly),
            json!({ "outcome": "selected", "optionId": "deny" })
        );
        assert_eq!(
            decide_permission(&params, PermissionMode::Workspace),
            json!({ "outcome": "selected", "optionId": "allow" })
        );

        let read_params = json!({
            "toolCall": { "kind": "read", "title": "Read file" },
            "options": [
                { "optionId": "allow", "kind": "allow_once" },
                { "optionId": "deny", "kind": "reject_once" }
            ]
        });
        assert_eq!(
            decide_permission(&read_params, PermissionMode::ReadOnly),
            json!({ "outcome": "selected", "optionId": "allow" })
        );
    }

    #[test]
    fn picks_best_matching_acp_mode() {
        let meta = json!({
            "modes": {
                "availableModes": [
                    { "id": "default" },
                    { "id": "accept-edits" },
                    { "id": "auto" },
                    { "id": "plan" }
                ]
            }
        });
        assert_eq!(
            pick_acp_mode(&meta, PermissionMode::ReadOnly).as_deref(),
            Some("plan")
        );
        assert_eq!(
            pick_acp_mode(&meta, PermissionMode::Workspace).as_deref(),
            Some("accept-edits")
        );
        assert_eq!(
            pick_acp_mode(&meta, PermissionMode::Auto).as_deref(),
            Some("auto")
        );
    }
}
