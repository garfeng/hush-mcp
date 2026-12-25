use crate::denoise::{relativize_path_in_line, strip_ansi};
use crate::error::ApiError;
use crate::history::{format_indexed_chunks, truncate_head_tail};
use crate::types::{home_dir, CLIENT_INLINE_CHARS};
use rquickjs::{Context, Function, Object, Runtime, Value as JsValue};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const DEFAULT_JS_FILTER_TIMEOUT_MS: u64 = 50;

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

/// Write embedded default JS filters into `dst_dir` without overwriting existing files.
pub fn sync_embedded_filters_to_dir(
    dst_dir: &Path,
    dry_run: bool,
) -> Result<Vec<String>, ApiError> {
    let mut copied = Vec::new();
    if !dry_run {
        fs::create_dir_all(dst_dir)?;
    }
    for (name, src) in EMBEDDED_JS_FILTERS {
        let dst = dst_dir.join(name);
        if dst.exists() {
            continue;
        }
        if !dry_run {
            fs::write(&dst, src.as_bytes())?;
        }
        copied.push((*name).to_string());
    }
    copied.sort();
    Ok(copied)
}

/// Copy embedded default JS filters into `~/.lsh/filters/` without overwriting existing files.
pub fn sync_bundled_filters_to_user(dry_run: bool) -> Result<Vec<String>, ApiError> {
    let Some(home) = home_dir() else {
        return Ok(Vec::new());
    };
    let dst_dir = home.join(".lsh").join("filters");
    sync_embedded_filters_to_dir(&dst_dir, dry_run)
}

#[derive(Debug, Clone)]
pub struct JsFilterInput {
    pub cmd: String,
    pub stdout: String,
    pub stderr: String,
    pub combined: String,
    pub lines: Vec<String>,
    pub cwd: String,
    pub exit_code: i32,
    pub duration_ms: i64,
    pub builtin: bool,
    pub max_chars: usize,
}

#[derive(Debug, Clone)]
pub struct JsFilterOutput {
    pub filter_name: String,
    pub text: String,
    pub summary: String,
    pub truncated: bool,
}

fn parse_chunk_entries_json(entries_json: &str) -> Vec<(usize, String)> {
    let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(entries_json) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        match item {
            Value::Array(pair) if pair.len() >= 2 => {
                let n = pair[0].as_u64().unwrap_or(0) as usize;
                let t = pair[1]
                    .as_str()
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| pair[1].to_string());
                out.push((n, t));
            }
            Value::Object(obj) => {
                let n = obj
                    .get("n")
                    .or_else(|| obj.get("line"))
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0) as usize;
                let t = obj
                    .get("t")
                    .or_else(|| obj.get("text"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                out.push((n, t));
            }
            Value::String(s) => out.push((0, s)),
            _ => {}
        }
    }
    out
}

/// Evaluate a single JS filter source inside a zero-IO QuickJS sandbox with a hard interrupt timeout.
pub fn eval_single_js_filter(
    name: &str,
    source: &str,
    input: &JsFilterInput,
    timeout_ms: u64,
) -> Result<Option<JsFilterOutput>, ApiError> {
    let rt = Runtime::new().map_err(|e| ApiError::internal(format!("quickjs init: {}", e)))?;
    rt.set_memory_limit(16 * 1024 * 1024);
    rt.set_max_stack_size(512 * 1024);

    let budget = Duration::from_millis(timeout_ms.max(1));
    let deadline = Instant::now() + budget;
    rt.set_interrupt_handler(Some(Box::new(move || Instant::now() >= deadline)));

    let ctx = Context::full(&rt).map_err(|e| ApiError::internal(format!("quickjs ctx: {}", e)))?;
    let cwd_for_rel = input.cwd.clone();

    let result: Result<Option<JsFilterOutput>, String> = ctx.with(|js| {
        let globals = js.globals();

        // Inject zero-IO helper object `lsh`
        let lsh_obj = Object::new(js.clone()).map_err(|e| e.to_string())?;
        let cwd_cap = cwd_for_rel.clone();
        let relpath_fn = Function::new(js.clone(), move |s: String| -> String {
            relativize_path_in_line(&s, &cwd_cap)
        })
        .map_err(|e| e.to_string())?;
        let strip_fn = Function::new(js.clone(), |s: String| -> String { strip_ansi(&s) })
            .map_err(|e| e.to_string())?;
        let truncate_fn = Function::new(js.clone(), |s: String, max_chars: usize| -> String {
            truncate_head_tail(&s, max_chars).0
        })
        .map_err(|e| e.to_string())?;
        let chunks_fn = Function::new(
            js.clone(),
            |entries_json: String, total_lines: usize, max_chars: usize| -> String {
                let items = parse_chunk_entries_json(&entries_json);
                let (text, truncated) = format_indexed_chunks(&items, total_lines, max_chars);
                json!({ "text": text, "truncated": truncated }).to_string()
            },
        )
        .map_err(|e| e.to_string())?;
        lsh_obj
            .set("relpath", relpath_fn)
            .map_err(|e| e.to_string())?;
        lsh_obj
            .set("stripAnsi", strip_fn)
            .map_err(|e| e.to_string())?;
        lsh_obj
            .set("truncate", truncate_fn)
            .map_err(|e| e.to_string())?;
        lsh_obj
            .set("__formatChunksJson", chunks_fn)
            .map_err(|e| e.to_string())?;
        globals.set("lsh", lsh_obj).map_err(|e| e.to_string())?;
        let _: JsValue = js
            .eval(b"lsh.formatChunks = function(entries, total, maxChars) { return JSON.parse(lsh.__formatChunksJson(JSON.stringify(entries || []), total || 0, maxChars || 0)); };")
            .map_err(|e| e.to_string())?;

        // Pass ctx via JSON.parse so strings/arrays are cleanly marshaled
        let ctx_json = json!({
            "cmd": input.cmd,
            "stdout": input.stdout,
            "stderr": input.stderr,
            "combined": input.combined,
            "lines": input.lines,
            "cwd": input.cwd,
            "exit_code": input.exit_code,
            "duration_ms": input.duration_ms,
            "builtin": input.builtin,
            "max_chars": input.max_chars,
        })
        .to_string();
        globals
            .set("__lsh_ctx_json", ctx_json)
            .map_err(|e| e.to_string())?;

        // Evaluate filter script and run match(ctx) -> filter(ctx)
        let runner = format!(
            "{source}\n\
            (function() {{\n\
              const __ctx = JSON.parse(__lsh_ctx_json);\n\
              if (typeof match !== 'function' || typeof filter !== 'function') return null;\n\
              if (!match(__ctx)) return null;\n\
              const __res = filter(__ctx);\n\
              if (__res === null || __res === undefined) return null;\n\
              if (typeof __res === 'string') return JSON.stringify({{ text: __res, summary: '', truncated: false }});\n\
              return JSON.stringify({{ text: String(__res.text ?? ''), summary: String(__res.summary ?? ''), truncated: Boolean(__res.truncated) }});\n\
            }})();"
        );

        let val: JsValue = js.eval(runner.as_bytes()).map_err(|e| {
            if Instant::now() >= deadline {
                format!("filter '{}' timed out after {}ms", name, timeout_ms)
            } else {
                format!("filter '{}' error: {}", name, e)
            }
        })?;

        if val.is_null() || val.is_undefined() {
            return Ok(None);
        }
        let s = val
            .as_string()
            .and_then(|st| st.to_string().ok())
            .unwrap_or_default();
        if s.is_empty() {
            return Ok(None);
        }
        let parsed: Value = serde_json::from_str(&s).map_err(|e| e.to_string())?;
        let text = parsed
            .get("text")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let summary = parsed
            .get("summary")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let truncated = parsed
            .get("truncated")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        Ok(Some(JsFilterOutput {
            filter_name: name.to_string(),
            text,
            summary,
            truncated,
        }))
    });

    match result {
        Ok(opt) => Ok(opt),
        Err(msg) => Err(ApiError::internal(msg)),
    }
}

#[derive(Debug, Clone)]
pub struct JsFilterEntry {
    pub name: String,
    pub source: String,
    pub priority: i64,
    pub tier: u8, // 0 = workspace, 1 = user, 2 = bundled (<exe_dir>/filters)
}

/// Extract static numeric priority from a JS filter script (defaults to 0).
/// Recognizes `const priority = N`, `var priority = N`, `let priority = N`,
/// `priority = -Infinity`, or `// @priority N`.
pub fn parse_js_filter_priority(source: &str) -> i64 {
    for raw in source.lines().take(24) {
        let line = raw.trim();
        if let Some(rest) = line.strip_prefix("//") {
            let r = rest.trim();
            if let Some(after) = r.strip_prefix("@priority") {
                let val = after.trim().trim_start_matches(':').trim();
                if val.eq_ignore_ascii_case("-infinity") {
                    return i64::MIN;
                }
                if let Ok(n) = val.parse::<i64>() {
                    return n;
                }
            }
            continue;
        }
        let cleaned = line.strip_prefix("export ").unwrap_or(line).trim();
        let after_decl = cleaned
            .strip_prefix("const ")
            .or_else(|| cleaned.strip_prefix("let "))
            .or_else(|| cleaned.strip_prefix("var "))
            .unwrap_or(cleaned)
            .trim();
        if let Some(rest) = after_decl.strip_prefix("priority") {
            let r = rest.trim();
            if let Some(eq) = r.strip_prefix('=') {
                let val = eq
                    .split(';')
                    .next()
                    .unwrap_or("")
                    .split("//")
                    .next()
                    .unwrap_or("")
                    .trim();
                if val.eq_ignore_ascii_case("-infinity") {
                    return i64::MIN;
                }
                if let Ok(n) = val.parse::<i64>() {
                    return n;
                }
            }
        }
    }
    0
}

/// Collect all candidate JS filters into a single chain sorted by:
/// 1. `priority` descending (higher runs first; default 0; builtin.js = -999999; default.js = -1000000)
/// 2. `tier` ascending (workspace `.lsh/filters/*.js` > user `~/.lsh/filters/*.js` > embedded)
/// 3. `name` ascending
/// Higher-tier scripts run BEFORE lower-tier scripts of the same filename, while keeping embedded
/// scripts in the chain so a broken/null-returning user script safely falls back to the built-in one.
pub fn collect_js_filters(cwd: &Path) -> Vec<JsFilterEntry> {
    let mut out: Vec<JsFilterEntry> = Vec::new();

    let mut load_dir = |dir: PathBuf, tier: u8| {
        let Ok(entries) = fs::read_dir(&dir) else {
            return;
        };
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("js"))
            .collect();
        files.sort();
        for f in files {
            let name = f
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            if let Ok(src) = fs::read_to_string(&f) {
                let priority = parse_js_filter_priority(&src);
                out.push(JsFilterEntry {
                    name,
                    source: src,
                    priority,
                    tier,
                });
            }
        }
    };

    load_dir(cwd.join(".lsh").join("filters"), 0);
    if let Some(h) = home_dir() {
        load_dir(h.join(".lsh").join("filters"), 1);
    }
    for (name, src) in EMBEDDED_JS_FILTERS {
        let priority = parse_js_filter_priority(src);
        out.push(JsFilterEntry {
            name: (*name).to_string(),
            source: (*src).to_string(),
            priority,
            tier: 2,
        });
    }

    out.sort_by(|a, b| {
        b.priority
            .cmp(&a.priority)
            .then_with(|| a.tier.cmp(&b.tier))
            .then_with(|| a.name.cmp(&b.name))
    });
    out
}

/// Evaluate a batch of trusted embedded filters in a single shared QuickJS runtime for low latency.
fn eval_js_filter_batch(
    entries: &[&JsFilterEntry],
    input: &JsFilterInput,
    timeout_ms: u64,
) -> Option<JsFilterOutput> {
    if entries.is_empty() {
        return None;
    }
    let rt = Runtime::new().ok()?;
    rt.set_memory_limit(16 * 1024 * 1024);
    rt.set_max_stack_size(512 * 1024);
    let budget = Duration::from_millis((timeout_ms * entries.len() as u64).max(50));
    let deadline = Instant::now() + budget;
    rt.set_interrupt_handler(Some(Box::new(move || Instant::now() >= deadline)));

    let ctx = Context::full(&rt).ok()?;
    let cwd_for_rel = input.cwd.clone();

    ctx.with(|js| {
        let globals = js.globals();
        let lsh_obj = Object::new(js.clone()).ok()?;
        let cwd_cap = cwd_for_rel.clone();
        let relpath_fn = Function::new(js.clone(), move |s: String| -> String {
            relativize_path_in_line(&s, &cwd_cap)
        })
        .ok()?;
        let strip_fn = Function::new(js.clone(), |s: String| -> String { strip_ansi(&s) }).ok()?;
        let truncate_fn = Function::new(js.clone(), |s: String, max_chars: usize| -> String {
            truncate_head_tail(&s, max_chars).0
        })
        .ok()?;
        let chunks_fn = Function::new(
            js.clone(),
            |entries_json: String, total_lines: usize, max_chars: usize| -> String {
                let items = parse_chunk_entries_json(&entries_json);
                let (text, truncated) = format_indexed_chunks(&items, total_lines, max_chars);
                json!({ "text": text, "truncated": truncated }).to_string()
            },
        )
        .ok()?;
        lsh_obj.set("relpath", relpath_fn).ok()?;
        lsh_obj.set("stripAnsi", strip_fn).ok()?;
        lsh_obj.set("truncate", truncate_fn).ok()?;
        lsh_obj.set("__formatChunksJson", chunks_fn).ok()?;
        globals.set("lsh", lsh_obj).ok()?;
        let _: JsValue = js
            .eval(b"lsh.formatChunks = function(entries, total, maxChars) { return JSON.parse(lsh.__formatChunksJson(JSON.stringify(entries || []), total || 0, maxChars || 0)); };")
            .ok()?;

        let ctx_json = json!({
            "cmd": input.cmd,
            "stdout": input.stdout,
            "stderr": input.stderr,
            "combined": input.combined,
            "lines": input.lines,
            "cwd": input.cwd,
            "exit_code": input.exit_code,
            "duration_ms": input.duration_ms,
            "builtin": input.builtin,
            "max_chars": input.max_chars,
        })
        .to_string();
        globals.set("__lsh_ctx_json", ctx_json).ok()?;
        let _: JsValue = js.eval(b"const __ctx = JSON.parse(__lsh_ctx_json);").ok()?;

        for entry in entries {
            let runner = format!(
                "(function() {{\n{}\n\
                  if (typeof match !== 'function' || typeof filter !== 'function') return null;\n\
                  if (!match(__ctx)) return null;\n\
                  const __res = filter(__ctx);\n\
                  if (__res === null || __res === undefined) return null;\n\
                  if (typeof __res === 'string') return JSON.stringify({{ text: __res, summary: '', truncated: false }});\n\
                  return JSON.stringify({{ text: String(__res.text ?? ''), summary: String(__res.summary ?? ''), truncated: Boolean(__res.truncated) }});\n\
                }})();",
                entry.source
            );
            let Ok(val) = js.eval::<JsValue, _>(runner.as_bytes()) else {
                continue;
            };
            if val.is_null() || val.is_undefined() {
                continue;
            }
            let s = val
                .as_string()
                .and_then(|st| st.to_string().ok())
                .unwrap_or_default();
            if s.is_empty() {
                continue;
            }
            if let Ok(parsed) = serde_json::from_str::<Value>(&s) {
                return Some(JsFilterOutput {
                    filter_name: entry.name.clone(),
                    text: parsed
                        .get("text")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    summary: parsed
                        .get("summary")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    truncated: parsed
                        .get("truncated")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                });
            }
        }
        None
    })
}

/// Priority-ordered First-Match-Wins QuickJS filter chain.
/// Contiguous embedded scripts share a single QuickJS runtime for speed; external user scripts
/// run in isolated sandboxes with a strict 50ms timeout so a faulty user script never breaks the chain.
pub fn run_js_filters(input: &JsFilterInput, cwd: &Path) -> Option<JsFilterOutput> {
    let filters = collect_js_filters(cwd);
    let mut i = 0;
    while i < filters.len() {
        if filters[i].tier == 2 {
            let start = i;
            while i < filters.len() && filters[i].tier == 2 {
                i += 1;
            }
            let slice: Vec<&JsFilterEntry> = filters[start..i].iter().collect();
            if let Some(res) = eval_js_filter_batch(&slice, input, DEFAULT_JS_FILTER_TIMEOUT_MS) {
                return Some(res);
            }
        } else {
            let f = &filters[i];
            if let Ok(Some(res)) =
                eval_single_js_filter(&f.name, &f.source, input, DEFAULT_JS_FILTER_TIMEOUT_MS)
            {
                return Some(res);
            }
            i += 1;
        }
    }
    None
}

/// `lsh filter test <script.js> --cmd "<cmd>" [--exit N] [--input <file>]`
pub fn cmd_filter_test(
    script_path: &Path,
    cmd: &str,
    exit_code: i32,
    raw_input: &str,
    cwd: &Path,
) -> Result<(String, Value), ApiError> {
    let src = fs::read_to_string(script_path).map_err(|e| {
        ApiError::not_found(format!(
            "cannot read filter script '{}': {}",
            script_path.display(),
            e
        ))
    })?;
    let name = script_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "custom.js".to_string());
    let cleaned = strip_ansi(raw_input);
    let lines: Vec<String> = cleaned.lines().map(|l| l.to_string()).collect();
    let input = JsFilterInput {
        cmd: cmd.to_string(),
        stdout: cleaned.clone(),
        stderr: String::new(),
        combined: cleaned,
        lines,
        cwd: cwd.display().to_string(),
        exit_code,
        duration_ms: 0,
        builtin: false,
        max_chars: CLIENT_INLINE_CHARS,
    };
    let start = Instant::now();
    let res = eval_single_js_filter(&name, &src, &input, DEFAULT_JS_FILTER_TIMEOUT_MS)?;
    let elapsed_ms = start.elapsed().as_millis() as u64;
    match res {
        Some(out) => {
            let display = format!(
                "[matched: {} ({}ms)] {}\n{}\n",
                out.filter_name, elapsed_ms, out.summary, out.text
            );
            Ok((
                display,
                json!({
                    "matched": true,
                    "filter": out.filter_name,
                    "summary": out.summary,
                    "text": out.text,
                    "elapsed_ms": elapsed_ms,
                }),
            ))
        }
        None => {
            let display = format!("[not matched: {} ({}ms)]\n", name, elapsed_ms);
            Ok((
                display,
                json!({
                    "matched": false,
                    "filter": name,
                    "elapsed_ms": elapsed_ms,
                }),
            ))
        }
    }
}

/// `lsh filter install <script.js> [--local]`
pub fn cmd_filter_install(
    script_path: &Path,
    local: bool,
    cwd: &Path,
) -> Result<(String, Value), ApiError> {
    let src = fs::read_to_string(script_path).map_err(|e| {
        ApiError::not_found(format!(
            "cannot read filter script '{}': {}",
            script_path.display(),
            e
        ))
    })?;
    let name = script_path
        .file_name()
        .ok_or_else(|| ApiError::usage("invalid filter script path"))?
        .to_string_lossy()
        .to_string();
    if !name.ends_with(".js") {
        return Err(ApiError::usage("filter file must end with .js"));
    }
    let dest_dir = if local {
        cwd.join(".lsh").join("filters")
    } else {
        home_dir()
            .ok_or_else(|| ApiError::internal("cannot determine home directory"))?
            .join(".lsh")
            .join("filters")
    };
    fs::create_dir_all(&dest_dir)?;
    let dest = dest_dir.join(&name);
    fs::write(&dest, src.as_bytes())?;
    let msg = format!("installed filter to {}\n", dest.display());
    Ok((
        msg,
        json!({
            "installed": true,
            "name": name,
            "path": dest.display().to_string(),
        }),
    ))
}
