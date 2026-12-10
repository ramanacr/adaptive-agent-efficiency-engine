"""Tests for tool_mix.py on a synthetic pilot work folder.

    python -m unittest discover -s bench/pilot -p "test_*.py"
"""
from __future__ import annotations

import io
import json
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import tool_mix  # noqa: E402


def call(cid, name, **inp):
    return {"type": "assistant", "message": {"role": "assistant", "content": [
        {"type": "tool_use", "id": cid, "name": name, "input": inp}]}}


def result(cid, size, as_blocks=False):
    text = "x" * size
    content = [{"type": "text", "text": text}] if as_blocks else text
    return {"type": "user", "message": {"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": cid, "content": content}]}}


def write_jsonl(path: Path, lines) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text("".join(json.dumps(l) + "\n" for l in lines), encoding="utf-8")


class ClassifyTest(unittest.TestCase):
    def test_kinds(self):
        c = tool_mix.classify_bash
        self.assertEqual(c("cargo test --workspace"), "test_build")
        self.assertEqual(c("cd app && npx jest src | tail -20"), "test_build")
        self.assertEqual(c("python -m unittest discover"), "test_build")
        self.assertEqual(c("go test ./..."), "test_build")
        self.assertEqual(c("sed -n '1,80p' src/lib.rs"), "file_read")
        self.assertEqual(c("cd src && cat main.py"), "file_read")
        self.assertEqual(c("grep -rn foo src | head -5"), "search")
        self.assertEqual(c("find . -name '*.py'"), "search")
        self.assertEqual(c("git status"), "other")

    def test_test_build_only_at_command_position(self):
        c = tool_mix.classify_bash
        # Arguments and paths are not commands.
        self.assertEqual(c("ls ~/.cargo/bin"), "other")
        self.assertEqual(c("grep -rn make Makefile.am"), "search")
        self.assertEqual(c("cat ~/.cargo/config.toml"), "file_read")
        self.assertEqual(c("echo cargo"), "other")
        # Commands after a separator, a subshell, a shell -c string or a prefix still count.
        self.assertEqual(c("cd app && make -j4"), "test_build")
        self.assertEqual(c("(cd crates/x; cargo build)"), "test_build")
        self.assertEqual(c('bash -c "npm test"'), "test_build")
        self.assertEqual(c("RUST_LOG=debug cargo test"), "test_build")
        self.assertEqual(c("timeout 600 dotnet test"), "test_build")
        self.assertEqual(c("git stash\ncargo test"), "test_build")

    def test_heredoc_bodies_are_not_commands(self):
        c = tool_mix.classify_bash
        edit = "python - <<'E'\ns = open(p).read()\nmake = 1\ncat = 2\nE\n"
        self.assertEqual(c(edit + "git diff --stat"), "other")
        self.assertEqual(c(edit + "cargo test --test builder 2>&1 | tail -8"), "test_build")
        self.assertEqual(c("cat <<-EOF > notes.txt\n\tcargo test\n\tEOF"), "file_read")
        # An unterminated heredoc runs to the end; a here-string is not a heredoc.
        self.assertEqual(c("python - <<EOF\ncargo build"), "other")
        self.assertEqual(c('grep -c x <<< "a"\ncargo test'), "test_build")

    def test_filtered(self):
        f = tool_mix.is_filtered
        self.assertTrue(f("cargo test 2>&1 | tail -30"))
        self.assertTrue(f("pytest -q"))
        self.assertTrue(f("npx mocha --reporter dot"))
        self.assertTrue(f("dotnet build > build.log 2>&1"))
        self.assertTrue(f("npm install --silent"))
        self.assertTrue(f("make &> out.txt"))
        self.assertFalse(f("cargo test 2>&1"))
        self.assertFalse(f("pytest tests/ 2>/dev/null"))
        self.assertFalse(f("cargo build || echo failed"))

    def test_filtered_ignores_quoted_text_and_heredocs(self):
        f = tool_mix.is_filtered
        self.assertFalse(f('python -m pytest -k "a > b"'))
        self.assertFalse(f("cargo test -- 'x|tail'"))
        self.assertFalse(f('npx jest -t "--quiet mode"'))
        self.assertFalse(f("python - <<'EOF'\nimport unittest\nprint(1 > 0)\nEOF"))
        # Real shell syntax next to quotes or on the heredoc line still counts.
        self.assertTrue(f('pytest -k "a > b" | tail -5'))
        self.assertTrue(f("python -m unittest <<EOF > out.txt\nx\nEOF"))

    def test_filtered_after_heredoc_terminator(self):
        # Edit a file with a heredoc script, then run the tests in the same Bash call.
        f = tool_mix.is_filtered
        edit = "python - <<'E'\ns = open(p).read().replace(a, b)\nprint(1 > 0)\nE\n"
        self.assertTrue(f(edit + "cargo test --test builder help:: 2>&1 | tail -8"))
        self.assertFalse(f(edit + "cargo test --test builder help:: 2>&1"))
        self.assertTrue(f('cat <<"EOF" > a.txt\nx\nEOF\nnpm test --silent'))


class CollectTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.work = Path(self.tmp.name)
        rows = [
            {"task": "alpha-1", "arm": "C", "rep": 1},
            {"task": "beta-7", "arm": "Cshadow", "rep": 1, "run_dir": "beta-7/custom-dir"},
        ]
        write_jsonl(self.work / "results" / "runs-s1.jsonl", rows)

        # Run 1 (alpha, arm C): main thread plus one sub-agent transcript.
        r1 = self.work / "runs" / "alpha-1" / "C-r1" / "transcripts"
        write_jsonl(r1 / "main.jsonl", [
            call("a1", "Read", file_path="big.py"), result("a1", 12_000),
            call("a2", "Read", file_path="lib.py", offset=1, limit=100), result("a2", 3_000),
            call("a3", "Bash", command="cargo test 2>&1 | tail -40"), result("a3", 900),
            call("a4", "Bash", command="cargo test"), result("a4", 6_000, as_blocks=True),
            "not json is skipped",
        ])
        (r1 / "main.jsonl").write_text((r1 / "main.jsonl").read_text() + "{broken\n")
        write_jsonl(r1 / "subagents" / "agent-1.jsonl", [
            call("a5", "Grep", pattern="foo"), result("a5", 100),
            call("a6", "Bash", command="npm run dev", run_in_background=True), result("a6", 50),
            call("a7", "Edit", file_path="lib.py"),  # no result recorded
        ])

        # Run 2 (beta, arm Cshadow) under an explicit run_dir.
        r2 = self.work / "runs" / "beta-7" / "custom-dir" / "transcripts"
        write_jsonl(r2 / "main.jsonl", [
            call("b1", "Read", file_path="a.py"), result("b1", 5_000),
            call("b2", "Bash", command="pytest -q"), result("b2", 200),
            call("b3", "Bash", command="sed -n '1,50p' a.py"), result("b3", 1_000),
            call("b4", "mcp__x__y"), result("b4", 10),
        ])

    def tearDown(self):
        self.tmp.cleanup()

    def test_counts_sizes_reads_and_filtering(self):
        stats = tool_mix.collect(self.work, "s1")
        self.assertEqual(set(stats), {("alpha", "C"), ("beta", "Cshadow"),
                                      ("(all)", "C"), ("(all)", "Cshadow")})

        a = stats[("alpha", "C")]
        self.assertEqual(a.runs, 1)
        self.assertEqual(dict(a.calls), {"Read": 2, "Bash": 3, "Grep": 1, "Edit": 1})
        self.assertEqual(a.results, 6)
        self.assertEqual(a.result_bytes, 12_000 + 3_000 + 900 + 6_000 + 100 + 50)
        self.assertEqual(a.largest, 12_000)
        self.assertEqual(a.over_mid, 2)   # 12,000 and 6,000
        self.assertEqual(a.over_big, 1)   # 12,000
        self.assertEqual((a.read_ranged, a.read_whole, a.read_whole_bytes), (1, 1, 12_000))
        self.assertEqual(a.bash_kind["test_build"], 2)
        self.assertEqual(a.bash_kind["other"], 1)
        self.assertEqual(a.tb_filtered, 1)
        self.assertEqual(a.tb_filtered_bytes, 900)
        self.assertEqual(a.tb_unfiltered_bytes, 6_000)
        self.assertEqual(a.background, 1)

        b = stats[("beta", "Cshadow")]
        self.assertEqual(b.calls["mcp__x__y"], 1)
        self.assertEqual((b.over_mid, b.over_big), (1, 0))
        self.assertEqual((b.read_ranged, b.read_whole), (0, 1))
        self.assertEqual(b.bash_kind["file_read"], 1)
        self.assertEqual((b.bash_kind["test_build"], b.tb_filtered), (1, 1))

        self.assertEqual(stats[("(all)", "C")].result_bytes, a.result_bytes)

    def test_task_filter(self):
        stats = tool_mix.collect(self.work, "s1", task="beta")
        self.assertEqual(set(stats), {("beta", "Cshadow")})

    def test_cli_writes_markdown(self):
        md = self.work / "out.md"
        buf = io.StringIO()
        with redirect_stdout(buf):
            rc = tool_mix.main(["--work", str(self.work), "--tag", "s1", "--md", str(md)])
        self.assertEqual(rc, 0)
        text = md.read_text(encoding="utf-8")
        self.assertEqual(buf.getvalue(), text)
        for heading in ("## Tool mix", "## Result sizes", "## Read calls", "## Bash calls",
                        "## Test/build output filtering"):
            self.assertIn(heading, text)
        self.assertIn("| alpha | C | 2 | 1 | 50% | 900 | 6,000 |", text)
        self.assertIn("Other tools: mcp__x__y 1", text)

    def test_no_matching_runs(self):
        with redirect_stdout(io.StringIO()):
            rc = tool_mix.main(["--work", str(self.work), "--tag", "s1", "--task", "zzz"])
        self.assertEqual(rc, 2)


if __name__ == "__main__":
    unittest.main()
