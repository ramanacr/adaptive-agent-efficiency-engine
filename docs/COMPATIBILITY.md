# AAES compatibility

This page lists the Claude Code versions, platforms and toolchains that AAES supports, and how each one was checked. Updated 2026-11-11 for AAES 0.1.x.

## 1. Claude Code versions

AAES depends on the Claude Code hook protocol: the `PostToolUse` input fields and `updatedToolOutput`. Claude Code does not version this protocol separately, so AAES checks it in three ways:

| Check | What it proves | Where | Versions |
|---|---|---|---|
| Live contract test | Shaped text reaches the model, and facts survive (29 checks) | `scripts/contract-test.ps1`, run by hand | **2.1.321** on Windows 11, 2026-11-14: 28/29 pass, 1 soft warning; 2.1.233 on 2026-11-07: 29/29 pass |
| Observed payload shapes | Every field that AAES reads is present | Tool results in local transcripts (same shape as the hook input) | **2.1.209 to 2.1.321**, 29 versions, Windows, July to November 2026 |
| Offline payload contract | Each observed shape gets the right decision | `tests/contract/payloads.json` + `crates/aaes-runtime/tests/payload_contract.rs`, in CI | The shapes above |

Supported range: **Claude Code 2.1.209 or later**. Older versions are not tested.

The Claude desktop app has its own copy of Claude Code. Its version can be newer than the `claude` CLI on the same machine. For example, on 2026-11-10 the app ran 2.1.321 and the CLI ran 2.1.233. Hooks in desktop sessions run under the app's version. `scripts/contract-test.ps1 -Claude <path>` runs the live test against any build, which is how 2.1.321 was tested on 2026-11-14 while the CLI was still 2.1.233.

### 1.1 Fields AAES reads

| Tool | Input fields | Response fields |
|---|---|---|
| all | `hook_event_name`, `session_id`, `cwd`, `agent_id`, `agent_type`, `source` (SessionStart) | |
| Read | `file_path`, `offset`, `limit` | `type`, `file.content`, `file.numLines`, `file.startLine`, `file.totalLines`, `file.truncatedByTokenCap` |
| Grep | `path`, `-A`, `-B`, `-C` | `mode`, `content`, `filenames`, `numFiles` |
| Bash, PowerShell | `command` | `stdout`, `stderr`, `interrupted`, `isImage`, `persistedOutputPath` |
| `mcp__*` (prototype, off by default; observed on 2.1.330) | none | the whole `tool_response`: an array of content blocks (`type`, `text`); or a string, which is either the serialized `structuredContent` (when the tool returns one, the `content` side is absent) or the host's cap notice ("exceeds maximum allowed tokens", over ~25k tokens; passed through as `host_truncated`). Errors arrive only on `PostToolUseFailure`. A `CallToolResult` object is accepted as defence but was not seen. Replaced through `updatedMCPToolOutput`; the container type is not enforced by the host |

A shaped result replaces only the text field (`file.content`, `content` or `stdout`) and keeps every other field. Claude Code ignores a replacement that does not match the tool's schema, so the offline contract checks that no field is lost.

### 1.2 Optional fields and how AAES handles them

| Field | Seen in | Handling |
|---|---|---|
| `file.truncatedByTokenCap` (Read) | 2.1.217 to 2.1.281 | Pass through (`host_truncated`). Claude Code already cut the file, so an outline would look complete but miss the rest. |
| `persistedOutputPath`, `persistedOutputSize` (Bash, PowerShell) | 2.1.209 to 2.1.308 | Pass through (`host_truncated`). The hook gets only a preview. |
| `backgroundTaskId` (Bash, PowerShell) | 2.1.209 to 2.1.321 | Not a search or a read, so it is recorded as `other` and passes through. |
| Read with `type: image` (`file.base64`) | 2.1.209 to 2.1.321 | Pass through, no event. |
| Grep `mode: count`, `numMatches` | 2.1.260 to 2.1.321 | Pass through (`not_content_mode`). |
| Grep `appliedLimit` | 2.1.209 to 2.1.309 | Shaped like any content result. The totals in the summary line count the lines that Claude Code returned, not the lines the limit cut. |
| `noOutputExpected`, `returnCodeInterpretation`, `timedOutAfterMs`, `gitOperation`, `staleReadFileStateHint` | various | Ignored and kept. |

### 1.3 When Claude Code changes the protocol

AAES fails open. If a required field is missing, it passes the output through unchanged and logs `unexpected tool payload shape` with the field names (never values). Run `aaes logs --errors` to see it.

To add a new Claude Code version:

1. Run the live contract test with the new build: `pwsh scripts/contract-test.ps1 -Aaes target/release/aaes -Auth subscription` (add `-Claude <path>` for a build that is not on PATH, such as the desktop app's).
2. If it passes, record the version with `-UpdatePin`.
3. If the version has a new tool-result shape, add a case to `tests/contract/payloads.json` with its `observed` range, and run `cargo test -p aaes-runtime --test payload_contract`.
4. Update the tables on this page.

## 2. Platforms

| Platform | Release archive | CI (build and unit tests) | Clean-install test (runner) | Live contract test | Hook mode default |
|---|---|---|---|---|---|
| Windows x64 | yes | yes | yes (`windows-latest`) | yes (2.1.233) | `http` |
| Windows arm64 | yes (cross-built) | no | yes (`windows-11-arm`) | no | `http` |
| Linux x64 (musl) | yes | yes | yes (`ubuntu-latest`) | no | `command` |
| Linux arm64 (musl) | yes | no | yes (`ubuntu-24.04-arm`) | no | `command` |
| macOS (universal: x64 + arm64) | yes | yes (arm64 runner) | yes (`macos-latest`; x64 slice through Rosetta) | no | `command` |

The clean-install test runs in the release workflow, before the draft release is created. Each archive is unpacked on a fresh runner of its own platform, with an empty home folder and AAES data folder, and `scripts/clean-install-smoke.sh` checks:

1. The archive matches `SHA256SUMS`, and it holds `LICENSE` and `README.md`.
2. The binary needs no dynamic C runtime. On Windows it has no `VCRUNTIME140.dll` reference, on Linux it is statically linked, and on macOS it links system libraries only.
3. `aaes --version` prints the archive's version.
4. `aaes init --mode command` writes the hooks into a temporary settings file.
5. A hook call shapes a large Grep result with exact totals, and `aaes show` returns an omitted line from the encrypted store.
6. `aaes report --json` counts the session, `aaes uninstall` removes the hooks, and the AAES log has no errors or warnings.

A failure stops the release: no draft is created. The test does not run Claude Code. Encryption at rest keeps the key with DPAPI on Windows, in the login Keychain on macOS and in the kernel user keyring on Linux, with a mode-0600 file as the fallback (see the user guide, section 8). The Linux runs require the kernel keyring. The macOS run reports where the key is but does not require the Keychain, because the test uses an empty home folder; the unit test `os_keystore_holds_the_key_and_takes_over_a_plain_file` checks the Keychain in CI.

## 3. Rust toolchain

| Toolchain | Check |
|---|---|
| stable | CI: `fmt`, `clippy -D warnings`, `test` on Windows, Linux and macOS |
| 1.85 (MSRV, `rust-version` in `Cargo.toml`) | CI: `cargo check --workspace --locked` |

## 4. Transcript formats (`aaes mine`, `aaes replay`, `aaes report`)

| Agent | `aaes mine` | `aaes replay` | `aaes report` cost and Edit sections |
|---|---|---|---|
| Claude Code 2.1.209 or later | yes | yes | yes |
| Codex CLI | yes | no | no |

These commands read the transcript files only. They fail soft on lines they cannot parse and count them as bad lines.
