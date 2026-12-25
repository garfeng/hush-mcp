use crate::history::{
    combine_client_output, format_truncation_hint, resolve_history_dir, save_history_full,
    truncate_head_tail,
};
use crate::jsfilter::{run_js_filters, JsFilterInput};
use crate::stats::record_stat_ext;
use crate::types::{GlobalOptions, CLIENT_INLINE_CHARS};
use crate::view::apply_view;
use regex_lite::Regex;
use std::sync::OnceLock;

#[derive(Debug, Clone)]
pub struct DenoiseResult {
    pub text: String,
    pub summary: String,
    pub filter_name: String,
    pub truncated: bool,
    pub compressed: bool,
    pub custom_rule_matched: bool,
    pub raw_lines: usize,
    pub emitted_lines: usize,
    pub history_id: String,
    pub raw_bytes: usize,
}

pub struct OutputRequest<'a> {
    pub command: &'a str,
    pub stdout: &'a str,
    pub stderr: &'a str,
    pub cwd: &'a str,
    pub exit_code: i32,
    pub duration_ms: i64,
    pub builtin: bool,
    pub opts: &'a GlobalOptions,
    pub source_tag: &'a str,
    pub record_stats: bool,
}

pub fn strip_ansi(input: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"\x1b(?:\[[0-9;?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\)|[@-Z\\-_])")
            .unwrap()
    });
    re.replace_all(input, "").into_owned()
}

/// Simulate carriage-return (`\r`) progress-bar overwrites per line.
pub fn normalize_cr_overwrites(input: &str) -> String {
    let norm = input.replace("\r\n", "\n");
    let mut out_lines = Vec::new();
    for line in norm.split('\n') {
        if line.contains('\r') {
            let last = line
                .split('\r')
                .rev()
                .find(|seg| !seg.trim().is_empty())
                .unwrap_or("");
            out_lines.push(last);
        } else {
            out_lines.push(line);
        }
    }
    out_lines.join("\n")
}

/// Relativize absolute workspace paths appearing inside a line.
pub fn relativize_path_in_line(line: &str, cwd: &str) -> String {
    if cwd.trim().is_empty() {
        return line.to_string();
    }
    let cwd_slash = cwd.trim_end_matches(&['/', '\\'][..]).replace('\\', "/");
    let cwd_backslash = cwd_slash.replace('/', "\\");
    let mut out = line.to_string();
    if !cwd_slash.is_empty() {
        let with_slash = format!("{}/", cwd_slash);
        out = out.replace(&with_slash, "");
    }
    if !cwd_backslash.is_empty() && cwd_backslash != cwd_slash {
        let with_bs = format!("{}\\", cwd_backslash);
        out = out.replace(&with_bs, "");
    }
    out
}

/// Suggest a clean `.lsh/filters/<name>.js` filename stem from a command string.
pub fn suggest_filter_name(command: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    for tok in command.split_whitespace() {
        if tok.starts_with('-') || tok.contains('=') {
            continue;
        }
        let base = tok
            .rsplit(&['/', '\\'][..])
            .next()
            .unwrap_or(tok)
            .trim_end_matches(".exe")
            .trim_end_matches(".cmd")
            .trim_end_matches(".bat");
        let clean: String = base
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .map(|c| c.to_ascii_lowercase())
            .collect();
        if !clean.is_empty() {
            parts.push(clean);
            if parts.len() >= 2 {
                break;
            }
        }
    }
    if parts.is_empty() {
        "custom".to_string()
    } else {
        parts.join("-")
    }
}

/// Build at most ONE concise footer hint line for the processed output.
pub fn format_single_footer(
    command: &str,
    filter_name: &str,
    history_id: &str,
    raw_lines: usize,
    truncated: bool,
    compressed: bool,
    is_generic_fallback: bool,
) -> String {
    if !truncated && !compressed {
        return String::new();
    }
    let sug = suggest_filter_name(command);
    let custom_suffix = if is_generic_fallback {
        format!("; write .lsh/filters/{}.js for tailored filtering", sug)
    } else {
        String::new()
    };

    if truncated {
        if !history_id.is_empty() {
            format!(
                "[truncated -> ({}L) lsh history cat -s A -e B {} | lsh history grep <pat> {} | lsh history full {} (or --full){}]",
                raw_lines, history_id, history_id, history_id, custom_suffix
            )
        } else {
            format!(
                "[{}{}]",
                format_truncation_hint(""),
                custom_suffix
            )
        }
    } else if !history_id.is_empty() {
        format!(
            "[filtered by {} -> ({}L) lsh history cat -s A -e B {} | lsh history full {} (or --full){}]",
            filter_name, raw_lines, history_id, history_id, custom_suffix
        )
    } else {
        format!(
            "[filtered by {} -> ({}L) pass --full for raw output{}]",
            filter_name, raw_lines, custom_suffix
        )
    }
}

/// Single unified output pipeline for ALL lsh commands (built-in, shell, batch steps, and MCP):
///
/// 1. Bypass (`--full` / `--no-truncate` / `--raw` / `--filter raw` without explicit view):
///    skip JS filter chain and truncation, return raw output verbatim.
/// 2. Explicit view (`--grep` / `--tail` / `--head` / `--fuzzy` / `--view`):
///    apply view, enforce max_chars cap unless `--full`, archive raw history, attach 1-line footer.
/// 3. Priority-ordered JS filter chain (workspace > user > embedded language > builtin.js > default.js):
///    execute the highest-priority matching JS filter; enforce Rust 16K hard safety guardrail;
///    archive raw history whenever content was reduced or truncated; attach at most 1 footer line;
///    record stats.
pub fn process_output(req: OutputRequest<'_>) -> DenoiseResult {
    let raw_combined = combine_client_output(req.stdout, req.stderr);
    let raw_bytes = raw_combined.len();
    let raw_line_count = raw_combined.lines().count();
    let max_inline = if req.opts.max_chars > 0 {
        req.opts.max_chars
    } else {
        CLIENT_INLINE_CHARS
    };

    // 1. Bypass path (--full / --raw / --filter raw without explicit view)
    let bypass = !req.opts.view.active()
        && (req.opts.full_output
            || req.opts.raw_output
            || req.opts.filter_mode.eq_ignore_ascii_case("raw"));
    if bypass {
        let res = DenoiseResult {
            text: raw_combined,
            summary: format!(
                "exit={} ({})",
                req.exit_code,
                format_duration_ms(req.duration_ms)
            ),
            filter_name: "raw".to_string(),
            truncated: false,
            compressed: false,
            custom_rule_matched: false,
            raw_lines: raw_line_count,
            emitted_lines: raw_line_count,
            history_id: String::new(),
            raw_bytes,
        };
        if req.record_stats && !req.builtin {
            record_stat_ext(
                req.command,
                raw_bytes,
                res.text.len(),
                &res.filter_name,
                req.exit_code,
                req.source_tag,
                0,
            );
        }
        return res;
    }

    // 2. Explicit first-call view (--grep / --tail / --head / --fuzzy / --view)
    if req.opts.view.active() {
        let view_text = apply_view(&raw_combined, &req.opts.view)
            .map(|(t, _)| t)
            .unwrap_or_else(|_| raw_combined.clone());
        let mut text = view_text;
        let mut truncated = false;
        if !req.opts.full_output && max_inline > 0 && text.chars().count() > max_inline {
            text = truncate_head_tail(&text, max_inline).0;
            truncated = true;
        }
        let emitted_lines = text.lines().count();
        let compressed = truncated || text.trim_end() != raw_combined.trim_end();
        let filter_name = format!("view:{}", req.opts.view.mode);
        let history_id = maybe_save_history(
            req.opts,
            &raw_combined,
            req.command,
            req.source_tag,
            compressed || truncated || raw_combined.chars().count() > max_inline,
        );
        let footer = format_single_footer(
            req.command,
            &filter_name,
            &history_id,
            raw_line_count,
            truncated,
            compressed,
            false,
        );
        if !footer.is_empty() {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&footer);
        }
        if req.record_stats {
            record_stat_ext(
                req.command,
                raw_bytes,
                text.len(),
                &filter_name,
                req.exit_code,
                req.source_tag,
                0,
            );
        }
        return DenoiseResult {
            text,
            summary: format!("{} ({}L)", filter_name, emitted_lines),
            filter_name,
            truncated,
            compressed,
            custom_rule_matched: true,
            raw_lines: raw_line_count,
            emitted_lines,
            history_id,
            raw_bytes,
        };
    }

    // 3. Single priority-ordered JS filter chain (applies identically to built-in & shell commands)
    let (clean_out, clean_err, combined) = if req.builtin {
        (
            req.stdout.to_string(),
            req.stderr.to_string(),
            raw_combined.clone(),
        )
    } else {
        let co = normalize_cr_overwrites(&strip_ansi(req.stdout));
        let ce = normalize_cr_overwrites(&strip_ansi(req.stderr));
        let comb = combine_client_output(&co, &ce);
        (co, ce, comb)
    };
    let clean_lines: Vec<String> = combined.lines().map(|l| l.to_string()).collect();
    let cwd_path = if req.cwd.trim().is_empty() {
        std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
    } else {
        std::path::PathBuf::from(req.cwd)
    };

    let js_input = JsFilterInput {
        cmd: req.command.to_string(),
        stdout: clean_out,
        stderr: clean_err,
        combined: combined.clone(),
        lines: clean_lines,
        cwd: cwd_path.display().to_string(),
        exit_code: req.exit_code,
        duration_ms: req.duration_ms,
        builtin: req.builtin,
        max_chars: max_inline,
    };

    let (mut text, mut summary, filter_name, mut truncated) =
        if let Some(js_res) = run_js_filters(&js_input, &cwd_path) {
            let sum = if js_res.summary.is_empty() {
                format!(
                    "exit={} ({})",
                    req.exit_code,
                    format_duration_ms(req.duration_ms)
                )
            } else {
                js_res.summary
            };
            (js_res.text, sum, js_res.filter_name, js_res.truncated)
        } else {
            // Hard fallback if even default.js failed (e.g. broken user override)
            (
                combined.clone(),
                format!(
                    "exit={} ({})",
                    req.exit_code,
                    format_duration_ms(req.duration_ms)
                ),
                "fallback".to_string(),
                false,
            )
        };

    // Final Rust 16K safety guardrail in case a custom/overridden JS filter returned > max_inline
    if max_inline > 0 && text.chars().count() > max_inline {
        text = truncate_head_tail(&text, max_inline).0;
        truncated = true;
    }

    let emitted_lines = text.lines().count();
    let compressed = truncated
        || emitted_lines < raw_line_count
        || text.trim_end() != combined.trim_end();

    let is_generic_fallback = filter_name == "default.js" || filter_name == "fallback";
    let custom_rule_matched = !is_generic_fallback && filter_name != "builtin.js";

    let history_id = maybe_save_history(
        req.opts,
        &raw_combined,
        req.command,
        req.source_tag,
        compressed || truncated || (max_inline > 0 && raw_combined.chars().count() > max_inline),
    );

    let footer = format_single_footer(
        req.command,
        &filter_name,
        &history_id,
        raw_line_count,
        truncated,
        compressed,
        is_generic_fallback,
    );
    if !footer.is_empty() {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&footer);
    }

    if !req.builtin {
        let misplaced = detect_misplaced_view_flag_hint(req.command, req.exit_code);
        if !misplaced.is_empty() {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&misplaced);
        }
    }

    if summary.is_empty() {
        summary = format!("exit={}", req.exit_code);
    }

    if req.record_stats && (!req.builtin || compressed || truncated) {
        record_stat_ext(
            req.command,
            raw_bytes,
            text.len(),
            &filter_name,
            req.exit_code,
            req.source_tag,
            0,
        );
    }

    DenoiseResult {
        text,
        summary,
        filter_name,
        truncated,
        compressed,
        custom_rule_matched,
        raw_lines: raw_line_count,
        emitted_lines,
        history_id,
        raw_bytes,
    }
}

fn maybe_save_history(
    opts: &GlobalOptions,
    raw_combined: &str,
    command: &str,
    source_tag: &str,
    should_save: bool,
) -> String {
    if !should_save || raw_combined.is_empty() {
        return String::new();
    }
    if let Ok(dir) = resolve_history_dir(opts) {
        if let Ok((id, _)) = save_history_full(&dir, raw_combined, command, source_tag) {
            return id;
        }
    }
    String::new()
}

/// Convenience wrapper kept for direct unit tests and simple callers.
pub fn denoise_command_output(
    command: &str,
    stdout: &str,
    stderr: &str,
    cwd: &str,
    exit_code: i32,
    duration_ms: i64,
    _history_id: &str,
    max_inline: usize,
) -> DenoiseResult {
    let mut opts = GlobalOptions::default();
    opts.max_chars = max_inline;
    process_output(OutputRequest {
        command,
        stdout,
        stderr,
        cwd,
        exit_code,
        duration_ms,
        builtin: false,
        opts: &opts,
        source_tag: "cli",
        record_stats: false,
    })
}

pub fn format_duration_ms(duration_ms: i64) -> String {
    if duration_ms >= 1000 {
        format!("{:.2}s", duration_ms as f64 / 1000.0)
    } else {
        format!("{}ms", duration_ms)
    }
}

pub fn detect_misplaced_view_flag_hint(command_text: &str, exit_code: i32) -> String {
    if exit_code == 0 {
        return String::new();
    }
    let words: Vec<&str> = command_text.split_whitespace().collect();
    for &w in words.iter().skip(1) {
        let flag = w.split('=').next().unwrap_or(w);
        if matches!(
            flag,
            "--tail" | "--head" | "--full" | "--no-truncate" | "--max-chars"
        ) {
            return "hint: lsh view flags must come before the wrapped command".to_string();
        }
    }
    String::new()
}
