use crate::history::{combine_client_output, format_truncation_hint, truncate_head_tail};
use crate::jsfilter::{run_js_filters, JsFilterInput};
use crate::sandbox::parse_toml_string_array;
use crate::types::home_dir;
use regex::Regex;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::OnceLock;

#[derive(Debug, Clone)]
pub struct DenoiseResult {
    pub text: String,
    pub summary: String,
    pub filter_name: String,
    pub truncated: bool,
}

#[derive(Debug, Clone, Default)]
pub struct DeclarativeFilterRule {
    pub name: String,
    pub cmd_pattern: String,
    pub drop_patterns: Vec<String>,
    pub keep_patterns: Vec<String>,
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

/// Collapse consecutive duplicate lines and redundant blank lines.
fn dedup_lines(lines: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut prev: Option<&str> = None;
    let mut repeat_count = 0usize;
    let mut blank_run = 0usize;

    let flush_repeat = |out: &mut Vec<String>, count: &mut usize| {
        if *count > 0 {
            out.push(format!("  ... (repeated {} more times)", *count));
            *count = 0;
        }
    };

    for line in lines {
        if line.trim().is_empty() {
            flush_repeat(&mut out, &mut repeat_count);
            blank_run += 1;
            if blank_run <= 1 {
                out.push(String::new());
            }
            prev = Some("");
            continue;
        }
        blank_run = 0;
        if prev == Some(line.as_str()) {
            repeat_count += 1;
            continue;
        }
        flush_repeat(&mut out, &mut repeat_count);
        out.push(line.clone());
        prev = Some(line.as_str());
    }
    flush_repeat(&mut out, &mut repeat_count);
    out
}

/// Load declarative Layer-2 rules from `.lsh.toml` and `~/.lsh/filters/*.toml`.
pub fn load_declarative_rules(cwd: &Path) -> Vec<DeclarativeFilterRule> {
    let mut rules = Vec::new();
    let ws_toml = cwd.join(".lsh.toml");
    if let Ok(content) = fs::read_to_string(&ws_toml) {
        rules.extend(parse_declarative_toml(&content));
    }
    if let Some(h) = home_dir() {
        let dir = h.join(".lsh").join("filters");
        if let Ok(entries) = fs::read_dir(&dir) {
            let mut files: Vec<_> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("toml"))
                .collect();
            files.sort();
            for f in files {
                if let Ok(content) = fs::read_to_string(&f) {
                    rules.extend(parse_declarative_toml(&content));
                }
            }
        }
    }
    rules
}

fn parse_declarative_toml(content: &str) -> Vec<DeclarativeFilterRule> {
    let mut rules = Vec::new();
    let mut cur: Option<DeclarativeFilterRule> = None;

    for raw in content.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line == "[[filters]]" || line == "[[filter]]" {
            if let Some(r) = cur.take() {
                if !r.cmd_pattern.is_empty() {
                    rules.push(r);
                }
            }
            cur = Some(DeclarativeFilterRule::default());
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            if let Some(r) = cur.take() {
                if !r.cmd_pattern.is_empty() {
                    rules.push(r);
                }
            }
            continue;
        }
        if let Some(ref mut r) = cur {
            if let Some((k, v)) = line.split_once('=') {
                let key = k.trim();
                let val = v.trim();
                match key {
                    "name" => r.name = val.trim_matches(&['"', '\''][..]).to_string(),
                    "cmd" | "match" | "command" => {
                        r.cmd_pattern = val.trim_matches(&['"', '\''][..]).to_string()
                    }
                    "drop" => r.drop_patterns = parse_toml_string_array(val),
                    "keep" => r.keep_patterns = parse_toml_string_array(val),
                    _ => {}
                }
            }
        }
    }
    if let Some(r) = cur {
        if !r.cmd_pattern.is_empty() {
            rules.push(r);
        }
    }
    rules
}

fn apply_declarative_rule(
    rules: &[DeclarativeFilterRule],
    cmd: &str,
    lines: &[String],
) -> Option<(String, Vec<String>)> {
    for r in rules {
        let Ok(re) = Regex::new(&r.cmd_pattern) else {
            continue;
        };
        if !re.is_match(cmd) {
            continue;
        }
        let drop_res: Vec<Regex> = r
            .drop_patterns
            .iter()
            .filter_map(|p| Regex::new(p).ok())
            .collect();
        let keep_res: Vec<Regex> = r
            .keep_patterns
            .iter()
            .filter_map(|p| Regex::new(p).ok())
            .collect();

        let filtered: Vec<String> = lines
            .iter()
            .filter(|l| {
                if !keep_res.is_empty() && !keep_res.iter().any(|kr| kr.is_match(l)) {
                    return false;
                }
                !drop_res.iter().any(|dr| dr.is_match(l))
            })
            .cloned()
            .collect();
        let name = if r.name.is_empty() {
            "toml-rule".to_string()
        } else {
            r.name.clone()
        };
        return Some((name, filtered));
    }
    None
}

/// Layer 3 generic compiler/test diagnostic extraction when exit_code != 0.
fn extract_generic_diagnostics(lines: &[String]) -> Option<Vec<String>> {
    static DIAG_RE: OnceLock<Regex> = OnceLock::new();
    let diag_re = DIAG_RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:^.+?:\d+(?::\d+)?:\s*(?:error|fatal|warning)|^(?:error|fatal|panic|traceback|exception|fail(?:ed)?)\b|\b(?:CS\d{4}|MSB\d{4}|E\d{4}|TS\d{4})\b)",
        )
        .unwrap()
    });

    let mut include = vec![false; lines.len()];
    let mut hits = 0usize;
    for (i, line) in lines.iter().enumerate() {
        if diag_re.is_match(line) {
            hits += 1;
            let lo = i.saturating_sub(1);
            let hi = (i + 3).min(lines.len());
            for slot in &mut include[lo..hi] {
                *slot = true;
            }
        }
    }
    if hits == 0 {
        return None;
    }
    let kept: Vec<String> = lines
        .iter()
        .enumerate()
        .filter(|(i, _)| include[*i])
        .map(|(_, l)| l.clone())
        .collect();
    Some(kept)
}

/// Aggregate repeated compiler warnings into a compact count when > 5 warnings occur.
fn aggregate_warnings(lines: &[String]) -> Vec<String> {
    static WARN_RE: OnceLock<Regex> = OnceLock::new();
    let warn_re = WARN_RE.get_or_init(|| Regex::new(r"(?i)\bwarning(?:\s+[A-Z0-9]+)?\s*:").unwrap());
    let mut warn_counts: HashMap<String, usize> = HashMap::new();
    let mut non_warn = Vec::new();
    let mut total_warns = 0usize;

    for l in lines {
        if warn_re.is_match(l) {
            total_warns += 1;
            let key = l
                .split(':')
                .last()
                .unwrap_or(l)
                .trim()
                .chars()
                .take(80)
                .collect::<String>();
            *warn_counts.entry(key).or_insert(0) += 1;
        } else {
            non_warn.push(l.clone());
        }
    }
    if total_warns <= 6 {
        return lines.to_vec();
    }
    non_warn.push(format!(
        "[aggregated {} warnings across {} distinct types]",
        total_warns,
        warn_counts.len()
    ));
    non_warn
}

pub fn denoise_command_output(
    command: &str,
    stdout: &str,
    stderr: &str,
    cwd: &str,
    exit_code: i32,
    duration_ms: i64,
    history_id: &str,
    max_inline: usize,
) -> DenoiseResult {
    let clean_out = normalize_cr_overwrites(&strip_ansi(stdout));
    let clean_err = normalize_cr_overwrites(&strip_ansi(stderr));
    let combined = combine_client_output(&clean_out, &clean_err);
    let raw_lines: Vec<String> = combined.lines().map(|l| l.to_string()).collect();
    let cwd_path = if cwd.trim().is_empty() {
        std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
    } else {
        std::path::PathBuf::from(cwd)
    };

    // Layer 2a: QuickJS zero-IO sandbox filters (First-Match-Wins)
    let js_input = JsFilterInput {
        cmd: command.to_string(),
        stdout: clean_out.clone(),
        stderr: clean_err.clone(),
        combined: combined.clone(),
        lines: raw_lines.clone(),
        cwd: cwd_path.display().to_string(),
        exit_code,
        duration_ms,
    };

    let (mut text, mut summary, filter_name) = if let Some(js_res) = run_js_filters(&js_input, &cwd_path) {
        let sum = if js_res.summary.is_empty() {
            format!("exit={} ({})", exit_code, format_duration_ms(duration_ms))
        } else {
            js_res.summary
        };
        (js_res.text, sum, js_res.filter_name)
    } else {
        // Layer 1: generic cleanup + path relativization + dedup
        let mut lines: Vec<String> = raw_lines
            .iter()
            .map(|l| relativize_path_in_line(l, &cwd_path.display().to_string()))
            .collect();
        lines = dedup_lines(&lines);

        // Layer 2b: declarative TOML rules
        let rules = load_declarative_rules(&cwd_path);
        let mut fname = "layer1".to_string();
        if let Some((rname, filtered)) = apply_declarative_rule(&rules, command, &lines) {
            lines = filtered;
            fname = rname;
        } else if exit_code != 0 {
            // Layer 3: generic compiler diagnostic extraction
            if let Some(diag) = extract_generic_diagnostics(&lines) {
                lines = diag;
                fname = "layer3-diag".to_string();
            }
        } else {
            lines = aggregate_warnings(&lines);
        }

        let joined = lines.join("\n");
        let sum = if exit_code == 0 {
            format!("OK ({}L, {})", lines.len(), format_duration_ms(duration_ms))
        } else {
            format!(
                "exit={} ({}L, {})",
                exit_code,
                lines.len(),
                format_duration_ms(duration_ms)
            )
        };
        (joined, sum, fname)
    };

    let mut truncated = false;
    if max_inline > 0 && text.chars().count() > max_inline {
        let (t, _) = truncate_head_tail(&text, max_inline);
        text = t;
        truncated = true;
        let hint = format_truncation_hint(history_id);
        text.push_str(&format!("\n[{}]", hint));
    }

    if summary.is_empty() {
        summary = format!("exit={}", exit_code);
    }

    DenoiseResult {
        text,
        summary,
        filter_name,
        truncated,
    }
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
