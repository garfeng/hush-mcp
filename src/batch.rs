use crate::batch_dsl::{parse_batch_input, BatchStep};
use crate::ctx::build_workspace_ctx;
use crate::denoise::{denoise_with_history, detect_misplaced_view_flag_hint};
use crate::error::ApiError;
use crate::fs_ops::{
    find_files, grep_search, list_dir, merge_split_path_slices, read_file_lines, stat_path,
    sysinfo, tree_dir, which_cmds, GrepOptions,
};
use crate::history::{
    apply_client_output_policy, combine_client_output, format_truncation_hint, resolve_history_dir,
    run_history_command, save_history_with_id, truncate_head_tail,
};
use crate::map::build_repo_map;
use crate::project::detect_project;
use crate::shell::{build_command_string, exec_shell_raw, resolve_shell, ShellExecRequest};
use crate::stats::record_stat_ext;
use crate::types::{ExecContext, GlobalOptions, CLIENT_INLINE_CHARS};
use crate::view::parse_view_spec;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::atomic::AtomicBool;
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
    matches!(
        op,
        "ctx" | "map" | "tree" | "ls" | "find" | "grep" | "cat" | "stat" | "which" | "sysinfo" | "history"
    )
}

pub fn execute_batch(
    ctx: &ExecContext,
    input: &str,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<(String, Value, bool), ApiError> {
    let steps = parse_batch_input(input)?;
    let total_steps = steps.len();
    let mut results = Vec::with_capacity(total_steps);
    let mut all_ok = true;

    for (i, step) in steps.into_iter().enumerate() {
        let idx = i + 1;
        let op = step.op.to_ascii_lowercase();
        let res = run_single_step(ctx, idx, &op, step, cancel.clone());
        if !res.ok {
            all_ok = false;
            let ro = is_readonly_batch_op(&op);
            results.push(res);
            // Read-only steps continue on error; mutating/exec steps stop early.
            if !ro {
                break;
            }
        } else {
            results.push(res);
        }
    }

    let formatted = format_batch_results_with_options(&results, total_steps, &ctx.opts);
    let total_raw_bytes: usize = results
        .iter()
        .map(|r| r.raw_bytes.max(r.output.len()))
        .sum();
    let executed_steps = results.len();
    record_stat_ext(
        &format!("batch ({} steps)", executed_steps),
        total_raw_bytes,
        formatted.len(),
        "batch",
        if all_ok { 0 } else { 1 },
        "batch",
        executed_steps,
    );
    let json_val = json!({
        "ok": all_ok,
        "total_steps": total_steps,
        "executed_steps": executed_steps,
        "results": results,
    });
    Ok((formatted, json_val, all_ok))
}

fn run_single_step(
    ctx: &ExecContext,
    idx: usize,
    op: &str,
    s: BatchStep,
    cancel: Option<Arc<AtomicBool>>,
) -> BatchStepResult {
    let mut res = BatchStepResult {
        index: idx,
        op: op.to_string(),
        ..Default::default()
    };

    match op {
        "ctx" => match build_workspace_ctx(ctx, &s.path, s.depth, s.limit, true) {
            Ok((text, _)) => {
                res.ok = true;
                res.summary = format!("ctx {}", if s.path.is_empty() { "." } else { &s.path });
                res.output = text;
            }
            Err(e) => res.error = e.to_string(),
        },
        "map" => match build_repo_map(ctx, &s.path, 60, 30) {
            Ok((text, _)) => {
                res.ok = true;
                res.summary = format!("map {}", if s.path.is_empty() { "." } else { &s.path });
                res.output = text;
            }
            Err(e) => res.error = e.to_string(),
        },
        "tree" => match tree_dir(ctx, &s.path, s.depth, s.limit, false) {
            Ok((text, _)) => {
                res.ok = true;
                res.summary = format!("tree {}", if s.path.is_empty() { "." } else { &s.path });
                res.output = text;
            }
            Err(e) => res.error = e.to_string(),
        },
        "ls" => match list_dir(ctx, &s.path, s.depth, false, s.limit) {
            Ok((text, _)) => {
                res.ok = true;
                res.summary = format!("ls {}", if s.path.is_empty() { "." } else { &s.path });
                res.output = text;
            }
            Err(e) => res.error = e.to_string(),
        },
        "find" => match find_files(ctx, &s.path, &s.pattern, &s.query, &s.kind, s.depth, s.limit) {
            Ok((text, _)) => {
                res.ok = true;
                res.summary = format!("find {} {}", s.pattern, s.query).trim().to_string();
                res.output = text;
            }
            Err(e) => res.error = e.to_string(),
        },
        "grep" => {
            let gopts = GrepOptions {
                pattern: s.pattern.clone(),
                path: if s.path.is_empty() {
                    ".".to_string()
                } else {
                    s.path.clone()
                },
                glob: s.glob.clone(),
                ignore_case: s.ignore_case,
                fixed: s.fixed,
                context: s.context,
                limit: if s.limit == 0 { 200 } else { s.limit },
                files_only: false,
            };
            match grep_search(ctx, &gopts) {
                Ok((text, _)) => {
                    res.ok = true;
                    res.summary = format!("grep {:?}", s.pattern);
                    res.output = text;
                }
                Err(e) => res.error = e.to_string(),
            }
        }
        "cat" => {
            let raw_paths = if !s.args.is_empty() {
                merge_split_path_slices(&s.args)
            } else if !s.path.is_empty() {
                vec![s.path.clone()]
            } else {
                res.error = "cat requires at least one path".to_string();
                return res;
            };
            let mut combined = String::new();
            let mut all_good = true;
            for p in &raw_paths {
                match read_file_lines(ctx, p, s.start, s.end, true) {
                    Ok((text, _)) => {
                        if raw_paths.len() > 1 {
                            combined.push_str(&format!("=== {} ===\n", p));
                        }
                        combined.push_str(&text);
                    }
                    Err(e) => {
                        all_good = false;
                        res.error = e.to_string();
                        break;
                    }
                }
            }
            res.ok = all_good;
            res.summary = format!("cat {}", raw_paths.join(", "));
            res.output = combined;
        }
        "stat" => match stat_path(ctx, &s.path) {
            Ok((text, _)) => {
                res.ok = true;
                res.summary = format!("stat {}", s.path);
                res.output = text;
            }
            Err(e) => res.error = e.to_string(),
        },
        "which" => {
            let names = if !s.names.is_empty() {
                s.names.clone()
            } else if !s.path.is_empty() {
                vec![s.path.clone()]
            } else {
                res.error = "which requires at least one command name".to_string();
                return res;
            };
            let (text, _) = which_cmds(&names);
            res.ok = true;
            res.summary = format!("which {}", names.join(", "));
            res.output = text;
        }
        "sysinfo" => {
            let (text, _) = sysinfo(ctx);
            res.ok = true;
            res.summary = "sysinfo OK".to_string();
            res.output = text;
        }
        "history" => match run_history_command(&ctx.opts, &s.args) {
            Ok((text, _)) => {
                res.ok = true;
                res.summary = format!("history {}", s.args.join(" ")).trim().to_string();
                res.output = text;
            }
            Err(e) => res.error = e.to_string(),
        },
        "build" | "test" => {
            let cwd = ctx.effective_cwd();
            let Some(proj) = detect_project(&cwd) else {
                res.error = format!("could not auto-detect project type in {}", cwd.display());
                return res;
            };
            let mut cmd_str = if op == "build" {
                proj.build_cmd
            } else {
                proj.test_cmd
            };
            if !s.args.is_empty() {
                cmd_str.push(' ');
                cmd_str.push_str(&s.args.join(" "));
            }
            let mut run_step = s;
            run_step.cmd = Some(Value::String(cmd_str));
            return run_batch_shell_step(ctx, idx, run_step, cancel);
        }
        "run" | "exec" => return run_batch_shell_step(ctx, idx, s, cancel),
        _ => {
            res.error = format!("unsupported batch op '{}'", op);
        }
    }
    res
}

fn extract_cmd_args(val: Option<&Value>) -> Result<Vec<String>, ApiError> {
    match val {
        Some(Value::String(s)) if !s.trim().is_empty() => Ok(vec![s.clone()]),
        Some(Value::Array(arr)) if !arr.is_empty() => Ok(arr
            .iter()
            .map(|v| match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .collect()),
        _ => Err(ApiError::usage("run step requires 'cmd'")),
    }
}

fn run_batch_shell_step(
    ctx: &ExecContext,
    idx: usize,
    s: BatchStep,
    cancel: Option<Arc<AtomicBool>>,
) -> BatchStepResult {
    let mut res = BatchStepResult {
        index: idx,
        op: "run".to_string(),
        ..Default::default()
    };
    let cmd_args = match extract_cmd_args(s.cmd.as_ref().or(s.command.as_ref())) {
        Ok(a) => a,
        Err(e) => {
            res.error = e.to_string();
            return res;
        }
    };
    let shell = resolve_shell(if !s.shell.is_empty() {
        &s.shell
    } else {
        &ctx.opts.shell
    });
    let command_text = build_command_string(&cmd_args, &shell);

    let req = ShellExecRequest {
        command: command_text.clone(),
        shell: if s.shell.is_empty() {
            None
        } else {
            Some(shell)
        },
        cwd: if s.cwd.is_empty() {
            None
        } else {
            Some(s.cwd.clone())
        },
        env: s.env.clone(),
        timeout_sec: if s.timeout_sec > 0 {
            Some(s.timeout_sec)
        } else {
            None
        },
    };

    let mut data = match exec_shell_raw(ctx, &req, cancel) {
        Ok(d) => d,
        Err(e) => {
            res.error = e.to_string();
            return res;
        }
    };

    let exit_code = data.get("exit_code").and_then(|v| v.as_i64()).unwrap_or(1) as i32;
    let duration_ms = data
        .get("duration_ms")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let raw_stdout = data
        .get("stdout")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let raw_stderr = data
        .get("stderr")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let combined = combine_client_output(&raw_stdout, &raw_stderr);
    res.duration_ms = duration_ms;
    res.raw_bytes = combined.len();

    let label: String = if command_text.chars().count() > 60 {
        format!("{}...", command_text.chars().take(57).collect::<String>())
    } else {
        command_text.clone()
    };

    let mut step_opts = ctx.opts.clone();
    if s.full {
        step_opts.full_output = true;
    }
    if s.max_chars > 0 {
        step_opts.max_chars = s.max_chars;
    }
    if let Some(vo) = s.view_opts {
        if vo.active() {
            step_opts.view = vo;
        }
    } else if !s.view.is_empty() {
        if let Ok(parsed) = parse_view_spec(&s.view) {
            step_opts.view = parsed;
        }
    }

    if step_opts.view.active() || step_opts.full_output || s.raw || step_opts.max_chars > 0 {
        let _ = apply_client_output_policy(&step_opts, &mut data);
        res.ok = exit_code == 0;
        res.truncated = data
            .get("truncated")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        res.history_id = data
            .get("history_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        res.summary = format!("run `{}`: exit={}", label, exit_code);
        let mut out = combine_client_output(
            data.get("stdout").and_then(|v| v.as_str()).unwrap_or(""),
            data.get("stderr").and_then(|v| v.as_str()).unwrap_or(""),
        )
        .trim()
        .to_string();
        if let Some(hint) = data.get("truncation_hint").and_then(|v| v.as_str()) {
            if !hint.is_empty() {
                out.push_str(&format!("\n[{}]", hint));
            }
        }
        res.output = out;
        if !res.ok && res.output.is_empty() {
            res.error = format!("exit={}", exit_code);
        }
        return res;
    }

    // 3-layer denoising pipeline
    let max_inline = if step_opts.max_chars > 0 {
        step_opts.max_chars
    } else {
        CLIENT_INLINE_CHARS
    };
    let cwd_str = data
        .get("cwd")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let (mut den, history_id) = denoise_with_history(
        &command_text,
        &raw_stdout,
        &raw_stderr,
        &cwd_str,
        exit_code,
        duration_ms,
        &step_opts,
        "batch",
        max_inline,
    );
    let hint = detect_misplaced_view_flag_hint(&command_text, exit_code);
    if !hint.is_empty() {
        if !den.text.is_empty() {
            den.text.push('\n');
        }
        den.text.push_str(&hint);
    }

    res.ok = exit_code == 0;
    res.truncated = den.truncated;
    res.history_id = history_id;
    res.raw_bytes = combined.len();
    res.summary = format!("run `{}`: {}", label, den.summary);
    res.output = den.text;
    if !res.ok && res.output.is_empty() {
        res.error = format!("exit={}", exit_code);
    }
    res
}

pub fn format_batch_results_with_options(
    results: &[BatchStepResult],
    total_steps: usize,
    opts: &GlobalOptions,
) -> String {
    let full = format_batch_results_with_headers(results, total_steps, None);
    if opts.full_output {
        return full;
    }
    let max_inline = if opts.max_chars > 0 {
        opts.max_chars
    } else {
        CLIENT_INLINE_CHARS
    };
    if full.chars().count() <= max_inline {
        return full;
    }

    let hist_hint = if let Ok(dir) = resolve_history_dir(opts) {
        if let Ok((id, _)) = save_history_with_id(&dir, &full, "batch") {
            format!("[{}]", format_truncation_hint(&id))
        } else {
            String::new()
        }
    } else {
        String::new()
    };

    let empty_overrides = vec![String::new(); results.len()];
    let overhead = format_batch_results_with_headers(results, total_steps, Some(&empty_overrides));
    let extra = if hist_hint.is_empty() {
        0
    } else {
        hist_hint.chars().count() + 1
    };
    let budget = max_inline
        .saturating_sub(overhead.chars().count())
        .saturating_sub(extra)
        .saturating_sub(16)
        .max(400);

    let outputs: Vec<String> = results.iter().map(|r| r.output.clone()).collect();
    let budgeted = budget_outputs(&outputs, budget);
    let mut formatted = format_batch_results_with_headers(results, total_steps, Some(&budgeted));
    if !hist_hint.is_empty() {
        formatted.push_str(&hist_hint);
        formatted.push('\n');
    }
    formatted
}

fn format_batch_results_with_headers(
    results: &[BatchStepResult],
    total_steps: usize,
    override_outputs: Option<&[String]>,
) -> String {
    let mut out = String::new();
    for (i, r) in results.iter().enumerate() {
        let status = if r.ok { "OK" } else { "FAIL" };
        if !r.summary.is_empty() {
            out.push_str(&format!("[{}] {}\n", r.index, r.summary));
        } else {
            out.push_str(&format!("[{}] {}: {}\n", r.index, r.op, status));
        }
        if !r.error.is_empty() && !r.summary.contains(&r.error) {
            out.push_str(&format!("  error: {}\n", r.error));
        }
        let body = override_outputs
            .and_then(|ov| ov.get(i))
            .map(|s| s.as_str())
            .unwrap_or(&r.output);
        if !body.is_empty() {
            out.push_str(body);
            if !body.ends_with('\n') {
                out.push('\n');
            }
        }
    }
    if results.len() < total_steps {
        out.push_str(&format!(
            "[stopped early: {}/{} steps skipped]\n",
            total_steps - results.len(),
            total_steps
        ));
    }
    out
}

/// Water-filling character budget allocation across batch step outputs (1:1 with Go `budgetOutputs`).
pub fn budget_outputs(items: &[String], budget: usize) -> Vec<String> {
    let mut total = 0usize;
    let mut non_empty = Vec::new();
    for (i, s) in items.iter().enumerate() {
        let n = s.chars().count();
        total += n;
        if n > 0 {
            non_empty.push(i);
        }
    }
    let mut out = items.to_vec();
    if total <= budget || non_empty.is_empty() {
        return out;
    }

    non_empty.sort_by_key(|&idx| items[idx].chars().count());
    let mut remaining = budget;
    for (k, &idx) in non_empty.iter().enumerate() {
        let rem_count = non_empty.len() - k;
        let fair = remaining / rem_count;
        let n = items[idx].chars().count();
        if n <= fair {
            remaining = remaining.saturating_sub(n);
            continue;
        }
        let cap_chars = fair.max(120);
        let (trunc, _) = truncate_head_tail(&items[idx], cap_chars);
        let used = trunc.chars().count();
        out[idx] = trunc;
        remaining = remaining.saturating_sub(used);
    }
    out
}
