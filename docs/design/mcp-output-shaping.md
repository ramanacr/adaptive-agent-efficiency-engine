# MCP output shaping (M3 prototype)

Status: **prototype, off by default.** Decision record: ADR-026 (PROPOSED) in
`Implementation Docs/02_ARCHITECTURE_ADRS.md`. Roadmap item: M3, "MCP output shaping". Hook-surface
live checks L1–L6 A passed on Claude Code 2.1.330 (section 7); L6 B, L7 and L8 remain.

**Where it acts.** Claude Code caps MCP results at about 25k tokens (`MAX_MCP_OUTPUT_TOKENS`):
above that it saves the result to a file and gives the hook and the model a ~1.2 KB notice, and
the model reads the file with `Read` or `Grep`, which the existing shapers already cover. So MCP
shaping acts on results between `mcp_threshold_tokens` (3000) and the host cap.

## 1. Why MCP, and why now

The M2 study (`Implementation Docs/03_BENCHMARK_PLAN.md`, from "Larger-file corpus" to "Older and
smaller models, checked (2026-12-10)") found that current models limit their own shell and file
output: they pipe test and build output through `tail` or `grep`, and read chosen line ranges. So
Read/Grep/Bash shaping has little left to cut.

MCP results are different. The model cannot pipe, range or `tail` an MCP result: whatever the
server returns enters the context whole. A code-graph server, for example, can return around 10k
tokens per call. That makes MCP output the most promising source that remains, and the one where
the model has no way to help itself.

## 2. Scope

In scope: results of MCP tools that Claude Code calls (`mcp__<server>__<tool>`, plugin servers
`mcp__plugin_<plugin>_<server>__<tool>`), replaced through the existing `PostToolUse` hook.
Payloads seen on 2.1.330: an array of content blocks, or a string (a serialized
`structuredContent`, or the host's cap notice).

Not in scope: an MCP proxy (FUN-001, separate M3 item), an MCP recovery tool (recovery stays
`aaes show <handle>` through the shell), Codex (its hooks cannot replace output, ADR-002). A
`structuredContent` object inside a `CallToolResult` is left untouched; on 2.1.330 the hook never
sees that form, because a result with `structuredContent` arrives as the serialized
`structuredContent` string alone, which is shaped as JSON (L2, L7).

## 3. What gets shaped

A result is shaped only if **all** of these hold:

1. `mcp_shaping` covers the server (`true`, or a list that names it). Shadow mode (`"shadow":
   ["mcp"]`) computes and logs the shaped size for every server, but delivers the original.
2. The payload has a known shape: a string, an array of content blocks, or a `CallToolResult`
   object with a `content` array. Anything else passes through with a schema-drift warning.
3. It is not an error: `isError: true` passes through, however large. (On 2.1.330 errors fire only
   `PostToolUseFailure`, which AAES does not handle; the guard is defence.)
   It is not the host's cap notice (a string of at most 4 KB that starts `Error: result (` and
   contains "exceeds maximum allowed tokens" and "Output has been saved to"): that passes through
   as `host_truncated`.
4. Every content block is a text block. Any image, audio, resource or unknown block makes the
   whole result pass through, as does text with NUL bytes.
5. It is large: at least `mcp_threshold_tokens` (default 3000) estimated tokens.
6. Shaping saves at least `mcp_min_saving` (30%), measured on the whole `tool_response`, so
   fields copied unchanged such as `structuredContent` count. Otherwise it passes through as
   `no_gain`. Event byte counts, for shaped results and every pass-through reason, are
   whole-response sizes too.
7. The full original was stored under a new handle. If the store fails, nothing is cut.

A string `tool_response` that is itself a serialized result (a JSON array of MCP content blocks,
or a `CallToolResult` object) is unwrapped, shaped like the unwrapped result, and serialized back
into a string. An `isError` inside it still passes through. It counts as a serialized result only
if every element is a known content block and, for an object, `content` is a non-empty block
array and the object has no keys besides `content`, `isError`, `structuredContent` and `_meta`.
Anything else, such as a tool's JSON array whose items have their own `type` field, or a tool's
object that happens to have a `content` key, is treated as ordinary JSON. A wrapper whose numbers would not
write back exactly (see section 4) is not unwrapped either, since unwrapping re-serializes all
its fields: it is shaped as the string it is.

Multiple text blocks are joined with newlines and replaced by one block (the first block's other
fields, such as `annotations`, are kept). The container type is kept: a string stays a string,
an array an array, an object keeps all its other fields (`isError`, `_meta`, `structuredContent`).
Claude Code 2.1.330 does not enforce the container type for MCP output (L3: a bare string
replacing a block array was applied); keeping it is hygiene against a future check.

## 4. How it is shaped (loss-aware, never paraphrased)

The rules follow ADR-005, ADR-012, ADR-022 and ADR-023: nothing is summarised in prose; every cut
is stated with exact counts; the full original is one command away.

**JSON** (the joined text parses as one object or array):

- Arrays keep their first *N* items (`mcp_max_array_items`, 20), then a marker item
  `"[aaes] 130 more items, 150 in total"`.
- Objects keep their first *K* keys (50), then a key `"[aaes] omitted": "12 more keys, 62 in total"`
  (with `_` appended until it is unique, if the tool's own object already has that key).
- Strings keep their first *S* bytes (`mcp_max_string_bytes`, 600), cut on a UTF-8 boundary,
  then `"... [aaes] +1840 bytes"`.
- Containers deeper than *D* levels (8) become `"[aaes] array of 40 items"` or
  `"[aaes] object with 6 keys: a, b, c, d, e, ..."`: an outline of what is below.
- Numbers, booleans and null are never changed. serde_json would rewrite some numbers (`1.10` as
  `1.1`, `1e2` as `100.0`, an integer past 64 bits as a float), so a result whose numbers do not
  write back exactly gets the text treatment instead.
- A string that holds at least half of the result's bytes (Markdown or code wrapped in JSON,
  common for code-graph servers) is not cut to the string limit. It gets the text treatment
  below, in place: its first lines plus a heading outline, with line numbers counted within that
  string. Its item and key stay even when they are past the array or key limits.
- If the result is still above `mcp_target_tokens` (1500), the item, string and key limits are
  halved and the depth limit drops by one, down to fixed floors (3 items, 80 bytes, 8 keys,
  depth 3), and the pass is repeated, at most six times.
- The result is compact JSON (valid, so the model can still reason about its structure), behind a
  one-line header that gives the original size, the final limits, the marker convention and the
  handle.

**Text** (anything else, and JSON whose numbers would not write back exactly):

- The first lines verbatim, up to `mcp_text_head_bytes` (3600, about 1500 tokens). A single line
  longer than that shows its first bytes.
- Then an outline: the Markdown headings (`#` to `######`) of the omitted lines, with their line
  numbers in the full original, so `aaes show <handle> --lines a-b` can fetch a section.
- A header with the original size and line count and the handle.

Output is deterministic: the same input and config give the same bytes. Object key order is the
original order in the shipped binary (`serde_json/preserve_order` is enabled by `aaes-cli`).

**Recovery.** Every shaped result names `aaes show <handle>`. The handle stores the joined result
text verbatim (encrypted at rest, session-scoped, SEC-012/014), so `--lines`, `--grep`, `--head`
and `--tail` work as for search results. A minified one-line JSON result is one line in the store;
`--grep` then returns that line whole. A `--json <pointer>` view is a possible follow-up.

## 5. What is never shaped

- Errors (`isError: true`).
- Small results (below the threshold) and results where shaping saves less than 30%.
- Non-text content (images, audio, embedded resources), unknown blocks, NUL bytes.
- Unknown payload shapes (logged as a schema-drift warning, like the other tools).
- Servers not covered by `mcp_shaping`, and every MCP call while the option is off.

## 6. Fit with the hook contract

- **Routing.** `aaes init` adds `mcp__.*` to the PostToolUse matcher only when `config.json`
  turns MCP shaping on (globally or in a repo override) or puts `mcp` in shadow mode. Otherwise
  the matcher is unchanged and MCP calls pay no hook cost. After changing the option, run
  `aaes init` again. With `.*` the matcher is a regex, so it is anchored,
  `^(Read|Grep|Bash|PowerShell|mcp__.*)$`: unanchored, it could also catch tools such as
  `BashOutput`.
- **Off means unchanged.** With the option off, the hook returns `{}` for MCP tools and records
  nothing, exactly as before. Read/Grep/Bash/PowerShell handling does not change in any mode.
- **Output key.** The hook returns the replacement in `updatedMCPToolOutput`, the field Claude
  Code documents for MCP tools. On 2.1.330 `updatedToolOutput` also works for MCP tools (L1);
  AAES uses only the MCP-specific key.
- **Events.** Kind `mcp`; reasons `json` / `text` (shaped), `error`, `non_text`, `unknown_shape`,
  `empty`, `small`, `no_gain`, `host_truncated`, `store_failed`. The detail holds structural
  counts only (items, keys, bytes and lines omitted, passes). No result content, query or argument is logged; the
  tool name is. `aaes report` shows MCP as its own family.
- **Session guidance** gains one sentence about shortened MCP results when the option is on.
- **Fail open.** Every failure returns `{}` (the panic guard in `hook::handle_safe` included).

Configuration (`config.json`; every key is also accepted in a repo override):

| Key | Default | Meaning |
|---|---|---|
| `mcp_shaping` | `false` | `true`, `false`, or a list of server names (`["codegraph"]`) |
| `shadow` | `[]` | add `"mcp"` for shadow mode |
| `mcp_threshold_tokens` | 3000 | shape results at or above this size |
| `mcp_target_tokens` | 1500 | tighten JSON limits until under this size |
| `mcp_max_array_items` | 20 | first-pass array items |
| `mcp_max_string_bytes` | 600 | first-pass string bytes |
| `mcp_max_object_keys` | 50 | first-pass object keys |
| `mcp_max_depth` | 8 | first-pass nesting levels |
| `mcp_min_saving` | 0.3 | minimum saving (0–0.9), measured on the whole `tool_response` |
| `mcp_text_head_bytes` | 3600 | verbatim head of long text |

## 7. Live checks still needed (pinned Claude Code version)

The prototype is built from documentation and synthetic payloads only. Before the option can be
recommended, run these on a pinned Claude Code. Step-by-step runbook, with a synthetic MCP server
and a hook probe: `docs/spikes/M3-mcp-live-checks.md`.

- **L1, replacement.** With matcher `mcp__.*`: does `PostToolUse` fire for MCP tools, and does
  `updatedMCPToolOutput`, `updatedToolOutput` or both replace what the model sees? In the main
  thread **and inside a sub-agent**. Marker method of the M1 spike. Also confirm that the anchored
  matcher still routes `Read`, `Grep` and `Bash` and no other built-in tool (the probe log lists
  every tool that reached the hook).
- **L2, payload shape.** In what shape does an MCP result reach the hook's `tool_response`
  (string, content-block array, `CallToolResult` object)? Record it in
  `tests/contract/payloads.json` with the observed version, replacing the synthetic `mcp_*` cases.
- **L3, container type.** Is a replacement of a different container type ignored silently (as for
  built-in tools)? The prototype keeps the type; confirm that is enough.
- **L4, host truncation.** Large MCP results: does Claude Code already cap or persist them
  (`MAX_MCP_OUTPUT_TOKENS`, a saved file plus preview, as Bash's `persistedOutputPath`)? If the hook
  sees only a preview, AAES must pass through as `host_truncated`, as for Bash and Read.
- **L5, errors.** Does a failing MCP call reach `PostToolUse` with `isError: true`, or
  `PostToolUseFailure` instead?
- **L6, recovery use.** Does the model run `aaes show <handle>` on a shaped MCP result, and how
  often (the follow-up rate)? M2 showed that follow-ups can erase the saving. Run shadow mode first,
  then on, on real MCP-heavy work; count follow-ups in `aaes report`. Linking an `aaes show` Bash
  call to the MCP handle it fetched is a follow-up change.
- **L7, `structuredContent`.** When a result carries both `content` and `structuredContent`, which
  does the model see? If both, `structuredContent` needs the same treatment.
- **L8, latency.** Hook latency on MCP calls in HTTP mode (Windows) and command mode.
- **L9, transcripts.** Does the transcript record the original or the replaced output? This
  decides whether `aaes mine` and `aaes replay` can measure MCP sizes after shaping.

Results on Claude Code 2.1.330 (full table and run ids: `docs/spikes/M3-mcp-live-checks.md`):

| Check | Result | Change made |
|---|---|---|
| L1 | Both keys replace MCP output, main thread and sub-agents; the anchored matcher is accepted | Use `updatedMCPToolOutput` only |
| L2 | Block array; a string for `structuredContent` and for the cap notice | Contract cases now use these shapes |
| L3 | Container type not enforced | None (kept as hygiene) |
| L4 | Host caps at ~25k tokens and persists to a file; the hook gets a notice | `host_truncated` pass-through |
| L5 | Errors fire only `PostToolUseFailure` | None |
| L6 A | Text: 3/3 correct, one `aaes show --lines` each, cost -34%; JSON over the cap: identical arms | `read_transcript.py` counts quoted-path `aaes show` |
| L7 (in passing) | The model sees only the serialized `structuredContent` | Shaped as JSON; L7 proper still to run |
| L9 (in passing) | The transcript keeps the replacement | Post-shaping sizes come from AAES events; `replay` needs pre-shaping history |

Not run yet: L6 B (real work, shadow then on), L7 proper, L8 (latency).

## 8. Open questions

- Per-tool rules (some servers return JSON where the first items are not the most relevant).
- Whether compact JSON or indented JSON reads better for the model at the same token cost.
- A JSON-pointer view in `aaes show`.
- Thresholds: start from the measured size distribution of MCP results (`aaes mine` per server)
  rather than the defaults above.
