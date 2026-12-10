"""Tests for the M3 spike helpers. Run: python -m unittest discover -s spikes/mcp-probe -v"""

import json
import os
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import probe_server  # noqa: E402
import read_transcript  # noqa: E402


class ProbeServerTest(unittest.TestCase):
    def call(self, name):
        return probe_server.handle(
            {"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name}}
        )

    def test_initialize_echoes_protocol_and_lists_tools(self):
        r = probe_server.handle(
            {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "X"}}
        )
        self.assertEqual(r["result"]["protocolVersion"], "X")
        self.assertIsNone(probe_server.handle({"jsonrpc": "2.0", "method": "notifications/initialized"}))
        names = [t["name"] for t in probe_server.handle({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})["result"]["tools"]]
        self.assertEqual(names, list(probe_server.TOOLS))

    def test_facts_and_sizes(self):
        j = self.call("big_json")["result"]["content"][0]["text"]
        data = json.loads(j)
        self.assertEqual(data["results"][0]["owner"], "team-alpha-0001")
        self.assertEqual(data["results"][137]["owner"], "team-kestrel-4471")
        self.assertLess(len(j), 25_000 * 4, "below Claude Code's default MCP cap")
        self.assertIn("ORCA-5512", self.call("big_text")["result"]["content"][0]["text"])
        self.assertTrue(self.call("huge")["result"]["content"][0]["text"].endswith("TAIL-FACT-8080."))
        self.assertGreater(len(self.call("huge")["result"]["content"][0]["text"]), 25_000 * 4)
        self.assertTrue(self.call("fail_flag")["result"]["isError"])
        self.assertIn("PROBE-RPC-ERROR-6620", self.call("fail_rpc")["error"]["message"])
        self.assertEqual(self.call("image")["result"]["content"][1]["type"], "image")
        self.assertEqual(self.call("structured")["result"]["structuredContent"]["marker"], "STRUCT-SIDE-2718")


class ReadTranscriptTest(unittest.TestCase):
    def test_reports_calls_markers_latency_and_subagents(self):
        d = tempfile.mkdtemp()
        main = os.path.join(d, "s1.jsonl")
        sub = os.path.join(d, "s1", "subagents")
        os.makedirs(sub)

        def use(tid, name, t, cmd=None):
            inp = {"command": cmd} if cmd else {}
            return {"type": "assistant", "timestamp": t, "message": {"content": [{"type": "tool_use", "id": tid, "name": name, "input": inp}]}}

        def result(tid, content, t, record):
            return {"type": "user", "timestamp": t, "toolUseResult": record, "message": {"content": [{"type": "tool_result", "tool_use_id": tid, "content": content}]}}

        with open(main, "w") as f:
            for r in [
                use("a", "mcp__probe__big_json", "2026-12-10T10:00:00.000Z"),
                result("a", [{"type": "text", "text": "AAES-MCP-MCP-7731 tool=x"}], "2026-12-10T10:00:00.250Z", [{"type": "text", "text": "team-alpha-0001"}]),
                use("b", "Bash", "2026-12-10T10:00:01Z", "aaes show h_abc --grep Symbol137"),
                use("b2", "PowerShell", "2026-12-10T10:00:01Z", '& "C:/Program Files/aaes/aaes.exe" show h_abc --lines 1-20'),
                use("b3", "Bash", "2026-12-10T10:00:01Z", "echo aaes-show-like; ls aaes"),
                {"type": "assistant", "message": {"content": [{"type": "text", "text": "Owner is team-kestrel-4471"}]}},
            ]:
                f.write(json.dumps(r) + "\n")
        with open(os.path.join(sub, "agent-1.jsonl"), "w") as f:
            f.write(json.dumps(use("c", "mcp__probe__big_text", "2026-12-10T10:00:02Z")) + "\n")
            f.write(json.dumps(result("c", "ORCA-5512 text", "2026-12-10T10:00:02.100Z", None)) + "\n")

        # A sub-agent call whose result was written to the main file, and one with no result.
        with open(os.path.join(sub, "agent-2.jsonl"), "w") as f:
            f.write(json.dumps(use("d", "mcp__probe__structured", "2026-12-10T10:00:03Z")) + "\n")
            f.write(json.dumps(use("e", "mcp__probe__small", "2026-12-10T10:00:04Z")) + "\n")
        with open(main, "a") as f:
            f.write(json.dumps(result("d", "STRUCT-SIDE-2718", "2026-12-10T10:00:03.500Z", None)) + "\n")

        out = read_transcript.read(main)
        self.assertEqual(len(out["calls"]), 3)
        d = [c for c in out["calls"] if c["tool"] == "mcp__probe__structured"][0]
        self.assertEqual((d["result_in"], d["latency_ms"], d["seen_markers"]), ("main", 500, ["STRUCT-SIDE-2718"]))
        self.assertTrue(d["where"].startswith("s1"))
        self.assertEqual([u["tool"] for u in out["unpaired"]], ["mcp__probe__small"])
        out["calls"] = [c for c in out["calls"] if c is not d]
        a, c = out["calls"]
        self.assertEqual((a["where"], a["latency_ms"], a["seen_markers"]), ("main", 250, ["AAES-MCP-MCP-7731"]))
        self.assertEqual(a["record_markers"], ["team-alpha-0001"], "transcript kept the original")
        self.assertTrue(c["where"].startswith("s1"))
        self.assertEqual(c["seen_markers"], ["ORCA-5512"])
        self.assertEqual(len(out["aaes_show"]), 2, "plain and quoted-path calls; not look-alikes")
        self.assertEqual(out["answers"][0]["markers"], ["team-kestrel-4471"])


if __name__ == "__main__":
    unittest.main()
