use crate::error::ApiError;
use crate::types::ViewOptions;
use regex_lite::{Regex, RegexBuilder};
use serde_json::{json, Value};
use std::collections::HashSet;

pub fn parse_view_spec(spec: &str) -> Result<ViewOptions, ApiError> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Ok(ViewOptions::default());
    }
    let (mode, arg) = match trimmed.split_once(':') {
        Some((m, a)) => (m.trim().to_ascii_lowercase(), a.trim()),
        None => (trimmed.to_ascii_lowercase(), ""),
    };
    let mut v = ViewOptions::default();
    match mode.as_str() {
        "tail" => {
            v.mode = "tail".to_string();
            v.lines = if arg.is_empty() {
                50
            } else {
                arg.parse::<usize>()
                    .map_err(|_| ApiError::usage(format!("invalid tail line count: {}", arg)))?
            };
        }
        "head" => {
            v.mode = "head".to_string();
            v.lines = if arg.is_empty() {
                50
            } else {
                arg.parse::<usize>()
                    .map_err(|_| ApiError::usage(format!("invalid head line count: {}", arg)))?
            };
        }
        "grep" => {
            if arg.is_empty() {
                return Err(ApiError::usage("view grep:<pattern> requires a pattern"));
            }
            v.mode = "grep".to_string();
            v.pattern = arg.to_string();
            v.limit = 100;
        }
        "fuzzy" => {
            if arg.is_empty() {
                return Err(ApiError::usage("view fuzzy:<query> requires a query"));
            }
            v.mode = "fuzzy".to_string();
            v.pattern = arg.to_string();
            v.limit = 40;
        }
        _ => {
            return Err(ApiError::usage(format!(
                "unsupported view mode '{}' (expected tail|head|grep|fuzzy)",
                mode
            )));
        }
    }
    Ok(v)
}

pub fn apply_view(text: &str, opts: &ViewOptions) -> Result<(String, Value), ApiError> {
    let norm = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut lines: Vec<&str> = norm.split('\n').collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }
    let total_lines = lines.len();

    match opts.mode.as_str() {
        "tail" => {
            let n = if opts.lines == 0 { 50 } else { opts.lines };
            let start = total_lines.saturating_sub(n);
            let slice = &lines[start..];
            let start_line = if slice.is_empty() { 0 } else { start + 1 };
            let mut out = String::new();
            if !slice.is_empty() {
                out.push_str(&format!("@@ lines {}-{} / {} @@\n", start_line, total_lines, total_lines));
                for (offset, line) in slice.iter().enumerate() {
                    if opts.line_numbers {
                        out.push_str(&format!("{}|{}\n", start + offset + 1, line));
                    } else {
                        out.push_str(line);
                        out.push('\n');
                    }
                }
            }
            Ok((
                out,
                json!({
                    "mode": "tail",
                    "lines": slice.len(),
                    "total_lines": total_lines,
                    "start_line": start_line,
                    "end_line": total_lines,
                }),
            ))
        }
        "head" => {
            let n = if opts.lines == 0 { 50 } else { opts.lines };
            let end = n.min(total_lines);
            let slice = &lines[..end];
            let start_line = if slice.is_empty() { 0 } else { 1 };
            let mut out = String::new();
            if !slice.is_empty() {
                out.push_str(&format!("@@ lines {}-{} / {} @@\n", start_line, end, total_lines));
                for (offset, line) in slice.iter().enumerate() {
                    if opts.line_numbers {
                        out.push_str(&format!("{}|{}\n", offset + 1, line));
                    } else {
                        out.push_str(line);
                        out.push('\n');
                    }
                }
            }
            Ok((
                out,
                json!({
                    "mode": "head",
                    "lines": slice.len(),
                    "total_lines": total_lines,
                    "start_line": start_line,
                    "end_line": end,
                }),
            ))
        }
        "grep" => apply_grep_view(&lines, opts),
        "fuzzy" => Ok(apply_fuzzy_view(&lines, opts)),
        _ => Ok((
            text.to_string(),
            json!({ "mode": "none", "total_lines": total_lines }),
        )),
    }
}

fn apply_grep_view(lines: &[&str], opts: &ViewOptions) -> Result<(String, Value), ApiError> {
    let limit = if opts.limit == 0 { 100 } else { opts.limit };
    let ctx = opts.context;
    let mut matched_indices: Vec<usize> = Vec::new();

    if opts.fixed {
        let needle = if opts.ignore_case {
            opts.pattern.to_lowercase()
        } else {
            opts.pattern.clone()
        };
        for (i, line) in lines.iter().enumerate() {
            let hit = if opts.ignore_case {
                line.to_lowercase().contains(&needle)
            } else {
                line.contains(&needle)
            };
            if hit {
                matched_indices.push(i);
                if matched_indices.len() >= limit {
                    break;
                }
            }
        }
    } else {
        // Default: try regex (when is_regex or default), fall back to literal if invalid regex
        let re_opt: Option<Regex> = RegexBuilder::new(&opts.pattern)
            .case_insensitive(opts.ignore_case)
            .build()
            .ok();
        if let Some(re) = re_opt {
            for (i, line) in lines.iter().enumerate() {
                if re.is_match(line) {
                    matched_indices.push(i);
                    if matched_indices.len() >= limit {
                        break;
                    }
                }
            }
        } else {
            let needle = if opts.ignore_case {
                opts.pattern.to_lowercase()
            } else {
                opts.pattern.clone()
            };
            for (i, line) in lines.iter().enumerate() {
                let hit = if opts.ignore_case {
                    line.to_lowercase().contains(&needle)
                } else {
                    line.contains(&needle)
                };
                if hit {
                    matched_indices.push(i);
                    if matched_indices.len() >= limit {
                        break;
                    }
                }
            }
        }
    }

    let mut include = vec![false; lines.len()];
    let match_set: HashSet<usize> = matched_indices.iter().copied().collect();
    for &idx in &matched_indices {
        let lo = idx.saturating_sub(ctx);
        let hi = (idx + ctx + 1).min(lines.len());
        for slot in &mut include[lo..hi] {
            *slot = true;
        }
    }

    let mut out = String::new();
    if !matched_indices.is_empty() {
        out.push_str(&format!("@@ matched {} / {} lines @@\n", matched_indices.len(), lines.len()));
    }
    let mut prev: Option<usize> = None;
    for (i, line) in lines.iter().enumerate() {
        if !include[i] {
            continue;
        }
        if let Some(p) = prev {
            if i > p + 1 && ctx > 0 {
                out.push_str("--\n");
            }
        }
        let sep = if match_set.contains(&i) { ':' } else { '-' };
        out.push_str(&format!("{}{}{}\n", i + 1, sep, line));
        prev = Some(i);
    }

    Ok((
        out,
        json!({
            "mode": "grep",
            "pattern": opts.pattern,
            "matched_lines": matched_indices.len(),
            "total_lines": lines.len(),
        }),
    ))
}

fn expand_fuzzy_terms(query: &str) -> Vec<String> {
    const SYNONYMS: &[&[&str]] = &[
        &["error", "err", "fail", "failed", "failure", "fatal", "panic", "exception", "错误", "报错", "失败", "异常", "崩溃"],
        &["warn", "warning", "警告"],
        &["test", "tests", "passed", "failed", "测试", "用例"],
        &["build", "compile", "link", "编译", "构建", "链接"],
        &["timeout", "timed out", "deadline", "超时"],
        &["permission", "denied", "unauthorized", "forbidden", "权限", "拒绝"],
        &["not found", "missing", "enoent", "找不到", "不存在", "缺失"],
        &["memory", "oom", "heap", "leak", "内存", "泄漏"],
        &["network", "connection", "refused", "socket", "网络", "连接"],
    ];

    let base_terms: Vec<String> = query
        .split_whitespace()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    let mut expanded: Vec<String> = base_terms.clone();
    let mut seen: HashSet<String> = base_terms.iter().cloned().collect();

    for t in &base_terms {
        for group in SYNONYMS {
            if group.iter().any(|g| *g == t.as_str()) {
                for g in *group {
                    if seen.insert(g.to_string()) {
                        expanded.push(g.to_string());
                    }
                }
            }
        }
    }
    expanded
}

fn apply_fuzzy_view(lines: &[&str], opts: &ViewOptions) -> (String, Value) {
    let limit = if opts.limit == 0 { 40 } else { opts.limit };
    let ctx = opts.context;
    let terms = expand_fuzzy_terms(&opts.pattern);
    if terms.is_empty() {
        return (
            String::new(),
            json!({ "mode": "fuzzy", "query": opts.pattern, "matched_lines": 0, "total_lines": lines.len() }),
        );
    }

    let mut scored: Vec<(usize, usize)> = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let lower = line.to_lowercase();
        let mut score = 0usize;
        for (ti, term) in terms.iter().enumerate() {
            if lower.contains(term.as_str()) {
                // Direct query terms score higher than synonym expansions
                score += if ti == 0 { 3 } else { 1 };
            }
        }
        if score > 0 {
            scored.push((i, score));
        }
    }

    scored.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    scored.truncate(limit);
    scored.sort_by_key(|(idx, _)| *idx);

    let match_set: HashSet<usize> = scored.iter().map(|(i, _)| *i).collect();
    let mut include = vec![false; lines.len()];
    for &(idx, _) in &scored {
        let lo = idx.saturating_sub(ctx);
        let hi = (idx + ctx + 1).min(lines.len());
        for slot in &mut include[lo..hi] {
            *slot = true;
        }
    }

    let mut out = String::new();
    if !scored.is_empty() {
        out.push_str(&format!("@@ matched {} / {} lines @@\n", scored.len(), lines.len()));
    }
    let mut prev: Option<usize> = None;
    for (i, line) in lines.iter().enumerate() {
        if !include[i] {
            continue;
        }
        if let Some(p) = prev {
            if i > p + 1 && ctx > 0 {
                out.push_str("--\n");
            }
        }
        let sep = if match_set.contains(&i) { ':' } else { '-' };
        out.push_str(&format!("{}{}{}\n", i + 1, sep, line));
        prev = Some(i);
    }

    (
        out,
        json!({
            "mode": "fuzzy",
            "query": opts.pattern,
            "matched_lines": scored.len(),
            "total_lines": lines.len(),
        }),
    )
}

pub fn build_view_history_command(history_id: &str, v: &ViewOptions) -> String {
    match v.mode.as_str() {
        "tail" => format!("lsh history tail -n {} {}", v.lines.max(1), history_id),
        "head" => format!("lsh history head -n {} {}", v.lines.max(1), history_id),
        "grep" => format!("lsh history grep {:?} {}", v.pattern, history_id),
        "fuzzy" => format!("lsh history grep -i {:?} {}", v.pattern, history_id),
        _ => format!("lsh history full {}", history_id),
    }
}
