//! MCP tool-result shaping (M3 prototype, off by default; `docs/design/mcp-output-shaping.md`).
//!
//! The model can pipe and range a shell command's output, but not an MCP result: a large MCP
//! result reaches the context whole. This module shortens one, loss-aware:
//!
//! - **JSON** (the result text parses as an object or array): the structure is kept. Arrays keep
//!   their first items, objects their first keys, strings their first bytes, and deep nesting is
//!   summarised. Every cut is marked with [`MARK`] and states exact counts. If the result is still
//!   over the target size, the limits are tightened and the pass repeated (deterministic).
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
    let size = |v: &Value| match v {
        Value::String(s) => s.len(),
        other => other.to_string().len(),
    };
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

/// Shape an MCP `tool_response`, or say why it passes through (with its size in bytes).
pub fn shape_response(
    resp: &Value,
    cfg: &ShapeConfig,
    handle: &str,
) -> Result<McpShape, (McpSkip, usize)> {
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
            let (t, s, p) = shape_json(&v, raw_tokens, cfg, handle);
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
    Ok(McpShape {
        replacement,
        raw,
        text,
        format,
        blocks,
        raw_tokens,
        stats,
        passes,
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
        .filter(|v| v.is_object() || v.is_array())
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

fn shape_json(
    v: &Value,
    raw_tokens: usize,
    cfg: &ShapeConfig,
    handle: &str,
) -> (String, PruneStats, usize) {
    let mut lim = Limits::first(cfg);
    let mut passes = 0;
    let (body, stats) = loop {
        passes += 1;
        let mut st = PruneStats::default();
        let pruned = prune(v, 0, &lim, &mut st);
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
    let text = format!(
        "{MARK} Large MCP result (JSON, ~{raw_tokens} tokens), shortened: arrays keep their first {} items, objects {} keys, strings {} bytes, nesting {} levels. Each cut is marked {MARK} with exact counts. Full original: `aaes show {handle}`.\n{body}",
        lim.items, lim.keys, lim.string, lim.depth
    );
    (text, stats, passes)
}

fn prune(v: &Value, depth: usize, lim: &Limits, st: &mut PruneStats) -> Value {
    match v {
        Value::Array(a) => {
            if depth >= lim.depth {
                st.depth_cut += 1;
                return json!(format!("{MARK} array of {} items", a.len()));
            }
            let keep = a.len().min(lim.items);
            let mut out: Vec<Value> = a[..keep]
                .iter()
                .map(|x| prune(x, depth + 1, lim, st))
                .collect();
            if a.len() > keep {
                st.arrays_capped += 1;
                st.items_omitted += a.len() - keep;
                out.push(json!(format!(
                    "{MARK} {} more items, {} in total",
                    a.len() - keep,
                    a.len()
                )));
            }
            Value::Array(out)
        }
        Value::Object(m) => {
            if depth >= lim.depth {
                st.depth_cut += 1;
                let names: Vec<&str> = m.keys().take(5).map(String::as_str).collect();
                return json!(format!(
                    "{MARK} object with {} keys: {}{}",
                    m.len(),
                    names.join(", "),
                    if m.len() > 5 { ", ..." } else { "" }
                ));
            }
            let mut out = Map::new();
            for (k, x) in m.iter().take(lim.keys) {
                out.insert(k.clone(), prune(x, depth + 1, lim, st));
            }
            if m.len() > lim.keys {
                st.objects_capped += 1;
                st.keys_omitted += m.len() - lim.keys;
                out.insert(
                    format!("{MARK} omitted"),
                    json!(format!(
                        "{} more keys, {} in total",
                        m.len() - lim.keys,
                        m.len()
                    )),
                );
            }
            Value::Object(out)
        }
        Value::String(s) if s.len() > lim.string => {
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

fn shape_text(
    raw: &str,
    raw_tokens: usize,
    cfg: &ShapeConfig,
    handle: &str,
) -> (String, PruneStats) {
    let total_lines = raw.lines().count();
    let budget = cfg.mcp_text_head_bytes.max(1);
    let mut head = String::new();
    let mut head_lines = 0;
    for line in raw.split_inclusive('\n') {
        if head.len() + line.len() > budget {
            break;
        }
        head.push_str(line);
        head_lines += 1;
    }
    let mut stats = PruneStats {
        lines_omitted: total_lines - head_lines,
        ..PruneStats::default()
    };
    let shown = if head_lines == 0 {
        // One line longer than the whole budget: show its start.
        let cut = floor_char_boundary(raw, budget);
        head.push_str(&raw[..cut]);
        stats.bytes_cut = raw.len() - cut;
        format!("the first {cut} of {} bytes below", raw.len())
    } else {
        format!(
            "lines 1-{head_lines} below, the other {} omitted",
            total_lines - head_lines
        )
    };
    if !head.ends_with('\n') {
        head.push('\n');
    }
    let mut text = format!(
        "{MARK} Large MCP result (text, ~{raw_tokens} tokens, {total_lines} lines): {shown}. Full original: `aaes show {handle}` (add --lines a-b or --grep pattern).\n{head}"
    );
    let headings: Vec<(usize, &str)> = raw
        .lines()
        .enumerate()
        .skip(head_lines.max(1))
        .filter(|(_, l)| is_heading(l))
        .collect();
    if !headings.is_empty() {
        text.push_str(&format!(
            "{MARK} Headings in the omitted lines (line numbers in the full original):\n"
        ));
        for (i, l) in headings.iter().take(TEXT_OUTLINE_MAX) {
            let l = l.trim_end();
            let cut = floor_char_boundary(l, TEXT_OUTLINE_LINE_BYTES);
            text.push_str(&format!("  {}  {}\n", i + 1, &l[..cut]));
        }
        if headings.len() > TEXT_OUTLINE_MAX {
            text.push_str(&format!(
                "  ({} more headings)\n",
                headings.len() - TEXT_OUTLINE_MAX
            ));
        }
    }
    (text, stats)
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
}
