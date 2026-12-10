#!/usr/bin/env python3
"""Tool-mix report for one pilot series: how did the agent use its tools?

The coverage gate (`coverage_check.py`) can fail for two different reasons: AAES declined
output it could have shaped, or the agent never produced large output in the first place.
Newer models limit their own output (ranged reads, test and build output piped through
`tail` or `grep`), which leaves AAES little to shape. This script reads the copied Claude
Code transcripts and reports the second case directly:

1. tool mix: calls per tool;
2. result sizes: total bytes, largest result, results over 4,800 and 10,240 bytes;
3. Read behaviour: ranged (`offset`/`limit`) versus whole-file reads;
4. Bash: test/build, file read, search or other, and for test/build calls the share the
   agent filtered itself (pipe into `tail`/`head`/`grep`, redirect to a file, quiet flag);
5. background Bash calls (`run_in_background`).

Rows are grouped by corpus (task id up to the first `-`) and arm.

    python bench/pilot/tool_mix.py --work C:/Claude_Builds/pilot --tag <series> [--task <text>] [--md out.md]
"""
from __future__ import annotations

import argparse
import collections
import json
import re
import sys
from dataclasses import dataclass, field
from pathlib import Path

# Size buckets. 4,800 bytes is roughly where shaping starts to pay; 10,240 bytes is the
# size above which a single result dominates a turn.
MID_BYTES = 4_800
BIG_BYTES = 10_240

MAIN_TOOLS = ("Read", "Bash", "Grep", "Glob", "Edit", "Write")
ALL = "(all)"

# A segment starts the command or follows `&&`, `||`, `;`, a newline, an opening `(` or
# `bash -c "`, optionally after `VAR=value` assignments and `time`, `timeout N` or `env`.
# A command after a single `|` is a filter on someone else's output, not a command of its
# own; a word elsewhere is an argument or a path (`grep make`, `~/.cargo/bin`).
_SEG = (r"(?:^|&&|\|\||;|\n|\(|\b(?:ba)?sh\s+-c\s+[\"'])\s*"
        r"(?:\w+=\S*\s+|(?:time|env|timeout\s+\S+)\s+)*")
TEST_BUILD = re.compile(
    _SEG + r"(?:cargo|dotnet|pytest|make|go\s+test|npm\s+(?:test|install|i|ci|run\s+test)"
    r"|npx\s+(?:mocha|jest)|python3?\s+-m\s+(?:pytest|unittest))\b"
)
FILE_READ = re.compile(_SEG + r"(?:cat|head|tail|sed\s+-n)\b")
SEARCH = re.compile(r"(?:^|&&|\|\||;|\n|\(|\|)\s*(?:grep|egrep|rg|find)\b")

PIPE_FILTER = re.compile(r"(?<!\|)\|(?!\|)\s*(?:tail|head|grep|egrep|rg)\b")
QUIET = re.compile(r"(?:^|\s)(?:-q+|--quiet|--silent|--reporter[\s=]+dot)(?=\s|$)")
FD_DUP = re.compile(r"\d*>&\d+")
# Redirect of stdout (or of both streams, `&>`) to a file. `2>file` keeps stdout flowing.
STDOUT_REDIRECT = re.compile(r"(?:^|[^\d>&])(?:1|&)?>>?\s*[^\s&>|]")
QUOTED = re.compile(r"\"(?:[^\"\\]|\\.)*\"|'[^']*'")
# A heredoc body: from the line after `<<WORD` (quoted or not, `<<-` too, not a `<<<`
# here-string) up to and including the terminator line. Commands after the terminator are
# kept. An unterminated heredoc runs to the end of the command.
HEREDOC_BODY = re.compile(
    r"((?<!<)<<-?[ \t]*(['\"]?)(\w+)\2[^\n]*)\n.*?(?:\n[ \t]*\3[ \t]*(?=\n|$)|\Z)", re.S
)


def strip_heredocs(cmd: str) -> str:
    """The command without heredoc bodies: a script fed to `python - <<'EOF'` is data,
    not shell, whatever its lines start with."""
    return HEREDOC_BODY.sub(r"\1", cmd)


def shell_syntax(cmd: str) -> str:
    """The command with heredoc bodies dropped and quoted strings emptied, so a `>` or `|`
    inside `python -c "..."` or a heredoc is not read as shell syntax."""
    return QUOTED.sub("''", strip_heredocs(cmd))


def classify_bash(cmd: str) -> str:
    """Return `test_build`, `file_read`, `search` or `other` for one Bash command.

    Heredoc bodies are dropped first. Quoted text is kept: `bash -c "npm test"` runs a test.
    """
    cmd = strip_heredocs(cmd)
    if TEST_BUILD.search(cmd):
        return "test_build"
    if FILE_READ.search(cmd):
        return "file_read"
    if SEARCH.search(cmd):
        return "search"
    return "other"


def is_filtered(cmd: str) -> bool:
    """True when the command limits its own output: a pipe into a filter, a stdout
    redirect to a file, or a quiet flag."""
    cmd = shell_syntax(cmd)
    if PIPE_FILTER.search(cmd) or QUIET.search(cmd):
        return True
    return bool(STDOUT_REDIRECT.search(FD_DUP.sub(" ", cmd)))


def result_text(content) -> str:
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        return "".join(b.get("text", "") for b in content
                       if isinstance(b, dict) and b.get("type") == "text")
    return ""


@dataclass
class Stats:
    runs: int = 0
    calls: collections.Counter = field(default_factory=collections.Counter)
    results: int = 0
    result_bytes: int = 0
    largest: int = 0
    over_mid: int = 0
    over_big: int = 0
    read_ranged: int = 0
    read_whole: int = 0
    read_whole_bytes: int = 0
    bash_kind: collections.Counter = field(default_factory=collections.Counter)
    tb_filtered: int = 0
    tb_filtered_bytes: int = 0
    tb_unfiltered_bytes: int = 0
    background: int = 0

    def add_call(self, name: str, inp: dict, size: int | None) -> None:
        self.calls[name] += 1
        if size is not None:
            self.results += 1
            self.result_bytes += size
            self.largest = max(self.largest, size)
            self.over_mid += size > MID_BYTES
            self.over_big += size > BIG_BYTES
        n = size or 0
        if name == "Read":
            if inp.get("offset") is not None or inp.get("limit") is not None:
                self.read_ranged += 1
            else:
                self.read_whole += 1
                self.read_whole_bytes += n
        elif name == "Bash":
            cmd = str(inp.get("command", ""))
            kind = classify_bash(cmd)
            self.bash_kind[kind] += 1
            if inp.get("run_in_background") is True:
                self.background += 1
            if kind == "test_build":
                if is_filtered(cmd):
                    self.tb_filtered += 1
                    self.tb_filtered_bytes += n
                else:
                    self.tb_unfiltered_bytes += n

    def merge(self, o: Stats) -> None:
        for k, v in vars(o).items():
            if k == "largest":
                self.largest = max(self.largest, v)
            elif isinstance(v, collections.Counter):
                getattr(self, k).update(v)
            else:
                setattr(self, k, getattr(self, k) + v)


def run_calls(run: Path):
    """Yield (name, input, result_bytes or None) for every tool call in a run's transcripts
    (main thread and sub-agents). Calls are paired with results by id."""
    calls: dict[str, tuple[str, dict]] = {}
    sizes: dict[str, int] = {}
    for f in sorted((run / "transcripts").rglob("*.jsonl")):
        with open(f, encoding="utf-8", errors="replace") as fh:
            for line in fh:
                try:
                    v = json.loads(line)
                except json.JSONDecodeError:
                    continue
                if not isinstance(v, dict):
                    continue
                content = (v.get("message") or {}).get("content")
                if not isinstance(content, list):
                    continue
                for c in content:
                    if not isinstance(c, dict):
                        continue
                    if c.get("type") == "tool_use" and c.get("id"):
                        calls.setdefault(c["id"], (str(c.get("name", "?")), c.get("input") or {}))
                    elif c.get("type") == "tool_result" and c.get("tool_use_id"):
                        sizes.setdefault(c["tool_use_id"],
                                         len(result_text(c.get("content")).encode("utf-8")))
    for cid, (name, inp) in calls.items():
        yield name, inp, sizes.get(cid)


def corpus_of(task: str) -> str:
    return task.split("-", 1)[0]


def collect(work: Path, tag: str = "", task: str | None = None) -> dict[tuple[str, str], Stats]:
    """Stats keyed by (corpus, arm), plus an `(all)` corpus per arm when there are several."""
    name = f"runs-{tag}.jsonl" if tag else "runs.jsonl"
    path = work / "results" / name
    rows = [json.loads(l) for l in path.read_text(encoding="utf-8", errors="replace").splitlines()
            if l.strip()]
    if task:
        rows = [r for r in rows if task in r["task"]]
    out: dict[tuple[str, str], Stats] = collections.defaultdict(Stats)
    for r in rows:
        rel = r.get("run_dir") or f"{r['task']}/{r['arm']}-r{r['rep']}"
        run = work / "runs" / rel
        if not (run / "transcripts").is_dir():
            print(f"warning: no transcripts in {run}", file=sys.stderr)
            continue
        s = out[(corpus_of(r["task"]), r["arm"])]
        s.runs += 1
        for name, inp, size in run_calls(run):
            s.add_call(name, inp, size)
    corpora = {c for c, _ in out}
    if len(corpora) > 1:
        for (c, arm), s in list(out.items()):
            out[(ALL, arm)].merge(s)
    return dict(out)


def _pct(n: int, d: int) -> str:
    return f"{n / d:.0%}" if d else "n/a"


def _order(stats: dict[tuple[str, str], Stats]):
    return sorted(stats.items(), key=lambda kv: (kv[0][0] == ALL, kv[0][0], kv[0][1]))


def render(stats: dict[tuple[str, str], Stats], title: str) -> str:
    out: list[str] = []
    p = out.append
    rows = _order(stats)
    p(f"# {title}\n")

    p("## Tool mix (calls per tool)\n")
    p("| Corpus | Arm | Runs | Calls | " + " | ".join(MAIN_TOOLS) + " | Other |")
    p("|---|---|---:|---:|" + "---:|" * (len(MAIN_TOOLS) + 1))
    others: collections.Counter = collections.Counter()
    for (c, arm), s in rows:
        other = sum(v for k, v in s.calls.items() if k not in MAIN_TOOLS)
        if c != ALL:
            others.update({k: v for k, v in s.calls.items() if k not in MAIN_TOOLS})
        p(f"| {c} | {arm} | {s.runs} | {sum(s.calls.values())} | "
          + " | ".join(str(s.calls[t]) for t in MAIN_TOOLS) + f" | {other} |")
    if others:
        p("\nOther tools: " + ", ".join(f"{k} {v}" for k, v in others.most_common()))

    p("\n## Result sizes\n")
    p(f"| Corpus | Arm | Results | Total bytes | Mean | Largest | > {MID_BYTES:,} | > {BIG_BYTES:,} |")
    p("|---|---|---:|---:|---:|---:|---:|---:|")
    for (c, arm), s in rows:
        mean = f"{s.result_bytes / s.results:,.0f}" if s.results else "n/a"
        p(f"| {c} | {arm} | {s.results} | {s.result_bytes:,} | {mean} | {s.largest:,} | "
          f"{s.over_mid} | {s.over_big} |")

    p("\n## Read calls\n")
    p("| Corpus | Arm | Reads | Ranged | Whole-file | Ranged share | Whole-file bytes |")
    p("|---|---|---:|---:|---:|---:|---:|")
    for (c, arm), s in rows:
        n = s.read_ranged + s.read_whole
        p(f"| {c} | {arm} | {n} | {s.read_ranged} | {s.read_whole} | {_pct(s.read_ranged, n)} | "
          f"{s.read_whole_bytes:,} |")

    p("\n## Bash calls\n")
    p("| Corpus | Arm | Bash | Test/build | File read | Search | Other | Background |")
    p("|---|---|---:|---:|---:|---:|---:|---:|")
    for (c, arm), s in rows:
        k = s.bash_kind
        p(f"| {c} | {arm} | {sum(k.values())} | {k['test_build']} | {k['file_read']} | "
          f"{k['search']} | {k['other']} | {s.background} |")

    p("\n## Test/build output filtering\n")
    p("Filtered: piped into `tail`/`head`/`grep`, stdout redirected to a file, or a quiet flag "
      "(`-q`, `--quiet`, `--silent`, `--reporter dot`).\n")
    p("| Corpus | Arm | Test/build | Filtered | Filtered share | Filtered bytes | Unfiltered bytes |")
    p("|---|---|---:|---:|---:|---:|---:|")
    for (c, arm), s in rows:
        n = s.bash_kind["test_build"]
        p(f"| {c} | {arm} | {n} | {s.tb_filtered} | {_pct(s.tb_filtered, n)} | "
          f"{s.tb_filtered_bytes:,} | {s.tb_unfiltered_bytes:,} |")
    return "\n".join(out) + "\n"


def main(argv: list[str] | None = None) -> int:
    if hasattr(sys.stdout, "reconfigure"):  # absent when stdout is redirected in tests
        sys.stdout.reconfigure(encoding="utf-8", errors="replace")
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--work", type=Path, required=True, help="pilot work folder")
    ap.add_argument("--tag", default="", help="read the series run with this --tag")
    ap.add_argument("--task", help="only tasks whose id contains this text")
    ap.add_argument("--md", type=Path, help="also write the report to this file")
    a = ap.parse_args(argv)

    stats = collect(a.work, a.tag, a.task)
    if not stats:
        print("no runs with transcripts match", file=sys.stderr)
        return 2
    title = f"Tool mix: series {a.tag or '(untagged)'}" + (f", tasks matching {a.task!r}" if a.task else "")
    report = render(stats, title)
    print(report, end="")
    if a.md:
        a.md.write_text(report, encoding="utf-8")
    return 0


if __name__ == "__main__":
    sys.exit(main())
