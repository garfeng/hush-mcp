use crate::chunks::format_hunks;
use crate::denoise::{normalize_cr_overwrites, relativize_path_in_line, strip_ansi};
use crate::error::ApiError;
use crate::history::truncate_head_tail;
use crate::symbols::with_persistent_quickjs;
use crate::types::{home_dir, CLIENT_INLINE_CHARS};
use crate::view::LineMatcher;
use regex_lite::Regex;
use rquickjs::{Ctx, Function, Object, Value as JsValue};
use serde_json::{json, Value};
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

fn setup_filter_host_and_ctx<'js>(js: &Ctx<'js>, input: &JsFilterInput) -> Result<(), String> {
    let cwd_cap = input.cwd.clone();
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
    let _: JsValue = js.eval(b"globalThis.__hush_ctx = JSON.parse(__hush_ctx_json);").map_err(|e| e.to_string())?;
    Ok(())
}

fn eval_filter_in_ctx<'js>(
    js: &Ctx<'js>,
    is_timed_out: &dyn Fn() -> bool,
    name: &str,
    source: &str,
    timeout_ms: u64,
    forced: bool,
) -> Result<Option<JsFilterOutput>, String> {
    let match_guard = if forced {
        "if(typeof filter!=='function')return null;"
    } else {
        "if(typeof match!=='function'||typeof filter!=='function'||!match(__ctx))return null;"
    };
    let runner = format!(
        "(function(){{\n{source}\nconst __ctx=globalThis.__hush_ctx;{match_guard}const r=filter(__ctx);if(r==null)return null;if(typeof r==='string')return JSON.stringify({{text:r,summary:'',truncated:false}});return JSON.stringify({{text:String(r.text??''),summary:String(r.summary??''),truncated:Boolean(r.truncated)}});}})();"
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
}

pub fn eval_single_js_filter(name: &str, source: &str, input: &JsFilterInput, timeout_ms: u64) -> Result<Option<JsFilterOutput>, ApiError> {
    eval_single_js_filter_inner(name, source, input, timeout_ms, false)
}

fn eval_single_js_filter_inner(name: &str, source: &str, input: &JsFilterInput, timeout_ms: u64, forced: bool) -> Result<Option<JsFilterOutput>, ApiError> {
    with_persistent_quickjs(timeout_ms, |js, is_timed_out| -> Result<Option<JsFilterOutput>, String> {
        setup_filter_host_and_ctx(&js, input)?;
        eval_filter_in_ctx(&js, is_timed_out, name, source, timeout_ms, forced)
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

fn sorted_embedded_filters() -> &'static [JsFilterEntry] {
    static EMBEDDED: OnceLock<Vec<JsFilterEntry>> = OnceLock::new();
    EMBEDDED.get_or_init(|| {
        let mut out: Vec<JsFilterEntry> = EMBEDDED_JS_FILTERS
            .iter()
            .map(|&(name, src)| JsFilterEntry {
                name: name.into(),
                source: src.into(),
                priority: parse_js_filter_priority(src),
                tier: 2,
            })
            .collect();
        out.sort_by(|a, b| b.priority.cmp(&a.priority).then_with(|| a.name.cmp(&b.name)));
        out
    })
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
    let custom_list;
    let filters: &[JsFilterEntry] = if has_custom_js_filters(cwd) {
        custom_list = collect_js_filters(cwd);
        &custom_list
    } else {
        sorted_embedded_filters()
    };

    if !input.builtin {
        if let Some(directive) = detect_script_filter_directive(&input.cmd, cwd) {
            if matches!(directive.as_str(), "none" | "raw" | "off") {
                return None;
            }
            let target = if directive.ends_with(".js") { directive } else { format!("{}.js", directive) };
            for f in filters {
                if f.name.eq_ignore_ascii_case(&target) {
                    if let Ok(Some(res)) = eval_single_js_filter_inner(&f.name, &f.source, input, DEFAULT_JS_FILTER_TIMEOUT_MS, true) {
                        return Some(res);
                    }
                }
            }
        }
    }

    let timeout_ms = DEFAULT_JS_FILTER_TIMEOUT_MS * 4;
    let Ok(res) = with_persistent_quickjs(timeout_ms, |js, is_timed_out| -> Result<Option<JsFilterOutput>, String> {
        setup_filter_host_and_ctx(&js, input)?;
        for f in filters {
            if is_timed_out() { break; }
            if let Ok(Some(out)) = eval_filter_in_ctx(&js, is_timed_out, &f.name, &f.source, timeout_ms, false) {
                return Ok(Some(out));
            }
        }
        Ok(None)
    }) else {
        return None;
    };
    res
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
