use crate::denoise::{relativize_path_in_line, strip_ansi};
use crate::error::ApiError;
use crate::types::home_dir;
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
];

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
}

#[derive(Debug, Clone)]
pub struct JsFilterOutput {
    pub filter_name: String,
    pub text: String,
    pub summary: String,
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
        lsh_obj
            .set("relpath", relpath_fn)
            .map_err(|e| e.to_string())?;
        lsh_obj
            .set("stripAnsi", strip_fn)
            .map_err(|e| e.to_string())?;
        globals.set("lsh", lsh_obj).map_err(|e| e.to_string())?;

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
              if (typeof __res === 'string') return JSON.stringify({{ text: __res, summary: '' }});\n\
              return JSON.stringify({{ text: String(__res.text ?? ''), summary: String(__res.summary ?? '') }});\n\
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
        Ok(Some(JsFilterOutput {
            filter_name: name.to_string(),
            text,
            summary,
        }))
    });

    match result {
        Ok(opt) => Ok(opt),
        Err(msg) => Err(ApiError::internal(msg)),
    }
}

/// Collect candidate JS filters in priority order: workspace `.lsh/filters/*.js` > user `~/.lsh/filters/*.js` > embedded.
pub fn collect_js_filters(cwd: &Path) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut seen = std::collections::HashSet::new();

    let mut load_dir = |dir: PathBuf| {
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
            if seen.insert(name.clone()) {
                if let Ok(src) = fs::read_to_string(&f) {
                    out.push((name, src));
                }
            }
        }
    };

    load_dir(cwd.join(".lsh").join("filters"));
    if let Some(h) = home_dir() {
        load_dir(h.join(".lsh").join("filters"));
    }
    for (name, src) in EMBEDDED_JS_FILTERS {
        if seen.insert((*name).to_string()) {
            out.push(((*name).to_string(), (*src).to_string()));
        }
    }
    out
}

/// First-Match-Wins QuickJS filter pipeline. Any error or timeout safely falls through to the next filter / layer.
pub fn run_js_filters(input: &JsFilterInput, cwd: &Path) -> Option<JsFilterOutput> {
    let filters = collect_js_filters(cwd);
    for (name, src) in filters {
        if let Ok(Some(res)) =
            eval_single_js_filter(&name, &src, input, DEFAULT_JS_FILTER_TIMEOUT_MS)
        {
            return Some(res);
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
    if !name.ends_with(".js") && !name.ends_with(".toml") {
        return Err(ApiError::usage("filter file must end with .js or .toml"));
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
