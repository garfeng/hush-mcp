use crate::batch_dsl::{parse_batch_input, BatchStep};
use crate::chunks::clamp_chars_head_tail;
use crate::ctx::build_workspace_ctx;
use crate::denoise::{process_output, OutputRequest};
use crate::error::ApiError;
use crate::fs_ops::{find_files, grep_search, list_dir, merge_split_path_slices, read_file_lines, read_text_file_bounded, stat_path, sysinfo, tree_dir_opts, which_cmds, GrepOptions, DEFAULT_WALK_DEPTH};
use crate::history::{resolve_history_dir, run_history_command, save_history_full, truncate_head_tail};
use crate::map::build_repo_map;
use crate::shell::{build_command_string, exec_shell_raw, resolve_shell, ShellExecRequest};
use crate::stats::record_stat_ext;
use crate::types::{ExecContext, GlobalOptions, ViewOptions, CLIENT_INLINE_CHARS};
use crate::view::{apply_view, parse_view_spec};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BatchStepResult {
    pub index: usize,
    pub op: String,
    pub ok: bool,
    pub summary: String,
    pub output: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub history_id: String,
    pub truncated: bool,
    pub duration_ms: i64,
    pub raw_bytes: usize,
}

pub fn is_readonly_batch_op(op: &str) -> bool {
    matches!(op, "ctx" | "map" | "tree" | "ls" | "find" | "grep" | "cat" | "head" | "tail" | "stat" | "which" | "sysinfo" | "history")
}

pub fn execute_batch(ctx: &ExecContext, input: &str, cancel: Option<Arc<AtomicBool>>) -> Result<(String, Value, bool), ApiError> {
    execute_batch_opts(ctx, input, false, cancel)
}

pub fn execute_batch_opts(ctx: &ExecContext, input: &str, parallel: bool, cancel: Option<Arc<AtomicBool>>) -> Result<(String, Value, bool), ApiError> {
    execute_batch_with_budget(ctx, input, parallel, 0, cancel)
}

pub fn execute_batch_with_budget(
    ctx: &ExecContext,
    input: &str,
    parallel: bool,
    max_total_chars: usize,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<(String, Value, bool), ApiError> {
    let steps = parse_batch_input(input)?;
    let total_steps = steps.len();
    let (mut results, all_ok) = if parallel && total_steps > 1 {
        let res_vec: Vec<BatchStepResult> = std::thread::scope(|s| {
            let handles: Vec<_> = steps.into_iter().enumerate().map(|(i, step)| {
                let c = cancel.clone();
                s.spawn(move || {
                    if c.as_ref().is_some_and(|f| f.load(Ordering::Relaxed)) {
                        return BatchStepResult { index: i + 1, op: step.op.to_ascii_lowercase(), ok: false, error: "canceled".into(), ..Default::default() };
                    }
                    let op = step.op.to_ascii_lowercase();
                    run_single_step(ctx, i + 1, &op, step, c)
                })
            }).collect();
            handles.into_iter().enumerate().map(|(i, h)| {
                h.join().unwrap_or_else(|_| BatchStepResult { index: i + 1, op: "batch".into(), ok: false, error: "batch worker panicked".into(), ..Default::default() })
            }).collect()
        });
        let ok = res_vec.iter().all(|r| r.ok);
        (res_vec, ok)
    } else {
        let mut results = Vec::with_capacity(total_steps);
        let mut all_ok = true;
        for (i, step) in steps.into_iter().enumerate() {
            if cancel.as_ref().is_some_and(|f| f.load(Ordering::Relaxed)) {
                all_ok = false;
                break;
            }
            let op = step.op.to_ascii_lowercase();
            let res = run_single_step(ctx, i + 1, &op, step, cancel.clone());
            let failed = !res.ok;
            results.push(res);
            if failed {
                all_ok = false;
                if !is_readonly_batch_op(&op) { break; }
            }
        }
        (results, all_ok)
    };

    let (emit_multi_tip, emit_debug_trunc) = if max_total_chars > 0 && !ctx.opts.full_output && !results.is_empty() {
        apply_batch_total_budget(ctx, &mut results, total_steps, max_total_chars)
    } else {
        (false, false)
    };

    let mut formatted = format_batch_results(&results, total_steps);
    if emit_multi_tip {
        if !formatted.is_empty() && !formatted.ends_with('\n') {
            formatted.push('\n');
        }
        formatted.push_str(MULTI_STEP_TRUNC_TIP);
    }
    if max_total_chars > 0 && !ctx.opts.full_output && formatted.chars().count() > max_total_chars {
        formatted = clamp_chars_head_tail(&formatted, max_total_chars);
    }
    if emit_debug_trunc {
        if !formatted.is_empty() && !formatted.ends_with('\n') {
            formatted.push('\n');
        }
        formatted.push_str(DEBUG_BATCH_TRUNC_TIP);
    }
    let total_raw_bytes: usize = results.iter().map(|r| r.raw_bytes.max(r.output.len())).sum();
    let executed_steps = results.len();
    record_stat_ext(&format!("batch ({} steps)", executed_steps), total_raw_bytes, formatted.len(), "batch", if all_ok { 0 } else { 1 }, "batch", executed_steps);
    Ok((formatted, json!({ "ok": all_ok, "async": parallel, "total_steps": total_steps, "executed_steps": executed_steps, "results": results }), all_ok))
}

/// Max-min fair (water-filling) budget allocation across `lengths` given total content `pool`
/// and optional per-step cap (`per_step_cap == 0` means no per-step cap).
pub fn water_fill_budgets(lengths: &[usize], pool: usize, per_step_cap: usize) -> Vec<usize> {
    let n = lengths.len();
    if n == 0 {
        return Vec::new();
    }
    let mut budgets = vec![0usize; n];
    let mut pending: Vec<usize> = (0..n).collect();
    let mut remaining_pool = pool;

    loop {
        if pending.is_empty() {
            break;
        }
        let avg = remaining_pool / pending.len();
        let mut finalized_any = false;
        let mut next_pending = Vec::with_capacity(pending.len());
        for &idx in &pending {
            let eff_len = if per_step_cap > 0 { lengths[idx].min(per_step_cap) } else { lengths[idx] };
            if eff_len <= avg {
                budgets[idx] = eff_len;
                remaining_pool = remaining_pool.saturating_sub(eff_len);
                finalized_any = true;
            } else {
                next_pending.push(idx);
            }
        }
        pending = next_pending;
        if !finalized_any {
            break;
        }
    }

    if !pending.is_empty() {
        let base = remaining_pool / pending.len();
        let mut rem = remaining_pool % pending.len();
        for &idx in &pending {
            let extra = if rem > 0 { rem -= 1; 1 } else { 0 };
            let mut share = base + extra;
            if per_step_cap > 0 {
                share = share.min(per_step_cap);
            }
            budgets[idx] = share;
        }
    }
    budgets
}

fn batch_framing_overhead(results: &[BatchStepResult], total_steps: usize) -> usize {
    let mut overhead = 0usize;
    for (i, r) in results.iter().enumerate() {
        if i > 0 {
            overhead += 1; // '\n' between steps
        }
        let header = if !r.summary.is_empty() {
            format!("@@ [{}] {} @@\n", r.index, r.summary)
        } else {
            format!("@@ [{}] {}: {} @@\n", r.index, r.op, if r.ok { "OK" } else { "FAIL" })
        };
        overhead += header.chars().count();
        if !r.error.is_empty() && !r.summary.contains(&r.error) {
            overhead += format!("  error: {}\n", r.error).chars().count();
        }
        if !r.output.is_empty() {
            overhead += 1; // conservative allowance for trailing '\n'
        }
    }
    if results.len() < total_steps {
        overhead += format!("[stopped early: {}/{} steps skipped]\n", total_steps - results.len(), total_steps)
            .chars()
            .count();
    }
    overhead
}

const MULTI_STEP_TRUNC_TIP: &str =
    "[tip: multiple steps hit shared batch budget; use parallel hush_explore calls for large multi-file reads]\n";
const DEBUG_BATCH_TRUNC_TIP: &str =
    "[HUSH-DEBUG: TRUNCATED] Batch step output was truncated by shared budget. If this forced a follow-up history lookup, full=true, or extra read turn, you MUST record it via hush_meta(action=\"feedback\"), propose a budget/algorithm fix, and report it to the user in your final reply.\n";

fn apply_batch_total_budget(ctx: &ExecContext, results: &mut [BatchStepResult], total_steps: usize, max_total_chars: usize) -> (bool, bool) {
    let overhead = batch_framing_overhead(results, total_steps);
    let pool = max_total_chars.saturating_sub(overhead);
    let lengths: Vec<usize> = results.iter().map(|r| r.output.chars().count()).collect();
    let per_step_cap = if ctx.opts.max_chars > 0 { ctx.opts.max_chars } else { CLIENT_INLINE_CHARS };
    let mut budgets = water_fill_budgets(&lengths, pool, per_step_cap);

    let trunc_cnt = results
        .iter()
        .zip(&budgets)
        .filter(|(r, &b)| r.output.chars().count() > b)
        .count();
    let tip_len = MULTI_STEP_TRUNC_TIP.chars().count();
    let emit_multi_tip = ctx.opts.mcp_mode && trunc_cnt >= 2 && pool > tip_len + 64;
    if emit_multi_tip {
        budgets = water_fill_budgets(&lengths, pool.saturating_sub(tip_len), per_step_cap);
    }

    for (r, &budget) in results.iter_mut().zip(&budgets) {
        if r.output.chars().count() <= budget {
            continue;
        }
        if r.history_id.is_empty() && !r.output.is_empty() {
            r.history_id = resolve_history_dir(&ctx.opts)
                .ok()
                .and_then(|d| save_history_full(&d, &r.output, &r.summary, "batch").ok())
                .map(|(id, _)| id)
                .unwrap_or_default();
        }
        let hint = if ctx.opts.mcp_mode {
            if !r.history_id.is_empty() {
                format!(
                    "\n[budget truncated -> hush_meta(action=\"history\", history_id=\"{}\", history_action=\"full\") or full=true]",
                    r.history_id
                )
            } else {
                "\n[budget truncated -> pass full=true]".to_string()
            }
        } else if !r.history_id.is_empty() {
            format!("\n[budget truncated -> hush history full {} (or --full)]", r.history_id)
        } else {
            "\n[budget truncated -> pass --full for complete output]".to_string()
        };
        let hint_chars = hint.chars().count();
        if budget > hint_chars + 16 {
            let body_budget = budget - hint_chars;
            let (mut body, _) = truncate_head_tail(&r.output, body_budget);
            let trimmed = body.trim_end_matches('\n');
            if trimmed.chars().count() > body_budget {
                body = clamp_chars_head_tail(trimmed, body_budget);
            } else if trimmed.len() != body.len() {
                body = trimmed.to_string();
            }
            r.output = format!("{}{}", body, hint);
        } else {
            r.output = clamp_chars_head_tail(&r.output, budget);
        }
        r.truncated = true;
    }
    (emit_multi_tip, ctx.opts.debug && trunc_cnt > 0)
}

fn build_step_opts(base: &GlobalOptions, s: &BatchStep) -> GlobalOptions {
    let mut opts = base.clone();
    if s.full { opts.full_output = true; }
    if s.max_chars > 0 { opts.max_chars = s.max_chars; }
    if let Some(vo) = &s.view_opts {
        if vo.active() { opts.view = vo.clone(); }
    } else if !s.view.is_empty() {
        if let Ok(parsed) = parse_view_spec(&s.view) { opts.view = parsed; }
    }
    opts
}

fn run_single_step(ctx: &ExecContext, idx: usize, op: &str, s: BatchStep, cancel: Option<Arc<AtomicBool>>) -> BatchStepResult {
    if matches!(op, "run" | "exec") {
        return run_batch_shell_step(ctx, idx, s, cancel);
    }
    let mut res = BatchStepResult { index: idx, op: op.to_string(), ..Default::default() };
    let disp_path = if s.path.is_empty() { "." } else { &s.path };

    let outcome: Result<(String, String), ApiError> = match op {
        "ctx" => build_workspace_ctx(ctx, &s.path, s.depth, s.limit, !s.no_map).map(|(t, _)| (format!("ctx {}", disp_path), t)),
        "map" => build_repo_map(ctx, &s.path, if s.limit == 0 { 60 } else { s.limit }, if s.depth == 0 { 30 } else { s.depth }).map(|(t, _)| (format!("map {}", disp_path), t)),
        "tree" => tree_dir_opts(ctx, &s.path, s.depth, s.limit, s.show_hidden, s.dirs_only).map(|(t, _)| (format!("tree {}", disp_path), t)),
        "ls" => list_dir(ctx, &s.path, s.depth, s.show_hidden, s.limit).map(|(t, _)| (format!("ls {}", disp_path), t)),
        "find" => find_files(ctx, &s.path, &s.pattern, &s.query, &s.kind, s.depth, s.limit).map(|(t, _)| (format!("find {} {}", s.pattern, s.query).trim().into(), t)),
        "grep" => {
            let gopts = GrepOptions {
                pattern: s.pattern.clone(), path: disp_path.into(), paths: s.paths.clone(), glob: s.glob.clone(),
                kind: if s.kind.is_empty() { "all".into() } else { s.kind.clone() },
                ignore_case: s.ignore_case, fixed: s.fixed,
                context: GrepOptions::resolve_context(s.context, s.before_context, s.after_context),
                before_context: s.before_context, after_context: s.after_context,
                explicit_context: s.explicit_context || s.context.is_some() || s.before_context > 0 || s.after_context > 0,
                limit: if s.limit == 0 { 200 } else { s.limit }, max_depth: if s.depth == 0 { DEFAULT_WALK_DEPTH } else { s.depth }, files_only: s.files_only, count_only: s.count_only,
            };
            grep_search(ctx, &gopts).map(|(t, _)| (format!("grep {:?}", s.pattern), t))
        }
        "cat" => {
            let mut ln = s.line_numbers;
            let mut filtered = Vec::new();
            for a in &s.args {
                match a.as_str() {
                    "-n" | "--line-number" | "--line-numbers" => ln = true,
                    "--plain" | "--no-line-numbers" => ln = false,
                    _ => filtered.push(a.clone()),
                }
            }
            let raw_paths = if !filtered.is_empty() { merge_split_path_slices(&filtered) }
                else if !s.path.is_empty() { vec![s.path.clone()] }
                else { return BatchStepResult { error: "cat requires at least one path".into(), ..res }; };
            let mut combined = String::new();
            let mut err = None;
            for p in &raw_paths {
                match read_file_lines(ctx, p, s.start, s.end, ln) {
                    Ok((t, _)) => {
                        if raw_paths.len() > 1 { combined.push_str(&format!("=== {} ===\n", p)); }
                        combined.push_str(&t);
                    }
                    Err(e) => { err = Some(e); break; }
                }
            }
            match err {
                Some(e) => Err(e),
                None => Ok((format!("cat {}", raw_paths.join(", ")), combined)),
            }
        }
        "head" | "tail" => {
            let paths = if !s.args.is_empty() { s.args.clone() }
                else if !s.path.is_empty() { vec![s.path.clone()] }
                else { return BatchStepResult { error: format!("{} requires at least one path", op), ..res }; };
            let n = if s.limit == 0 { 20 } else { s.limit };
            let mut combined = String::new();
            let mut err = None;
            for p in &paths {
                match ctx.resolve_path(p).and_then(|rp| read_text_file_bounded(&rp)) {
                    Ok(bytes) => {
                        let content = String::from_utf8_lossy(&bytes);
                        match apply_view(&content, &ViewOptions { mode: op.into(), lines: n, line_numbers: s.line_numbers, ..Default::default() }) {
                            Ok((t, _)) => {
                                if paths.len() > 1 { combined.push_str(&format!("=== {} ===\n", p)); }
                                combined.push_str(&t);
                            }
                            Err(e) => { err = Some(e); break; }
                        }
                    }
                    Err(e) => { err = Some(e); break; }
                }
            }
            match err {
                Some(e) => Err(e),
                None => Ok((format!("{} {}", op, paths.join(", ")), combined)),
            }
        }
        "stat" => stat_path(ctx, &s.path).map(|(t, _)| (format!("stat {}", s.path), t)),
        "which" => {
            let names = if !s.names.is_empty() { s.names.clone() } else if !s.path.is_empty() { vec![s.path.clone()] }
                else { return BatchStepResult { error: "which requires at least one command name".into(), ..res }; };
            Ok((format!("which {}", names.join(", ")), which_cmds(&names).0))
        }
        "sysinfo" => Ok(("sysinfo OK".into(), sysinfo(ctx).0)),
        "history" => run_history_command(&ctx.opts, &s.args).map(|(t, _)| (format!("history {}", s.args.join(" ")).trim().into(), t)),
        _ => Err(ApiError::usage(format!("unsupported batch op '{}'", op))),
    };

    match outcome {
        Ok((summary, output)) => {
            res.ok = true;
            res.summary = summary;
            res.output = output;
        }
        Err(e) => { res.error = e.to_string(); return res; }
    }

    if op != "history" && !res.output.is_empty() {
        let step_opts = build_step_opts(&ctx.opts, &s);
        let cwd_str = ctx.effective_cwd().display().to_string();
        let processed = process_output(OutputRequest {
            command: &res.summary, stdout: &res.output, stderr: "", cwd: &cwd_str,
            exit_code: 0, duration_ms: res.duration_ms, builtin: true,
            opts: &step_opts, source_tag: "batch", record_stats: false,
        });
        res.raw_bytes = processed.raw_bytes;
        res.truncated = processed.truncated;
        res.history_id = processed.history_id;
        res.output = processed.text;
    } else {
        res.raw_bytes = res.output.len();
    }
    res
}

fn extract_cmd_args(val: Option<&Value>) -> Result<Vec<String>, ApiError> {
    match val {
        Some(Value::String(s)) if !s.trim().is_empty() => Ok(vec![s.clone()]),
        Some(Value::Array(arr)) if !arr.is_empty() => Ok(arr.iter().map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())).collect()),
        _ => Err(ApiError::usage("run step requires 'cmd'")),
    }
}

fn run_batch_shell_step(ctx: &ExecContext, idx: usize, s: BatchStep, cancel: Option<Arc<AtomicBool>>) -> BatchStepResult {
    let mut res = BatchStepResult { index: idx, op: "run".into(), ..Default::default() };
    let cmd_args = match extract_cmd_args(s.cmd.as_ref().or(s.command.as_ref())) {
        Ok(a) => a,
        Err(e) => { res.error = e.to_string(); return res; }
    };
    let shell = resolve_shell(if !s.shell.is_empty() { &s.shell } else { &ctx.opts.shell });
    let command_text = build_command_string(&cmd_args, &shell);
    let req = ShellExecRequest {
        command: command_text.clone(),
        shell: (!s.shell.is_empty()).then_some(shell),
        cwd: (!s.cwd.is_empty()).then(|| s.cwd.clone()),
        env: s.env.clone(),
        timeout_sec: s.timeout_sec,
    };
    let mut data = match exec_shell_raw(ctx, &req, cancel) {
        Ok(d) => d,
        Err(e) => { res.error = e.to_string(); return res; }
    };
    let exit_code = data.get("exit_code").and_then(|v| v.as_i64()).unwrap_or(1) as i32;
    let duration_ms = data.get("duration_ms").and_then(|v| v.as_i64()).unwrap_or(0);
    let raw_stdout = data.remove("stdout").and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default();
    let raw_stderr = data.remove("stderr").and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default();
    let cwd_str = data.remove("cwd").and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default();

    let step_opts = build_step_opts(&ctx.opts, &s);
    let processed = process_output(OutputRequest {
        command: &command_text, stdout: &raw_stdout, stderr: &raw_stderr, cwd: &cwd_str,
        exit_code, duration_ms, builtin: false, opts: &step_opts, source_tag: "batch", record_stats: false,
    });
    let label = if command_text.chars().count() > 60 { format!("{}...", command_text.chars().take(57).collect::<String>()) } else { command_text.clone() };
    res.duration_ms = duration_ms;
    res.ok = exit_code == 0;
    res.truncated = processed.truncated;
    res.history_id = processed.history_id;
    res.raw_bytes = processed.raw_bytes;
    res.summary = format!("run `{}`: {}", label, processed.summary);
    res.output = processed.text;
    if !res.ok && is_windows_find_exe_collision(&command_text, &raw_stdout, &raw_stderr) {
        if !res.output.is_empty() && !res.output.ends_with('\n') { res.output.push('\n'); }
        res.output.push_str("hint: use '@find ...' instead of bare 'find' (Windows FIND.EXE).\n");
    }
    if !res.ok && res.output.is_empty() { res.error = format!("exit={}", exit_code); }
    res
}

fn is_windows_find_exe_collision(command_text: &str, stdout: &str, stderr: &str) -> bool {
    let first = command_text.trim_start().split_whitespace().next().unwrap_or("");
    if !first.eq_ignore_ascii_case("find") && !first.eq_ignore_ascii_case("find.exe") {
        return false;
    }
    let combined = format!("{}\n{}", stdout, stderr);
    combined.contains("FIND: Parameter format not correct")
        || combined.contains("FIND: Invalid switch")
        || combined.contains("FIND: 参数格式不正确")
        || combined.contains("FIND: 无效开关")
}

fn format_batch_results(results: &[BatchStepResult], total_steps: usize) -> String {
    let mut out = String::new();
    for (i, r) in results.iter().enumerate() {
        if i > 0 { out.push('\n'); }
        if !r.summary.is_empty() { out.push_str(&format!("@@ [{}] {} @@\n", r.index, r.summary)); }
        else { out.push_str(&format!("@@ [{}] {}: {} @@\n", r.index, r.op, if r.ok { "OK" } else { "FAIL" })); }
        if !r.error.is_empty() && !r.summary.contains(&r.error) { out.push_str(&format!("  error: {}\n", r.error)); }
        if !r.output.is_empty() {
            out.push_str(&r.output);
            if !r.output.ends_with('\n') { out.push('\n'); }
        }
    }
    if results.len() < total_steps {
        out.push_str(&format!("[stopped early: {}/{} steps skipped]\n", total_steps - results.len(), total_steps));
    }
    out
}
