use super::{Events, Output, Process, StreamEvent, TurnRequest};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};

impl Process {
    async fn packet(&mut self) -> Result<Value> {
        loop {
            let v = self.read().await?;
            if v.get("method").is_some() && v.get("id").is_some() {
                // A headless worker cannot obtain interactive approvals.
                self.write(
                    json!({"id":v["id"],"error":{"code":-32601,"message":"unsupported request"}}),
                )
                .await?;
            } else {
                return Ok(v);
            }
        }
    }

    pub(super) async fn rpc(&mut self, method: &str, params: Value) -> Result<Value> {
        self.request(method, params, &mut Vec::new()).await
    }

    async fn request(
        &mut self,
        method: &str,
        params: Value,
        early: &mut Vec<Value>,
    ) -> Result<Value> {
        self.rpc_id += 1;
        self.write(json!({"id":self.rpc_id,"method":method,"params":params}))
            .await?;
        loop {
            let v = self.packet().await?;
            if v["id"] != self.rpc_id {
                // A fast turn may emit notifications before the start response.
                if method == "turn/start" && v["params"]["threadId"] == self.session {
                    ensure!(early.len() < 256, "missing turn/start response");
                    early.push(v);
                }
                continue;
            }
            if let Some(e) = v.get("error") {
                bail!(
                    "{method}: {}",
                    e["message"].as_str().unwrap_or("request failed")
                )
            }
            return v.get("result").cloned().context("missing RPC result");
        }
    }

    pub(super) async fn initialize_codex(&mut self, req: &TurnRequest) -> Result<String> {
        self.rpc(
            "initialize",
            json!({"clientInfo":{"name":"mbs","version":env!("CARGO_PKG_VERSION")}}),
        )
        .await?;
        self.write(json!({"method":"initialized"})).await?;
        let mut params = json!({"cwd":req.cwd,"approvalPolicy":"never","sandbox":"read-only"});
        if let Some(model) = &req.model {
            params["model"] = json!(model);
        }
        let method = if let Some(id) = &req.session_id {
            params["threadId"] = json!(id);
            "thread/resume"
        } else {
            "thread/start"
        };
        let thread = self.rpc(method, params).await?;
        Ok(thread["thread"]["id"]
            .as_str()
            .context("missing thread id")?
            .to_owned())
    }

    pub(super) async fn codex_turn(
        &mut self,
        req: &TurnRequest,
        tx: &Events,
        out: &mut Output,
    ) -> Result<()> {
        self.turn_id = None;
        let mut params = json!({"threadId":self.session,"input":[{"type":"text","text":req.prompt,"text_elements":[]}]});
        if let Some(effort) = &req.effort {
            params["effort"] = json!(effort);
        }
        let mut early = Vec::new();
        let start = self.request("turn/start", params, &mut early).await?;
        let mut early = early.into_iter();
        let id = start["turn"]["id"].as_str().context("missing turn id")?;
        self.turn_id = Some(id.into());
        let alias = &req.alias;
        let mut items = Vec::<(String, String)>::new();
        loop {
            let v = match early.next() {
                Some(v) => v,
                None => self.packet().await?,
            };
            let p = &v["params"];
            if p["threadId"] != self.session {
                continue;
            }
            if v["method"] == "turn/completed" && p["turn"]["id"] == id {
                let t = &p["turn"];
                ensure!(
                    t["status"] == "completed",
                    "codex: {}",
                    t["error"]["message"]
                        .as_str()
                        .or(t["status"].as_str())
                        .unwrap_or("turn failed")
                );
                return Ok(());
            }
            if p["turnId"] != id {
                continue;
            }
            let item = &p["item"];
            match v["method"].as_str().unwrap_or_default() {
                "item/agentMessage/delta" => {
                    let key = p["itemId"].as_str().context("missing message id")?;
                    let delta = p["delta"].as_str().context("missing message delta")?;
                    if !items.iter().any(|(k, _)| k == key) {
                        if !items.is_empty() {
                            out.text.push_str("\n\n");
                            let _ = tx.send(StreamEvent::TextDelta {
                                alias: alias.clone(),
                                delta: "\n\n".into(),
                            });
                        }
                        items.push((key.into(), String::new()));
                    }
                    let part = items.iter_mut().find(|(k, _)| k == key).unwrap();
                    part.1.push_str(delta);
                    out.text.push_str(delta);
                    let _ = tx.send(StreamEvent::TextDelta {
                        alias: alias.clone(),
                        delta: delta.into(),
                    });
                }
                "item/completed" if item["type"] == "agentMessage" => {
                    let key = item["id"].as_str().context("missing message id")?;
                    let text = item["text"].as_str().context("missing message text")?;
                    if let Some(part) = items.iter_mut().find(|(k, _)| k == key) {
                        part.1 = text.into();
                    } else {
                        items.push((key.into(), text.into()));
                    }
                    out.text = items
                        .iter()
                        .map(|(_, s)| s.as_str())
                        .collect::<Vec<_>>()
                        .join("\n\n");
                    let _ = tx.send(StreamEvent::TextReplace {
                        alias: alias.clone(),
                        text: out.text.clone(),
                    });
                }
                "item/started"
                    if matches!(
                        item["type"].as_str(),
                        Some("commandExecution" | "mcpToolCall" | "webSearch" | "fileChange")
                    ) =>
                {
                    let summary = item["command"]
                        .as_str()
                        .or(item["tool"].as_str())
                        .or(item["type"].as_str())
                        .unwrap_or("tool")
                        .chars()
                        .take(80)
                        .collect::<String>();
                    out.tools.push(summary.clone());
                    let _ = tx.send(StreamEvent::ToolActivity {
                        alias: alias.clone(),
                        summary,
                    });
                }
                _ => {}
            }
        }
    }
}
