//! ACP (Agent Client Protocol) over stdio: newline-delimited JSON-RPC 2.0.
//! Implements what buzz-acp uses: initialize, authenticate, session/new,
//! session/prompt, session/cancel, and no-op answers for model/config setters.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use oi_kit_agent::{events::AgentEvent, operation::Emitter};
use oi_kit_provider_types::conversation::message::{Message, MessageContent};
use rmcp::model::Role;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::agent::{stdio_extension, trim_history, Agent, Session};
use crate::buzz::{self, Route, NO_REPLY};
use crate::config::Config;

type Out = mpsc::UnboundedSender<Value>;

struct Server {
    cfg: Config,
    agent: Agent,
    out: Out,
    cancels: Mutex<HashMap<String, CancellationToken>>,
    next_session: AtomicU64,
}

pub async fn serve(cfg: Config, agent: Agent) -> Result<()> {
    let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(msg) = rx.recv().await {
            let mut line = serde_json::to_vec(&msg).expect("json");
            line.push(b'\n');
            if stdout.write_all(&line).await.is_err() || stdout.flush().await.is_err() {
                break;
            }
        }
    });

    let server = Arc::new(Server {
        cfg,
        agent,
        out: tx,
        cancels: Mutex::default(),
        next_session: AtomicU64::new(1),
    });

    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!("unparseable frame: {e}");
                continue;
            }
        };
        let Some(method) = msg.get("method").and_then(Value::as_str).map(str::to_owned) else {
            continue; // a response to something we never send; ignore
        };
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        match msg.get("id").cloned() {
            None => server.notification(&method, &params),
            Some(id) => {
                let s = Arc::clone(&server);
                // Prompts run concurrently so cancel notifications get through.
                tokio::spawn(async move {
                    let reply = match s.request(&method, params).await {
                        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
                        Err(RpcError(code, message)) => json!({
                            "jsonrpc": "2.0", "id": id,
                            "error": {"code": code, "message": message}
                        }),
                    };
                    let _ = s.out.send(reply);
                });
            }
        }
    }
    // stdin closed: the client is gone.
    drop(server);
    let _ = writer.await;
    Ok(())
}

struct RpcError(i64, String);

impl From<anyhow::Error> for RpcError {
    fn from(e: anyhow::Error) -> Self {
        RpcError(-32603, format!("{e:#}"))
    }
}

impl Server {
    fn notification(&self, method: &str, params: &Value) {
        if method == "session/cancel" {
            if let Some(id) = params.get("sessionId").and_then(Value::as_str) {
                if let Some(token) = self.cancels.lock().unwrap().get(id) {
                    tracing::info!(session = id, "cancel");
                    token.cancel();
                }
            }
        }
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        match method {
            "initialize" => Ok(json!({
                // v2 makes buzz-acp pass its instructions as `systemPrompt`.
                "protocolVersion": params.get("protocolVersion").and_then(Value::as_u64).unwrap_or(1).min(2),
                "agentCapabilities": {
                    "loadSession": false,
                    "promptCapabilities": {"image": false, "audio": false, "embeddedContext": false},
                    "mcpCapabilities": {"http": false, "sse": false}
                },
                "agentInfo": {"name": "oi-buzz-agent", "version": env!("CARGO_PKG_VERSION")},
                "authMethods": []
            })),
            "authenticate" => Ok(json!({})),
            "session/new" => self.session_new(params).map_err(Into::into),
            "session/prompt" => self.session_prompt(params).await.map_err(Into::into),
            // Model and options are fixed by our own configuration.
            "session/set_model" | "session/set_config_option" | "session/set_mode" => Ok(json!({})),
            "session/close" | "session/delete" => Ok(json!({})),
            _ => Err(RpcError(-32601, format!("method not found: {method}"))),
        }
    }

    fn session_new(&self, params: Value) -> Result<Value> {
        let n = self.next_session.fetch_add(1, Ordering::Relaxed);
        let id = format!("oi-buzz-{}-{n}", std::process::id());
        let persona = params
            .get("systemPrompt")
            .and_then(Value::as_str)
            .or_else(|| params.pointer("/_meta/systemPrompt").and_then(Value::as_str))
            .or_else(|| params.pointer("/_meta/systemPrompt/append").and_then(Value::as_str))
            .map(str::to_owned);
        let cwd = params.get("cwd").and_then(Value::as_str).map(PathBuf::from);

        let mut extensions: Vec<_> = self
            .cfg
            .extensions
            .iter()
            .map(|e| stdio_extension(&e.name, &e.cmd, &e.args, e.env.clone(), e.timeout_secs))
            .collect();
        // MCP servers the client passes (stdio only).
        for server in params.get("mcpServers").and_then(Value::as_array).into_iter().flatten() {
            let (Some(name), Some(cmd)) = (
                server.get("name").and_then(Value::as_str),
                server.get("command").and_then(Value::as_str),
            ) else {
                tracing::warn!("skipping non-stdio MCP server: {server}");
                continue;
            };
            if extensions.iter().any(|e| e.name() == name) {
                continue;
            }
            let args: Vec<String> = server
                .get("args")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|a| a.as_str().map(str::to_owned))
                .collect();
            let env: HashMap<String, String> = server
                .get("env")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|e| Some((e.get("name")?.as_str()?.to_owned(), e.get("value")?.as_str()?.to_owned())))
                .collect();
            extensions.push(stdio_extension(name, cmd, &args, env, 300));
        }

        tracing::info!(
            session = %id,
            persona_bytes = persona.as_ref().map_or(0, |p| p.len()),
            extensions = ?extensions.iter().map(|e| e.name()).collect::<Vec<_>>(),
            "session/new"
        );
        self.agent.store.insert(Session {
            id: id.clone(),
            conversation: Default::default(),
            persona,
            cwd,
            extensions,
            seeded: false,
        });
        Ok(json!({"sessionId": id}))
    }

    async fn session_prompt(&self, params: Value) -> Result<Value> {
        let session_id = params
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("missing sessionId"))?
            .to_owned();
        let text: String = params
            .get("prompt")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n");

        let session = self.agent.store.get(&session_id).ok_or_else(|| anyhow::anyhow!("unknown session {session_id}"))?;
        let turn = buzz::parse_turn(&text);
        let user_text = match &turn {
            Some(t) => buzz::render_for_model(t, !session.seeded),
            None => text.clone(),
        };
        let route = turn.as_ref().map(|t| t.route.clone()).unwrap_or_default();
        tracing::info!(
            session = %session_id,
            channel = ?route.channel_name,
            reply_to = ?route.reply_to.as_deref().map(|r| &r[..8.min(r.len())]),
            raw_bytes = text.len(),
            model_bytes = user_text.len(),
            "turn"
        );

        let budget = self.cfg.history_budget_tokens;
        let turn_start = self
            .agent
            .store
            .update(&session_id, |s| {
                if let Some(trimmed) = trim_history(&s.conversation, budget) {
                    tracing::info!(session = %s.id, dropped = s.conversation.len() - trimmed.len(), "trimmed history");
                    s.conversation = trimmed;
                }
                s.conversation.push(Message::user().with_text(&user_text));
                s.seeded = true;
                s.conversation.len() - 1
            })
            .expect("session exists");

        let cancel = CancellationToken::new();
        self.cancels.lock().unwrap().insert(session_id.clone(), cancel.clone());
        let (etx, erx) = mpsc::unbounded_channel();
        let forward = tokio::spawn(forward_events(self.out.clone(), session_id.clone(), erx));
        let result = self.agent.run(&session_id, &Emitter::new(etx, cancel.clone()), cancel.clone()).await;
        let _ = forward.await;
        self.cancels.lock().unwrap().remove(&session_id);

        if cancel.is_cancelled() {
            return Ok(json!({"stopReason": "cancelled"}));
        }
        let session = result?;
        let reply = final_text(&session.conversation.messages()[turn_start..]);
        self.publish(&session_id, &route, turn.is_some(), &reply).await;
        Ok(json!({"stopReason": "end_turn"}))
    }

    async fn publish(&self, session_id: &str, route: &Route, is_buzz: bool, reply: &str) {
        if reply.is_empty() || reply == NO_REPLY {
            tracing::info!(session = session_id, "no reply");
            return;
        }
        if !self.cfg.publish || !is_buzz {
            tracing::info!(session = session_id, reply, "reply (not published)");
            return;
        }
        match buzz::post_reply(&self.cfg.buzz_cli, route, reply).await {
            Ok(_) => tracing::info!(session = session_id, bytes = reply.len(), "reply posted"),
            Err(e) => tracing::error!(session = session_id, "posting reply failed: {e:#}"),
        }
    }
}

/// Text of the last assistant message in this turn, minus any think block.
fn final_text(turn: &[Message]) -> String {
    let Some(last) = turn.iter().rev().find(|m| {
        m.role == Role::Assistant && m.content.iter().any(|c| matches!(c, MessageContent::Text(t) if !t.text.trim().is_empty()))
    }) else {
        return String::new();
    };
    let text: String = last
        .content
        .iter()
        .filter_map(|c| match c {
            MessageContent::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    strip_think(&text).trim().to_string()
}

fn strip_think(s: &str) -> String {
    match (s.find("<think>"), s.find("</think>")) {
        (Some(a), Some(b)) if b > a => format!("{}{}", &s[..a], &s[b + "</think>".len()..]),
        (None, Some(b)) => s[b + "</think>".len()..].to_string(),
        _ => s.to_string(),
    }
}

/// Mirror the loop's progress to the client as `session/update`s, which is
/// also how buzz-acp knows the turn is alive.
async fn forward_events(out: Out, session_id: String, mut rx: mpsc::UnboundedReceiver<AgentEvent>) {
    let send = |update: Value| {
        let _ = out.send(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {"sessionId": session_id, "update": update}
        }));
    };
    while let Some(event) = rx.recv().await {
        let AgentEvent::Message(m) = event else { continue };
        for c in &m.content {
            match c {
                MessageContent::Text(t) if m.role == Role::Assistant && !t.text.is_empty() => send(json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": t.text}
                })),
                MessageContent::ToolRequest(r) => {
                    let (title, input) = match &r.tool_call {
                        Ok(call) => (call.name.to_string(), json!(call.arguments)),
                        Err(e) => ("invalid tool call".to_string(), json!(e.to_string())),
                    };
                    send(json!({
                        "sessionUpdate": "tool_call",
                        "toolCallId": r.id,
                        "title": title,
                        "kind": "other",
                        "status": "in_progress",
                        "rawInput": input
                    }))
                }
                MessageContent::ToolResponse(r) => send(json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": r.id,
                    "status": if r.tool_result.as_ref().is_ok_and(|x| x.is_error != Some(true)) { "completed" } else { "failed" }
                })),
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn think_blocks_are_dropped() {
        assert_eq!(strip_think("<think>hmm</think>Hi"), "Hi");
        assert_eq!(strip_think("hmm</think>Hi"), "Hi");
        assert_eq!(strip_think("Hi"), "Hi");
    }
}
