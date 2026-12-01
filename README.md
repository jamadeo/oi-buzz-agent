# oi-buzz-agent

A lightweight [ACP](https://agentclientprotocol.com) agent for Buzz, built on
oi-kit (`oi-kit-agent`, `oi-kit-providers`), for small local models such as
Qwen3.5-9B behind `oi-kit-model-server`. buzz-acp launches it in place of goose.

```
Buzz relay ⇄ buzz-acp ⇄ (ACP, stdio) oi-buzz-agent ⇄ (OpenAI HTTP) oi-kit-model-server
                                         ⇅ (MCP, stdio)
                                     extensions you provide
```

## What makes it small-model friendly

- **Tiny prompt.** buzz-acp's per-turn text (routing context, conversation
  context, event metadata) is parsed by the harness; the model sees only
  `Jack: <message>` lines. System prompt = a ~100-word Buzz preamble + the persona
  buzz-acp sends (run buzz-acp with `BUZZ_ACP_NO_BASE_PROMPT=1`).
  A "hello" turn is ~175 prompt tokens (goose under buzz-acp: ~10,500).
- **The harness posts the reply.** The model's final text is published to the
  right channel/thread with `buzz messages send` (channel and `--reply-to` come
  from buzz-acp's `<context>`). The model never has to remember a CLI.
  Answering `NO_REPLY` stays silent.
- **No built-in tools.** Tools come only from MCP extensions: the
  `OI_BUZZ_EXTENSIONS` file, plus any stdio `mcpServers` the ACP client passes.
- **Bounded turns.** Tool loop capped (`OI_BUZZ_MAX_ROUNDS`), tool output cut
  from the middle past `OI_BUZZ_MAX_TOOL_RESULT_BYTES`, history trimmed by whole
  turns to `OI_BUZZ_HISTORY_TOKENS`.

## Configuration (environment)

| Variable | Default | |
|---|---|---|
| `OI_BUZZ_BASE_URL` | `http://127.0.0.1:8080/v1` | OpenAI-compatible base URL |
| `OI_BUZZ_MODEL` | `qwen3.5-9b` | |
| `OI_BUZZ_API_KEY` | none | Bearer token, if the server wants one |
| `OI_BUZZ_CONTEXT_TOKENS` | `26624` | Model's real context window |
| `OI_BUZZ_HISTORY_TOKENS` | half of the above | History budget before old turns are dropped |
| `OI_BUZZ_MAX_OUTPUT_TOKENS` | `1024` | |
| `OI_BUZZ_TEMPERATURE` | server default | |
| `OI_BUZZ_MAX_ROUNDS` | `8` | Model calls per turn |
| `OI_BUZZ_MAX_TOOL_RESULT_BYTES` | `6000` | |
| `OI_BUZZ_EXTENSIONS` | none | JSON file: `[{"name","cmd","args"?,"env"?,"timeout_secs"?}]` |
| `OI_BUZZ_CLI` | `buzz` | CLI used to post (reads `BUZZ_PRIVATE_KEY`/`BUZZ_RELAY_URL`) |
| `OI_BUZZ_PUBLISH` | `true` | `false` logs replies instead of posting |
| `OI_BUZZ_LOG` | `oi_buzz_agent=info,oi_kit_agent=warn` | Logs go to stderr |

## Extensions

`oi-buzz-shell` (in this repo) is a minimal MCP server with one tool, `shell`.
It's separate from the agent; give it (or anything else that speaks MCP over
stdio) through the extensions file:

```json
[{"name": "shell", "cmd": "/path/to/oi-buzz-shell"}]
```

## Testing

```sh
cargo test
# Drive it like buzz-acp would, against the running model server, without posting:
OI_BUZZ_PUBLISH=false OI_BUZZ_EXTENSIONS=ext.json \
  python3 tests/acp/drive.py target/debug/oi-buzz-agent -- "@Cobble how much disk is free?"
```
