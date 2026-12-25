use crate::error::ApiError;
use crate::types::home_dir;
use chrono::{Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatRecord {
    pub ts: String, pub command: String, pub raw_bytes: usize, pub out_bytes: usize,
    pub filter: String, pub exit_code: i32,
    #[serde(default)] pub source: String, #[serde(default)] pub batch_steps: usize,
}

fn stats_disabled() -> bool {
    std::env::var("LSH_DISABLE_STATS")
        .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

fn stats_file_path() -> Option<PathBuf> {
    if let Ok(custom) = std::env::var("LSH_STATS_FILE") {
        let t = custom.trim();
        if !t.is_empty() {
            return Some(PathBuf::from(t));
        }
    }
    Some(home_dir()?.join(".lsh").join("stats.jsonl"))
}

pub fn record_stat(command: &str, raw_bytes: usize, out_bytes: usize, filter: &str, exit_code: i32) {
    record_stat_ext(command, raw_bytes, out_bytes, filter, exit_code, "cli", 0);
}

pub fn record_stat_ext(command: &str, raw_bytes: usize, out_bytes: usize, filter: &str, exit_code: i32, source: &str, batch_steps: usize) {
    if stats_disabled() { return; }
    let Some(path) = stats_file_path() else { return };
    if let Some(p) = path.parent() { let _ = fs::create_dir_all(p); }
    let rec = StatRecord { ts: Utc::now().to_rfc3339(), command: command.chars().take(120).collect(), raw_bytes, out_bytes, filter: filter.into(), exit_code, source: source.into(), batch_steps };
    if let Ok(mut line) = serde_json::to_string(&rec) {
        line.push('\n');
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) { let _ = f.write_all(line.as_bytes()); }
    }
}

pub fn format_bytes(bytes: usize) -> String {
    let b = bytes as f64;
    if b < 1024.0 { format!("{} B", bytes) }
    else if b < 1048576.0 { format!("{:.1} KB", b / 1024.0) }
    else if b < 1073741824.0 { format!("{:.2} MB", b / 1048576.0) }
    else { format!("{:.2} GB", b / 1073741824.0) }
}
pub fn format_bytes_signed(b: i64) -> String { if b < 0 { format!("-{}", format_bytes(b.unsigned_abs() as usize)) } else { format_bytes(b as usize) } }
pub fn format_tokens(t: usize) -> String {
    let f = t as f64;
    if f < 1e3 { format!("{}", t) } else if f < 1e6 { format!("{:.1}K", f / 1e3) } else { format!("{:.2}M", f / 1e6) }
}
pub fn format_tokens_signed(t: i64) -> String { if t < 0 { format!("-~{}", format_tokens(t.unsigned_abs() as usize)) } else { format!("~{}", format_tokens(t as usize)) } }

fn format_md_table(headers: &[&str], rows: &[Vec<String>]) -> String {
    let mut w: Vec<usize> = headers.iter().map(|h| h.chars().count()).collect();
    for r in rows { for (i, c) in r.iter().enumerate().take(w.len()) { w[i] = w[i].max(c.chars().count()); } }
    let mut out = String::new();
    let push = |o: &mut String, cells: &[String]| { o.push('|'); for (i, c) in cells.iter().enumerate().take(w.len()) { o.push_str(&format!(" {:<width$} |", c, width = w[i])); } o.push('\n'); };
    push(&mut out, &headers.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    out.push('|'); for &x in &w { out.push_str(&format!(" {} |", "-".repeat(x.max(3)))); } out.push('\n');
    for r in rows { push(&mut out, r); }
    out
}

pub fn run_stats(days: i64) -> Result<(String, Value), ApiError> {
    let window_days = if days <= 0 { 7 } else { days };
    let cutoff = Utc::now() - Duration::days(window_days);
    let (mut total_runs, mut cli_runs, mut mcp_runs, mut batch_runs, mut batch_steps, mut calls_saved, mut total_raw, mut total_out) = (0u64, 0u64, 0u64, 0u64, 0u64, 0u64, 0u64, 0u64);

    if let Some(content) = stats_file_path().and_then(|p| fs::read_to_string(p).ok()) {
        for line in content.lines() {
            let Ok(rec) = serde_json::from_str::<StatRecord>(line) else { continue };
            let Ok(dt) = chrono::DateTime::parse_from_rfc3339(&rec.ts) else { continue };
            if dt.with_timezone(&Utc) < cutoff { continue; }
            total_runs += 1;
            total_raw = total_raw.saturating_add(rec.raw_bytes as u64);
            total_out = total_out.saturating_add(rec.out_bytes as u64);
            if rec.batch_steps > 0 || rec.source == "batch" {
                let st = (rec.batch_steps as u64).max(1);
                batch_runs += 1; batch_steps += st; calls_saved += st.saturating_sub(1);
            } else if rec.source == "mcp" { mcp_runs += 1; } else { cli_runs += 1; }
        }
    }

    let saved_bytes = (total_raw as i128 - total_out as i128).clamp(i64::MIN as i128, i64::MAX as i128) as i64;
    let bytes_pct = if total_raw > 0 { (saved_bytes as f64 / total_raw as f64) * 100.0 } else { 0.0 };
    let total_calls = cli_runs + mcp_runs + batch_steps;
    let calls_pct = if total_calls > 0 { (calls_saved as f64 / total_calls as f64) * 100.0 } else { 0.0 };
    let combined_ratio = (if total_raw > 0 { total_out as f64 / total_raw as f64 } else { 1.0 }) * (if total_calls > 0 { total_runs as f64 / total_calls as f64 } else { 1.0 });
    let combined_pct = (1.0 - combined_ratio) * 100.0;
    let (tok_total, tok_actual) = ((total_raw / 4) as usize, ((total_raw / 4) as f64 * combined_ratio).round() as usize);
    let tok_saved = tok_total as i64 - tok_actual as i64;
    let (raw_h, out_h, saved_h) = (format_bytes(total_raw as usize), format_bytes(total_out as usize), format_bytes_signed(saved_bytes));

    let rows = vec![
        vec!["Bytes".into(), raw_h.clone(), out_h.clone(), saved_h.clone(), format!("{:.1}%", bytes_pct)],
        vec!["Tool Calls".into(), total_calls.to_string(), total_runs.to_string(), calls_saved.to_string(), format!("{:.1}%", calls_pct)],
        vec!["Summary (est. tokens)".into(), format!("~{}", format_tokens(tok_total)), format!("~{}", format_tokens(tok_actual)), format_tokens_signed(tok_saved), format!("{:.1}%", combined_pct)],
    ];
    let text = format!("lsh stats (last {} days) — runs: {} (cli: {}, batch: {}/{}, mcp: {})\n\n{}", window_days, total_runs, cli_runs, batch_runs, batch_steps, mcp_runs, format_md_table(&["Items", "Total", "Actual", "Saved", "Saved %"], &rows));
    Ok((text, json!({
        "days": window_days, "runs": total_runs, "cli_runs": cli_runs, "batch_runs": batch_runs, "mcp_runs": mcp_runs,
        "batch_steps": batch_steps, "tool_calls_total": total_calls, "tool_calls_actual": total_runs, "tool_calls_saved": calls_saved,
        "tool_calls_saved_percent": calls_pct, "raw_bytes": total_raw, "raw_bytes_human": raw_h, "out_bytes": total_out,
        "out_bytes_human": out_h, "saved_bytes": saved_bytes, "saved_bytes_human": saved_h, "saved_percent": bytes_pct,
        "combined_saved_percent": combined_pct, "estimated_tokens_total": tok_total, "estimated_tokens_actual": tok_actual, "estimated_tokens_saved": tok_saved,
    })))
}
