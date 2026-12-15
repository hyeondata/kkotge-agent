"""테스트용 최소 MCP 서버 (stdio, 줄 단위 JSON-RPC). 외부 패키지 없이 표준 라이브러리만 쓴다."""
import json
import os
import sys

TOOLS = [
    {"name": "echo", "description": "Echo text back",
     "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]},
     "annotations": {"readOnlyHint": True}},
    {"name": "boom", "description": "Always fails",
     "inputSchema": {"type": "object"}, "annotations": {"destructiveHint": True}},
    {"name": "env", "description": "Report whether secret env vars leaked", "inputSchema": {"type": "object"}},
]


def reply(msg_id, result):
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": msg_id, "result": result}) + "\n")
    sys.stdout.flush()


for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method, msg_id = msg.get("method"), msg.get("id")
    if msg_id is None:
        continue  # notification
    params = msg.get("params") or {}
    if method == "initialize":
        reply(msg_id, {"protocolVersion": params.get("protocolVersion"), "capabilities": {"tools": {}},
                       "serverInfo": {"name": "echo-server", "version": "1.0"}})
    elif method == "tools/list":
        reply(msg_id, {"tools": TOOLS})
    elif method == "tools/call":
        name, args = params.get("name"), params.get("arguments") or {}
        if name == "echo":
            reply(msg_id, {"content": [{"type": "text", "text": "echo: " + args.get("text", "")}]})
        elif name == "boom":
            reply(msg_id, {"content": [{"type": "text", "text": "boom failed"}], "isError": True})
        else:
            leaked = [k for k in ("OPENAI_API_KEY", "ANTHROPIC_API_KEY") if k in os.environ]
            reply(msg_id, {"content": [{"type": "text", "text": "custom=" + os.environ.get("CUSTOM", "") +
                                        " leaked=" + ",".join(leaked)}]})
    elif method == "ping":
        reply(msg_id, {})
    else:
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": msg_id,
                                     "error": {"code": -32601, "message": "method not found"}}) + "\n")
        sys.stdout.flush()
