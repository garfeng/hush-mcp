use crate::history::{combine_client_output, format_truncation_hint, resolve_history_dir, save_history_full, truncate_head_tail};
use crate::jsfilter::{has_custom_js_filters, run_js_filters, JsFilterInput};
use crate::stats::record_stat_ext;
use crate::types::{GlobalOptions, CLIENT_INLINE_CHARS};
use crate::view::apply_view;
use regex_lite::Regex;
use std::borrow::Cow;
use std::path::PathBuf;
use std::sync::OnceLock;

#[derive(Debug, Clone)]
pub struct DenoiseResult {
    pub text: String, pub summary: String, pub filter_name: String,
    pub truncated: bool, pub compressed: bool, pub custom_rule_matched: bool,
    pub raw_lines: usize, pub emitted_lines: usize, pub history_id: String, pub raw_bytes: usize,
}

pub struct OutputRequest<'a> {
    pub command: &'a str, pub stdout: &'a str, pub stderr: &'a str, pub cwd: &'a str,
    pub exit_code: i32, pub duration_ms: i64, pub builtin: bool,
    pub opts: &'a GlobalOptions, pub source_tag: &'a str, pub record_stats: bool,
}

pub fn strip_ansi_cow(input: &str) -> Cow<'_, str> {
    if !input.as_bytes().contains(&0x1b) { return Cow::Borrowed(input); }
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\x1b(?:\[[0-9:;?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\)|[PX^_][^\x1b]*\x1b\\|[()][0-9A-Za-z]|[@-Z\\-_])").unwrap()).replace_all(input, "")
}
pub fn strip_ansi(input: &str) -> String { strip_ansi_cow(input).into_owned() }

pub fn normalize_cr_overwrites_cow(input: &str) -> Cow<'_, str> {
    if !input.as_bytes().contains(&b'\r') { return Cow::Borrowed(input); }
    let norm = input.replace("\r\n", "\n");
    if !norm.as_bytes().contains(&b'\r') { return Cow::Owned(norm); }
    let lines: Vec<&str> = norm.split('\n').map(|line| {
        if !line.contains('\r') { return line; }
        let last = line.rsplit('\r').next().unwrap_or("");
        if last.is_empty() { line.rsplit('\r').find(|s| !s.is_empty()).unwrap_or("") } else if last.trim().is_empty() { "" } else { last }
    }).collect();
    Cow::Owned(lines.join("\n"))
}
pub fn normalize_cr_overwrites(input: &str) -> String { normalize_cr_overwrites_cow(input).into_owned() }

pub fn relativize_path_in_line(line: &str, cwd: &str) -> String {
    let cwd_slash = cwd.trim().trim_end_matches(&['/', '\\'][..]).replace('\\', "/");
    if cwd_slash.is_empty() { return line.into(); }
    let p_slash = format!("{}/", cwd_slash);
    let p_bs = format!("{}\\", cwd_slash.replace('/', "\\"));
    let out = replace_at_boundary(line, &p_slash);
    if p_bs != p_slash { replace_at_boundary(&out, &p_bs) } else { out }
}

fn replace_at_boundary(line: &str, prefix: &str) -> String {
    if line.len() < prefix.len() { return line.into(); }
    #[cfg(windows)] let (hay, pat) = (line.to_ascii_lowercase(), prefix.to_ascii_lowercase());
    #[cfg(not(windows))] let (hay, pat) = (line, prefix);
    let (mut out, mut pos, bytes) = (String::with_capacity(line.len()), 0, line.as_bytes());
    while let Some(rel) = hay[pos..].find(&pat) {
        let abs = pos + rel;
        let bound = abs == 0 || matches!(bytes[abs - 1], b' ' | b'\t' | b'"' | b'\'' | b'(' | b'[' | b'<' | b'=' | b':' | b',' | b';');
        if bound { out.push_str(&line[pos..abs]); pos = abs + prefix.len(); }
        else { out.push_str(&line[pos..abs + 1]); pos = abs + 1; }
    }
    if pos == 0 { line.into() } else { out.push_str(&line[pos..]); out }
}

pub fn suggest_filter_name(command: &str) -> String {
    let parts: Vec<String> = command.split_whitespace().filter(|t| !t.starts_with('-') && !t.contains('='))
        .map(|t| t.rsplit(&['/', '\\'][..]).next().unwrap_or(t).trim_end_matches(".exe").trim_end_matches(".cmd").trim_end_matches(".bat")
            .chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')).map(|c| c.to_ascii_lowercase()).collect::<String>())
        .filter(|s| !s.is_empty()).take(2).collect();
    if parts.is_empty() { "custom".into() } else { parts.join("-") }
}

pub fn format_single_footer(cmd: &str, filter: &str, hid: &str, raw_lines: usize, truncated: bool, compressed: bool, generic: bool) -> String {
    format_single_footer_for(cmd, filter, hid, raw_lines, truncated, compressed, generic, false, false)
}

pub fn format_single_footer_for(cmd: &str, filter: &str, hid: &str, raw_lines: usize, truncated: bool, compressed: bool, generic: bool, mcp_mode: bool, _debug: bool) -> String {
    if !truncated && !compressed { return String::new(); }
    let suf = if generic { format!("; write .hush/filters/{}.js for tailored filtering", suggest_filter_name(cmd)) } else { String::new() };
    if mcp_mode {
        if truncated {
            if !hid.is_empty() { format!("[truncated -> ({}L) exec(argv=[\"history\", \"cat\", \"{}:A-B\"]) | [\"history\", \"grep\", \"<pat>\", \"{}\"] or full=true{}]", raw_lines, hid, hid, suf) }
            else { format!("[pass full=true or max_chars=N for complete output{}]", suf) }
        } else if !hid.is_empty() {
            format!("[filtered by {} -> ({}L) exec(argv=[\"history\", \"cat\", \"{}:A-B\"]) | [\"history\", \"full\", \"{}\"] or full=true{}]", filter, raw_lines, hid, hid, suf)
        } else {
            format!("[filtered by {} -> ({}L) pass full=true for raw output{}]", filter, raw_lines, suf)
        }
    } else if truncated {
        if !hid.is_empty() { format!("[truncated -> ({}L) hush history cat {}:A-B | hush history grep <pat> {} | hush history full {} (or --full){}]", raw_lines, hid, hid, hid, suf) }
        else { format!("[{}{}]", format_truncation_hint(""), suf) }
    } else if !hid.is_empty() {
        format!("[filtered by {} -> ({}L) hush history cat {}:A-B | hush history full {} (or --full){}]", filter, raw_lines, hid, hid, suf)
    } else {
        format!("[filtered by {} -> ({}L) pass --full for raw output{}]", filter, raw_lines, suf)
    }
}

pub fn process_output(req: OutputRequest<'_>) -> DenoiseResult {
    let raw_combined = combine_client_output(req.stdout, req.stderr);
    let (raw_bytes, raw_line_count) = (raw_combined.len(), raw_combined.lines().count());
    let max_inline = if req.opts.max_chars > 0 { req.opts.max_chars } else { CLIENT_INLINE_CHARS };
    let default_sum = format!("exit={} ({})", req.exit_code, format_duration_ms(req.duration_ms));

    let mut cmd_words = req.command.split_whitespace();
    let is_history_cmd = req.builtin && cmd_words.next().is_some_and(|w| w.trim_matches(&['"', '\''][..]).eq_ignore_ascii_case("history"));
    let is_history_cat = is_history_cmd && cmd_words.next().is_some_and(|w| w.trim_matches(&['"', '\''][..]).eq_ignore_ascii_case("cat"));

    if !req.opts.view.active() && (req.opts.full_output || is_history_cat) {
        let fname = if req.opts.full_output { "raw" } else { "builtin" };
        if req.record_stats { record_stat_ext(req.command, raw_bytes, raw_combined.len(), fname, req.exit_code, req.source_tag, 0); }
        if req.opts.debug {
            crate::debug_log::push_trace(crate::debug_log::DenoiseTrace {
                cmd: req.command.into(),
                filter_name: fname.into(),
                history_id: String::new(),
                truncated: false,
                raw_text: raw_combined.clone(),
                filtered_text: raw_combined.clone(),
                final_text: raw_combined.clone(),
            });
        }
        return DenoiseResult { text: raw_combined, summary: default_sum, filter_name: fname.into(), truncated: false, compressed: false, custom_rule_matched: false, raw_lines: raw_line_count, emitted_lines: raw_line_count, history_id: String::new(), raw_bytes };
    }

    let cwd_path = if req.cwd.trim().is_empty() { std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")) } else { PathBuf::from(req.cwd) };
    let (mut text, mut summary, filter_name, mut truncated, generic, custom, compare_base, skip_cap) =
        if req.opts.view.active() {
            let vt = apply_view(&raw_combined, &req.opts.view).map(|(t, _)| t).unwrap_or_else(|_| raw_combined.clone());
            let fname = format!("view:{}", req.opts.view.mode);
            let sum = format!("{} ({}L)", fname, vt.lines().count());
            (vt, sum, fname, false, false, true, raw_combined.clone(), req.opts.full_output)
        } else if req.builtin && !has_custom_js_filters(&cwd_path) {
            let trunc = max_inline > 0 && raw_combined.len() > max_inline && raw_combined.chars().count() > max_inline;
            let t = if trunc { truncate_head_tail(&raw_combined, max_inline).0 } else { raw_combined.clone() };
            (t, default_sum, "builtin.js".into(), trunc, false, false, raw_combined.clone(), false)
        } else {
            let (co, ce, comb) = if req.builtin { (req.stdout.into(), req.stderr.into(), raw_combined.clone()) } else {
                let (a, b) = (normalize_cr_overwrites(&strip_ansi(req.stdout)), normalize_cr_overwrites(&strip_ansi(req.stderr)));
                let c = combine_client_output(&a, &b); (a, b, c)
            };
            let js_in = JsFilterInput { cmd: req.command.into(), stdout: co, stderr: ce, lines: comb.lines().map(str::to_string).collect(), combined: comb.clone(), cwd: cwd_path.display().to_string(), exit_code: req.exit_code, duration_ms: req.duration_ms, builtin: req.builtin, max_chars: max_inline };
            let (t, sum, fname, trunc) = match run_js_filters(&js_in, &cwd_path) {
                Some(r) => (r.text, if r.summary.is_empty() { default_sum } else { r.summary }, r.filter_name, r.truncated),
                None => (comb.clone(), default_sum, "fallback".into(), false),
            };
            let gen = fname == "default.js" || fname == "fallback";
            (t, sum, fname.clone(), trunc, gen, !gen && fname != "builtin.js", comb, false)
        };

    let filtered_before_cap = if req.opts.debug { text.clone() } else { String::new() };
    if !skip_cap && max_inline > 0 && text.len() > max_inline && text.chars().count() > max_inline {
        text = truncate_head_tail(&text, max_inline).0;
        truncated = true;
    }
    let emitted_lines = text.lines().count();
    let compressed = truncated || emitted_lines < raw_line_count || text.trim_end() != compare_base.trim_end();
    let should_archive = !is_history_cmd && (compressed || truncated || (max_inline > 0 && raw_combined.len() > max_inline && raw_combined.chars().count() > max_inline));
    let history_id = if should_archive && !raw_combined.is_empty() {
        resolve_history_dir(req.opts).ok().and_then(|d| save_history_full(&d, &raw_combined, req.command, req.source_tag).ok()).map(|(id, _)| id).unwrap_or_default()
    } else { String::new() };

    let footer = format_single_footer_for(req.command, &filter_name, &history_id, raw_line_count, truncated, compressed, generic, req.opts.mcp_mode, req.opts.debug);
    if !footer.is_empty() { if !text.is_empty() { text.push('\n'); } text.push_str(&footer); }
    if !req.builtin && !req.opts.mcp_mode && !req.opts.view.active() && req.exit_code != 0 {
        if req.command.split_whitespace().skip(1).any(|w| matches!(w.split('=').next().unwrap_or(w), "--tail" | "--head" | "--full" | "--max-chars" | "--grep" | "--fuzzy" | "--view")) {
            if !text.is_empty() { text.push('\n'); }
            text.push_str("hint: hush view flags must come before the wrapped command");
        }
    }
    if summary.is_empty() { summary = format!("exit={}", req.exit_code); }
    if req.record_stats {
        record_stat_ext(req.command, raw_bytes, text.len(), &filter_name, req.exit_code, req.source_tag, 0);
    }
    if req.opts.debug {
        crate::debug_log::push_trace(crate::debug_log::DenoiseTrace {
            cmd: req.command.into(),
            filter_name: filter_name.clone(),
            history_id: history_id.clone(),
            truncated,
            raw_text: raw_combined,
            filtered_text: filtered_before_cap,
            final_text: text.clone(),
        });
    }
    DenoiseResult { text, summary, filter_name, truncated, compressed, custom_rule_matched: custom, raw_lines: raw_line_count, emitted_lines, history_id, raw_bytes }
}

pub fn denoise_command_output(command: &str, stdout: &str, stderr: &str, cwd: &str, exit_code: i32, duration_ms: i64, _hid: &str, max_inline: usize) -> DenoiseResult {
    let mut opts = GlobalOptions::default();
    opts.max_chars = max_inline;
    process_output(OutputRequest { command, stdout, stderr, cwd, exit_code, duration_ms, builtin: false, opts: &opts, source_tag: "cli", record_stats: false })
}

pub fn format_duration_ms(ms: i64) -> String { if ms >= 1000 { format!("{:.2}s", ms as f64 / 1000.0) } else { format!("{}ms", ms) } }
