use std::borrow::Cow;
use std::collections::HashSet;

pub fn normalize_lines(text: &str) -> Cow<'_, str> {
    if text.contains("\r\n") { Cow::Owned(text.replace("\r\n", "\n")) } else { Cow::Borrowed(text) }
}

pub fn split_normalized_lines(norm: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = norm.split('\n').collect();
    if lines.last() == Some(&"") { lines.pop(); }
    lines
}

pub fn format_line_slice(lines: &[&str], start_1based: usize, total_lines: usize, line_numbers: bool) -> String {
    if lines.is_empty() { return String::new(); }
    let (start, end) = (start_1based.max(1), start_1based.max(1) + lines.len() - 1);
    let mut out = format!("@@ lines {}-{} / {} @@\n", start, end, total_lines.max(end));
    for (i, line) in lines.iter().enumerate() {
        if line_numbers { out.push_str(&format!("{}|{}\n", start + i, line)); }
        else { out.push_str(line); out.push('\n'); }
    }
    out
}

pub fn chunk_header(first: usize, last: usize, total: usize) -> String {
    if first == last { format!("@@ line {} / {} @@", first, total) } else { format!("@@ lines {}-{} / {} @@", first, last, total) }
}

pub fn clamp_chars_head_tail(text: &str, max_chars: usize) -> String {
    if max_chars == 0 || text.len() <= max_chars { return text.into(); }
    let total = text.chars().count();
    if total <= max_chars { return text.into(); }
    if max_chars <= 24 { return text.chars().take(max_chars).collect(); }
    let body = max_chars.saturating_sub(96).max(16);
    let (h, t) = ((body * 2 / 5).max(1), body.saturating_sub((body * 2 / 5).max(1)).max(1));
    if h + t >= total { return text.chars().take(max_chars).collect(); }
    let head: String = text.chars().take(h).collect();
    let tail_i = text.char_indices().nth(total - t).map(|(i, _)| i).unwrap_or(text.len());
    let out = format!("{}\n... [truncated: kept {}+{} chars, omitted {} of {} chars] ...\n{}", head, h, t, total - h - t, total, &text[tail_i..]);
    if out.chars().count() <= max_chars { return out; }
    let avail = max_chars.saturating_sub(5);
    let (hh, tt) = (avail / 2, avail - avail / 2);
    let ti = text.char_indices().nth(total - tt).map(|(i, _)| i).unwrap_or(text.len());
    format!("{} ... {}", text.chars().take(hh).collect::<String>(), &text[ti..])
}

pub fn select_head_tail_indices<F: FnMut(usize) -> usize>(len: usize, budget: usize, mut cost: F) -> (usize, usize) {
    let (hb, tb) = (budget * 2 / 5, budget - budget * 2 / 5);
    let (mut he, mut hu) = (0, 0);
    while he < len { let c = cost(he); if hu + c > hb { break; } hu += c; he += 1; }
    let (mut ts, mut tu) = (len, 0);
    while ts > he { let c = cost(ts - 1); if tu + c > tb { break; } tu += c; ts -= 1; }
    (he, ts)
}

pub fn format_hunks(items: &[(usize, String)], total_raw_lines: usize, max_chars: usize) -> (String, bool) {
    if items.is_empty() { return (String::new(), false); }
    let total = total_raw_lines.max(items.iter().map(|(n, _)| *n).max().unwrap_or(0));
    if total > 0 && items.len() == total && items.iter().enumerate().all(|(i, (n, _))| *n == i + 1) {
        let plain = items.iter().map(|(_, t)| t.as_str()).collect::<Vec<_>>().join("\n");
        if max_chars == 0 || plain.len() <= max_chars || plain.chars().count() <= max_chars { return (plain, false); }
        let (t, info) = crate::history::truncate_head_tail(&plain, max_chars);
        return (t, info.is_some());
    }
    let render = |slice: &[(usize, String)]| -> String {
        let (mut out, mut i) = (String::new(), 0);
        while i < slice.len() {
            if slice[i].0 == 0 { if !out.is_empty() { out.push('\n'); } out.push_str(&slice[i].1); i += 1; continue; }
            let (rs, first) = (i, slice[i].0);
            let mut last = first;
            i += 1;
            while i < slice.len() && slice[i].0 == last + 1 { last = slice[i].0; i += 1; }
            if !out.is_empty() { out.push('\n'); }
            out.push_str(&chunk_header(first, last, total));
            for (_, t) in &slice[rs..i] { out.push('\n'); out.push_str(t); }
        }
        out
    };
    let full = render(items);
    if max_chars == 0 || full.len() <= max_chars || full.chars().count() <= max_chars { return (full, false); }
    let (he, ts) = select_head_tail_indices(items.len(), max_chars.saturating_sub(180), |idx| {
        items[idx].1.chars().count() + 1 + if items[idx].0 > 0 && (idx == 0 || items[idx - 1].0 + 1 != items[idx].0) { 28 } else { 0 }
    });
    let omitted = ts.saturating_sub(he);
    if omitted == 0 || (he == 0 && ts == items.len()) { return (clamp_chars_head_tail(&full, max_chars), true); }

    let mut out = String::new();
    if he > 0 { out.push_str(&render(&items[..he])); out.push('\n'); }
    let a = items[he..ts].iter().find(|(n, _)| *n > 0).map(|(n, _)| *n);
    let b = items[he..ts].iter().rev().find(|(n, _)| *n > 0).map(|(n, _)| *n);
    match (a, b) {
        (Some(x), Some(y)) => out.push_str(&format!("... [omitted lines {}-{} ({} filtered lines) of {} total] ...", x, y, omitted, total)),
        _ => out.push_str(&format!("... [omitted {} filtered lines of {} total] ...", omitted, total)),
    }
    if ts < items.len() { out.push('\n'); out.push_str(&render(&items[ts..])); }
    if out.len() > max_chars && out.chars().count() > max_chars { out = clamp_chars_head_tail(&out, max_chars); }
    (out, true)
}

pub fn format_grep_hunks(file_prefix: Option<&str>, lines: &[&str], matched_indices: &[usize], before_ctx: usize, after_ctx: usize, include_header: bool) -> String {
    let valid: Vec<usize> = matched_indices.iter().copied().filter(|&i| i < lines.len()).collect();
    if valid.is_empty() { return String::new(); }
    let mut out = if include_header { format!("@@ matched {} / {} lines @@\n", valid.len(), lines.len()) } else { String::new() };
    let hit_set: HashSet<usize> = valid.iter().copied().collect();
    let mut ranges: Vec<(usize, usize)> = valid.iter().map(|&i| (i.saturating_sub(before_ctx), i.saturating_add(after_ctx).saturating_add(1).min(lines.len()))).collect();
    ranges.sort_unstable_by_key(|r| r.0);
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (lo, hi) in ranges {
        if let Some(last) = merged.last_mut() { if lo <= last.1 { last.1 = last.1.max(hi); continue; } }
        merged.push((lo, hi));
    }
    let has_ctx = before_ctx > 0 || after_ctx > 0;
    for (ri, (lo, hi)) in merged.into_iter().enumerate() {
        if has_ctx && ri > 0 { out.push_str("--\n"); }
        for idx in lo..hi {
            let sep = if hit_set.contains(&idx) { ':' } else { '-' };
            match file_prefix {
                Some(p) => out.push_str(&format!("{}{}{}{}{}\n", p, sep, idx + 1, sep, lines[idx])),
                None => out.push_str(&format!("{}{}{}\n", idx + 1, sep, lines[idx])),
            }
        }
    }
    out
}
