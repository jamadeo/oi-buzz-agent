#!/usr/bin/env python3
"""Play buzz-acp against oi-buzz-agent over stdio: initialize, session/new, one
or more session/prompt turns in Buzz's format. Prints updates and results.

usage: drive.py <agent-binary> [--mcp NAME=CMD ...] -- "message" ["message" ...]
"""
import json, subprocess, sys, time

args = sys.argv[1:]
agent = args.pop(0)
mcp = []
while args and args[0] == "--mcp":
    args.pop(0); name, cmd = args.pop(0).split("=", 1)
    parts = cmd.split()
    mcp.append({"name": name, "command": parts[0], "args": parts[1:], "env": []})
if args and args[0] == "--": args.pop(0)
messages = args or ["hello @Cobble"]

p = subprocess.Popen([agent], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, bufsize=1)
nid = 0
def call(method, params):
    global nid; nid += 1; my = nid
    p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": my, "method": method, "params": params}) + "\n"); p.stdin.flush()
    while True:
        msg = json.loads(p.stdout.readline())
        if msg.get("id") == my: return msg
        u = msg.get("params", {}).get("update", {})
        kind = u.get("sessionUpdate")
        detail = u.get("content", {}).get("text") or u.get("title") or u.get("status")
        print(f"  update {kind}: {str(detail)[:200]}  {json.dumps(u.get('rawInput'))[:200] if u.get('rawInput') else ''}")

print(call("initialize", {"protocolVersion": 2, "clientInfo": {"name": "drive.py"}})["result"]["protocolVersion"])
r = call("session/new", {"cwd": "/tmp", "mcpServers": mcp,
                          "systemPrompt": "You are Cobble, a helpful engineering agent. Keep replies short."})
sid = r["result"]["sessionId"]
for i, text in enumerate(messages):
    eid = f"{i:064x}"
    prompt = f"""<context>
Scope: channel
Channel: general (#11111111-2222-3333-4444-555555555555)
IMPORTANT: This is a new top-level message. For ordinary replies in this turn, use `--reply-to {eid}` on `buzz messages send`.
</context>
<buzz-event type="@mention">
Event ID: {eid}
Channel: general (#11111111-2222-3333-4444-555555555555)
Kind: 9
From: Jack (npub: npub1test, hex: {'3'*64})
Time: 2026-12-01T19:00:42+00:00
Content: {text}
Tags: []
</buzz-event>"""
    t = time.time()
    r = call("session/prompt", {"sessionId": sid, "prompt": [{"type": "text", "text": prompt}]})
    print(f"turn {i+1}: {r.get('result') or r.get('error')}  ({time.time()-t:.1f}s)")
p.stdin.close(); p.wait(timeout=10)
