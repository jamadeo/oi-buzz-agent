//! oi-buzz-shell: a minimal MCP extension (stdio) with one tool, `shell`.
//! Not part of the agent; give it to the agent through OI_BUZZ_EXTENSIONS.

use std::time::Duration;

use rmcp::{
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{CallToolResult, ContentBlock, ServerCapabilities, ServerConfig},
    schemars, tool, tool_handler, tool_router, ErrorData, ServerHandler, ServiceExt,
};
use serde::Deserialize;
use tokio::process::Command;

const MAX_OUTPUT: usize = 20_000;

#[derive(Deserialize, schemars::JsonSchema)]
struct ShellParams {
    /// The command line to run with /bin/sh -c, in the agent's working directory.
    command: String,
    /// Seconds before the command is killed (default 60, max 600).
    timeout_secs: Option<u64>,
}

#[derive(Clone)]
struct Shell {
    tool_router: ToolRouter<Self>,
}

#[tool_router]
impl Shell {
    #[tool(description = "Run a shell command and return its exit code and output (stdout and stderr).")]
    async fn shell(&self, Parameters(p): Parameters<ShellParams>) -> Result<CallToolResult, ErrorData> {
        let timeout = Duration::from_secs(p.timeout_secs.unwrap_or(60).min(600));
        let child = Command::new("/bin/sh")
            .arg("-c")
            .arg(&p.command)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output();
        let text = match tokio::time::timeout(timeout, child).await {
            Err(_) => return Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                "timed out after {}s",
                timeout.as_secs()
            ))])),
            Ok(Err(e)) => return Ok(CallToolResult::error(vec![ContentBlock::text(format!("failed to run: {e}"))])),
            Ok(Ok(out)) => {
                let mut text = format!("exit code: {}\n", out.status.code().map_or("signal".into(), |c| c.to_string()));
                text.push_str(&String::from_utf8_lossy(&out.stdout));
                if !out.stderr.is_empty() {
                    text.push_str("\n[stderr]\n");
                    text.push_str(&String::from_utf8_lossy(&out.stderr));
                }
                if text.len() > MAX_OUTPUT {
                    let mut cut = MAX_OUTPUT;
                    while !text.is_char_boundary(cut) {
                        cut -= 1;
                    }
                    text.truncate(cut);
                    text.push_str("\n[output truncated]");
                }
                text
            }
        };
        Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for Shell {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    Shell { tool_router: Shell::tool_router() }
        .serve(rmcp::transport::stdio())
        .await?
        .waiting()
        .await?;
    Ok(())
}
