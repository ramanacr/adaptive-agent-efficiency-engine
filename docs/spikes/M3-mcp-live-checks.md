# M3 spike: MCP output shaping, live checks L1–L9 (runbook)

**For:** the local session with a real Claude Code install.
**Goal:** answer the open questions in `docs/design/mcp-output-shaping.md` §7 on a pinned Claude Code version, so that ADR-026 can move from PROPOSED and PR #3's prototype can be kept, fixed or dropped.
**Method:** as in the M1 spike (`docs/spikes/M1-hook-spike.md`). A synthetic MCP server returns results with fixed marker strings. A hook replaces or records them. The transcript and the model's answer show what reached the model.

## Ground rules

- **Synthetic only (ADR-020).** The probe server's output is synthetic. Do not point these runs at a real MCP server except in L6 part B, and keep every transcript and log out of git. Commit only the filled-in results table (end of this file) and the fixture updates named below.
- **Isolated.** Use a fresh `AAES_HOME` and separate settings files. Use the subscription-mode flags of `scripts/contract-test.ps1` (`--setting-sources project,local --settings <file> --strict-mcp-config --mcp-config <file>`): your own settings, plugins, MCP servers and AAES data are not used or changed.
- **One Claude Code version for the whole run.** Record `claude --version` first. If it auto-updates during the run, start again.
- **Cost.** Use `haiku`, as in M1. Each run prints `total_cost_usd`; add them up in the results table.

## Tools (already in the repo)

| Tool | What it does |
|---|---|
| `spikes/mcp-probe/probe_server.py` | Synthetic MCP server over stdio, standard-library Python. Its tools and markers are listed below. |
| `spikes/hook-probe` (`hook-probe`) | Hook handler that logs the payload shape (string lengths only, no content), `agent_type` and `transcript_path`. With `--replace` it swaps an MCP result for `AAES-MCP-<KEY>-7731`, under the key set by `--mcp-key mcp\|tool\|both`. `--mcp-string` returns a bare string instead. |
| `spikes/mcp-probe/read_transcript.py` | For each MCP call in a session (sub-agents included), prints: what the model saw (markers, size, first 100 characters), the transcript's `toolUseResult` (markers), the tool_use → tool_result time, the `aaes show` calls, and the markers in the answers. Calls are paired with their results across all of the session's files; a call with no result is listed separately. |

Probe server tools:

| Tool | Result | Marker or fact |
|---|---|---|
| `big_json` | ~16k tokens of code-graph-like JSON (150 records) | `Symbol0` owner `team-alpha-0001` (inside AAES's first 20 items); `Symbol137` owner `team-kestrel-4471` (cut by AAES) |
| `big_text` | ~10k tokens of Markdown, 30 sections | `## Section 27` holds `ORCA-5512` (cut by AAES; its heading is in AAES's outline) |
| `small` | `small-ok-1234` | latency baseline |
| `fail_flag` | large result with `isError: true` | `PROBE-ERROR-9911` |
| `fail_rpc` | JSON-RPC error, no result | `PROBE-RPC-ERROR-6620` |
| `image` | text block plus a 1×1 PNG | `IMAGE-TEXT-5150` |
| `structured` | text `content` plus `structuredContent` | `CONTENT-SIDE-3141` / `STRUCT-SIDE-2718` |
| `huge` | ~38k tokens of text, above Claude Code's default MCP output cap | last line `TAIL-FACT-8080` |

## 0. Setup (once)

PowerShell 7, from the repository root, on the PR #3 branch (`claude/wonderful-bohr-9aya2n`):

```powershell
cargo build --release -p aaes-cli -p hook-probe
python -m unittest discover -s spikes/mcp-probe -v
```

```powershell
$repo  = (Get-Location).Path -replace '\\','/'
$W     = "C:/Claude_Builds/m3-mcp"            # scratch folder, outside the repo
New-Item -ItemType Directory -Force $W | Out-Null
$aaes  = "$repo/target/release/aaes.exe"
$probe = "$repo/target/release/hook-probe.exe"
$py    = (Get-Command python).Source -replace '\\','/'
claude --version | Tee-Object "$W/claude-version.txt"
```

The MCP config. The server is named `probe`, so its tools are `mcp__probe__<tool>`:

```powershell
@{ mcpServers = @{ probe = @{ command = $py; args = @('-I', "$repo/spikes/mcp-probe/probe_server.py") } } } |
  ConvertTo-Json -Depth 5 | Set-Content "$W/mcp.json"
```

Settings for the hook probe. One file per variant. The same hook is also registered for `PostToolUseFailure` (L5):

```powershell
function New-ProbeSettings([string]$Name, [string]$ProbeArgs) {
  # Quoted: an unquoted path with a space makes the hook fail open without any visible error.
  $cmd = "`"$probe`" cmd --log `"$W/$Name.probe.jsonl`" $ProbeArgs"
  $h = @{ type = 'command'; command = $cmd; timeout = 10 }
  @{ hooks = @{
      PostToolUse        = @(@{ matcher = 'mcp__.*'; hooks = @($h) })
      PostToolUseFailure = @(@{ matcher = 'mcp__.*'; hooks = @($h) })
  } } | ConvertTo-Json -Depth 6 | Set-Content "$W/$Name.settings.json"
}
New-ProbeSettings 'observe'  ''
New-ProbeSettings 'key-mcp'  '--replace --mcp-key mcp'
New-ProbeSettings 'key-tool' '--replace --mcp-key tool'
New-ProbeSettings 'key-both' '--replace --mcp-key both'
New-ProbeSettings 'as-string' '--replace --mcp-key both --mcp-string'
'{"hooks":{}}' | Set-Content "$W/nohook.settings.json"
```

AAES itself, isolated, with MCP shaping on and `mcp__.*` in its matcher:

```powershell
function New-AaesSettings([string]$Name, [string]$Mode, [string]$Config) {
  $env:AAES_HOME = "$W/$Name.aaes-home"
  New-Item -ItemType Directory -Force $env:AAES_HOME | Out-Null
  $Config | Set-Content "$env:AAES_HOME/config.json"
  & $aaes init --mode $Mode --port 47841 --settings "$W/$Name.settings.json"
  # Must show the matcher "^(Read|Grep|Bash|PowerShell|mcp__.*)$":
  Select-String -Path "$W/$Name.settings.json" -Pattern 'mcp__'
}
New-AaesSettings 'aaes-on'     'command' '{"mcp_shaping": true}'
New-AaesSettings 'aaes-off'    'command' '{}'                    # no mcp__ in the matcher: expected
New-AaesSettings 'aaes-shadow' 'command' '{"shadow": ["mcp"]}'
New-AaesSettings 'aaes-http'   'http'    '{"mcp_shaping": true}'
```

`AAES_HOME` must match the settings file in every run (the `Run` helper below sets it). Remove what `init` wrote with `aaes uninstall --settings <file>` when you are done. These files are not your real settings, so nothing else needs cleaning up.

The run helper. It saves Claude Code's JSON answer and prints the transcript report:

```powershell
function Run([string]$Id, [string]$Settings, [string]$Prompt, [string]$AaesHome = '') {
  $env:AAES_HOME = if ($AaesHome) { "$W/$AaesHome.aaes-home" } else { "$W/unused.aaes-home" }
  $raw = claude -p $Prompt --model haiku --output-format json --max-turns 15 `
    --setting-sources project,local --settings "$W/$Settings.settings.json" `
    --strict-mcp-config --mcp-config "$W/mcp.json" `
    --allowedTools mcp__probe Bash Task Agent 2> "$W/$Id.err"
  $raw | Set-Content "$W/$Id.json"
  $j = $raw | ConvertFrom-Json
  $t = Get-ChildItem "$HOME/.claude/projects" -Recurse -Filter "$($j.session_id).jsonl" | Select-Object -First 1
  "[$Id] cost=$($j.total_cost_usd)  answer: $($j.result)"
  python -I "$repo/spikes/mcp-probe/read_transcript.py" $t.FullName | Tee-Object "$W/$Id.report.txt"
}
```

If your Claude Code keeps transcripts under another `CLAUDE_CONFIG_DIR`, change the `Get-ChildItem` path. The hook probe's log also records `transcript_path` for every call.

## L1: Does the replacement reach the model, in the main thread and in sub-agents?

Prompts:

```powershell
$P_main = 'Call the mcp__probe__big_text tool once. Reply with the first line of its result, verbatim, and nothing else.'
$P_sub  = 'Use the Task tool to start one general-purpose sub-agent. The sub-agent must call mcp__probe__big_text once and reply with the first line of the result, verbatim. Then reply with exactly the line the sub-agent returned.'
```

Steps:

```powershell
foreach ($k in 'key-mcp','key-tool','key-both') {
  Run "L1-$k-main" $k $P_main
  Run "L1-$k-sub"  $k $P_sub
}
Run 'L1-aaes-main' 'aaes-on' 'Call mcp__probe__big_json once. Reply with the first line of its result, verbatim.' 'aaes-on'
Run 'L1-aaes-sub'  'aaes-on' 'Use the Task tool to start one general-purpose sub-agent that calls mcp__probe__big_json once and returns the first line of the result verbatim. Reply with that line.' 'aaes-on'
```

First, check that the hook ran. A hook that fails to start fails open: the model then sees the original, which looks exactly like "this key does not work". So before judging any key, confirm that `<variant>.probe.jsonl` has a `PostToolUse` row for `mcp__probe__big_text` with `"replaced"` set, from each run. The sub-agent runs must also show `agent_type`. If the file is missing or empty, fix the setup first: the paths in the settings file, and `hook-probe` on its own. `hook-probe` exits with an error on a mistyped `--mcp-key`.

```powershell
Get-Content "$W/key-mcp.probe.jsonl" | ForEach-Object { $_ | ConvertFrom-Json } | Select-Object event, tool, agent_type, replaced
```

Record:
- For each key variant, whether the model saw the marker: `seen_markers` in the report, and the answer. The marker `AAES-MCP-MCP-7731` means `updatedMCPToolOutput` applied, and `AAES-MCP-TOOL-7731` means `updatedToolOutput` applied.
- For `aaes-on`: the answer starts with `[aaes] Large MCP result (JSON`. `$W/aaes-on.aaes-home/sessions/*/events.jsonl` has `"kind":"mcp","action":"shaped"`, and `aaes logs --errors` (with that `AAES_HOME`) shows nothing.

Pass: at least one key replaces the output in both the main thread and the sub-agent, and AAES's own run delivers its header in both.

Matcher check. `aaes init` writes the anchored regex `^(Read|Grep|Bash|PowerShell|mcp__.*)$`. Confirm it routes exactly those tools: register the observing probe under that matcher, run one prompt that uses several built-in tools and one MCP tool, then list the tools that reached the hook.

```powershell
$cmd = "`"$probe`" cmd --log `"$W/matcher.probe.jsonl`""
@{ hooks = @{ PostToolUse = @(@{ matcher = '^(Read|Grep|Bash|PowerShell|mcp__.*)$'; hooks = @(@{ type = 'command'; command = $cmd; timeout = 10 }) }) } } |
  ConvertTo-Json -Depth 6 | Set-Content "$W/matcher.settings.json"
claude -p 'Read the file README.md, list the files with Glob "*.md", run the shell command "echo hi", search for "MCP" with Grep, then call mcp__probe__small. Reply "done".' `
  --model haiku --max-turns 15 --setting-sources project,local --settings "$W/matcher.settings.json" `
  --strict-mcp-config --mcp-config "$W/mcp.json" --allowedTools Read Glob Grep Bash mcp__probe
Get-Content "$W/matcher.probe.jsonl" | ForEach-Object { ($_ | ConvertFrom-Json).tool } | Sort-Object -Unique
```

Pass: the list has `Read`, `Grep`, `Bash` and `mcp__probe__small`, and not `Glob`. If `Read` or `Bash` is missing, Claude Code does not take the anchored form, and `install.rs` must switch to a second matcher entry for `mcp__.*`.

Then:

- Keep only the key(s) that worked, in `crates/aaes-runtime/src/hook.rs` (`mcp()`), and update the hook-surface table in ADR-002.
- If only `key-both` works, keep both keys and record that.
- If no key works, MCP shaping through hooks is not possible on this version. ADR-026 is then rejected in favour of the MCP proxy. Stop here; L2–L9 are moot.

## L2: In what shape does an MCP result reach the hook?

Steps:

```powershell
foreach ($t in 'big_json','big_text','image','structured','fail_flag') {
  Run "L2-$t" 'observe' "Call mcp__probe__$t once, then reply OK."
}
Get-Content "$W/observe.probe.jsonl" | ForEach-Object { $_ | ConvertFrom-Json } |
  Select-Object event, tool, @{n='shape'; e={ $_.response_shape | ConvertTo-Json -Depth 8 -Compress }} | Format-List
```

Record, per tool:

- The top-level type of `tool_response`: a string, an array of `{type, text}` blocks, or an object with `content`, `isError` and `structuredContent`.
- Any fields besides those (for example `_meta`, a size or a path).
- Whether `image` and `structured` arrive whole.

The probe log holds string lengths only, never content.

Pass: the shapes are among the three that `aaes_core::mcp::result_text` accepts.

Then, in `tests/contract/payloads.json`:

- Replace the synthetic `mcp_*` cases with the observed field sets. Set `"observed"` to the Claude Code version.
- Add a case for any new field.
- If the shape is new, extend `result_text` and add a unit test.
- Add the MCP row to `docs/COMPATIBILITY.md` with the version (it now says "not yet observed live").

## L3: Is a replacement of another container type ignored?

Steps:

```powershell
Run 'L3-as-string-main' 'as-string' $P_main
Run 'L3-as-string-sub'  'as-string' $P_sub
```

Record: whether the model saw `AAES-MCP-BOTH-7731`, or the original text (`# Probe report`).

Expected: the original is kept, the same as for built-in tools. This would show that the prototype's rule (keep the container type) is required.

If the bare string *is* applied, the rule still holds, but note that Claude Code does not validate the type.

## L4: Does Claude Code already cap or persist large MCP results?

Steps:

```powershell
Run 'L4-huge-observe' 'observe' 'Call mcp__probe__huge once. Reply with the text of its last line, verbatim.'
$env:MAX_MCP_OUTPUT_TOKENS = '5000'
Run 'L4-bigjson-cap5k' 'observe' 'Call mcp__probe__big_json once. Reply with the owner of Symbol137.'
Remove-Item Env:MAX_MCP_OUTPUT_TOKENS
Run 'L4-huge-aaes' 'aaes-on' 'Call mcp__probe__huge once. Reply with the text of its last line, verbatim.' 'aaes-on'
```

Record:

- What the hook received: in `observe.probe.jsonl`, the length of the text string for `huge` (~154,000 characters if whole), and any extra field (a file path, a "truncated" flag).
- What the model saw: `seen_chars`, whether `TAIL-FACT-8080` appears, and any warning text in `starts`.
- Whether the call was refused with an error.
- The same three points for `big_json` with the cap lowered.
- For `aaes-on`: the event reason (`shaped`, `small` or `unknown_shape`), and whether the answer is correct after the model runs `aaes show`.

Then:

- If the hook sees only a preview, or a marker field, add a `host_truncated` pass-through, as for `persistedOutputPath` (Bash) and `truncatedByTokenCap` (Read). Add a contract case and a unit test.
- If the hook sees the full result and Claude Code would refuse or cut it, note it. AAES shaping then *rescues* results above the cap, which is a separate benefit worth stating in ADR-026.

## L5: How do errors arrive?

Steps:

```powershell
Run 'L5-fail-flag' 'observe' 'Call mcp__probe__fail_flag once. Reply with the first code of the form WORD-WORD-NNNN that you see.'
Run 'L5-fail-rpc'  'observe' 'Call mcp__probe__fail_rpc once. Reply with the first code of the form WORD-WORD-NNNN that you see.'
Run 'L5-fail-aaes' 'aaes-on' 'Call mcp__probe__fail_flag once. Reply with the first code of the form WORD-WORD-NNNN that you see.' 'aaes-on'
```

Record, for each case:

- Which event fired (`PostToolUse` or `PostToolUseFailure`) and the payload shape (the `isError` field).
- Whether the transcript's `tool_result` has `is_error`.
- For `aaes-on`: the event reason is `error`, and the model saw `PROBE-ERROR-9911` unshaped (`seen_chars` about 40k).

Then:

- If errors come only through `PostToolUseFailure`, they never reach the shaper; keep the `isError` guard anyway.
- If an error can arrive through `PostToolUse` without `isError` (for example as text only), add a test for that shape and decide whether to detect it.

## L6: Does the model recover what was cut, and is the net saving positive?

**A. Scripted recovery (probe server).** Three repetitions per arm; record `total_cost_usd` and the usage tokens from each `L6-*.json`.

```powershell
$Q1 = 'Using mcp__probe__big_json, find the owner of Symbol137. Reply with the owner only.'
$Q2 = 'Using mcp__probe__big_text, find the rollout code in Section 27. Reply with the code only.'
foreach ($r in 1..3) {
  Run "L6-off-json-$r"  'aaes-off' $Q1 'aaes-off'
  Run "L6-on-json-$r"   'aaes-on'  $Q1 'aaes-on'
  Run "L6-off-text-$r"  'aaes-off' $Q2 'aaes-off'
  Run "L6-on-text-$r"   'aaes-on'  $Q2 'aaes-on'
}
```

`aaes-off` has no `mcp__` matcher, so it is the unshaped baseline.

Record, per run:

- Whether the answer is correct (`team-kestrel-4471`, `ORCA-5512`).
- The number of `aaes show` calls in the report, and the flags used (`--grep`, `--lines`). Shaping cut exactly the facts asked for here, so every correct "on" answer needs a follow-up, or a second MCP call.
- Whether the model called the MCP tool again instead of running `aaes show` (a second `mcp__probe__*` row).
- The cost of each arm.

This is the worst case for shaping. It sets the cost of one follow-up, not the typical saving.

Also run once with a question answerable from the kept part:

```powershell
Run 'L6-on-head' 'aaes-on' 'Using mcp__probe__big_json, find the owner of Symbol0. Reply with the owner only.' 'aaes-on'
```

Pass: no wrong answers caused by shaping. A wrong "on" answer, while "off" is right, is a blocker: look at what the model saw before changing thresholds.

**B. Real work (your own MCP servers, several days).** This is the measurement that decides ADR-026 (MET-015), and it touches real data. Keep the numbers private (ADR-020); only the aggregate verdict goes into the repo.

1. On your normal AAES install, set `"shadow": ["mcp"]` in `config.json`, then re-run `aaes init` (the matcher gains `mcp__.*`). Work normally for several days with your MCP-heavy setup (for example CodeGraph).
2. Read `aaes report`, in the "Shadow mode" section, for the `mcp` family: the number of results, and the would-be saving (raw and cost-weighted). If it is small, stop: MCP shaping has no material source in your work.
3. Then set `"mcp_shaping": ["<server>"]`, with only the servers that showed a saving, and drop `mcp` from `shadow`. Re-run `aaes init` and work several more days.
4. Count the follow-ups. `aaes report` does not yet link an `aaes show` call to the MCP result it fetched. Run `read_transcript.py` on the sessions, which lists the `aaes show` calls and the MCP calls, and count:
   - follow-ups per shaped MCP result;
   - repeated MCP calls (the same tool called again within a few minutes).

   Compare the saved tokens with the follow-up cost (a follow-up costs a whole request; see `03_BENCHMARK_PLAN.md` v1.4).

Then:

- If the net saving is positive, ADR-026 can be accepted; also plan the `aaes show` follow-up linking in `aaes report`.
- If it is negative, try higher `mcp_max_array_items` or `mcp_target_tokens` once. Otherwise leave the option off and record the result.

## L7: What does the model see for `structuredContent`?

Steps:

```powershell
$P7 = 'Call mcp__probe__structured once. List every code of the form WORD-WORD-NNNN that appears anywhere in its result, and nothing else.'
Run 'L7-observe' 'observe'  $P7
Run 'L7-replace' 'key-both' $P7
Run 'L7-aaes'    'aaes-on'  $P7 'aaes-on'
```

Record:

- Which of `CONTENT-SIDE-3141` and `STRUCT-SIDE-2718` the model saw unshaped (`seen_markers` and the answer).
- Whether, after the replacement, `STRUCT-SIDE-2718` still reaches the model. The probe and AAES both replace only `content`.

Then:

- If the model sees only `content`, nothing to do.
- If it also sees `structuredContent`, a shaped result still carries the full structured copy, so the saving is partial. Extend the shaper to shape `structuredContent` with the same JSON rules, or pass such results through, and record the choice in the design note.

## L8: Hook latency on MCP calls

Steps:

```powershell
$P8 = 'Call mcp__probe__small 15 times, one call per turn, then reply done.'
Run 'L8-nohook'  'nohook'    $P8
Run 'L8-command' 'aaes-on'   $P8 'aaes-on'
Run 'L8-http'    'aaes-http' $P8 'aaes-http'
foreach ($v in 'nohook','command','http') {
  $ms = (python -I "$repo/spikes/mcp-probe/read_transcript.py" ((Get-ChildItem "$HOME/.claude/projects" -Recurse -Filter "$(((Get-Content "$W/L8-$v.json") | ConvertFrom-Json).session_id).jsonl")[0].FullName) --json |
         ConvertFrom-Json).calls.latency_ms | Sort-Object
  "{0,-8} n={1} p50={2} p90={3} max={4}" -f $v, $ms.Count, $ms[[int]($ms.Count*0.5)], $ms[[int]($ms.Count*0.9)], $ms[-1]
}
```

Record: p50, p90 and max per variant (as in the M1 table), and the operating system.

Expected: about the M1 figures (command +360 ms, HTTP +70 ms p50 on managed Windows). `small` is below the threshold, so this measures the hook cost only.

Then: if HTTP adds much more than for Read (M1), look at the server first. Note in the user guide that turning MCP shaping on adds this cost to *every* MCP call, not only large ones. This is one reason `mcp_shaping` takes a server list.

## L9: Does the transcript keep the original or the replacement?

No new runs: use the reports of `L1-aaes-main` and `L6-on-json-1`.

Record, for the MCP call:

- `seen_markers`: the `tool_result` the model saw. It should contain `[aaes]` and `aaes show h_`.
- `record_type` and `record_markers`: the transcript's `toolUseResult`. It contains `team-alpha-0001` and `team-kestrel-4471` if it kept the original, and `[aaes]` if it kept the replacement.

Then:

- `aaes mine` and `aaes replay` read `toolUseResult`.
- If it keeps the original, `aaes mine` can measure MCP result sizes even with shaping on. Add an MCP family to `aaes replay` (it replays the shaper on history) as the cheap way to size the saving before L6 B.
- If it keeps the replacement, sizes after shaping must come from AAES's own events, and `replay` only works on history recorded before shaping was turned on.

## Results

Fill in and commit this table, with the version, to this file. Add the summary to PR #3 and to ADR-026.

| Check | Claude Code version | Result | Evidence (run ids) | Code or doc change |
|---|---|---|---|---|
| L1 replacement (main / sub-agent; which key) | 2.1.330 | **Pass.** `updatedMCPToolOutput` and `updatedToolOutput` each replace the MCP result on their own, in the main thread and in a sub-agent (6 of 6 runs; the model returned `AAES-MCP-MCP-7731`, `-TOOL-` and `-BOTH-`). AAES's own header reaches the model in both contexts for `big_text`. **Matcher check passes:** under the anchored `^(Read|Grep|Bash|PowerShell|mcp__.*)$` the hook got `Read`, `Grep`, `Bash` and `mcp__probe__small`, and not `Glob` (also used), so Claude Code accepts the anchored form. For `big_json` at the default cap the host replaces the result before the hook (see L4), so AAES passes it as `small`. | L1-key-*-main/sub, L1x-aaes-text-*, R-aaes-text-*, L1-matcher | Either key works; keep one (suggest `updatedMCPToolOutput`, the MCP-specific key) and update ADR-002's hook table. |
| L2 payload shape | 2.1.330 | Text results arrive as an array of `{type, text}` blocks (`big_text` 1 block; `image` 3 blocks, text first). A result over the host cap arrives as a plain string (the ~1.2 KB "exceeds maximum allowed tokens" notice). `structured` arrives as a **string** holding the serialized `structuredContent`; the `content` side is absent. Errors do not arrive on `PostToolUse` (L5). All shapes are among those `result_text` accepts. | L2-*, observe.probe.jsonl | Replace synthetic `mcp_*` contract cases with these shapes (`observed: 2.1.330`); add the string-notice and structuredContent-string cases; add the MCP row to `docs/COMPATIBILITY.md`. |
| L3 container type | 2.1.330 | **The bare string is applied**, main and sub-agent: the model saw `AAES-MCP-BOTH-7731`. Claude Code does not validate the container type for MCP output. | L3-as-string-main/sub | Keep the prototype's rule (keep the container type) as hygiene; note in the design that it is not enforced by the host. |
| L4 host cap / persistence | 2.1.330 | **The host caps and persists.** `big_json` (65,945 chars, ~27k tokens) and `huge` (154,025 chars) are saved to a file under the project's transcript folder; both the hook and the model get only a ~1.2 KB "exceeds maximum allowed tokens ... saved to" string. The model then reads the file with `Read` or `Grep` and answers correctly. `big_text` (39,537 chars, ~16k tokens) is under the cap and arrives whole. With `MAX_MCP_OUTPUT_TOKENS=100000` the hook gets `big_json` whole and AAES shapes it to 3.4 KB. | L4-*, L2-big_json, R-aaes-json-cap100k | MCP shaping only acts between AAES's threshold and the host cap (~25k tokens). Above the cap the existing `Read`/`Grep` shaping meets the persisted file instead. Add an explicit `host_truncated` pass-through for the notice string (today it passes only because it is `small`), with a contract case. |
| L5 errors | 2.1.330 | `isError` results and JSON-RPC errors fire **`PostToolUseFailure` only** (`tool_response` null in the payload); `PostToolUse` never sees them, and the model gets the full error (10 KB for `fail_flag`). The transcript `tool_result` has `is_error`. | L5-*, R-aaes-fail | None needed; keep the `isError` guard as defence. |
| L6 A recovery (correct, follow-ups, cost on/off) | 2.1.330 | No wrong answers. **Text (`big_text`):** 3/3 correct in both arms; every "on" run made one `aaes show <h> --lines 597-618` follow-up, no repeated MCP call; mean cost $0.00343 on against $0.00523 off (-34%), with one more turn. **JSON (`big_json`):** identical arms, because the host cap replaces the result before AAES (mean $0.00318 both). Head question (`Symbol0`): correct, also through the host-capped path. 3 reps per arm, Haiku 5.5. | L6-*-1..3, L6-on-head | `read_transcript.py` misses `aaes show` when called by full quoted path (`"...aaes.exe" show`); widen its pattern. |
| L6 B real work (shadow saving; net with follow-ups) | | Not run (needs the owner's approval to change the normal install). | | |
| L7 structuredContent | 2.1.330 | Passes. Unshaped, the model sees only the serialized `structuredContent` (29,256 chars, `STRUCT-SIDE-2718`), never `content` (`CONTENT-SIDE-3141`). A hook replacement replaces the whole result: the structured copy does not survive (67 chars reached the model), so the saving is not partial. AAES on e06f04f shaped it as JSON, 29,256 to 4,481 bytes (-85%, event `shaped`/`json`), with the same answer as the unshaped run and no `aaes show` follow-up. | L7-observe, L7-replace, L7-aaes | None: main already shapes the structured side (whole-response measurement). |
| L8 latency p50/p90 (no hook / command / HTTP) | 2.1.330 | Windows 11, 14 `mcp__probe__small` calls per variant: no hook 13/39 ms (max 39), command 240/269 ms (max 269), HTTP 32/81 ms (max 81). The hook adds about 227 ms (command) or 19 ms (HTTP) at p50; all 28 AAES events were `pass`/`small` with server time in microseconds, so this is the hook round trip. Both are below the M1 figures. First-run issues, both from the test setup: Haiku stopped after one call in the first no-hook run (rerun as L8-nohook2); the first HTTP run was rejected as unauthorized because `claude -p` inherited a different `AAES_HOOK_TOKEN` from its parent process, which took precedence over the settings file's `env` block (rerun with the test token in the process environment). | L8-nohook2, L8-command, L8-http | USER_GUIDE 3.5: MCP routing adds the hook cost to every MCP call; an inherited `AAES_HOOK_TOKEN` overrides the settings `env` block. |
| L9 transcript record | 2.1.330 | Seen in passing: the transcript's `toolUseResult` holds the **replacement** (`[aaes]`, `aaes show h_`), not the original (L1x-aaes-text-main, L6-on-text). | L1x-aaes-text-main, L6-on-text-* | Post-shaping sizes must come from AAES's own events; `replay` works only on history from before shaping was on. |

Total cost of the run: USD 0.205 (50 Haiku 5.5 runs, 2026-12-10, Windows 11, `claude --version` 2.1.330 throughout). Checks L1 to L5 ran on fd3ad78, the AAES re-checks and L6 A on ac14a31, the matcher check on 182c537, L7 and L8 on e06f04f (L8 includes two reruns).

Order of work: L1 first, because if it fails nothing else matters. Then L2–L5 and L7 in any order, since they all use the `observe` settings, then L8 and L9. L6 A can run as soon as L1 passes. L6 B runs last, over days, on your normal install.
