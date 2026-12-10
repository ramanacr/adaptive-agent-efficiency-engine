#!/usr/bin/env python3
"""M3 spike: a synthetic MCP server for the MCP-shaping live checks. **Not product code.**

See docs/spikes/M3-mcp-live-checks.md. Standard library only; MCP over stdio (one JSON-RPC
message per line). Every result is synthetic and carries fixed marker strings, so a check can
tell from the transcript and the model's answer exactly what reached the model.

Tools (all take no required arguments):
  big_json    ~10k tokens of code-graph-like JSON. Facts: Symbol0 owner team-alpha-0001 (kept by
              AAES), Symbol137 owner team-kestrel-4471 (cut by AAES, only in the full original).
  big_text    ~10k tokens of Markdown. Fact in "## Section 27": rollout code ORCA-5512.
  small       a short text result (latency baseline).
  fail_flag   a large result with isError: true (PROBE-ERROR-9911).
  fail_rpc    a JSON-RPC error instead of a result (PROBE-RPC-ERROR-6620).
  image       one text block plus a 1x1 PNG.
  structured  content CONTENT-SIDE-3141 plus structuredContent STRUCT-SIDE-2718.
  huge        ~40k tokens of text, above Claude Code's default MCP output cap. Fact at the end:
              TAIL-FACT-8080.

Run: python probe_server.py   (Claude Code starts it from an --mcp-config file.)
"""

import json
import sys

PNG_1X1 = (
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg=="
)


def big_json(items=150):
    results = []
    for i in range(items):
        owner = {0: "team-alpha-0001", 137: "team-kestrel-4471"}.get(i, f"team-{i % 11:02d}")
        results.append(
            {
                "name": f"Symbol{i}",
                "kind": "function",
                "owner": owner,
                "file": f"src/module{i % 7}/file{i}.rs",
                "range": {"start": i * 10 + 1, "end": i * 10 + 9},
                "source": f"fn symbol_{i}(input: &Input) -> Output {{ "
                + "let value = compute(input); " * 3
                + "}",
                "callers": [f"caller_{i}_{c}" for c in range(3)],
            }
        )
    return json.dumps({"query": "compute", "total": items, "results": results}, indent=2)


def big_text(sections=30):
    out = ["# Probe report", ""]
    for s in range(sections):
        out.append(f"## Section {s}")
        for line in range(20):
            if s == 27 and line == 10:
                out.append("The rollout code for this section is ORCA-5512.")
            else:
                out.append(f"- item {line} of section {s}: synthetic explanatory text for the probe")
        out.append("")
    return "\n".join(out)


def huge():
    lines = [f"line {i}: " + "filler text for the oversized probe result " * 3 for i in range(1100)]
    lines.append("The last line holds TAIL-FACT-8080.")
    return "\n".join(lines)


def text(t):
    return [{"type": "text", "text": t}]


TOOLS = {
    "big_json": ("Large JSON answer (synthetic code graph).", lambda: {"content": text(big_json())}),
    "big_text": ("Large Markdown answer.", lambda: {"content": text(big_text())}),
    "small": ("Short answer.", lambda: {"content": text("small-ok-1234")}),
    "fail_flag": (
        "Fails with isError: true.",
        lambda: {
            "content": text("PROBE-ERROR-9911: the probe failed on purpose.\n" + big_text()),
            "isError": True,
        },
    ),
    "fail_rpc": ("Fails with a JSON-RPC error.", None),
    "image": (
        "Text plus an image.",
        lambda: {
            "content": text("IMAGE-TEXT-5150 " + big_text())
            + [{"type": "image", "data": PNG_1X1, "mimeType": "image/png"}]
        },
    ),
    "structured": (
        "Text content plus structured content.",
        lambda: {
            "content": text("CONTENT-SIDE-3141 " + big_text()),
            "structuredContent": {"marker": "STRUCT-SIDE-2718", "rows": big_json(60)},
        },
    ),
    "huge": ("Oversized text answer.", lambda: {"content": text(huge())}),
}


def tool_list():
    tools = []
    for name, (desc, _) in TOOLS.items():
        t = {"name": name, "description": desc, "inputSchema": {"type": "object", "properties": {}}}
        if name == "structured":
            t["outputSchema"] = {
                "type": "object",
                "properties": {"marker": {"type": "string"}, "rows": {"type": "string"}},
                "required": ["marker"],
            }
        tools.append(t)
    return tools


def handle(msg):
    """The response to one JSON-RPC message, or None for a notification."""
    method, mid = msg.get("method"), msg.get("id")
    if mid is None:
        return None
    if method == "initialize":
        version = msg.get("params", {}).get("protocolVersion", "2025-06-18")
        return {
            "jsonrpc": "2.0",
            "id": mid,
            "result": {
                "protocolVersion": version,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "aaes-mcp-probe", "version": "0.0.0"},
            },
        }
    if method == "tools/list":
        return {"jsonrpc": "2.0", "id": mid, "result": {"tools": tool_list()}}
    if method == "tools/call":
        name = msg.get("params", {}).get("name")
        if name == "fail_rpc":
            return {
                "jsonrpc": "2.0",
                "id": mid,
                "error": {"code": -32000, "message": "PROBE-RPC-ERROR-6620: failed on purpose"},
            }
        if name in TOOLS:
            return {"jsonrpc": "2.0", "id": mid, "result": TOOLS[name][1]()}
        return {"jsonrpc": "2.0", "id": mid, "error": {"code": -32602, "message": f"unknown tool {name}"}}
    if method == "ping":
        return {"jsonrpc": "2.0", "id": mid, "result": {}}
    return {"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": f"no method {method}"}}


def main():
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            msg = json.loads(line)
        except ValueError:
            continue
        resp = handle(msg)
        if resp is not None:
            sys.stdout.write(json.dumps(resp) + "\n")
            sys.stdout.flush()


if __name__ == "__main__":
    main()
