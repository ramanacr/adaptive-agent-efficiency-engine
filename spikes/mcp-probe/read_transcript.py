#!/usr/bin/env python3
"""M3 spike: report what reached the model for each MCP call in a Claude Code transcript.

**Not product code.** See docs/spikes/M3-mcp-live-checks.md. Standard library only.

Usage:
  python -I read_transcript.py <session.jsonl> [--json]

Reads the session transcript and its sub-agent transcripts (the `<session>/` folder next to it,
any depth). For every `mcp__*` tool call it prints:
  - where it ran (main or the sub-agent file), the tool, the tool_use -> tool_result time (L8);
    the call and its result are paired across all files of the session, and calls with no
    result are listed separately;
  - the markers found in the tool_result the model saw, its size and first characters (L1, L4,
    L5, L7);
  - the markers found in the transcript's `toolUseResult` record (L9);
and then the `aaes show` shell calls (L6) and the markers in the assistant's text answers.
Markers are the fixed strings of probe_server.py and hook-probe; no other content is printed
except the first 100 characters of each tool result.
"""

import json
import os
import re
import sys
from datetime import datetime

# `aaes show`, also by path and quoted: `aaes.exe show`, `"C:/x/aaes.exe" show`, `'/x/aaes' show`.
SHOW_RE = re.compile(r"\baaes(?:\.exe)?[\"']?\s+show\b")

MARKERS = [
    "AAES-MCP-MCP-7731",
    "AAES-MCP-TOOL-7731",
    "AAES-MCP-BOTH-7731",
    "[aaes]",
    "aaes show h_",
    "team-alpha-0001",
    "team-kestrel-4471",
    "ORCA-5512",
    "PROBE-ERROR-9911",
    "PROBE-RPC-ERROR-6620",
    "IMAGE-TEXT-5150",
    "CONTENT-SIDE-3141",
    "STRUCT-SIDE-2718",
    "TAIL-FACT-8080",
    "small-ok-1234",
]


def markers_in(text):
    return [m for m in MARKERS if m in text]


def as_text(v):
    """The text of a tool_result content value (string, block list or other JSON)."""
    if isinstance(v, str):
        return v
    if isinstance(v, list):
        parts = []
        for b in v:
            if isinstance(b, dict) and b.get("type") == "text":
                parts.append(b.get("text", ""))
            else:
                parts.append(json.dumps(b))
        return "\n".join(parts)
    return json.dumps(v)


def ts(rec):
    t = rec.get("timestamp")
    if not t:
        return None
    try:
        return datetime.fromisoformat(t.replace("Z", "+00:00"))
    except ValueError:
        return None


def transcript_files(path):
    files = [path]
    folder = os.path.splitext(path)[0]
    if os.path.isdir(folder):
        for root, _, names in os.walk(folder):
            files.extend(os.path.join(root, n) for n in sorted(names) if n.endswith(".jsonl"))
    return files


def read(path):
    # Load every file first: a tool_use and its tool_result can sit in different files (a
    # sub-agent's call in its own file, its result in the main one), so pairing is session-wide.
    records = []
    for f in transcript_files(path):
        where = "main" if f == path else os.path.relpath(f, os.path.dirname(path))
        with open(f, encoding="utf-8") as fh:
            for line in fh:
                try:
                    rec = json.loads(line)
                except ValueError:
                    continue
                place = "sidechain" if rec.get("isSidechain") and where == "main" else where
                records.append((place, rec))

    def blocks(rec):
        content = (rec.get("message") or {}).get("content")
        return [b for b in content if isinstance(b, dict)] if isinstance(content, list) else []

    uses, shows, answers = {}, [], []
    for place, rec in records:
        for block in blocks(rec):
            kind = block.get("type")
            if kind == "tool_use":
                name = block.get("name", "")
                if name.startswith("mcp__"):
                    uses[block.get("id")] = (name, ts(rec), place)
                cmd = (block.get("input") or {}).get("command", "")
                if SHOW_RE.search(cmd):
                    shows.append({"where": place, "command": cmd[:120]})
            elif kind == "text" and rec.get("type") == "assistant":
                found = markers_in(block.get("text", ""))
                if found:
                    answers.append({"where": place, "markers": found})

    calls, paired = [], set()
    for place, rec in records:
        for block in blocks(rec):
            tid = block.get("tool_use_id")
            if block.get("type") != "tool_result" or tid not in uses or tid in paired:
                continue
            paired.add(tid)
            name, t0, where = uses[tid]
            seen = as_text(block.get("content"))
            t1 = ts(rec)
            record = rec.get("toolUseResult")
            calls.append(
                {
                    "where": where,
                    "result_in": place,
                    "tool": name,
                    "latency_ms": round((t1 - t0).total_seconds() * 1000) if t0 and t1 else None,
                    "is_error": bool(block.get("is_error")),
                    "seen_chars": len(seen),
                    "seen_markers": markers_in(seen),
                    "seen_start": seen[:100].replace("\n", " "),
                    "record_type": type(record).__name__ if record is not None else None,
                    "record_markers": markers_in(as_text(record)) if record is not None else [],
                }
            )
    unpaired = [
        {"where": where, "tool": name, "tool_use_id": tid}
        for tid, (name, _, where) in uses.items()
        if tid not in paired
    ]
    return {"calls": calls, "unpaired": unpaired, "aaes_show": shows, "answers": answers}


def main(argv):
    if not argv or argv[0] in ("-h", "--help"):
        print(__doc__)
        return 2
    out = read(argv[0])
    if "--json" in argv:
        print(json.dumps(out, indent=2))
        return 0
    print(f"MCP calls: {len(out['calls'])}")
    for c in out["calls"]:
        print(
            f"- [{c['where']}] {c['tool']}  {c['latency_ms']} ms  error={c['is_error']}  "
            f"seen={c['seen_chars']} chars {c['seen_markers']}  record={c['record_type']} {c['record_markers']}"
        )
        print(f"    starts: {c['seen_start']}")
    if out["unpaired"]:
        print(f"MCP calls with no tool_result found: {len(out['unpaired'])}")
        for u in out["unpaired"]:
            print(f"- [{u['where']}] {u['tool']} {u['tool_use_id']}")
    print(f"aaes show calls: {len(out['aaes_show'])}")
    for s in out["aaes_show"]:
        print(f"- [{s['where']}] {s['command']}")
    print("markers in answers:")
    for a in out["answers"]:
        print(f"- [{a['where']}] {a['markers']}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
