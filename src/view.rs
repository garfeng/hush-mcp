use crate::chunks::{format_grep_hunks, format_line_slice, normalize_lines, split_normalized_lines};
use crate::error::{parse_num_flag, ApiError};
use crate::types::ViewOptions;
use regex_lite::{Regex, RegexBuilder};
use serde_json::{json, Value};
use std::collections::HashSet;

pub enum LineMatcher { Regex(Regex), Literal(String), AsciiCi(Vec<u8>), UnicodeCi(String) }

impl LineMatcher {
    pub fn new(pattern: &str, ignore_case: bool, fixed: bool) -> Self {
        if !fixed { if let Ok(re) = RegexBuilder::new(pattern).case_insensitive(ignore_case).build() { return Self::Regex(re); } }
        if !ignore_case { Self::Literal(pattern.into()) }
        else if pattern.is_ascii() { Self::AsciiCi(pattern.bytes().map(|b| b.to_ascii_lowercase()).collect()) }
        else { Self::UnicodeCi(pattern.to_lowercase()) }
    }
    #[inline]
    pub fn is_match(&self, line: &str) -> bool {
        match self {
            Self::Regex(re) => re.is_match(line),
            Self::Literal(p) => line.contains(p.as_str()),
            Self::AsciiCi(n) => n.is_empty() || line.as_bytes().windows(n.len()).any(|w| w.iter().zip(n).all(|(a, b)| a.to_ascii_lowercase() == *b)),
            Self::UnicodeCi(p) => line.to_lowercase().contains(p.as_str()),
        }
    }
}

pub fn parse_view_spec(spec: &str) -> Result<ViewOptions, ApiError> {
    let trimmed = spec.trim();
    if trimmed.is_empty() { return Ok(ViewOptions::default()); }
    let (mode, arg) = trimmed.split_once(':').map(|(m, a)| (m.trim().to_ascii_lowercase(), a.trim())).unwrap_or_else(|| (trimmed.to_ascii_lowercase(), ""));
    let mut v = ViewOptions::default();
    match mode.as_str() {
        "tail" | "head" => { v.lines = if arg.is_empty() { 50 } else { parse_num_flag(&format!("view {}", mode), arg)? }; v.mode = mode; }
        "grep" | "fuzzy" => {
            if arg.is_empty() { return Err(ApiError::usage(format!("view {}:<pattern> requires a pattern", mode))); }
            v.limit = if mode == "grep" { 100 } else { 40 };
            v.mode = mode; v.pattern = arg.into();
        }
        _ => return Err(ApiError::usage(format!("unsupported view mode '{}' (expected tail|head|grep|fuzzy)", mode))),
    }
    Ok(v)
}

pub fn apply_view(text: &str, opts: &ViewOptions) -> Result<(String, Value), ApiError> {
    let norm = normalize_lines(text);
    let lines = split_normalized_lines(&norm);
    let total = lines.len();
    match opts.mode.as_str() {
        "tail" | "head" => {
            let n = if opts.lines == 0 { 50 } else { opts.lines };
            let (s, e) = if opts.mode == "tail" { (total.saturating_sub(n), total) } else { (0, n.min(total)) };
            let slice = &lines[s..e];
            let rendered = if opts.raw {
                let mut buf = String::new();
                for (i, line) in slice.iter().enumerate() {
                    if opts.line_numbers {
                        buf.push_str(&format!("{}:{}\n", s + 1 + i, line));
                    } else {
                        buf.push_str(line);
                        buf.push('\n');
                    }
                }
                buf
            } else {
                format_line_slice(slice, s + 1, total, opts.line_numbers)
            };
            Ok((rendered, json!({ "mode": opts.mode, "lines": slice.len(), "total_lines": total, "start_line": if slice.is_empty() { 0 } else { s + 1 }, "end_line": e })))
        }
        "grep" => {
            let m = LineMatcher::new(&opts.pattern, opts.ignore_case, opts.fixed);
            let hits: Vec<usize> = lines.iter().enumerate().filter(|(_, l)| m.is_match(l)).map(|(i, _)| i).take(if opts.limit == 0 { 100 } else { opts.limit }).collect();
            let rendered = if opts.raw {
                let mut buf = String::new();
                let mut emitted = std::collections::BTreeSet::new();
                for &h in &hits {
                    let lo = h.saturating_sub(opts.context);
                    let hi = (h + opts.context).min(total.saturating_sub(1));
                    for idx in lo..=hi {
                        if emitted.insert(idx) {
                            if opts.line_numbers {
                                buf.push_str(&format!("{}:{}\n", idx + 1, lines[idx]));
                            } else {
                                buf.push_str(lines[idx]);
                                buf.push('\n');
                            }
                        }
                    }
                }
                buf
            } else {
                format_grep_hunks(None, &lines, &hits, opts.context, opts.context, true)
            };
            Ok((rendered, json!({ "mode": "grep", "pattern": opts.pattern, "matched_lines": hits.len(), "total_lines": total })))
        }
        "fuzzy" => Ok(apply_fuzzy_view(&lines, opts)),
        _ => Ok((text.into(), json!({ "mode": "none", "total_lines": total }))),
    }
}

fn contains_term(lower: &str, term: &str, bounded: bool) -> bool {
    if !bounded || term.len() > 3 || !term.is_ascii() { return lower.contains(term); }
    let (bytes, mut off) = (lower.as_bytes(), 0);
    while let Some(pos) = lower[off..].find(term) {
        let abs = off + pos;
        if (abs == 0 || !bytes[abs - 1].is_ascii_alphanumeric()) && (abs + term.len() >= bytes.len() || !bytes[abs + term.len()].is_ascii_alphanumeric()) { return true; }
        off = abs + 1;
    }
    false
}

fn apply_fuzzy_view(lines: &[&str], opts: &ViewOptions) -> (String, Value) {
    const SYNONYMS: &[&[&str]] = &[
        &["error", "err", "fail", "failed", "failure", "fatal", "panic", "exception", "错误", "报错", "失败", "异常", "崩溃"],
        &["warn", "warning", "警告"], &["test", "tests", "passed", "failed", "测试", "用例"],
        &["build", "compile", "link", "编译", "构建", "链接"], &["timeout", "timed out", "deadline", "超时"],
        &["permission", "denied", "unauthorized", "forbidden", "权限", "拒绝"],
        &["not found", "missing", "enoent", "找不到", "不存在", "缺失"],
        &["memory", "oom", "heap", "leak", "内存", "泄漏"], &["network", "connection", "refused", "socket", "网络", "连接"],
    ];
    let base: Vec<String> = opts.pattern.split_whitespace().map(str::to_lowercase).filter(|s| !s.is_empty()).collect();
    if base.is_empty() { return (String::new(), json!({ "mode": "fuzzy", "query": opts.pattern, "matched_lines": 0, "total_lines": lines.len() })); }
    let (base_len, mut terms, mut seen) = (base.len(), base.clone(), base.iter().cloned().collect::<HashSet<_>>());
    for t in &base {
        for g in SYNONYMS { if g.contains(&t.as_str()) { for &w in *g { if seen.insert(w.into()) { terms.push(w.into()); } } } }
    }
    let mut scored: Vec<(usize, usize)> = lines.iter().enumerate().filter_map(|(i, l)| {
        let lower = l.to_lowercase();
        let sc: usize = terms.iter().enumerate().filter(|(ti, t)| contains_term(&lower, t, *ti >= base_len)).map(|(ti, _)| if ti < base_len { 3 } else { 1 }).sum();
        (sc > 0).then_some((i, sc))
    }).collect();
    scored.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    scored.truncate(if opts.limit == 0 { 40 } else { opts.limit });
    scored.sort_by_key(|(i, _)| *i);
    let matched: Vec<usize> = scored.iter().map(|(i, _)| *i).collect();
    (format_grep_hunks(None, lines, &matched, opts.context, opts.context, true), json!({ "mode": "fuzzy", "query": opts.pattern, "matched_lines": matched.len(), "total_lines": lines.len() }))
}

pub fn build_view_history_command(history_id: &str, v: &ViewOptions) -> String {
    match v.mode.as_str() {
        "tail" => format!("hush history tail -n {} {}", v.lines.max(1), history_id),
        "head" => format!("hush history head -n {} {}", v.lines.max(1), history_id),
        "grep" => format!("hush history grep {:?} {}", v.pattern, history_id),
        "fuzzy" => format!("hush history grep -i {:?} {}", v.pattern, history_id),
        _ => format!("hush history full {}", history_id),
    }
}
