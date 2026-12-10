//! MCP tool-result shaping (M3 prototype, off by default; `docs/design/mcp-output-shaping.md`).
//!
//! The model can pipe and range a shell command's output, but not an MCP result: a large MCP
//! result reaches the context whole. This module shortens one, loss-aware:
//!
//! - **JSON** (the result text parses as an object or array): the structure is kept. Arrays keep
//!   their first items, objects their first keys, strings their first bytes, and deep nesting is
//!   summarised. Every cut is marked with [`MARK`] and states exact counts. If the result is still
//!   over the target size, the limits are tightened and the pass repeated (deterministic). A
//!   string that holds most of the result's bytes (Markdown or code wrapped in JSON) is shaped
//!   like text instead of being cut to the string limit.
//! - **Text**: the first lines verbatim, plus the Markdown headings of the omitted lines with
//!   their line numbers in the full original.
//!
//! The caller stores the full original under `handle` (`aaes show <handle>`) before it delivers
//! the shaped result. Errors, small results, non-text content and unknown payload shapes pass
//! through. No I/O here.

use serde_json::{Map, Value, json};

use crate::shape::ShapeConfig;

/// Prefix of every note AAES adds to a shaped result.
pub const MARK: &str = "[aaes]";

/// Most headings listed for a shaped text result.
const TEXT_OUTLINE_MAX: usize = 40;
/// Headings longer than this are cut in the outline.
const TEXT_OUTLINE_LINE_BYTES: usize = 120;
/// Tightening passes for JSON before giving up on the target size.
const MAX_PASSES: usize = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Json,
    Text,
}

impl Format {
    pub fn as_str(self) -> &'static str {
        match self {
            Format::Json => "json",
            Format::Text => "text",
        }
    }
}

/// Why an MCP result passes through unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpSkip {
    /// The tool reported an error (`isError: true`): never shaped.
    Error,
    /// Image, audio, resource or other non-text content, or text with NUL bytes.
    NonText,
    /// A `tool_response` shape this version does not know (Claude Code schema change?).
    UnknownShape,
    /// No content.
    Empty,
    /// Below `mcp_threshold_tokens`.
    Small,
    /// Shaping would save less than `mcp_min_saving`.
    NoGain,
    /// Claude Code's own notice for a result over its MCP output cap (the result was saved to a
    /// file; the hook gets only the notice). Nothing to shape.
    HostTruncated,
}

impl McpSkip {
    pub fn reason(self) -> &'static str {
        match self {
            McpSkip::Error => "error",
            McpSkip::NonText => "non_text",
            McpSkip::UnknownShape => "unknown_shape",
            McpSkip::Empty => "empty",
            McpSkip::Small => "small",
            McpSkip::NoGain => "no_gain",
            McpSkip::HostTruncated => "host_truncated",
        }
    }
}

/// What the shaper cut (structural counts only; safe to log).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PruneStats {
    pub arrays_capped: usize,
    pub items_omitted: usize,
    pub objects_capped: usize,
    pub keys_omitted: usize,
    pub strings_cut: usize,
    pub bytes_cut: usize,
    pub depth_cut: usize,
    pub lines_omitted: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct McpShape {
    /// The new `tool_response`, in the same container shape as the original.
    pub replacement: Value,
    /// The full original result text; the caller stores it under the handle.
    pub raw: String,
    /// The shaped text inside `replacement`.
    pub text: String,
    pub format: Format,
    /// Content blocks in the original result.
    pub blocks: usize,
    pub raw_tokens: usize,
    pub stats: PruneStats,
    /// JSON tightening passes (1 = the first limits were enough; 0 for text).
    pub passes: usize,
    /// Size of the whole original `tool_response` (a string's length, else its JSON), including
    /// fields left untouched such as `structuredContent`.
    pub orig_bytes: usize,
    /// Size of the whole `replacement`, measured the same way.
    pub new_bytes: usize,
}

/// Size of a whole `tool_response`: a string's length, otherwise its serialized JSON.
fn value_bytes(v: &Value) -> usize {
    match v {
        Value::String(s) => s.len(),
        other => other.to_string().len(),
    }
}

/// The replacement as a whole must still save `mcp_min_saving`: fields that are copied
/// unchanged (`structuredContent`, `_meta`) count too.
fn gains(cfg: &ShapeConfig, orig_bytes: usize, new_bytes: usize) -> bool {
    new_bytes as f64 <= orig_bytes as f64 * (1.0 - cfg.mcp_min_saving)
}

/// The server part of an MCP tool name: `mcp__<server>__<tool>` → `<server>`. Plugin servers
/// (`mcp__plugin_<plugin>_<server>__<tool>`) give `plugin_<plugin>_<server>`.
pub fn server_of(tool: &str) -> Option<&str> {
    let rest = tool.strip_prefix("mcp__")?;
    let server = rest.split_once("__").map_or(rest, |(s, _)| s);
    (!server.is_empty()).then_some(server)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Container {
    /// `tool_response` is a string.
    Str,
    /// `tool_response` is an array of content blocks.
    Blocks,
    /// `tool_response` is an object with a `content` array (a `CallToolResult`).
    Object,
}

/// The result's text: all content blocks must be text blocks; they are joined with newlines.
/// The error carries the size of what was seen, for the event log.
fn result_text(resp: &Value) -> Result<(Container, String, usize), (McpSkip, usize)> {
    let size = value_bytes;
    let (container, blocks) = match resp {
        Value::String(s) => return Ok((Container::Str, s.clone(), 1)),
        Value::Array(a) => (Container::Blocks, a),
        Value::Object(m) => {
            if m.get("isError").and_then(Value::as_bool) == Some(true) {
                return Err((McpSkip::Error, size(resp)));
            }
            match m.get("content") {
                Some(Value::Array(a)) => (Container::Object, a),
                _ => return Err((McpSkip::UnknownShape, size(resp))),
            }
        }
        _ => return Err((McpSkip::UnknownShape, size(resp))),
    };
    if blocks.is_empty() {
        return Err((McpSkip::Empty, 0));
    }
    let mut text = String::new();
    for (i, b) in blocks.iter().enumerate() {
        match (b["type"].as_str(), b["text"].as_str()) {
            (Some("text"), Some(t)) => {
                if i > 0 {
                    text.push('\n');
                }
                text.push_str(t);
            }
            _ => return Err((McpSkip::NonText, size(resp))),
        }
    }
    Ok((container, text, blocks.len()))
}

/// A string `tool_response` that is itself a serialized result: an array of MCP content blocks
/// or a `CallToolResult` object. A JSON tool answer that happens to be an array of objects with
/// a `type` field is not one: every element must be a known content-block type.
fn serialized_result(s: &str) -> Option<Value> {
    let t = s.trim_start();
    if !(t.starts_with('[') || t.starts_with('{')) {
        return None;
    }
    let v: Value = serde_json::from_str(s).ok()?;
    // Unwrapping re-serializes the whole wrapper (`structuredContent`, `_meta` included): only
    // when every number writes back exactly. Otherwise the string is shaped as it stands.
    if !numbers_round_trip(s, &v) {
        return None;
    }
    const BLOCK_TYPES: &[&str] = &["text", "image", "audio", "resource", "resource_link"];
    const WRAPPER_KEYS: &[&str] = &["content", "isError", "structuredContent", "_meta"];
    let is_block = |b: &Value| {
        b["type"].as_str().is_some_and(|t| BLOCK_TYPES.contains(&t))
            && (b["type"] != "text" || b["text"].is_string())
    };
    let ok = match &v {
        Value::Array(a) => !a.is_empty() && a.iter().all(is_block),
        // Only the wrapper's own fields: a tool's JSON that merely has a `content` key is data.
        Value::Object(m) => {
            m.keys().all(|k| WRAPPER_KEYS.contains(&k.as_str()))
                && m.get("content")
                    .and_then(Value::as_array)
                    .is_some_and(|a| !a.is_empty() && a.iter().all(is_block))
        }
        _ => false,
    };
    ok.then_some(v)
}

/// The phrase in Claude Code's notice for a result over its MCP output cap (observed on
/// 2.1.330: a plain string of about 1.2 KB, in place of the result).
const HOST_CAP_PHRASE: &str = "exceeds maximum allowed tokens";

/// Whether `resp` is the host's cap notice rather than a tool result: a short plain string with
/// the notice's observed start and its two fixed phrases.
fn is_host_cap_notice(resp: &Value) -> bool {
    resp.as_str().is_some_and(|s| {
        s.len() <= 4096
            && s.starts_with("Error: result (")
            && s.contains(HOST_CAP_PHRASE)
            && s.contains("Output has been saved to")
    })
}

/// Shape an MCP `tool_response`, or say why it passes through, with the size in bytes of the
/// whole `tool_response` (what the event log records).
pub fn shape_response(
    resp: &Value,
    cfg: &ShapeConfig,
    handle: &str,
) -> Result<McpShape, (McpSkip, usize)> {
    shape_inner(resp, cfg, handle).map_err(|(skip, _)| (skip, value_bytes(resp)))
}

fn shape_inner(
    resp: &Value,
    cfg: &ShapeConfig,
    handle: &str,
) -> Result<McpShape, (McpSkip, usize)> {
    if is_host_cap_notice(resp) {
        return Err((McpSkip::HostTruncated, value_bytes(resp)));
    }
    // A result serialized into a string: shape what it holds, return it serialized again.
    if let Some(inner) = resp.as_str().and_then(serialized_result) {
        let mut shaped = shape_inner(&inner, cfg, handle)?;
        shaped.replacement = Value::String(shaped.replacement.to_string());
        shaped.orig_bytes = value_bytes(resp);
        shaped.new_bytes = value_bytes(&shaped.replacement);
        if !gains(cfg, shaped.orig_bytes, shaped.new_bytes) {
            return Err((McpSkip::NoGain, shaped.orig_bytes));
        }
        return Ok(shaped);
    }
    let (container, raw, blocks) = result_text(resp)?;
    let bytes = raw.len();
    let raw_tokens = cfg.est_tokens(bytes);
    if raw.trim().is_empty() {
        return Err((McpSkip::Empty, bytes));
    }
    if raw.contains('\0') {
        return Err((McpSkip::NonText, bytes));
    }
    if raw_tokens < cfg.mcp_threshold_tokens {
        return Err((McpSkip::Small, bytes));
    }
    let (text, format, stats, passes) = match parse_json(&raw) {
        Some(v) => {
            let (t, s, p) = shape_json(&v, bytes, raw_tokens, cfg, handle);
            (t, Format::Json, s, p)
        }
        None => {
            let (t, s) = shape_text(&raw, raw_tokens, cfg, handle);
            (t, Format::Text, s, 0)
        }
    };
    if text.len() as f64 > bytes as f64 * (1.0 - cfg.mcp_min_saving) {
        return Err((McpSkip::NoGain, bytes));
    }
    let replacement = match container {
        Container::Str => Value::String(text.clone()),
        Container::Blocks => json!([text_block(&resp[0], &text)]),
        Container::Object => {
            let mut r = resp.clone();
            r["content"] = json!([text_block(&resp["content"][0], &text)]);
            r
        }
    };
    let orig_bytes = value_bytes(resp);
    let new_bytes = value_bytes(&replacement);
    if !gains(cfg, orig_bytes, new_bytes) {
        return Err((McpSkip::NoGain, orig_bytes));
    }
    Ok(McpShape {
        replacement,
        raw,
        text,
        format,
        blocks,
        raw_tokens,
        stats,
        passes,
        orig_bytes,
        new_bytes,
    })
}

/// The first original block with its text replaced (keeps fields such as `annotations`).
fn text_block(first: &Value, text: &str) -> Value {
    let mut b = first.clone();
    b["text"] = json!(text);
    b
}

/// JSON only when the whole text is one object or array.
fn parse_json(raw: &str) -> Option<Value> {
    let t = raw.trim_start();
    if !(t.starts_with('{') || t.starts_with('[')) {
        return None;
    }
    serde_json::from_str::<Value>(raw)
        .ok()
        .filter(|v| (v.is_object() || v.is_array()) && numbers_round_trip(raw, v))
}

/// Whether every number in `raw` is written back exactly as it was. serde_json parses numbers
/// into `u64`/`i64`/`f64`, so `1.10`, `1e2` or an integer past 64 bits would come out changed
/// (`1.1`, `100.0`, `1.2e23`) and unmarked; such a result is shaped as text instead.
fn numbers_round_trip(raw: &str, v: &Value) -> bool {
    let mut written = Vec::new();
    collect_numbers(v, &mut written);
    let mut literals = number_literals(raw);
    if literals.len() != written.len() {
        return false;
    }
    // Compared as multisets: object key order may differ between builds (`preserve_order`).
    literals.sort_unstable();
    written.sort_unstable();
    literals == written
}

fn collect_numbers(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::Number(n) => out.push(n.to_string()),
        Value::Array(a) => a.iter().for_each(|x| collect_numbers(x, out)),
        Value::Object(m) => m.values().for_each(|x| collect_numbers(x, out)),
        _ => {}
    }
}

/// The number literals of a JSON text, outside strings, in order.
fn number_literals(raw: &str) -> Vec<String> {
    let b = raw.as_bytes();
    let (mut out, mut i, mut in_str) = (Vec::new(), 0, false);
    while i < b.len() {
        let c = b[i];
        if in_str {
            match c {
                b'\\' => i += 1,
                b'"' => in_str = false,
                _ => {}
            }
            i += 1;
        } else if c == b'"' {
            in_str = true;
            i += 1;
        } else if c == b'-' || c.is_ascii_digit() {
            let start = i;
            while i < b.len() && matches!(b[i], b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E') {
                i += 1;
            }
            out.push(raw[start..i].to_owned());
        } else {
            i += 1;
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Limits {
    items: usize,
    string: usize,
    keys: usize,
    depth: usize,
}

impl Limits {
    fn first(cfg: &ShapeConfig) -> Self {
        Self {
            items: cfg.mcp_max_array_items.max(1),
            string: cfg.mcp_max_string_bytes.max(16),
            keys: cfg.mcp_max_object_keys.max(1),
            depth: cfg.mcp_max_depth.max(1),
        }
    }

    /// Halve each limit down to a floor, never above its current value.
    fn tighter(self) -> Self {
        let t = |cur: usize, div: usize, floor: usize| (cur / div).max(floor).min(cur);
        Self {
            items: t(self.items, 2, 3),
            string: t(self.string, 2, 80),
            keys: t(self.keys, 2, 8),
            depth: self.depth.saturating_sub(1).max(3).min(self.depth),
        }
    }
}

/// One step of a path into a JSON value.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Seg {
    Key(String),
    Idx(usize),
}

/// Path and length of the longest string in `v`.
fn longest_string(v: &Value) -> Option<(Vec<Seg>, usize)> {
    fn walk(v: &Value, path: &mut Vec<Seg>, best: &mut Option<(Vec<Seg>, usize)>) {
        match v {
            Value::String(s) if best.as_ref().is_none_or(|(_, l)| s.len() > *l) => {
                *best = Some((path.clone(), s.len()));
            }
            Value::Array(a) => {
                for (i, x) in a.iter().enumerate() {
                    path.push(Seg::Idx(i));
                    walk(x, path, best);
                    path.pop();
                }
            }
            Value::Object(m) => {
                for (k, x) in m {
                    path.push(Seg::Key(k.clone()));
                    walk(x, path, best);
                    path.pop();
                }
            }
            _ => {}
        }
    }
    let mut best = None;
    walk(v, &mut Vec::new(), &mut best);
    best
}

fn get_mut<'a>(v: &'a mut Value, path: &[Seg]) -> Option<&'a mut Value> {
    path.iter().try_fold(v, |cur, seg| match (seg, cur) {
        (Seg::Key(k), Value::Object(m)) => m.get_mut(k),
        (Seg::Idx(i), Value::Array(a)) => a.get_mut(*i),
        _ => None,
    })
}

/// A string that holds at least half of the result's bytes is the result's real content
/// (Markdown or code wrapped in JSON). Cutting it to the string limit would leave the model a
/// few hundred bytes, so it gets the text treatment instead: head plus heading outline.
fn shape_dominant_string(
    v: &Value,
    raw_bytes: usize,
    cfg: &ShapeConfig,
    handle: &str,
) -> Option<(Value, Vec<Seg>, PruneStats)> {
    let (path, len) = longest_string(v)?;
    // Short enough to survive the string limit: the ordinary pruning keeps it whole.
    if len * 2 < raw_bytes || len <= cfg.mcp_max_string_bytes.max(16) {
        return None;
    }
    // Fits in the text head: keep it verbatim and exempt it from cuts.
    if len <= cfg.mcp_text_head_bytes {
        return Some((v.clone(), path, PruneStats::default()));
    }
    let mut out = v.clone();
    let slot = get_mut(&mut out, &path)?;
    let text = slot.as_str()?.to_owned();
    let h = head_outline(&text, cfg);
    *slot = Value::String(format!(
        "{MARK} Long text ({} lines): {}; line numbers below count within this text. Full original: `aaes show {handle}` (add --grep pattern).\n{}",
        h.total_lines, h.shown, h.body
    ));
    Some((out, path, h.stats))
}

fn shape_json(
    v: &Value,
    raw_bytes: usize,
    raw_tokens: usize,
    cfg: &ShapeConfig,
    handle: &str,
) -> (String, PruneStats, usize) {
    let dominant = shape_dominant_string(v, raw_bytes, cfg, handle);
    let (v, keep, text_stats) = match &dominant {
        Some((d, path, st)) => (d, Some(path.as_slice()), *st),
        None => (v, None, PruneStats::default()),
    };
    let mut lim = Limits::first(cfg);
    let mut passes = 0;
    let (body, mut stats) = loop {
        passes += 1;
        let mut st = PruneStats::default();
        let pruned = prune(v, 0, &lim, &mut st, &mut Vec::new(), keep);
        let body = serde_json::to_string(&pruned).unwrap_or_default();
        let next = lim.tighter();
        if cfg.est_tokens(body.len()) <= cfg.mcp_target_tokens
            || next == lim
            || passes >= MAX_PASSES
        {
            break (body, st);
        }
        lim = next;
    };
    stats.lines_omitted = text_stats.lines_omitted;
    stats.bytes_cut += text_stats.bytes_cut;
    let text = format!(
        "{MARK} Large MCP result (JSON, ~{raw_tokens} tokens), shortened: arrays keep their first {} items, objects {} keys, strings {} bytes, nesting {} levels. Each cut is marked {MARK} with exact counts. Full original: `aaes show {handle}`.\n{body}",
        lim.items, lim.keys, lim.string, lim.depth
    );
    (text, stats, passes)
}

/// `keep`: the path of a string already shaped as text ([`shape_dominant_string`]). It is not
/// cut again, and the containers on its way are not summarised or capped away.
fn prune(
    v: &Value,
    depth: usize,
    lim: &Limits,
    st: &mut PruneStats,
    path: &mut Vec<Seg>,
    keep: Option<&[Seg]>,
) -> Value {
    let on_path = keep.is_some_and(|k| k.starts_with(path));
    match v {
        Value::Array(a) => {
            if depth >= lim.depth && !on_path {
                st.depth_cut += 1;
                return json!(format!("{MARK} array of {} items", a.len()));
            }
            // The kept string's item stays, after the first items.
            let kept_idx = keep
                .filter(|_| on_path)
                .and_then(|k| match k.get(path.len()) {
                    Some(Seg::Idx(i)) if *i >= lim.items => Some(*i),
                    _ => None,
                });
            let n = a.len().min(lim.items);
            let mut out = Vec::new();
            for i in (0..n).chain(kept_idx) {
                path.push(Seg::Idx(i));
                out.push(prune(&a[i], depth + 1, lim, st, path, keep));
                path.pop();
            }
            if a.len() > out.len() {
                st.arrays_capped += 1;
                st.items_omitted += a.len() - out.len();
                out.push(json!(format!(
                    "{MARK} {} more items, {} in total",
                    a.len() - out.len(),
                    a.len()
                )));
            }
            Value::Array(out)
        }
        Value::Object(m) => {
            if depth >= lim.depth && !on_path {
                st.depth_cut += 1;
                let names: Vec<&str> = m.keys().take(5).map(String::as_str).collect();
                return json!(format!(
                    "{MARK} object with {} keys: {}{}",
                    m.len(),
                    names.join(", "),
                    if m.len() > 5 { ", ..." } else { "" }
                ));
            }
            let kept_key = keep
                .filter(|_| on_path)
                .and_then(|k| match k.get(path.len()) {
                    Some(Seg::Key(key)) => Some(key.as_str()),
                    _ => None,
                });
            let mut out = Map::new();
            for (i, (k, x)) in m.iter().enumerate() {
                if i < lim.keys || kept_key == Some(k.as_str()) {
                    path.push(Seg::Key(k.clone()));
                    out.insert(k.clone(), prune(x, depth + 1, lim, st, path, keep));
                    path.pop();
                }
            }
            if m.len() > out.len() {
                st.objects_capped += 1;
                st.keys_omitted += m.len() - out.len();
                // Never overwrite a tool's own key of the same name.
                let mut note = format!("{MARK} omitted");
                while m.contains_key(&note) || out.contains_key(&note) {
                    note.push('_');
                }
                out.insert(
                    note,
                    json!(format!(
                        "{} more keys, {} in total",
                        m.len() - out.len(),
                        m.len()
                    )),
                );
            }
            Value::Object(out)
        }
        Value::String(s) if s.len() > lim.string && keep != Some(path.as_slice()) => {
            let cut = floor_char_boundary(s, lim.string);
            st.strings_cut += 1;
            st.bytes_cut += s.len() - cut;
            json!(format!("{}... {MARK} +{} bytes", &s[..cut], s.len() - cut))
        }
        other => other.clone(),
    }
}

/// Largest index `<= i` on a UTF-8 character boundary (`str::floor_char_boundary` is newer than
/// the MSRV).
fn floor_char_boundary(s: &str, i: usize) -> usize {
    if i >= s.len() {
        return s.len();
    }
    (0..=i).rev().find(|&j| s.is_char_boundary(j)).unwrap_or(0)
}

/// A Markdown heading at the start of the line (`# ...` to `###### ...`).
fn is_heading(line: &str) -> bool {
    let hashes = line.bytes().take_while(|&b| b == b'#').count();
    (1..=6).contains(&hashes) && line[hashes..].starts_with(' ')
}

/// The first lines of a text and an outline of the headings in the rest.
struct HeadOutline {
    /// Head lines, then the heading outline (if any); ends with a newline.
    body: String,
    /// What the head shows, e.g. "lines 1-80 below, the other 520 omitted".
    shown: String,
    total_lines: usize,
    stats: PruneStats,
}

fn head_outline(raw: &str, cfg: &ShapeConfig) -> HeadOutline {
    let total_lines = raw.lines().count();
    let budget = cfg.mcp_text_head_bytes.max(1);
    let mut body = String::new();
    let mut head_lines = 0;
    for line in raw.split_inclusive('\n') {
        if body.len() + line.len() > budget {
            break;
        }
        body.push_str(line);
        head_lines += 1;
    }
    let mut stats = PruneStats {
        lines_omitted: total_lines - head_lines,
        ..PruneStats::default()
    };
    let shown = if head_lines == 0 {
        // One line longer than the whole budget: show its start.
        let cut = floor_char_boundary(raw, budget);
        body.push_str(&raw[..cut]);
        stats.bytes_cut = raw.len() - cut;
        format!("the first {cut} of {} bytes below", raw.len())
    } else {
        format!(
            "lines 1-{head_lines} below, the other {} omitted",
            total_lines - head_lines
        )
    };
    if !body.ends_with('\n') {
        body.push('\n');
    }
    let headings: Vec<(usize, &str)> = raw
        .lines()
        .enumerate()
        .skip(head_lines.max(1))
        .filter(|(_, l)| is_heading(l))
        .collect();
    if !headings.is_empty() {
        body.push_str(&format!("{MARK} Headings in the omitted lines:\n"));
        for (i, l) in headings.iter().take(TEXT_OUTLINE_MAX) {
            let l = l.trim_end();
            let cut = floor_char_boundary(l, TEXT_OUTLINE_LINE_BYTES);
            body.push_str(&format!("  {}  {}\n", i + 1, &l[..cut]));
        }
        if headings.len() > TEXT_OUTLINE_MAX {
            body.push_str(&format!(
                "  ({} more headings)\n",
                headings.len() - TEXT_OUTLINE_MAX
            ));
        }
    }
    HeadOutline {
        body,
        shown,
        total_lines,
        stats,
    }
}

fn shape_text(
    raw: &str,
    raw_tokens: usize,
    cfg: &ShapeConfig,
    handle: &str,
) -> (String, PruneStats) {
    let h = head_outline(raw, cfg);
    let text = format!(
        "{MARK} Large MCP result (text, ~{raw_tokens} tokens, {} lines): {}; heading line numbers count in the full original. Full original: `aaes show {handle}` (add --lines a-b or --grep pattern).\n{}",
        h.total_lines, h.shown, h.body
    );
    (text, h.stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    const H: &str = "h_aaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn cfg() -> ShapeConfig {
        ShapeConfig::default()
    }

    fn blocks(text: &str) -> Value {
        json!([{ "type": "text", "text": text }])
    }

    /// A code-graph-like answer: an array of symbol records with source snippets.
    fn symbols(n: usize) -> String {
        let items: Vec<Value> = (0..n)
            .map(|i| {
                json!({
                    "name": format!("Symbol{i}"),
                    "kind": "function",
                    "file": format!("src/module{}/file{i}.rs", i % 7),
                    "range": { "start": i * 10 + 1, "end": i * 10 + 9 },
                    "source": format!("fn symbol_{i}(input: &Input) -> Output {{\n{}}}\n", "    let value = compute(input);\n".repeat(12)),
                    "callers": (0..6).map(|c| format!("caller_{i}_{c}")).collect::<Vec<_>>(),
                })
            })
            .collect();
        serde_json::to_string_pretty(&json!({ "query": "compute", "results": items })).unwrap()
    }

    /// The JSON body of a shaped JSON result (after the header line).
    fn body(text: &str) -> Value {
        let (header, body) = text.split_once('\n').unwrap();
        assert!(header.starts_with(MARK), "{header}");
        serde_json::from_str(body).expect("shaped body is valid JSON")
    }

    #[test]
    fn json_array_in_object_is_capped_with_exact_counts_and_handle() {
        let raw = symbols(150);
        let s = shape_response(&blocks(&raw), &cfg(), H).unwrap();
        assert_eq!(s.format, Format::Json);
        assert_eq!(s.raw, raw, "full original kept for the store");
        assert!(s.text.contains(&format!("`aaes show {H}`")));
        let v = body(&s.text);
        let results = v["results"].as_array().unwrap();
        let note = results.last().unwrap().as_str().unwrap();
        assert!(
            note.starts_with(MARK) && note.ends_with("150 in total"),
            "{note}"
        );
        let kept = results.len() - 1;
        assert!((3..150).contains(&kept));
        assert_eq!(
            note,
            format!("{MARK} {} more items, 150 in total", 150 - kept)
        );
        assert_eq!(v["query"], "compute", "scalars kept");
        assert_eq!(results[0]["name"], "Symbol0", "head items kept in order");
        assert!(s.stats.items_omitted >= 150 - kept);
        assert!(cfg().est_tokens(s.text.len()) < s.raw_tokens / 3);
        assert_eq!(s.replacement, json!([{ "type": "text", "text": s.text }]));
    }

    #[test]
    fn top_level_array_and_tightening_reach_the_target() {
        let raw = serde_json::to_string(&json!(
            (0..400)
                .map(|i| json!({ "id": i, "body": "x".repeat(900) }))
                .collect::<Vec<_>>()
        ))
        .unwrap();
        let s = shape_response(&Value::String(raw.clone()), &cfg(), H).unwrap();
        assert!(s.passes > 1, "first limits too loose for the target");
        assert!(cfg().est_tokens(s.text.len()) <= cfg().mcp_target_tokens + 100);
        let v = body(&s.text);
        let a = v.as_array().unwrap();
        assert!(
            a.last()
                .unwrap()
                .as_str()
                .unwrap()
                .ends_with("400 in total")
        );
        // Long strings are cut on the left, with the exact number of bytes cut.
        let b = a[0]["body"].as_str().unwrap();
        assert!(
            b.starts_with("xxx") && b.contains(&format!("{MARK} +")),
            "{b}"
        );
        // String container in, string container out.
        assert!(s.replacement.is_string());
    }

    #[test]
    fn deep_nesting_is_summarised_with_key_names() {
        let mut v = json!({ "leaf": "x".repeat(50) });
        for i in 0..12 {
            v = json!({ format!("level{i}"): v, "pad": "y".repeat(800) });
        }
        let raw = serde_json::to_string(&Value::Array(vec![v; 12])).unwrap();
        let s = shape_response(&blocks(&raw), &cfg(), H).unwrap();
        assert!(s.stats.depth_cut > 0);
        assert!(
            s.text.contains(&format!("{MARK} object with 2 keys: ")),
            "{}",
            s.text
        );
        body(&s.text);
    }

    #[test]
    fn object_with_many_keys_is_capped() {
        let m: Map<String, Value> = (0..300)
            .map(|i| (format!("key{i:03}"), json!("v".repeat(60))))
            .collect();
        let raw = serde_json::to_string(&Value::Object(m)).unwrap();
        let s = shape_response(&blocks(&raw), &cfg(), H).unwrap();
        let v = body(&s.text);
        let note = v[format!("{MARK} omitted")].as_str().unwrap();
        assert!(note.ends_with("300 in total"), "{note}");
        assert_eq!(s.stats.objects_capped, 1);
    }

    #[test]
    fn multibyte_strings_are_cut_on_char_boundaries() {
        let raw = serde_json::to_string(&json!(vec!["é😀".repeat(400); 20])).unwrap();
        let s = shape_response(&blocks(&raw), &cfg(), H).unwrap();
        body(&s.text); // valid UTF-8 and JSON
        assert!(s.stats.strings_cut > 0);
    }

    #[test]
    fn text_keeps_head_and_lists_omitted_headings() {
        let mut raw = String::from("# Report\n");
        for sec in 0..30 {
            raw.push_str(&format!("## Section {sec}\n"));
            for l in 0..20 {
                raw.push_str(&format!(
                    "line {l} of section {sec} with some padding text\n"
                ));
            }
        }
        let s = shape_response(&blocks(&raw), &cfg(), H).unwrap();
        assert_eq!(s.format, Format::Text);
        let total = raw.lines().count();
        assert!(s.text.starts_with(&format!(
            "{MARK} Large MCP result (text, ~{} tokens, {total} lines): lines 1-",
            s.raw_tokens
        )));
        assert!(
            s.text
                .contains("# Report\n## Section 0\nline 0 of section 0")
        );
        assert!(s.text.contains(&format!("`aaes show {H}`")));
        // Line numbers point into the full original.
        let last = raw.lines().position(|l| l == "## Section 29").unwrap() + 1;
        assert!(
            s.text.contains(&format!("  {last}  ## Section 29\n")),
            "{}",
            s.text
        );
        assert!(s.stats.lines_omitted > 0);
        assert!(s.text.len() < raw.len() / 2);
    }

    #[test]
    fn one_giant_line_shows_its_start() {
        let raw = "word ".repeat(5_000);
        let s = shape_response(&blocks(&raw), &cfg(), H).unwrap();
        assert!(
            s.text.contains("the first 3600 of 25000 bytes below"),
            "{}",
            s.text
        );
    }

    #[test]
    fn invalid_json_is_treated_as_text() {
        let raw = format!("{{ not json {}", "z ".repeat(5_000));
        assert_eq!(
            shape_response(&blocks(&raw), &cfg(), H).unwrap().format,
            Format::Text
        );
    }

    #[test]
    fn pass_through_cases() {
        let c = cfg();
        let reason = |v: Value| shape_response(&v, &c, H).unwrap_err().0;
        let big = symbols(150);
        // Below the threshold.
        assert_eq!(reason(blocks("{\"ok\": true}")), McpSkip::Small);
        // Errors are never shaped, however large.
        assert_eq!(
            reason(json!({ "content": [{ "type": "text", "text": big }], "isError": true })),
            McpSkip::Error
        );
        // Any non-text block: pass the whole result through.
        assert_eq!(
            reason(json!([
                { "type": "text", "text": big },
                { "type": "image", "data": "iVBORw0KGgo=", "mimeType": "image/png" }
            ])),
            McpSkip::NonText
        );
        assert_eq!(reason(blocks(&format!("{big}\0"))), McpSkip::NonText);
        assert_eq!(reason(json!([])), McpSkip::Empty);
        assert_eq!(reason(blocks("   \n")), McpSkip::Empty);
        assert_eq!(reason(json!({ "result": big })), McpSkip::UnknownShape);
        assert_eq!(reason(json!(42)), McpSkip::UnknownShape);
        // Nothing to cut: few short keys.
        let flat = serde_json::to_string(&json!({ "a": "q".repeat(9_000) })).unwrap();
        let loose = ShapeConfig {
            mcp_max_string_bytes: 100_000,
            mcp_target_tokens: 100_000,
            mcp_text_head_bytes: 100_000,
            ..ShapeConfig::default()
        };
        assert_eq!(
            shape_response(&blocks(&flat), &loose, H).unwrap_err().0,
            McpSkip::NoGain
        );
    }

    #[test]
    fn object_container_keeps_its_other_fields() {
        let raw = symbols(150);
        let resp = json!({
            "content": [{ "type": "text", "text": raw, "annotations": { "audience": ["assistant"] } }],
            "isError": false,
            "_meta": { "server": "example" }
        });
        let s = shape_response(&resp, &cfg(), H).unwrap();
        assert_eq!(s.replacement["isError"], false);
        assert_eq!(s.replacement["_meta"], resp["_meta"]);
        assert_eq!(
            s.replacement["content"][0]["annotations"]["audience"][0],
            "assistant"
        );
        assert_eq!(s.replacement["content"][0]["text"], json!(s.text));
    }

    #[test]
    fn untouched_structured_content_counts_against_the_saving() {
        let raw = symbols(150);
        // A large `structuredContent` is copied unchanged: the whole replacement saves nothing.
        let big = json!({
            "content": [{ "type": "text", "text": raw }],
            "structuredContent": { "x": "y".repeat(raw.len() * 4) }
        });
        let (skip, bytes) = shape_response(&big, &cfg(), H).unwrap_err();
        assert_eq!(skip, McpSkip::NoGain);
        assert_eq!(bytes, big.to_string().len());

        // A small one: shaped, and the byte counts cover the whole response.
        let small = json!({
            "content": [{ "type": "text", "text": raw }],
            "structuredContent": { "count": 150 }
        });
        let s = shape_response(&small, &cfg(), H).unwrap();
        assert_eq!(
            s.replacement["structuredContent"],
            small["structuredContent"]
        );
        assert_eq!(s.orig_bytes, small.to_string().len());
        assert_eq!(s.new_bytes, s.replacement.to_string().len());
        assert!(s.new_bytes < s.orig_bytes / 2);
    }

    #[test]
    fn mid_size_dominant_string_is_kept_whole_with_a_low_threshold() {
        // 2 KB of text: above the 600-byte string limit, below the 3600-byte text head.
        let doc = "word ".repeat(400);
        let raw = serde_json::to_string(&json!({
            "doc": doc,
            "items": (0..40).map(|i| format!("item_{i:03}")).collect::<Vec<_>>(),
        }))
        .unwrap();
        let low = ShapeConfig {
            mcp_threshold_tokens: 300,
            mcp_target_tokens: 100,
            mcp_min_saving: 0.0,
            ..cfg()
        };
        let s = shape_response(&blocks(&raw), &low, H).unwrap();
        let v = body(&s.text);
        assert_eq!(v["doc"], json!(doc), "not cut to the string limit");
        assert_eq!(s.stats.strings_cut, 0);
        assert!(v["items"].as_array().unwrap().len() < 40);
    }

    #[test]
    fn host_cap_notice_passes_through_as_host_truncated() {
        // Claude Code 2.1.330 wording (synthetic numbers and path).
        let notice = "Error: result (65,945 characters across 1,812 lines) exceeds maximum allowed tokens. Output has been saved to /home/user/.claude/projects/-repo/c-mcp-cap/tool-results/mcp-example-tool-1765360000000-k3x9qa.txt.\nFormat: Plain text\n- For targeted searches (find a line, locate a string): use grep on the file directly.\n- For analysis or summarization that requires reading the full content: read /home/user/.claude/projects/-repo/c-mcp-cap/tool-results/mcp-example-tool-1765360000000-k3x9qa.txt in chunks of ~400 lines using offset/limit until you have read 100% of it.\n- If the Agent tool is available, do this inside a subagent so the full output stays out of your main context. Give it the instruction above verbatim, and be explicit about what it must return — e.g. \"Read /home/user/.claude/projects/-repo/c-mcp-cap/tool-results/mcp-example-tool-1765360000000-k3x9qa.txt in chunks of ~400 lines using offset/limit until you have read all 1,812 lines, then summarize and quote any key findings verbatim.\" A vague \"summarize this\" may lose detail.";
        let low = ShapeConfig {
            mcp_threshold_tokens: 1,
            ..cfg()
        };
        assert_eq!(
            shape_response(&json!(notice), &low, H).unwrap_err().0,
            McpSkip::HostTruncated
        );
        // Ordinary text quoting the phrase is not the notice.
        let quote = format!(
            "# Notes\nThe server said: result exceeds maximum allowed tokens.\n{}",
            "more text\n".repeat(30)
        );
        assert_ne!(
            shape_response(&json!(quote), &low, H).unwrap_err().0,
            McpSkip::HostTruncated
        );
        // The same words inside a large block result are tool content, not the notice.
        let mut raw = symbols(150);
        raw.push_str(notice);
        assert!(shape_response(&blocks(&raw), &cfg(), H).is_ok());
    }

    #[test]
    fn numbers_that_would_change_make_the_result_text() {
        // Integers past 64 bits, trailing zeros and exponents would be rewritten by serde_json.
        for odd in ["123456789012345678901234", "1.10", "1e2", "-0"] {
            let raw = format!(
                "{{\"id\": {odd}, \"rows\": {}}}",
                serde_json::to_string(
                    &(0..1500)
                        .map(|i| format!("row {i} padding"))
                        .collect::<Vec<_>>()
                )
                .unwrap()
            );
            let s = shape_response(&blocks(&raw), &cfg(), H).unwrap();
            assert_eq!(s.format, Format::Text, "{odd}");
            assert!(
                s.text.contains(&format!("\"id\": {odd}")),
                "{odd} kept verbatim"
            );
        }
        // Numbers that round-trip keep the JSON path; strings that look like numbers don't count.
        let raw = format!(
            "{{\"id\": 42, \"f\": 1.5, \"neg\": -7, \"s\": \"1e2 and -0\", \"rows\": {}}}",
            serde_json::to_string(
                &(0..1500)
                    .map(|i| format!("row {i} padding"))
                    .collect::<Vec<_>>()
            )
            .unwrap()
        );
        let s = shape_response(&blocks(&raw), &cfg(), H).unwrap();
        assert_eq!(s.format, Format::Json);
        let v = body(&s.text);
        assert_eq!(
            (v["id"].clone(), v["f"].clone(), v["neg"].clone()),
            (json!(42), json!(1.5), json!(-7))
        );
    }

    #[test]
    fn a_wrapper_with_odd_numbers_is_not_unwrapped() {
        let md = markdown(30);
        let wrapper = format!(
            "{{\"content\":[{{\"type\":\"text\",\"text\":{}}}],\"structuredContent\":{{\"price\":1.10,\"id\":123456789012345678901234}}}}",
            serde_json::to_string(&md).unwrap()
        );
        let s = shape_response(&json!(wrapper), &cfg(), H).unwrap();
        // Shaped as the string it is (text), not unwrapped and re-serialized.
        assert_eq!(s.format, Format::Text);
        assert_eq!(s.raw, wrapper);
        assert!(!s.text.contains("1.2345678901234567e+23"));
    }

    #[test]
    fn pass_through_sizes_are_whole_response_sizes() {
        let resp = json!({
            "content": [{ "type": "text", "text": "small" }],
            "structuredContent": { "x": "y".repeat(100_000) }
        });
        let (skip, bytes) = shape_response(&resp, &cfg(), H).unwrap_err();
        assert_eq!(skip, McpSkip::Small);
        assert_eq!(bytes, resp.to_string().len());
        // A serialized result reports the outer string's size.
        let inner = json!([{ "type": "text", "text": "small" }]).to_string();
        let (_, bytes) = shape_response(&json!(inner), &cfg(), H).unwrap_err();
        assert_eq!(bytes, inner.len());
    }

    #[test]
    fn tool_json_with_a_content_key_is_not_a_wrapper() {
        let rows: Vec<Value> = (0..400)
            .map(|i| json!({ "row": i, "name": format!("n{i}") }))
            .collect();
        // An empty `content` array next to data.
        let data = json!({ "content": [], "rows": rows }).to_string();
        let s = shape_response(&json!(data), &cfg(), H).unwrap();
        assert_eq!(s.format, Format::Json);
        assert!(s.raw.contains("\"rows\""), "the whole JSON is the result");
        // Text blocks under `content`, but with a foreign key beside them.
        let data =
            json!({ "content": [{ "type": "text", "text": "hi" }], "rows": rows }).to_string();
        let s = shape_response(&json!(data), &cfg(), H).unwrap();
        assert!(s.raw.contains("\"rows\""));
    }

    #[test]
    fn a_tools_own_omitted_key_is_not_overwritten() {
        let mut m: Map<String, Value> = Map::new();
        m.insert(format!("{MARK} omitted"), json!("ORIGINAL VALUE"));
        for i in 0..300 {
            m.insert(
                format!("k{i:03}"),
                json!(format!("value {i} with padding text")),
            );
        }
        let raw = serde_json::to_string(&Value::Object(m)).unwrap();
        let s = shape_response(&blocks(&raw), &cfg(), H).unwrap();
        let v = body(&s.text);
        let obj = v.as_object().unwrap();
        if let Some(orig) = obj.get(&format!("{MARK} omitted")) {
            assert_eq!(orig, "ORIGINAL VALUE");
        }
        let note = obj
            .iter()
            .find(|(k, _)| k.starts_with(&format!("{MARK} omitted_")))
            .expect("note under a unique key");
        assert!(
            note.1.as_str().unwrap().ends_with("301 in total"),
            "{note:?}"
        );
    }

    #[test]
    fn multiple_text_blocks_are_joined_into_one() {
        let half = symbols(80);
        let resp = json!([{ "type": "text", "text": half }, { "type": "text", "text": half }]);
        let s = shape_response(&resp, &cfg(), H).unwrap();
        assert_eq!(s.blocks, 2);
        assert_eq!(s.raw, format!("{half}\n{half}"));
        assert_eq!(
            s.format,
            Format::Text,
            "two JSON documents are not one JSON value"
        );
        assert_eq!(s.replacement.as_array().unwrap().len(), 1);
    }

    #[test]
    fn output_is_deterministic() {
        let raw = symbols(150);
        let a = shape_response(&blocks(&raw), &cfg(), H).unwrap();
        let b = shape_response(&blocks(&raw), &cfg(), H).unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn server_names() {
        assert_eq!(server_of("mcp__codegraph__explore"), Some("codegraph"));
        assert_eq!(
            server_of("mcp__plugin_bio_c-trials__search"),
            Some("plugin_bio_c-trials")
        );
        assert_eq!(server_of("mcp__solo"), Some("solo"));
        assert_eq!(server_of("mcp____x"), None);
        assert_eq!(server_of("Read"), None);
    }

    fn markdown(sections: usize) -> String {
        let mut raw = String::from("# Report\n");
        for sec in 0..sections {
            raw.push_str(&format!("## Section {sec}\n"));
            for l in 0..20 {
                raw.push_str(&format!(
                    "line {l} of section {sec} with some padding text\n"
                ));
            }
        }
        raw
    }

    #[test]
    fn json_wrapping_one_long_text_shapes_that_text_like_text() {
        let md = markdown(30);
        let raw = serde_json::to_string(&json!({
            "query": "explain compute",
            "answer": md,
            "related": (0..40).map(|i| format!("symbol_{i}")).collect::<Vec<_>>(),
        }))
        .unwrap();
        let s = shape_response(&blocks(&raw), &cfg(), H).unwrap();
        assert_eq!(s.format, Format::Json);
        let v = body(&s.text);
        let answer = v["answer"].as_str().unwrap();
        // Head plus outline, not a 600-byte cut.
        assert!(
            answer.starts_with(&format!("{MARK} Long text (")),
            "{answer}"
        );
        assert!(answer.contains("# Report\n## Section 0\nline 0 of section 0"));
        assert!(answer.len() > 3_000, "{}", answer.len());
        let last = md.lines().position(|l| l == "## Section 29").unwrap() + 1;
        assert!(
            answer.contains(&format!("  {last}  ## Section 29\n")),
            "{answer}"
        );
        assert!(answer.contains(&format!("`aaes show {H}`")));
        assert!(s.stats.lines_omitted > 0);
        // The rest is still shaped by the JSON rules.
        assert_eq!(v["query"], "explain compute");
        assert!(
            v["related"]
                .as_array()
                .unwrap()
                .last()
                .unwrap()
                .as_str()
                .unwrap()
                .ends_with("40 in total")
        );
        assert!(s.text.len() < raw.len() / 3);
    }

    #[test]
    fn long_text_past_the_item_and_key_limits_is_kept() {
        let md = markdown(30);
        // In item 50 of an array (past 20 items), under a key past the first 50 (sorted or not).
        let mut items: Vec<Value> = (0..60).map(|i| json!({ "id": i })).collect();
        let mut obj: Map<String, Value> = (0..60).map(|i| (format!("k{i:02}"), json!(i))).collect();
        obj.insert("zz_doc".into(), json!(md));
        items[50] = Value::Object(obj);
        let raw = serde_json::to_string(&Value::Array(items)).unwrap();
        let s = shape_response(&blocks(&raw), &cfg(), H).unwrap();
        assert!(s.text.contains("Long text ("), "{}", s.text);
        assert!(s.text.contains("## Section 29"));
        let v = body(&s.text);
        assert!(
            v.as_array()
                .unwrap()
                .last()
                .unwrap()
                .as_str()
                .unwrap()
                .ends_with("60 in total")
        );
    }

    #[test]
    fn serialized_result_in_a_string_is_unwrapped_and_reserialized() {
        let md = markdown(30);
        let inner = json!([{ "type": "text", "text": md }]);
        let s = shape_response(&Value::String(inner.to_string()), &cfg(), H).unwrap();
        assert_eq!(s.format, Format::Text);
        assert_eq!(
            s.raw, md,
            "the stored original is the text, not its wrapper"
        );
        // Still a string, holding the same block structure.
        let back: Value = serde_json::from_str(s.replacement.as_str().unwrap()).unwrap();
        assert_eq!(back[0]["type"], "text");
        assert_eq!(back[0]["text"], json!(s.text));
        assert!(s.text.contains("# Report\n## Section 0"));

        // A serialized CallToolResult with isError still passes through.
        let err = json!({ "content": [{ "type": "text", "text": md }], "isError": true });
        assert_eq!(
            shape_response(&Value::String(err.to_string()), &cfg(), H)
                .unwrap_err()
                .0,
            McpSkip::Error
        );
        // A tool's own JSON array whose items have a non-block `type` is plain JSON, not blocks.
        let own = serde_json::to_string(&json!(
            (0..300).map(|i| json!({ "type": "function", "name": format!("f{i}"), "doc": "d".repeat(50) })).collect::<Vec<_>>()
        ))
        .unwrap();
        let s = shape_response(&Value::String(own), &cfg(), H).unwrap();
        assert_eq!(s.format, Format::Json);
        assert!(s.replacement.as_str().unwrap().starts_with(MARK));
    }
}
