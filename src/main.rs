//! oi-buzz-agent: a lightweight ACP agent for Buzz, built on oi-kit, for small
//! local models. See README.md.

mod acp;
mod agent;
mod buzz;
mod config;

use std::sync::Arc;

use anyhow::Result;
use oi_kit_providers::api_client::{ApiClient, AuthMethod};
use oi_kit_providers::openai_compatible::OpenAiCompatibleProvider;

#[tokio::main]
async fn main() -> Result<()> {
    // stdout carries the protocol; logs go to stderr.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("OI_BUZZ_LOG")
                .unwrap_or_else(|_| "oi_buzz_agent=info,oi_kit_agent=warn".into()),
        )
        .init();

    let cfg = config::Config::from_env()?;
    tracing::info!(
        base_url = %cfg.base_url,
        model = %cfg.model,
        context_tokens = cfg.context_tokens,
        extensions = ?cfg.extensions.iter().map(|e| &e.name).collect::<Vec<_>>(),
        "starting"
    );
    let auth = match &cfg.api_key {
        Some(key) => AuthMethod::BearerToken(key.clone()),
        None => AuthMethod::NoAuth,
    };
    let client = ApiClient::new_with_tls(cfg.base_url.clone(), auth, None)?;
    let provider = OpenAiCompatibleProvider::new("oi-kit".into(), client, String::new());
    let agent = agent::Agent::new(&cfg, Arc::new(provider));
    acp::serve(cfg, agent).await
}
