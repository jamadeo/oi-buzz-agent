//! Configuration, all from the environment. Extensions come from an optional
//! JSON file plus whatever MCP servers the ACP client passes in `session/new`;
//! the agent has no tools of its own.

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::Deserialize;

#[derive(Debug, Clone)]
pub struct Config {
    /// OpenAI-compatible base URL, without the `/chat/completions` suffix.
    pub base_url: String,
    pub model: String,
    pub api_key: Option<String>,
    /// The model's real context window, in tokens.
    pub context_tokens: usize,
    /// Per-reply output cap, in tokens.
    pub max_output_tokens: i32,
    pub temperature: Option<f32>,
    /// Model calls per turn before the harness stops the tool loop.
    pub max_rounds: u32,
    /// Tool output beyond this many bytes is cut from the middle.
    pub max_tool_result_bytes: usize,
    /// Conversation history kept for the model, as a share of `context_tokens`.
    pub history_budget_tokens: usize,
    pub extensions: Vec<ExtensionEntry>,
    /// The `buzz` CLI used to publish replies.
    pub buzz_cli: String,
    /// Post replies to Buzz. Off for local testing without a relay.
    pub publish: bool,
}

/// One MCP server, as written in the extensions file: either a local process
/// (`cmd`, `args`, `env`) or a streamable-HTTP server (`url`, `headers`).
/// `${VAR}` in `url` and header values is filled in from the agent's
/// environment at startup, so secrets stay out of the file.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtensionEntry {
    pub name: String,
    #[serde(default)]
    pub cmd: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    /// Only offer these tools to the model (all when empty).
    #[serde(default)]
    pub tools: Vec<String>,
    #[serde(default = "default_ext_timeout")]
    pub timeout_secs: u64,
}

impl ExtensionEntry {
    fn validate_and_expand(mut self) -> Result<Self> {
        match (&self.cmd, &self.url) {
            (Some(_), None) | (None, Some(_)) => {}
            _ => anyhow::bail!("extension {:?}: set exactly one of `cmd` or `url`", self.name),
        }
        let name = self.name.clone();
        let ctx = |what: &str| format!("extension {name:?}, {what}");
        if let Some(url) = &self.url {
            self.url = Some(expand_env(url).with_context(|| ctx("url"))?);
        }
        for (k, v) in self.headers.iter_mut() {
            *v = expand_env(v).with_context(|| ctx(&format!("header {k}")))?;
        }
        Ok(self)
    }
}

/// Replace `${VAR}` with the variable's value; an unset variable is an error.
fn expand_env(s: &str) -> Result<String> {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find("${") {
        out.push_str(&rest[..i]);
        let after = &rest[i + 2..];
        let end = after.find('}').context("unclosed ${")?;
        let name = &after[..end];
        out.push_str(&var(name).with_context(|| format!("${{{name}}} is not set"))?);
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

fn default_ext_timeout() -> u64 {
    300
}

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn parse<T: std::str::FromStr>(name: &str, default: T) -> Result<T>
where
    T::Err: std::fmt::Display,
{
    match var(name) {
        None => Ok(default),
        Some(v) => v
            .parse()
            .map_err(|e| anyhow::anyhow!("{name}={v}: {e}")),
    }
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let context_tokens = parse("OI_BUZZ_CONTEXT_TOKENS", 26_624usize)?;
        let extensions = match var("OI_BUZZ_EXTENSIONS") {
            None => Vec::new(),
            Some(path) => {
                let path = PathBuf::from(path);
                let text = std::fs::read_to_string(&path)
                    .with_context(|| format!("reading extensions file {}", path.display()))?;
                let entries: Vec<ExtensionEntry> = serde_json::from_str(&text)
                    .with_context(|| format!("parsing extensions file {}", path.display()))?;
                entries
                    .into_iter()
                    .map(ExtensionEntry::validate_and_expand)
                    .collect::<Result<_>>()?
            }
        };
        Ok(Self {
            base_url: var("OI_BUZZ_BASE_URL").unwrap_or_else(|| "http://127.0.0.1:8080/v1".into()),
            model: var("OI_BUZZ_MODEL").unwrap_or_else(|| "qwen3.5-9b".into()),
            api_key: var("OI_BUZZ_API_KEY"),
            context_tokens,
            max_output_tokens: parse("OI_BUZZ_MAX_OUTPUT_TOKENS", 1024i32)?,
            temperature: var("OI_BUZZ_TEMPERATURE").map(|v| v.parse()).transpose()?,
            max_rounds: parse("OI_BUZZ_MAX_ROUNDS", 8u32)?,
            max_tool_result_bytes: parse("OI_BUZZ_MAX_TOOL_RESULT_BYTES", 6_000usize)?,
            history_budget_tokens: parse("OI_BUZZ_HISTORY_TOKENS", context_tokens / 2)?,
            extensions,
            buzz_cli: var("OI_BUZZ_CLI").unwrap_or_else(|| "buzz".into()),
            publish: parse("OI_BUZZ_PUBLISH", true)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_env_in_headers() {
        std::env::set_var("OI_BUZZ_TEST_TOKEN", "t0k");
        assert_eq!(expand_env("Bearer ${OI_BUZZ_TEST_TOKEN}").unwrap(), "Bearer t0k");
        assert_eq!(expand_env("no vars").unwrap(), "no vars");
        assert!(expand_env("${OI_BUZZ_TEST_UNSET_VAR}").is_err());
    }

    #[test]
    fn entry_needs_cmd_or_url() {
        let e: ExtensionEntry = serde_json::from_str(r#"{"name":"x"}"#).unwrap();
        assert!(e.validate_and_expand().is_err());
        let e: ExtensionEntry =
            serde_json::from_str(r#"{"name":"x","url":"http://h/mcp","tools":["a"]}"#).unwrap();
        assert!(e.validate_and_expand().is_ok());
    }
}
