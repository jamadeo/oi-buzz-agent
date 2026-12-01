//! The Buzz-specific part: turn buzz-acp's verbose per-turn prompt into a few
//! lines for the model, remember where the reply goes, and post it.

use std::sync::LazyLock;

use anyhow::{bail, Context, Result};
use regex::Regex;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

/// Where a turn's reply goes, taken from buzz-acp's `<context>` block.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Route {
    pub channel_id: Option<String>,
    pub channel_name: Option<String>,
    pub reply_to: Option<String>,
}

/// One incoming message, reduced to who said what.
#[derive(Debug, Clone, PartialEq)]
pub struct Line {
    pub from: String,
    pub content: String,
}

#[derive(Debug, Clone, Default)]
pub struct Turn {
    pub route: Route,
    /// Earlier messages buzz-acp included for context.
    pub history: Vec<Line>,
    /// The message(s) this turn is about.
    pub events: Vec<Line>,
}

static CHANNEL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^Channel: (.*?) \(#([0-9a-fA-F-]{36})\)\s*$").unwrap());
static REPLY_TO: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"--reply-to ([0-9a-f]{64})").unwrap());
static BLOCK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)<(context|conversation-context|buzz-event)\b[^>]*>\n?(.*?)</(?:context|conversation-context|buzz-event)>")
        .unwrap()
});
static HISTORY_LINE: LazyLock<Regex> = LazyLock::new(|| {
    // [1] Jack (32e0…hex) (2026-12-01T18:58:33+00:00): hello
    Regex::new(r"^\[\d+\] (.*?) \([0-9a-f]{64}\) \([^)]*\): ?(.*)$").unwrap()
});
static FROM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^From: (.*?) \(").unwrap());

/// Parse buzz-acp's prompt text. Returns `None` when it doesn't look like a
/// Buzz turn (the caller then passes the text through unchanged).
pub fn parse_turn(text: &str) -> Option<Turn> {
    let mut turn = Turn::default();
    for block in BLOCK.captures_iter(text) {
        let body = &block[2];
        match &block[1] {
            "context" => {
                if let Some(c) = CHANNEL.captures(body) {
                    turn.route.channel_name = Some(c[1].to_string());
                    turn.route.channel_id = Some(c[2].to_string());
                }
                if let Some(c) = REPLY_TO.captures(body) {
                    turn.route.reply_to = Some(c[1].to_string());
                }
            }
            "conversation-context" => turn.history.extend(parse_history(body)),
            "buzz-event" => {
                if turn.route.channel_id.is_none() {
                    if let Some(c) = CHANNEL.captures(body) {
                        turn.route.channel_name = Some(c[1].to_string());
                        turn.route.channel_id = Some(c[2].to_string());
                    }
                }
                if let Some(line) = parse_event(body) {
                    turn.events.push(line);
                }
            }
            _ => {}
        }
    }
    (!turn.events.is_empty()).then_some(turn)
}

fn parse_history(body: &str) -> Vec<Line> {
    let mut lines: Vec<Line> = Vec::new();
    for raw in body.lines() {
        if let Some(c) = HISTORY_LINE.captures(raw) {
            lines.push(Line {
                from: c[1].to_string(),
                content: c[2].to_string(),
            });
        } else if let Some(last) = lines.last_mut() {
            // Continuation of a multi-line message.
            last.content.push('\n');
            last.content.push_str(raw);
        }
    }
    lines
}

fn parse_event(body: &str) -> Option<Line> {
    let from = FROM
        .captures(body)
        .map(|c| c[1].to_string())
        .unwrap_or_else(|| "someone".into());
    let start = body.find("\nContent: ").map(|i| i + "\nContent: ".len())?;
    let rest = &body[start..];
    // Content runs until the next metadata field.
    let end = ["\nTags: ", "\nParsed: ", "\nKind: ", "\nTime: "]
        .iter()
        .filter_map(|m| rest.find(m))
        .min()
        .unwrap_or(rest.len());
    Some(Line {
        from,
        content: rest[..end].trim().to_string(),
    })
}

/// The few lines the model actually sees for this turn. `first_turn` adds the
/// recent channel history buzz-acp sent; later turns already have it.
pub fn render_for_model(turn: &Turn, first_turn: bool) -> String {
    let mut out = String::new();
    let place = match &turn.route.channel_name {
        Some(name) if name == "DM" => "a direct message".to_string(),
        Some(name) => format!("#{name}"),
        None => "Buzz".to_string(),
    };
    if first_turn && !turn.history.is_empty() {
        out.push_str(&format!("Earlier in {place}:\n"));
        for l in &turn.history {
            out.push_str(&format!("{}: {}\n", l.from, l.content));
        }
        out.push('\n');
    }
    out.push_str(&format!("New message in {place}:\n"));
    for l in &turn.events {
        out.push_str(&format!("{}: {}\n", l.from, l.content));
    }
    out
}

/// Sentinel the model can answer with to stay silent.
pub const NO_REPLY: &str = "NO_REPLY";

/// Post `text` to Buzz as the agent, via the `buzz` CLI (which reads the
/// agent's key and relay from the environment buzz-acp gives us).
pub async fn post_reply(cli: &str, route: &Route, text: &str) -> Result<String> {
    let Some(channel) = &route.channel_id else {
        bail!("no channel to reply in");
    };
    let mut cmd = Command::new(cli);
    cmd.args(["messages", "send", "--channel", channel, "--content", "-"]);
    if let Some(reply_to) = &route.reply_to {
        cmd.args(["--reply-to", reply_to]);
    }
    cmd.stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().with_context(|| format!("running {cli}"))?;
    let mut stdin = child.stdin.take().expect("piped");
    stdin.write_all(text.as_bytes()).await?;
    drop(stdin);
    let out = child.wait_with_output().await?;
    if !out.status.success() {
        bail!(
            "{cli} messages send failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHANNEL_TURN: &str = r#"<context>
Scope: channel
Session scope: channel
Channel: general (#7fb9b199-4878-4a30-bfe4-f34a67819531)
Hint: Use `buzz messages get --channel <UUID>` for recent messages if needed.
IMPORTANT: This is a new top-level message. For ordinary replies in this turn, use `--reply-to 60863b3741bd975288e7990291db783b3e6817f6bd8a2163625b34abf0202c1e` on `buzz messages send` — the triggering message is the thread root.
</context>
<conversation-context included="1" total="2" truncated="false">
[1] Jack (32e042ba25fe6622a003328617db46aaf2b46f8127b1f4e3ab4701355a479d26) (2026-12-01T18:58:33+00:00): first line
second line
</conversation-context>
<buzz-event type="@mention">
Event ID: 60863b3741bd975288e7990291db783b3e6817f6bd8a2163625b34abf0202c1e
Channel: general (#7fb9b199-4878-4a30-bfe4-f34a67819531)
Kind: 9
From: Jack (npub: npub1abc, hex: 32e042ba25fe6622a003328617db46aaf2b46f8127b1f4e3ab4701355a479d26)
Time: 2026-12-01T19:00:42+00:00
Content: hello @Cobble
what's up
Tags: [["h","7fb9b199-4878-4a30-bfe4-f34a67819531"]]
Parsed: mentions=[Cobble (ddac)]
</buzz-event>"#;

    #[test]
    fn parses_channel_turn() {
        let t = parse_turn(CHANNEL_TURN).unwrap();
        assert_eq!(t.route.channel_id.as_deref(), Some("7fb9b199-4878-4a30-bfe4-f34a67819531"));
        assert_eq!(t.route.channel_name.as_deref(), Some("general"));
        assert_eq!(
            t.route.reply_to.as_deref(),
            Some("60863b3741bd975288e7990291db783b3e6817f6bd8a2163625b34abf0202c1e")
        );
        assert_eq!(t.history, vec![Line { from: "Jack".into(), content: "first line\nsecond line".into() }]);
        assert_eq!(t.events, vec![Line { from: "Jack".into(), content: "hello @Cobble\nwhat's up".into() }]);
        let r = render_for_model(&t, true);
        assert!(r.contains("Earlier in #general:\nJack: first line"));
        assert!(r.ends_with("New message in #general:\nJack: hello @Cobble\nwhat's up\n"));
        assert!(!render_for_model(&t, false).contains("Earlier"));
    }

    #[test]
    fn dm_without_reply_to() {
        let dm = CHANNEL_TURN
            .replace("general (#", "DM (#")
            .replace("--reply-to 6086", "--reply-two 6086");
        let t = parse_turn(&dm).unwrap();
        assert_eq!(t.route.reply_to, None);
        assert!(render_for_model(&t, false).starts_with("New message in a direct message:"));
    }

    #[test]
    fn non_buzz_text_is_not_a_turn() {
        assert!(parse_turn("just a plain prompt").is_none());
    }
}
