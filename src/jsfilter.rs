use crate::chunks::format_hunks;
use crate::denoise::{format_duration_ms, normalize_cr_overwrites, relativize_path_in_line, strip_ansi};
use crate::error::ApiError;
use crate::history::truncate_head_tail;
use crate::symbols::with_persistent_quickjs;
use crate::types::{home_dir, CLIENT_INLINE_CHARS};
use crate::view::LineMatcher;
use regex_lite::Regex;
use rquickjs::{Function, Object, Value as JsValue};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Instant;

pub const DEFAULT_JS_FILTER_TIMEOUT_MS: u64 = 50;
pub const EXAMPLE_JS_FILTER: &str = include_str!("../filters/example.js");

pub const EMBEDDED_JS_FILTERS: &[(&str, &str)] = &[
    ("cargo.js", include_str!("../filters/cargo.js")),
    ("cpp.js", include_str!("../filters/cpp.js")),
    ("dotnet.js", include_str!("../filters/dotnet.js")),
    ("go.js", include_str!("../filters/go.js")),
    ("jvm.js", include_str!("../filters/jvm.js")),
    ("node.js", include_str!("../filters/node.js")),
    ("powershell.js", include_str!("../filters/powershell.js")),
    ("python.js", include_str!("../filters/python.js")),
    ("builtin.js", include_str!("../filters/builtin.js")),
    ("default.js", include_str!("../filters/default.js")),
];

pub fn sync_embedded_filters_to_dir(dst_dir: &Path, dry_run: bool) -> Result<Vec<String>, ApiError> {
    if !dry_run { fs::create_dir_all(dst_dir)?; }
    let mut copied: Vec<String> = EMBEDDED_JS_FILTERS.iter().filter_map(|(name, src)| {
        let dst = dst_dir.join(name);
        if dst.exists() { return None; }
        if !dry_run { fs::write(&dst, src.as_bytes()).ok()?; }
        Some((*name).to_string())
    }).collect();
    copied.sort();
    Ok(copied)
}

#[derive(Debug, Clone)]
pub struct JsFilterInput {
    pub cmd: String, pub stdout: String, pub stderr: String, pub combined: String,
    pub lines: Vec<String>, pub cwd: String, pub exit_code: i32,
    pub duration_ms: i64, pub builtin: bool, pub max_chars: usize,
}

#[derive(Debug, Clone)]
pub struct JsFilterOutput { pub filter_name: String, pub text: String, pub summary: String, pub truncated: bool }

#[derive(Debug, Clone)]
pub struct JsFilterEntry { pub name: String, pub source: String, pub priority: i64, pub tier: u8 }

fn dir_has_js(dir: &Path) -> bool {
    fs::read_dir(dir).ok().is_some_and(|rd| rd.flatten().any(|e| e.path().extension().and_then(|x| x.to_str()) == Some("js")))
}

pub fn has_custom_js_filters(cwd: &Path) -> bool {
    dir_has_js(&cwd.join(".hush").join("filters")) || home_dir().is_some_and(|h| dir_has_js(&h.join(".hush").join("filters")))
}

fn parse_chunk_entries_json(entries_json: &str) -> Vec<(usize, String)> {
    let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(entries_json) else { return Vec::new() };
    arr.into_iter().filter_map(|item| match item {
        Value::Array(p) if p.len() >= 2 => Some((p[0].as_u64().unwrap_or(0) as usize, p[1].as_str().map(str::to_string).unwrap_or_else(|| p[1].to_string()))),
        Value::Object(o) => Some((o.get("n").or_else(|| o.get("line")).and_then(|v| v.as_u64()).unwrap_or(0) as usize, o.get("t").or_else(|| o.get("text")).and_then(|v| v.as_str()).unwrap_or("").to_string())),
        Value::String(s) => Some((0, s)),
        _ => None,
    }).collect()
}

fn js_host_grep_json(lines_json: &str, pattern: &str, opts_json: &str) -> String {
    let items: Vec<(usize, String)> = match serde_json::from_str::<Value>(lines_json) {
        Ok(Value::Array(arr)) => arr
            .into_iter()
            .enumerate()
            .map(|(i, v)| match v {
                Value::Array(p) if p.len() >= 2 => (
                    p[0].as_u64().unwrap_or((i + 1) as u64) as usize,
                    p[1].as_str().map(str::to_string).unwrap_or_else(|| p[1].to_string()),
                ),
                Value::Object(o) => (
                    o.get("line").or_else(|| o.get("n")).and_then(|n| n.as_u64()).unwrap_or((i + 1) as u64) as usize,
                    o.get("text").or_else(|| o.get("t")).and_then(|t| t.as_str()).unwrap_or("").to_string(),
                ),
                Value::String(s) => (i + 1, s),
                other => (i + 1, other.to_string()),
            })
            .collect(),
        Ok(Value::String(s)) => s.lines().enumerate().map(|(i, l)| (i + 1, l.to_string())).collect(),
        _ => Vec::new(),
    };
    if pattern.is_empty() || items.is_empty() {
        return json!({ "text": "", "count": 0, "matches": [], "truncated": false }).to_string();
    }
    let opts: Value = serde_json::from_str(opts_json).unwrap_or(Value::Null);
    let ctx_n = opts.as_u64()
        .or_else(|| opts.get("context").or_else(|| opts.get("C")).and_then(|v| v.as_u64()))
        .unwrap_or(0) as usize;
    let before = opts.get("before").or_else(|| opts.get("B")).and_then(|v| v.as_u64()).map(|n| n as usize).unwrap_or(ctx_n);
    let after = opts.get("after").or_else(|| opts.get("A")).and_then(|v| v.as_u64()).map(|n| n as usize).unwrap_or(ctx_n);
    let ignore_case = opts.get("ignoreCase").or_else(|| opts.get("ignore_case")).or_else(|| opts.get("i")).and_then(|v| v.as_bool()).unwrap_or(false);
    let fixed = opts.get("fixed").or_else(|| opts.get("F")).and_then(|v| v.as_bool()).unwrap_or(false);
    let invert = opts.get("invert").or_else(|| opts.get("v")).and_then(|v| v.as_bool()).unwrap_or(false);
    let limit = opts.get("limit").or_else(|| opts.get("m")).and_then(|v| v.as_u64()).map(|n| n as usize).unwrap_or(200);
    let max_chars = opts.get("maxChars").or_else(|| opts.get("max_chars")).and_then(|v| v.as_u64()).unwrap_or(0) as usize;
    let total_lines = opts.get("total").and_then(|v| v.as_u64()).map(|n| n as usize).unwrap_or_else(|| {
        items.iter().map(|(n, _)| *n).max().unwrap_or(items.len()).max(items.len())
    });

    let matcher = LineMatcher::new(pattern, ignore_case, fixed);
    let mut hit_indices = Vec::new();
    let mut hit_limited = false;
    for (idx, (_, line)) in items.iter().enumerate() {
        let matched = matcher.is_match(line) ^ invert;
        if matched {
            if limit > 0 && hit_indices.len() >= limit {
                hit_limited = true;
                break;
            }
            hit_indices.push(idx);
        }
    }
    if hit_indices.is_empty() {
        return json!({ "text": "", "count": 0, "matches": [], "truncated": false }).to_string();
    }
    let mut keep = vec![false; items.len()];
    let last_idx = items.len() - 1;
    for &idx in &hit_indices {
        let lo = idx.saturating_sub(before);
        let hi = idx.saturating_add(after).min(last_idx);
        for slot in &mut keep[lo..=hi] {
            *slot = true;
        }
    }
    let entries: Vec<(usize, String)> = items.into_iter().enumerate()
        .filter(|(i, _)| keep[*i])
        .map(|(_, item)| item)
        .collect();
    let matches_json: Vec<Value> = entries.iter().map(|(ln, t)| json!({ "line": ln, "text": t })).collect();
    let (text, hunks_trunc) = format_hunks(&entries, total_lines, max_chars);
    json!({
        "text": text,
        "count": hit_indices.len(),
        "matches": matches_json,
        "truncated": hit_limited || hunks_trunc,
    }).to_string()
}

pub fn eval_single_js_filter(name: &str, source: &str, input: &JsFilterInput, timeout_ms: u64) -> Result<Option<JsFilterOutput>, ApiError> {
    eval_single_js_filter_inner(name, source, input, timeout_ms, false)
}

fn eval_single_js_filter_inner(name: &str, source: &str, input: &JsFilterInput, timeout_ms: u64, forced: bool) -> Result<Option<JsFilterOutput>, ApiError> {
    let cwd_cap = input.cwd.clone();
    with_persistent_quickjs(timeout_ms, |js, is_timed_out| -> Result<Option<JsFilterOutput>, String> {
        let g = js.globals();
        let hush_obj = Object::new(js.clone()).map_err(|e| e.to_string())?;
        hush_obj.set("relpath", Function::new(js.clone(), move |s: String| relativize_path_in_line(&s, &cwd_cap)).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        hush_obj.set("stripAnsi", Function::new(js.clone(), |s: String| strip_ansi(&s)).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        hush_obj.set("truncate", Function::new(js.clone(), |s: String, m: usize| truncate_head_tail(&s, m).0).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        hush_obj.set("__formatChunksJson", Function::new(js.clone(), |ej: String, t: usize, m: usize| {
            let (text, truncated) = format_hunks(&parse_chunk_entries_json(&ej), t, m);
            json!({ "text": text, "truncated": truncated }).to_string()
        }).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        hush_obj.set("__grepJson", Function::new(js.clone(), |lj: String, pat: String, oj: String| {
            js_host_grep_json(&lj, &pat, &oj)
        }).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        g.set("hush", hush_obj).map_err(|e| e.to_string())?;
        let _: JsValue = js.eval(b"hush.formatChunks=function(e,t,m){return JSON.parse(hush.__formatChunksJson(JSON.stringify(e||[]),t||0,m||0));};hush.grep=function(inp,pat,opts){var o=typeof opts==='number'?{context:opts}:(opts||{});var p=pat;if(pat instanceof RegExp){p=pat.source;if(pat.ignoreCase&&o.ignoreCase===undefined&&o.i===undefined){o=Object.assign({},o,{ignoreCase:true});}}return JSON.parse(hush.__grepJson(JSON.stringify(inp==null?'':inp),String(p||''),JSON.stringify(o)));};").map_err(|e| e.to_string())?;
        let heads = extract_command_heads(&input.cmd);
        let commands_json: Vec<Value> = heads.iter().map(|h| json!({ "program": h.program, "raw": h.raw_program, "args": h.args })).collect();
        g.set("__hush_ctx_json", json!({ "cmd": input.cmd, "commands": commands_json, "stdout": input.stdout, "stderr": input.stderr, "combined": input.combined, "lines": input.lines, "cwd": input.cwd, "exit_code": input.exit_code, "duration_ms": input.duration_ms, "builtin": input.builtin, "max_chars": input.max_chars }).to_string()).map_err(|e| e.to_string())?;

        let match_guard = if forced {
            "if(typeof filter!=='function')return null;"
        } else {
            "if(typeof match!=='function'||typeof filter!=='function'||!match(__ctx))return null;"
        };
        let runner = format!(
            "(function(){{\n{source}\nconst __ctx=JSON.parse(__hush_ctx_json);{match_guard}const r=filter(__ctx);if(r==null)return null;if(typeof r==='string')return JSON.stringify({{text:r,summary:'',truncated:false}});return JSON.stringify({{text:String(r.text??''),summary:String(r.summary??''),truncated:Boolean(r.truncated)}});}})();"
        );
        let val: JsValue = js.eval(runner.as_bytes()).map_err(|e| {
            if is_timed_out() { format!("filter '{}' timed out after {}ms", name, timeout_ms) } else { format!("filter '{}' error: {}", name, e) }
        })?;
        let s = val.as_string().and_then(|st| st.to_string().ok()).unwrap_or_default();
        if s.is_empty() { return Ok(None); }
        let p: Value = serde_json::from_str(&s).map_err(|e| e.to_string())?;
        Ok(Some(JsFilterOutput {
            filter_name: name.into(),
            text: p.get("text").and_then(|v| v.as_str()).unwrap_or("").into(),
            summary: p.get("summary").and_then(|v| v.as_str()).unwrap_or("").into(),
            truncated: p.get("truncated").and_then(|v| v.as_bool()).unwrap_or(false),
        }))
    })
}

pub fn parse_js_filter_priority(source: &str) -> i64 {
    let mut in_block = false;
    for raw in source.lines().take(32) {
        let mut line = raw.trim();
        if in_block { if let Some((_, r)) = line.split_once("*/") { in_block = false; line = r.trim(); } else { continue; } }
        if let Some((_, a)) = line.split_once("/*") { if !a.contains("*/") { in_block = true; } continue; }
        let val = line.strip_prefix("//").and_then(|r| r.trim().strip_prefix("@priority")).map(|a| a.trim().trim_start_matches(':').trim())
            .or_else(|| {
                let d = line.strip_prefix("export ").unwrap_or(line).trim();
                let d = d.strip_prefix("const ").or_else(|| d.strip_prefix("let ")).or_else(|| d.strip_prefix("var ")).unwrap_or(d).trim();
                d.strip_prefix("priority").and_then(|r| r.trim().strip_prefix('=')).map(|e| e.split(';').next().unwrap_or("").split("//").next().unwrap_or("").trim())
            });
        if let Some(v) = val {
            if v.eq_ignore_ascii_case("-infinity") { return i64::MIN; }
            if v.eq_ignore_ascii_case("infinity") || v.eq_ignore_ascii_case("+infinity") { return i64::MAX; }
            if let Ok(n) = v.parse::<i64>() { return n; }
        }
    }
    0
}

pub fn collect_js_filters(cwd: &Path) -> Vec<JsFilterEntry> {
    let mut out = Vec::new();
    let mut load = |dir: PathBuf, tier: u8| {
        let Ok(rd) = fs::read_dir(&dir) else { return };
        let mut files: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.extension().and_then(|e| e.to_str()) == Some("js")).collect();
        files.sort();
        for f in files {
            if let Ok(src) = fs::read_to_string(&f) {
                let name = f.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let priority = parse_js_filter_priority(&src);
                out.push(JsFilterEntry { name, source: src, priority, tier });
            }
        }
    };
    load(cwd.join(".hush").join("filters"), 0);
    if let Some(h) = home_dir() { load(h.join(".hush").join("filters"), 1); }
    for &(name, src) in EMBEDDED_JS_FILTERS {
        out.push(JsFilterEntry { name: name.into(), source: src.into(), priority: parse_js_filter_priority(src), tier: 2 });
    }
    out.sort_by(|a, b| b.priority.cmp(&a.priority).then_with(|| a.tier.cmp(&b.tier)).then_with(|| a.name.cmp(&b.name)));
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandHead {
    pub raw_program: String,
    pub program: String,
    pub args: Vec<String>,
}

fn is_env_assign(tok: &str) -> bool {
    let Some((k, _)) = tok.split_once('=') else { return false };
    !k.is_empty()
        && !k.contains('/')
        && !k.contains('\\')
        && k.bytes().enumerate().all(|(i, b)| {
            if i == 0 { b.is_ascii_alphabetic() || b == b'_' } else { b.is_ascii_alphanumeric() || b == b'_' }
        })
}

fn normalize_program_name(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw).to_ascii_lowercase();
    for ext in [".exe", ".cmd", ".bat"] {
        if let Some(stripped) = base.strip_suffix(ext) {
            if !stripped.is_empty() { return stripped.to_string(); }
        }
    }
    base
}

/// Extract actual command heads (executable + arguments) from each shell segment,
/// ignoring quoted argument payloads (e.g. `git commit -m "dotnet test"` -> program="git").
pub fn extract_command_heads(cmd: &str) -> Vec<CommandHead> {
    let mut segments: Vec<Vec<String>> = Vec::new();
    let mut cur_seg: Vec<String> = Vec::new();
    let mut cur_tok = String::new();
    let mut has_tok = false;
    let mut quote: Option<char> = None;
    let mut chars = cmd.chars().peekable();

    let flush_tok = |seg: &mut Vec<String>, tok: &mut String, has: &mut bool| {
        if *has {
            seg.push(std::mem::take(tok));
            *has = false;
        }
    };
    let flush_seg = |segs: &mut Vec<Vec<String>>, seg: &mut Vec<String>, tok: &mut String, has: &mut bool| {
        flush_tok(seg, tok, has);
        if !seg.is_empty() {
            segs.push(std::mem::take(seg));
        }
    };

    while let Some(ch) = chars.next() {
        if let Some(q) = quote {
            if q == '"' && ch == '\\' && matches!(chars.peek(), Some('"')) {
                cur_tok.push(chars.next().unwrap());
                continue;
            }
            if ch == q {
                quote = None;
            } else {
                cur_tok.push(ch);
            }
            continue;
        }
        match ch {
            '\'' | '"' => {
                quote = Some(ch);
                has_tok = true;
            }
            ';' | '\n' | '\r' => flush_seg(&mut segments, &mut cur_seg, &mut cur_tok, &mut has_tok),
            '|' => {
                if matches!(chars.peek(), Some('|')) { chars.next(); }
                flush_seg(&mut segments, &mut cur_seg, &mut cur_tok, &mut has_tok);
            }
            '&' => {
                if matches!(chars.peek(), Some('&')) {
                    chars.next();
                    flush_seg(&mut segments, &mut cur_seg, &mut cur_tok, &mut has_tok);
                } else if cur_seg.is_empty() && !has_tok {
                    // Leading PowerShell call operator `& "tool.exe" ...`
                } else {
                    flush_seg(&mut segments, &mut cur_seg, &mut cur_tok, &mut has_tok);
                }
            }
            c if c.is_whitespace() => flush_tok(&mut cur_seg, &mut cur_tok, &mut has_tok),
            _ => {
                cur_tok.push(ch);
                has_tok = true;
            }
        }
    }
    flush_seg(&mut segments, &mut cur_seg, &mut cur_tok, &mut has_tok);

    let mut heads = Vec::with_capacity(segments.len());
    for seg in segments {
        let mut idx = 0;
        while idx < seg.len() {
            let t = seg[idx].as_str();
            let tl = t.to_ascii_lowercase();
            if is_env_assign(t) || matches!(tl.as_str(), "&" | "." | "env" | "sudo" | "time" | "command" | "nohup" | "nice" | "call") {
                idx += 1;
                continue;
            }
            break;
        }
        if idx >= seg.len() { continue; }
        let raw_program = seg[idx].clone();
        let program = normalize_program_name(&raw_program);
        let args = seg[idx + 1..].to_vec();
        heads.push(CommandHead { raw_program, program, args });
    }
    heads
}

fn is_python_prog(prog: &str) -> bool {
    if prog == "python" { return true; }
    let Some(rest) = prog.strip_prefix("python") else { return false };
    !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit() || b == b'.')
}

fn first_subcmd(args: &[String], skip_plus: bool) -> Option<String> {
    args.iter()
        .find(|a| !a.starts_with('-') && !(skip_plus && a.starts_with('+')))
        .map(|a| a.to_ascii_lowercase())
}

pub fn matches_embedded_filter_cmd(name: &str, heads: &[CommandHead]) -> bool {
    heads.iter().any(|h| match name {
        "dotnet.js" => {
            h.program == "msbuild"
                || (h.program == "dotnet"
                    && matches!(first_subcmd(&h.args, false).as_deref(), Some("build" | "test" | "publish" | "restore")))
        }
        "cargo.js" => {
            h.program == "cargo"
                && matches!(first_subcmd(&h.args, true).as_deref(), Some("build" | "test" | "check" | "clippy" | "run" | "nextest"))
        }
        "cpp.js" => matches!(h.program.as_str(), "cmake" | "ninja" | "make" | "g++" | "clang++" | "gcc" | "clang"),
        "go.js" => h.program == "go" && matches!(first_subcmd(&h.args, false).as_deref(), Some("build" | "test" | "vet" | "run")),
        "jvm.js" => matches!(h.program.as_str(), "mvn" | "mvnw" | "gradle" | "gradlew"),
        "node.js" => {
            if matches!(h.program.as_str(), "tsc" | "jest" | "vitest") {
                true
            } else if matches!(h.program.as_str(), "npm" | "pnpm" | "yarn") {
                let subs: Vec<String> = h.args.iter().filter(|a| !a.starts_with('-')).take(2).map(|a| a.to_ascii_lowercase()).collect();
                match subs.first().map(String::as_str) {
                    Some("test" | "build") => true,
                    Some("run") => matches!(subs.get(1).map(String::as_str), Some("test" | "build")),
                    _ => false,
                }
            } else if matches!(h.program.as_str(), "vite" | "next") {
                matches!(first_subcmd(&h.args, false).as_deref(), Some("build"))
            } else {
                false
            }
        }
        "powershell.js" => {
            matches!(h.program.as_str(), "pwsh" | "powershell") || h.raw_program.to_ascii_lowercase().ends_with(".ps1")
        }
        "python.js" => {
            h.program == "pytest"
                || (is_python_prog(&h.program)
                    && h.args.windows(2).any(|w| w[0] == "-m" && matches!(w[1].to_ascii_lowercase().as_str(), "pytest" | "unittest")))
        }
        _ => false,
    })
}

// Native Rust Fast-Path for ALL 10 Embedded Filters (~0.02ms, zero QuickJS boot)
struct RuleSpec {
    name: &'static str, noise_re: Option<&'static str>,
    ok_re: &'static str, ok_lbl: &'static str, ok_tail: usize,
    err_re: &'static str, err_ctx: (usize, usize), err_cap: usize, err_lbl: &'static str,
}

const LANG_RULES: &[RuleSpec] = &[
    RuleSpec { name: "cargo.js", noise_re: Some(r"^\s*(?:Compiling|Downloading|Downloaded|Checking|Fresh)\s+"), ok_re: r"(?i)^\s*(?:Finished|test result:|running \d+ test)", ok_lbl: "cargo OK", ok_tail: 6, err_re: r"^(?:error(?:\[[A-Z0-9]+\])?:|thread '[^']+'(?:\s+\(\d+\))?\s+panicked at|panicked at|test .* FAILED$)|^\s*-->\s+", err_ctx: (1, 4), err_cap: 60, err_lbl: "cargo failed" },
    RuleSpec { name: "cpp.js", noise_re: Some(r"^\[\d+/\d+\]\s+Building\s+|^--\s+(?:Check for|Detecting|Found)\s+"), ok_re: r"(?i)Built target|Configuring done|Generating done|Nothing to be done", ok_lbl: "c/c++ build OK", ok_tail: 6, err_re: r"(?i)^.+?:\d+:(?:\d+:)?\s*(?:fatal )?error:|undefined reference|ld returned \d+ exit|CMake Error", err_ctx: (1, 2), err_cap: 60, err_lbl: "c/c++ build failed" },
    RuleSpec { name: "go.js", noise_re: Some(r"^go: downloading "), ok_re: r"^(?:ok\s+\S+|PASS$|\?\s+\S+\s+\[no test files\])", ok_lbl: "go OK", ok_tail: 6, err_re: r"(?i)^(?:---\s+FAIL:|#\s+\S+|FAIL\s+\S+|panic:|.+?:\d+:(?:\d+:)?\s+)|\bfail\b|\berror\b", err_ctx: (0, 2), err_cap: 60, err_lbl: "go failed" },
    RuleSpec { name: "jvm.js", noise_re: Some(r"^\[INFO\]\s+(?:Downloading|Downloaded)|^>\s+Task\s+:\S+\s+(?:UP-TO-DATE|FROM-CACHE)"), ok_re: r"(?i)BUILD SUCCESS|Tests run:", ok_lbl: "jvm build OK", ok_tail: 6, err_re: r"^\[ERROR\]|^>\s+Task\s+.*FAILED|BUILD FAILURE|Exception:|^\s*at\s+", err_ctx: (0, 0), err_cap: 60, err_lbl: "jvm build failed" },
    RuleSpec { name: "node.js", noise_re: Some(r"(?i)^\s*>\s+|^\s*RUNS\s+|^\s*✓\s+|^added \d+ packages|^npm warn"), ok_re: r"(?i)^\s*(?:Test Files|Tests|Test Suites|Time:|built in|compiled successfully)", ok_lbl: "node/ts OK", ok_tail: 5, err_re: r"(?i)error TS\d+:|^\s*FAIL\s+|^\s*●\s+|AssertionError:|SyntaxError:|TypeError:|ReferenceError:|Module not found|Found \d+ errors?", err_ctx: (0, 1), err_cap: 60, err_lbl: "node/ts failed" },
    RuleSpec { name: "powershell.js", noise_re: None, ok_re: r"(?i)Tests completed|Passed:\s*\d+|Failed:\s*0|\[\+\]", ok_lbl: "pwsh OK", ok_tail: 6, err_re: r"(?i)^\s*Line\s*\||^\s*\[-\]|^(?:Exception|ParserError|RuntimeException|InvalidOperation):|\bthrow\b|\berror\b", err_ctx: (1, 3), err_cap: 50, err_lbl: "pwsh failed" },
    RuleSpec { name: "python.js", noise_re: Some(r"(?i)^(?:platform |cachedir:|rootdir:|plugins:|collecting \.\.\.)"), ok_re: r"(?i)={3,}\s+.*(?:passed|skipped|xfailed).*={3,}|^Ran \d+ test|^OK$", ok_lbl: "python tests OK", ok_tail: 5, err_re: r#"^(?:_{3,}|={3,}\s*(?:FAILURES|ERRORS)|E\s{2,}|FAILED\s+|ERROR\s+|Traceback|File\s+"|\w*Error:|\w*Exception:)"#, err_ctx: (0, 0), err_cap: 60, err_lbl: "python tests failed" },
];

struct CompiledRule { spec: &'static RuleSpec, noise: Option<Regex>, ok: Regex, err: Regex }
fn compiled_rules() -> &'static [CompiledRule] {
    static R: OnceLock<Vec<CompiledRule>> = OnceLock::new();
    R.get_or_init(|| LANG_RULES.iter().map(|s| CompiledRule { spec: s, noise: s.noise_re.map(|p| Regex::new(p).unwrap()), ok: Regex::new(s.ok_re).unwrap(), err: Regex::new(s.err_re).unwrap() }).collect())
}

fn extract_windowed(entries: &[(usize, String)], re: &Regex, before: usize, after: usize) -> Vec<(usize, String)> {
    let mut keep = vec![false; entries.len()];
    for (i, (_, l)) in entries.iter().enumerate() {
        if re.is_match(l) { for s in &mut keep[i.saturating_sub(before)..=(i + after).min(entries.len() - 1)] { *s = true; } }
    }
    entries.iter().enumerate().filter(|(i, _)| keep[*i]).map(|(_, e)| e.clone()).collect()
}

fn eval_embedded_native(name: &str, input: &JsFilterInput) -> Option<JsFilterOutput> {
    eval_embedded_native_inner(name, input, false)
}

fn eval_embedded_native_inner(name: &str, input: &JsFilterInput, forced: bool) -> Option<JsFilterOutput> {
    if name == "builtin.js" {
        if !input.builtin { return None; }
        let trunc = input.max_chars > 0 && input.combined.len() > input.max_chars && input.combined.chars().count() > input.max_chars;
        let text = if trunc { truncate_head_tail(&input.combined, input.max_chars).0 } else { input.combined.clone() };
        return Some(JsFilterOutput { filter_name: "builtin.js".into(), text, summary: String::new(), truncated: trunc });
    }
    if name == "default.js" { return Some(eval_native_default(input)); }
    if input.builtin { return None; }
    if !forced {
        let heads = extract_command_heads(&input.cmd);
        if !matches_embedded_filter_cmd(name, &heads) { return None; }
    }
    if name == "dotnet.js" { return eval_native_dotnet(input); }

    let rule = compiled_rules().iter().find(|r| r.spec.name == name)?;
    let total = input.lines.len();
    let entries: Vec<(usize, String)> = input.lines.iter().enumerate()
        .map(|(i, l)| (i + 1, relativize_path_in_line(l, &input.cwd)))
        .filter(|(_, l)| rule.noise.as_ref().is_none_or(|re| !re.is_match(l)))
        .collect();
    if input.exit_code == 0 {
        let sum: Vec<_> = entries.iter().filter(|(_, l)| rule.ok.is_match(l.trim())).cloned().collect();
        if !sum.is_empty() {
            let slice = if matches!(name, "cpp.js" | "jvm.js" | "powershell.js") && sum.len() > 6 { &sum[sum.len() - 6..] } else { &sum[..] };
            let (text, truncated) = format_hunks(slice, total, input.max_chars);
            let summary = slice.last().map(|(_, l)| l.replace("===", "").trim().to_string()).unwrap_or_default();
            return Some(JsFilterOutput { filter_name: name.into(), text, summary, truncated });
        }
        let non_empty: Vec<_> = entries.into_iter().filter(|(_, l)| !l.trim().is_empty()).collect();
        if name == "powershell.js" && non_empty.len() <= 12 { return None; }
        if name == "go.js" && non_empty.is_empty() { return Some(JsFilterOutput { filter_name: name.into(), text: "OK".into(), summary: "go OK".into(), truncated: false }); }
        let (text, truncated) = format_hunks(&non_empty[non_empty.len().saturating_sub(rule.spec.ok_tail)..], total, input.max_chars);
        return Some(JsFilterOutput { filter_name: name.into(), text, summary: rule.spec.ok_lbl.into(), truncated });
    }
    let kept = extract_windowed(&entries, &rule.err, rule.spec.err_ctx.0, rule.spec.err_ctx.1);
    if name == "powershell.js" && kept.is_empty() { return None; }
    let final_e = if kept.is_empty() { &entries[entries.len().saturating_sub(25)..] } else { &kept[..kept.len().min(rule.spec.err_cap)] };
    let (text, truncated) = format_hunks(final_e, total, input.max_chars);
    Some(JsFilterOutput { filter_name: name.into(), text, summary: format!("{} (exit={})", rule.spec.err_lbl, input.exit_code), truncated })
}

fn eval_native_dotnet(input: &JsFilterInput) -> Option<JsFilterOutput> {
    static RES: OnceLock<(Regex, Regex, Regex, Regex, Regex)> = OnceLock::new();
    let (noise_re, w1, w2, sum_re, err_re) = RES.get_or_init(|| (
        Regex::new(r"(?i)Determining projects to restore|All projects are up-to-date for restore|You are using a preview version of \.NET|^\s*Restore complete|正在确定要还原的项目|所有项目均是最新的，无法还原|还原完成").unwrap(),
        Regex::new(r"(?i)^(.+?)\((\d+)(?:,\d+)?\):\s*(?:warning|警告)\s+([A-Z]+\d+)\s*:").unwrap(),
        Regex::new(r"(?i)^(.+?)\s*:\s*(?:warning|警告)\s+([A-Z]+\d+)\s*:").unwrap(),
        Regex::new(r"(?i)^(?:Build succeeded|Passed!|Total tests:|Tests run:|Test Run Successful|Time Elapsed|生成成功|已通过!|测试运行成功|已用时间|总计:|通过:|失败:)").unwrap(),
        Regex::new(r"(?i)(?:\berror|错误)\s+[A-Z]{2,}\d+\b|Unhandled exception|未经处理的异常|^\s*(?:Failed|失败)\s+|Build FAILED|生成失败|Failed!|失败!|已通过!|总计:").unwrap(),
    ));
    let (mut order, mut counts, mut first, mut out) = (Vec::new(), HashMap::<String, usize>::new(), HashMap::<String, String>::new(), Vec::new());
    for (i, raw) in input.lines.iter().enumerate() {
        let line = relativize_path_in_line(raw, &input.cwd);
        if noise_re.is_match(&line) { continue; }
        let wm = w1.captures(&line).map(|c| (c[3].to_ascii_uppercase(), format!("{}:{}", &c[1], &c[2])))
            .or_else(|| w2.captures(&line).map(|c| (c[2].to_ascii_uppercase(), c[1].trim().to_string())));
        if let Some((code, loc)) = wm {
            if !counts.contains_key(&code) { order.push(code.clone()); first.insert(code.clone(), loc); }
            *counts.entry(code).or_insert(0) += 1;
            continue;
        }
        out.push((i + 1, line));
    }
    let mut final_e = if input.exit_code == 0 {
        let mut s: Vec<_> = out.iter().filter(|(_, l)| sum_re.is_match(l.trim())).cloned().collect();
        if s.is_empty() { let ne: Vec<_> = out.into_iter().filter(|(_, l)| !l.trim().is_empty()).collect(); s.extend_from_slice(&ne[ne.len().saturating_sub(5)..]); }
        s
    } else {
        let kept = extract_windowed(&out, err_re, 1, 2);
        if kept.is_empty() { out[out.len().saturating_sub(20)..].to_vec() } else { kept[..kept.len().min(50)].to_vec() }
    };
    let summary = if input.exit_code == 0 {
        final_e.first().map(|(_, l)| l.trim().to_string()).unwrap_or_else(|| format!("dotnet OK ({} warn codes)", counts.len()))
    } else { format!("dotnet failed (exit={})", input.exit_code) };
    for code in &order { final_e.push((0, format!("warning {} x {} (first: {})", code, counts[code], first[code]))); }
    let (text, truncated) = format_hunks(&final_e, input.lines.len(), input.max_chars);
    Some(JsFilterOutput { filter_name: "dotnet.js".into(), text, summary, truncated })
}

fn eval_native_default(input: &JsFilterInput) -> JsFilterOutput {
    static RES: OnceLock<(Regex, Regex)> = OnceLock::new();
    let (diag_re, warn_re) = RES.get_or_init(|| (
        Regex::new(r"(?i)^.+?:\d+(?::\d+)?:\s*(?:error|fatal|warning)|^(?:error|fatal|panic|traceback|exception|fail(?:ed)?)\b|\b(?:CS\d{4}|MSB\d{4}|E\d{4}|TS\d{4})\b").unwrap(),
        Regex::new(r"(?i)\bwarning(?:\s+[A-Z0-9]+)?\s*:").unwrap(),
    ));
    let (mut deduped, mut prev, mut rc) = (Vec::with_capacity(input.lines.len()), None::<String>, 0usize);
    let flush = |out: &mut Vec<(usize, String)>, rc: &mut usize| { if *rc > 0 { out.push((0, format!("  ... (repeated {} more times)", *rc))); *rc = 0; } };
    for (i, raw) in input.lines.iter().enumerate() {
        let line = relativize_path_in_line(raw, &input.cwd);
        if line.trim().is_empty() { flush(&mut deduped, &mut rc); deduped.push((i + 1, line)); prev = None; continue; }
        if prev.as_deref() == Some(line.as_str()) { rc += 1; continue; }
        flush(&mut deduped, &mut rc);
        prev = Some(line.clone());
        deduped.push((i + 1, line));
    }
    flush(&mut deduped, &mut rc);

    let entries = if input.exit_code != 0 {
        let kept = extract_windowed(&deduped, diag_re, 1, 2);
        if kept.is_empty() { deduped } else { kept }
    } else {
        let (mut counts, mut non_warn, mut total_w) = (HashMap::<String, usize>::new(), Vec::new(), 0usize);
        for (n, l) in &deduped {
            if warn_re.is_match(l) {
                total_w += 1;
                *counts.entry(l.rsplit_once(':').map(|(_, r)| r).unwrap_or(l).trim().chars().take(80).collect()).or_insert(0) += 1;
            } else { non_warn.push((*n, l.clone())); }
        }
        if total_w > 6 { non_warn.push((0, format!("[aggregated {} warnings across {} distinct types]", total_w, counts.len()))); non_warn } else { deduped }
    };
    let unchanged = entries.len() == input.lines.len()
        && entries.iter().zip(input.lines.iter()).all(|((_, l), raw)| l == raw);
    let (text, truncated) = if unchanged && (input.max_chars == 0 || input.combined.chars().count() <= input.max_chars) {
        (input.combined.clone(), false)
    } else {
        format_hunks(&entries, input.lines.len(), input.max_chars)
    };
    let dur = format_duration_ms(input.duration_ms);
    let summary = if input.exit_code == 0 { format!("OK ({}L, {})", entries.len(), dur) } else { format!("exit={} ({}L, {})", input.exit_code, entries.len(), dur) };
    JsFilterOutput { filter_name: "default.js".into(), text, summary, truncated }
}

fn detect_script_filter_directive(cmd: &str, cwd: &Path) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"(?i)(?:^|[\s#;:]|\bREM\s)hush-filter\s*:\s*([a-zA-Z0-9_.-]+)").unwrap());
    let heads = extract_command_heads(cmd);
    for h in &heads {
        for raw_tok in std::iter::once(h.raw_program.as_str()).chain(h.args.iter().map(|s| s.as_str())) {
            let tok = raw_tok.trim_matches(|c| c == '"' || c == '\'');
            let lower = tok.to_ascii_lowercase();
            if !(lower.ends_with(".ps1") || lower.ends_with(".sh") || lower.ends_with(".bash") || lower.ends_with(".bat") || lower.ends_with(".cmd")) {
                continue;
            }
            let p = Path::new(tok);
            let full = if p.is_absolute() { p.to_path_buf() } else { cwd.join(p) };
            let Ok(file) = fs::File::open(&full) else { continue };
            let mut buf = Vec::with_capacity(512);
            if std::io::Read::read_to_end(&mut std::io::Read::take(file, 512), &mut buf).is_err() { continue; }
            let header = String::from_utf8_lossy(&buf);
            let header = header.trim_start_matches('\u{FEFF}');
            for line in header.lines().take(2) {
                if let Some(cap) = re.captures(line) {
                    return Some(cap[1].to_ascii_lowercase());
                }
            }
        }
    }
    None
}

pub fn run_js_filters(input: &JsFilterInput, cwd: &Path) -> Option<JsFilterOutput> {
    if !input.builtin {
        if let Some(directive) = detect_script_filter_directive(&input.cmd, cwd) {
            if matches!(directive.as_str(), "none" | "raw" | "off") {
                return None;
            }
            let target = if directive.ends_with(".js") { directive } else { format!("{}.js", directive) };
            if has_custom_js_filters(cwd) {
                for f in collect_js_filters(cwd) {
                    if f.tier < 2 && f.name.eq_ignore_ascii_case(&target) {
                        if let Ok(Some(res)) = eval_single_js_filter_inner(&f.name, &f.source, input, DEFAULT_JS_FILTER_TIMEOUT_MS, true) {
                            return Some(res);
                        }
                    }
                }
            }
            if let Some(res) = eval_embedded_native_inner(&target, input, true) {
                return Some(res);
            }
        }
    }
    if !has_custom_js_filters(cwd) {
        return EMBEDDED_JS_FILTERS.iter().find_map(|(name, _)| eval_embedded_native(name, input));
    }
    for f in collect_js_filters(cwd) {
        if f.tier == 2 {
            if let Some(res) = eval_embedded_native(&f.name, input) { return Some(res); }
        } else if let Ok(Some(res)) = eval_single_js_filter(&f.name, &f.source, input, DEFAULT_JS_FILTER_TIMEOUT_MS) {
            return Some(res);
        }
    }
    None
}

pub fn cmd_filter_test(script_path: &Path, cmd: &str, exit_code: i32, raw_input: &str, cwd: &Path) -> Result<(String, Value), ApiError> {
    let src = fs::read_to_string(script_path).map_err(|e| ApiError::not_found(format!("cannot read filter script '{}': {}", script_path.display(), e)))?;
    let name = script_path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "custom.js".into());
    let cleaned = normalize_cr_overwrites(&strip_ansi(raw_input));
    let input = JsFilterInput { cmd: cmd.into(), stdout: cleaned.clone(), stderr: String::new(), lines: cleaned.lines().map(str::to_string).collect(), combined: cleaned, cwd: cwd.display().to_string(), exit_code, duration_ms: 0, builtin: false, max_chars: CLIENT_INLINE_CHARS };
    let t0 = Instant::now();
    let res = eval_single_js_filter(&name, &src, &input, DEFAULT_JS_FILTER_TIMEOUT_MS)?;
    let ms = t0.elapsed().as_millis() as u64;
    Ok(match res {
        Some(o) => (format!("[matched: {} ({}ms)] {}\n{}\n", o.filter_name, ms, o.summary, o.text), json!({ "matched": true, "filter": o.filter_name, "summary": o.summary, "text": o.text, "elapsed_ms": ms })),
        None => (format!("[not matched: {} ({}ms)]\n", name, ms), json!({ "matched": false, "filter": name, "elapsed_ms": ms })),
    })
}

pub fn cmd_filter_install(script_path: &Path, local: bool, cwd: &Path) -> Result<(String, Value), ApiError> {
    let src = fs::read_to_string(script_path).map_err(|e| ApiError::not_found(format!("cannot read filter script '{}': {}", script_path.display(), e)))?;
    let name = script_path.file_name().ok_or_else(|| ApiError::usage("invalid filter script path"))?.to_string_lossy().into_owned();
    if !name.ends_with(".js") { return Err(ApiError::usage("filter file must end with .js")); }
    let dest_dir = if local { cwd.join(".hush").join("filters") } else { home_dir().ok_or_else(|| ApiError::internal("cannot determine home directory"))?.join(".hush").join("filters") };
    fs::create_dir_all(&dest_dir)?;
    let dest = dest_dir.join(&name);
    fs::write(&dest, src.as_bytes())?;
    Ok((format!("installed filter to {}\n", dest.display()), json!({ "installed": true, "name": name, "path": dest.display().to_string() })))
}
