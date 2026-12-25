//! Single source of truth for all line-range, git-chunk, and grep-hunk formatting across `lsh`.
//!
//! Every command (`cat`, `head`, `tail`, `grep`, `history`, `--tail`/`--head`/`--grep`/`--fuzzy`,
//! 16K truncation, and QuickJS filters) delegates to these 3 orthogonal formatters:
//! 1. `format_line_slice`: continuous 1-based line slices (`@@ lines A-B / total @@`, optional `N|text`)
//! 2. `format_hunks`: non-contiguous / filtered / truncated indexed lines aligned to raw history line numbers
//! 3. `format_grep_hunks`: grep/fuzzy matches with automatic overlapping-context merging and `--` separators

use std::collections::HashSet;

/// Normalize `\r\n` and standalone `\r` to `\n` and split into lines without a trailing phantom empty line.
pub fn normalize_lines(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

pub fn split_normalized_lines(norm: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = norm.split('\n').collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }
    lines
}

/// Format a contiguous 1-based slice of lines using a git-chunk header (`@@ lines A-B / total @@`).
/// Per-line `N|text` prefixes are emitted only when `line_numbers == true` to save tokens by default.
pub fn format_line_slice(
    lines: &[&str],
    start_1based: usize,
    total_lines: usize,
    line_numbers: bool,
) -> String {
    if lines.is_empty() {
        return String::new();
    }
    let start = start_1based.max(1);
    let end = start + lines.len() - 1;
    let total = total_lines.max(end);
    let mut out = format!("@@ lines {}-{} / {} @@\n", start, end, total);
    for (offset, line) in lines.iter().enumerate() {
        if line_numbers {
            out.push_str(&format!("{}|{}\n", start + offset, line));
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// Format a single git-chunk header line for a 1-based inclusive range.
pub fn chunk_header(first_line: usize, last_line: usize, total_lines: usize) -> String {
    if first_line == last_line {
        format!("@@ line {} / {} @@", first_line, total_lines)
    } else {
        format!("@@ lines {}-{} / {} @@", first_line, last_line, total_lines)
    }
}

/// Format `(line_no_1based, text)` entries (where `line_no == 0` denotes a synthetic annotation line)
/// as git-chunk hunks aligned to the original raw history line numbers.
///
/// - If all raw lines `1..=total_raw_lines` are present contiguously with no synthetic lines and fit
///   within `max_chars`, returns plain text with NO chunk headers (zero noise for unfiltered short outputs).
/// - If `max_chars > 0` and the rendered output exceeds `max_chars`, performs head (2/5) + tail (3/5)
///   truncation over `items` while preserving the exact 1-based raw history line numbers.
pub fn format_hunks(
    items: &[(usize, String)],
    total_raw_lines: usize,
    max_chars: usize,
) -> (String, bool) {
    if items.is_empty() {
        return (String::new(), false);
    }
    let total = total_raw_lines.max(items.iter().map(|(n, _)| *n).max().unwrap_or(0));

    let is_complete_unfiltered = total > 0
        && items.len() == total
        && items.iter().enumerate().all(|(i, (n, _))| *n == i + 1);

    if is_complete_unfiltered {
        let plain: String = items
            .iter()
            .map(|(_, t)| t.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        if max_chars == 0 || plain.chars().count() <= max_chars {
            return (plain, false);
        }
        let (trunc, info) = crate::history::truncate_head_tail(&plain, max_chars);
        return (trunc, info.is_some());
    }

    let render = |slice: &[(usize, String)]| -> String {
        let mut out = String::new();
        let mut i = 0usize;
        while i < slice.len() {
            if slice[i].0 == 0 {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(&slice[i].1);
                i += 1;
                continue;
            }
            let run_start = i;
            let first_line = slice[i].0;
            let mut last_line = first_line;
            i += 1;
            while i < slice.len() && slice[i].0 == last_line + 1 {
                last_line = slice[i].0;
                i += 1;
            }
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&chunk_header(first_line, last_line, total));
            out.push('\n');
            for j in run_start..i {
                if j > run_start {
                    out.push('\n');
                }
                out.push_str(&slice[j].1);
            }
        }
        out
    };

    let full_rendered = render(items);
    if max_chars == 0 || full_rendered.chars().count() <= max_chars {
        return (full_rendered, false);
    }

    const BANNER_RESERVE: usize = 180;
    let budget = if max_chars > BANNER_RESERVE + 200 {
        max_chars - BANNER_RESERVE
    } else {
        (max_chars / 2).max(60)
    };
    let head_budget = budget * 2 / 5;
    let tail_budget = budget.saturating_sub(head_budget);

    let mut head_end = 0usize;
    let mut head_used = 0usize;
    while head_end < items.len() && head_end < 40 {
        let cost = items[head_end].1.chars().count() + 1;
        if head_used + cost > head_budget {
            break;
        }
        head_used += cost;
        head_end += 1;
    }

    let mut tail_start = items.len();
    let mut tail_used = 0usize;
    let mut tail_count = 0usize;
    while tail_start > head_end && tail_count < 60 {
        let cost = items[tail_start - 1].1.chars().count() + 1;
        if tail_used + cost > tail_budget {
            break;
        }
        tail_used += cost;
        tail_start -= 1;
        tail_count += 1;
    }

    if head_end == 0 && tail_count == 0 {
        let (trunc, _) = crate::history::truncate_head_tail(&full_rendered, max_chars);
        return (trunc, true);
    }
    let omitted_items = tail_start.saturating_sub(head_end);
    if omitted_items == 0 {
        return (full_rendered, false);
    }

    let mut out = String::new();
    if head_end > 0 {
        out.push_str(&render(&items[..head_end]));
        out.push('\n');
    }
    let omit_first = items[head_end..tail_start]
        .iter()
        .find(|(n, _)| *n > 0)
        .map(|(n, _)| *n);
    let omit_last = items[head_end..tail_start]
        .iter()
        .rev()
        .find(|(n, _)| *n > 0)
        .map(|(n, _)| *n);
    match (omit_first, omit_last) {
        (Some(a), Some(b)) => out.push_str(&format!(
            "... [omitted lines {}-{} ({} filtered lines) of {} total] ...",
            a, b, omitted_items, total
        )),
        _ => out.push_str(&format!(
            "... [omitted {} filtered lines of {} total] ...",
            omitted_items, total
        )),
    }
    if tail_count > 0 {
        out.push('\n');
        out.push_str(&render(&items[tail_start..]));
    }
    (out, true)
}

/// Format grep / fuzzy match indices (0-based) with overlapping context merged and `--` separators
/// between disjoint hunks.
///
/// - With `file_prefix = Some(path)`: `path:line:text` (match) / `path-line-text` (context)
/// - With `file_prefix = None`: `line:text` (match) / `line-text` (context)
/// - When `include_header == true` and there is at least one match: prepends `@@ matched N / total lines @@\n`.
pub fn format_grep_hunks(
    file_prefix: Option<&str>,
    lines: &[&str],
    matched_indices: &[usize],
    before_ctx: usize,
    after_ctx: usize,
    include_header: bool,
) -> String {
    if matched_indices.is_empty() {
        return String::new();
    }

    let mut out = String::new();
    if include_header {
        out.push_str(&format!(
            "@@ matched {} / {} lines @@\n",
            matched_indices.len(),
            lines.len()
        ));
    }

    let has_ctx = before_ctx > 0 || after_ctx > 0;
    if !has_ctx {
        for &idx in matched_indices {
            if idx < lines.len() {
                match file_prefix {
                    Some(p) => out.push_str(&format!("{}:{}:{}\n", p, idx + 1, lines[idx])),
                    None => out.push_str(&format!("{}:{}\n", idx + 1, lines[idx])),
                }
            }
        }
        return out;
    }

    let hit_set: HashSet<usize> = matched_indices.iter().copied().collect();
    let mut include = vec![false; lines.len()];
    for &idx in matched_indices {
        let lo = idx.saturating_sub(before_ctx);
        let hi = (idx + after_ctx + 1).min(lines.len());
        for slot in &mut include[lo..hi] {
            *slot = true;
        }
    }

    let mut prev: Option<usize> = None;
    for (idx, line) in lines.iter().enumerate() {
        if !include[idx] {
            continue;
        }
        if let Some(p) = prev {
            if idx > p + 1 {
                out.push_str("--\n");
            }
        }
        let is_hit = hit_set.contains(&idx);
        let sep = if is_hit { ':' } else { '-' };
        match file_prefix {
            Some(p) => out.push_str(&format!("{}{}{}{}{}\n", p, sep, idx + 1, sep, line)),
            None => out.push_str(&format!("{}{}{}\n", idx + 1, sep, line)),
        }
        prev = Some(idx);
    }
    out
}
