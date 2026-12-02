//! The oi-kit agent loop: extensions → unhandled-call guard → turn cap →
//! inference, over an in-memory session store.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use oi_kit_agent::{
    action_required_manager::ActionRequiredManager,
    extension::{Envs, ExtensionConfig},
    inference::{InferenceEffect, InferenceRunner},
    machine::{EffectHandler, MachineSession, SessionLoader, StateMachine, Step},
    max_turns::MaxTurnsOperation,
    mcp::{
        ClientContext, ExtensionHost, ExtensionLease, ExtensionManager, ExtensionOperation,
        ExtensionSet, ExtensionSource,
    },
    operation::{Emitter, MachineEffect, Operation},
    unhandled_tool_calls::UnhandledToolCallsOperation,
};
use oi_kit_provider_types::{
    base::Provider,
    conversation::{
        message::{Message, MessageContent},
        token_usage::ProviderUsage,
        Conversation,
    },
    model::ModelConfig,
};
use rmcp::model::{ContentBlock, Role};
use tokio_util::sync::CancellationToken;

use crate::config::Config;

/// Always first in the system prompt. Kept short on purpose: small models
/// follow a few clear rules better than pages of them.
const BUZZ_PREAMBLE: &str = "\
You are an agent in Buzz, a team chat. Each turn shows you a new message addressed to you, \
sometimes with a few earlier messages for context.

Your final answer is posted to the chat automatically as your reply. So:
- Write the answer itself, for the person who asked. Plain and short; markdown is fine.
- Don't say what you are going to post, and don't ask how to send it.
- Use tools only when the request needs them, then report what they actually returned.
- If the message needs no reply at all, answer with exactly NO_REPLY.";

#[derive(Clone)]
pub struct Session {
    pub id: String,
    pub conversation: Conversation,
    /// Persona/instructions from the ACP client (`session/new` systemPrompt).
    pub persona: Option<String>,
    pub cwd: Option<PathBuf>,
    pub extensions: Vec<ExtensionConfig>,
    /// Whether the model has seen this session's earlier channel history.
    pub seeded: bool,
}

impl MachineSession for Session {
    fn id(&self) -> &str {
        &self.id
    }
    fn conversation(&self) -> Option<&Conversation> {
        Some(&self.conversation)
    }
}

pub enum Effect {
    Message(Box<Message>),
    Usage,
}

impl From<Message> for Effect {
    fn from(m: Message) -> Self {
        Effect::Message(Box::new(m))
    }
}

impl InferenceEffect for Effect {
    fn record_usage(_usage: ProviderUsage) -> Self {
        Effect::Usage
    }
}

impl MachineEffect for Effect {
    fn ensure_message_ids(&mut self) {
        if let Effect::Message(m) = self {
            if m.id.is_none() {
                **m = m.as_ref().clone().with_generated_id_if_missing();
            }
        }
    }
}

pub struct Store {
    sessions: Mutex<HashMap<String, Session>>,
    max_tool_result_bytes: usize,
}

impl Store {
    pub fn new(max_tool_result_bytes: usize) -> Self {
        Self {
            sessions: Mutex::default(),
            max_tool_result_bytes,
        }
    }
    pub fn insert(&self, s: Session) {
        self.sessions.lock().unwrap().insert(s.id.clone(), s);
    }
    pub fn get(&self, id: &str) -> Option<Session> {
        self.sessions.lock().unwrap().get(id).cloned()
    }
    pub fn update<R>(&self, id: &str, f: impl FnOnce(&mut Session) -> R) -> Option<R> {
        self.sessions.lock().unwrap().get_mut(id).map(f)
    }
}

#[async_trait]
impl SessionLoader<Session> for Store {
    async fn load(&self, id: &str) -> Result<Session> {
        self.get(id).ok_or_else(|| anyhow!("unknown session {id}"))
    }
}

#[async_trait]
impl EffectHandler<Session, Effect> for Store {
    async fn apply_effects(
        &self,
        session: &Session,
        effects: &mut [Effect],
        _emit: &Emitter,
    ) -> Result<()> {
        let mut sessions = self.sessions.lock().unwrap();
        let s = sessions
            .get_mut(&session.id)
            .ok_or_else(|| anyhow!("unknown session {}", session.id))?;
        for effect in effects {
            match effect {
                Effect::Message(m) => {
                    let mut m = m.as_ref().clone();
                    cap_tool_output(&mut m, self.max_tool_result_bytes);
                    s.conversation.push(m);
                }
                Effect::Usage => {}
            }
        }
        Ok(())
    }
}

/// Cut oversized tool output from the middle so one `cat` can't eat the context.
fn cap_tool_output(m: &mut Message, max: usize) {
    for content in &mut m.content {
        let MessageContent::ToolResponse(resp) = content else { continue };
        let Ok(result) = &mut resp.tool_result else { continue };
        for block in &mut result.content {
            if let ContentBlock::Text(t) = block {
                if t.text.len() > max {
                    let head = floor_char(&t.text, max * 2 / 3);
                    let tail = ceil_char(&t.text, t.text.len() - max / 3);
                    let cut = tail - head;
                    t.text = format!(
                        "{}\n[… {cut} bytes cut …]\n{}",
                        &t.text[..head],
                        &t.text[tail..]
                    );
                }
            }
        }
    }
}

fn floor_char(s: &str, mut i: usize) -> usize {
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}
fn ceil_char(s: &str, mut i: usize) -> usize {
    while !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

/// Rough token estimate (no tokenizer for the remote model): ~3.5 bytes/token.
fn estimate_tokens(m: &Message) -> usize {
    let bytes: usize = m
        .content
        .iter()
        .map(|c| serde_json::to_string(c).map(|s| s.len()).unwrap_or(0))
        .sum();
    bytes * 2 / 7 + 4
}

/// Drop the oldest whole turns (each starting at a user text message) until the
/// history fits the budget. Never splits a tool call from its result.
pub fn trim_history(conversation: &Conversation, budget_tokens: usize) -> Option<Conversation> {
    let messages = conversation.messages();
    let total: usize = messages.iter().map(estimate_tokens).sum();
    if total <= budget_tokens {
        return None;
    }
    let turn_starts: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| m.role == Role::User && m.content.iter().any(|c| matches!(c, MessageContent::Text(_))))
        .map(|(i, _)| i)
        .collect();
    let mut drop_to = 0;
    let mut remaining = total;
    for &start in turn_starts.iter().skip(1) {
        remaining -= messages[drop_to..start].iter().map(estimate_tokens).sum::<usize>();
        drop_to = start;
        if remaining <= budget_tokens {
            break;
        }
    }
    (drop_to > 0).then(|| Conversation::new_unvalidated(messages[drop_to..].iter().cloned()))
}

/// Contributes the system prompt: the Buzz preamble, then the persona.
struct PromptOperation;

#[async_trait]
impl Operation<Session, Effect> for PromptOperation {
    fn name(&self) -> &'static str {
        "oi-buzz-prompt"
    }
    async fn prompt_parts(
        &self,
        session: &Session,
        _conversation: &Conversation,
    ) -> Result<Vec<(String, String)>> {
        let mut parts = vec![("buzz".to_string(), BUZZ_PREAMBLE.to_string())];
        if let Some(p) = session.persona.as_deref().filter(|p| !p.trim().is_empty()) {
            parts.push(("persona".to_string(), p.to_string()));
        }
        Ok(parts)
    }
}

struct Host;
impl ExtensionHost<ExtensionConfig> for Host {}

struct Extensions {
    manager: Arc<ExtensionManager<ExtensionConfig>>,
}

#[async_trait]
impl ExtensionSource<Session, ExtensionConfig> for Extensions {
    async fn advertise(&self, session: &Session) -> Result<ExtensionLease<ExtensionConfig>> {
        let set = ExtensionSet::new(session.id.clone(), session.cwd.clone(), session.extensions.clone())?;
        Ok(self.manager.resolve(&set).await)
    }
}

/// The oi-kit config for one entry of the extensions file.
pub fn extension_config(e: &crate::config::ExtensionEntry) -> ExtensionConfig {
    let mut config = match (&e.cmd, &e.url) {
        (Some(cmd), _) => stdio_extension(&e.name, cmd, &e.args, e.env.clone(), e.timeout_secs),
        (None, Some(url)) => {
            let mut c = ExtensionConfig::streamable_http(e.name.as_str(), url.as_str(), "", e.timeout_secs);
            if let ExtensionConfig::StreamableHttp { headers, .. } = &mut c {
                *headers = e.headers.clone();
            }
            c
        }
        (None, None) => unreachable!("validated in Config::from_env"),
    };
    if !e.tools.is_empty() {
        match &mut config {
            ExtensionConfig::Stdio { available_tools, .. }
            | ExtensionConfig::StreamableHttp { available_tools, .. } => *available_tools = e.tools.clone(),
        }
    }
    config
}

pub fn stdio_extension(
    name: &str,
    cmd: &str,
    args: &[String],
    env: HashMap<String, String>,
    timeout_secs: u64,
) -> ExtensionConfig {
    let config = ExtensionConfig::stdio(name.to_string(), cmd.to_string(), String::new(), timeout_secs)
        .with_args(args.iter().cloned());
    with_envs(config, env)
}

fn with_envs(mut config: ExtensionConfig, env: HashMap<String, String>) -> ExtensionConfig {
    if let ExtensionConfig::Stdio { envs, .. } = &mut config {
        *envs = Envs::new(env);
    }
    config
}

pub struct Agent {
    pub store: Store,
    manager: Arc<ExtensionManager<ExtensionConfig>>,
    provider: Arc<dyn Provider>,
    model: ModelConfig,
    max_rounds: u32,
}

impl Agent {
    pub fn new(cfg: &Config, provider: Arc<dyn Provider>) -> Self {
        let model = ModelConfig::new(&cfg.model)
            .with_context_limit(Some(cfg.context_tokens))
            .with_max_tokens(Some(cfg.max_output_tokens))
            .with_temperature(cfg.temperature);
        Self {
            store: Store::new(cfg.max_tool_result_bytes),
            manager: Arc::new(ExtensionManager::new(
                Arc::new(Host),
                Arc::new(ActionRequiredManager::new()),
                ClientContext::new("oi-buzz-agent", env!("CARGO_PKG_VERSION")),
            )),
            provider,
            model,
            max_rounds: cfg.max_rounds,
        }
    }

    /// Run the loop until the model stops calling tools (or the turn cap).
    pub async fn run(&self, session_id: &str, emit: &Emitter, cancel: CancellationToken) -> Result<Session> {
        let machine = StateMachine::<Session, Effect>::new(
            vec![
                Step::Operation(Arc::new(PromptOperation)),
                Step::Operation(Arc::new(ExtensionOperation::new(Arc::new(Extensions {
                    manager: Arc::clone(&self.manager),
                })))),
                Step::Operation(Arc::new(UnhandledToolCallsOperation::new())),
                Step::Operation(Arc::new(MaxTurnsOperation::new(self.max_rounds))),
                Step::Inference(Arc::new(InferenceRunner::new(
                    Arc::clone(&self.provider),
                    self.model.clone(),
                ))),
            ],
            cancel,
        );
        machine.run(&self.store, session_id, emit).await
    }
}
