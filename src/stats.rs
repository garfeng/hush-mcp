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
    pub ts: String,
    pub command: String,
    pub raw_bytes: usize,
    pub out_bytes: usize,
    pub filter: String,
    pub exit_code: i32,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub batch_steps: usize,
}

fn stats_file_path() -> Option<PathBuf> {
    Some(home_dir()?.join(".lsh").join("stats.jsonl"))
}

pub fn record_stat(command: &str, raw_bytes: usize, out_bytes: usize, filter: &str, exit_code: i32) {
    record_stat_ext(command, raw_bytes, out_bytes, filter, exit_code, "cli", 0);
}

pub fn record_stat_ext(
    command: &str,
    raw_bytes: usize,
    out_bytes: usize,
    filter: &str,
    exit_code: i32,
    source: &str,
    batch_steps: usize,
) {
    let Some(path) = stats_file_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let rec = StatRecord {
        ts: Utc::now().to_rfc3339(),
        command: command.chars().take(120).collect(),
        raw_bytes,
        out_bytes,
        filter: filter.to_string(),
        exit_code,
        source: source.to_string(),
        batch_steps,
    };
    if let Ok(line) = serde_json::to_string(&rec) {
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
            let _ = writeln!(f, "{}", line);
        }
    }
}

pub fn format_bytes(bytes: usize) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b < KB {
        format!("{} B", bytes)
    } else if b < MB {
        format!("{:.1} KB", b / KB)
    } else if b < GB {
        format!("{:.2} MB", b / MB)
    } else {
        format!("{:.2} GB", b / GB)
    }
}

pub fn format_bytes_signed(bytes: i64) -> String {
    if bytes < 0 {
        format!("-{}", format_bytes(bytes.unsigned_abs() as usize))
    } else {
        format_bytes(bytes as usize)
    }
}

pub fn format_tokens(tokens: usize) -> String {
    let t = tokens as f64;
    if t < 1_000.0 {
        format!("{}", tokens)
    } else if t < 1_000_000.0 {
        format!("{:.1}K", t / 1_000.0)
    } else {
        format!("{:.2}M", t / 1_000_000.0)
    }
}

pub fn format_tokens_signed(tokens: i64) -> String {
    if tokens < 0 {
        format!("-~{}", format_tokens(tokens.unsigned_abs() as usize))
    } else {
        format!("~{}", format_tokens(tokens as usize))
    }
}

fn format_md_table(headers: &[&str], rows: &[Vec<String>]) -> String {
    let ncols = headers.len();
    let mut widths: Vec<usize> = headers.iter().map(|h| h.chars().count()).collect();
    for row in rows {
        for (i, cell) in row.iter().enumerate().take(ncols) {
            widths[i] = widths[i].max(cell.chars().count());
        }
    }
    let mut out = String::new();
    out.push('|');
    for (i, h) in headers.iter().enumerate() {
        out.push_str(&format!(" {:<width$} |", h, width = widths[i]));
    }
    out.push('\n');
    out.push('|');
    for w in &widths {
        out.push_str(&format!(" {} |", "-".repeat((*w).max(3))));
    }
    out.push('\n');
    for row in rows {
        out.push('|');
        for (i, cell) in row.iter().enumerate().take(ncols) {
            out.push_str(&format!(" {:<width$} |", cell, width = widths[i]));
        }
        out.push('\n');
    }
    out
}

pub fn run_stats(days: i64) -> Result<(String, Value), ApiError> {
    let window_days = if days <= 0 { 7 } else { days };
    let cutoff = Utc::now() - Duration::days(window_days);

    let mut total_runs = 0usize;
    let mut total_raw = 0usize;
    let mut total_out = 0usize;
    let mut batch_runs = 0usize;
    let mut batch_steps = 0usize;
    let mut tool_calls_saved = 0usize;
    let mut cli_runs = 0usize;
    let mut mcp_runs = 0usize;

    if let Some(path) = stats_file_path() {
        if let Ok(content) = fs::read_to_string(&path) {
            for line in content.lines() {
                let Ok(rec) = serde_json::from_str::<StatRecord>(line) else {
                    continue;
                };
                if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(&rec.ts) {
                    if dt.with_timezone(&Utc) < cutoff {
                        continue;
                    }
                }
                total_runs += 1;
                total_raw += rec.raw_bytes;
                total_out += rec.out_bytes;
                if rec.batch_steps > 0 || rec.source == "batch" {
                    let steps = rec.batch_steps.max(1);
                    batch_runs += 1;
                    batch_steps += steps;
                    tool_calls_saved += steps.saturating_sub(1);
                } else if rec.source == "mcp" {
                    mcp_runs += 1;
                } else {
                    cli_runs += 1;
                }
            }
        }
    }

    let saved_bytes: i64 = total_raw as i64 - total_out as i64;
    let bytes_saved_pct = if total_raw > 0 {
        (saved_bytes as f64 / total_raw as f64) * 100.0
    } else {
        0.0
    };

    // Total logical commands vs actual tool calls
    let total_calls = cli_runs + mcp_runs + batch_steps;
    let actual_calls = total_runs;
    let calls_saved_pct = if total_calls > 0 {
        (tool_calls_saved as f64 / total_calls as f64) * 100.0
    } else {
        0.0
    };

    // Combined effective token cost: honest un-clamped (out/raw) * (actual_calls/total_calls)
    let bytes_ratio = if total_raw > 0 {
        total_out as f64 / total_raw as f64
    } else {
        1.0
    };
    let calls_ratio = if total_calls > 0 {
        actual_calls as f64 / total_calls as f64
    } else {
        1.0
    };
    let combined_ratio = bytes_ratio * calls_ratio;
    let combined_saved_pct = (1.0 - combined_ratio) * 100.0;

    let est_tokens_total = total_raw / 4;
    let est_tokens_actual = (est_tokens_total as f64 * combined_ratio).round() as usize;
    let est_tokens_saved: i64 = est_tokens_total as i64 - est_tokens_actual as i64;

    let raw_human = format_bytes(total_raw);
    let out_human = format_bytes(total_out);
    let saved_human = format_bytes_signed(saved_bytes);

    let rows = vec![
        vec![
            "Bytes".to_string(),
            raw_human.clone(),
            out_human.clone(),
            saved_human.clone(),
            format!("{:.1}%", bytes_saved_pct),
        ],
        vec![
            "Tool Calls".to_string(),
            total_calls.to_string(),
            actual_calls.to_string(),
            tool_calls_saved.to_string(),
            format!("{:.1}%", calls_saved_pct),
        ],
        vec![
            "Summary (est. tokens)".to_string(),
            format!("~{}", format_tokens(est_tokens_total)),
            format!("~{}", format_tokens(est_tokens_actual)),
            format_tokens_signed(est_tokens_saved),
            format!("{:.1}%", combined_saved_pct),
        ],
    ];

    let mut text = format!(
        "lsh stats (last {} days) — runs: {} (cli: {}, batch: {}/{}, mcp: {})\n\n",
        window_days, total_runs, cli_runs, batch_runs, batch_steps, mcp_runs
    );
    text.push_str(&format_md_table(
        &["Items", "Total", "Actual", "Saved", "Saved %"],
        &rows,
    ));

    Ok((
        text,
        json!({
            "days": window_days,
            "runs": total_runs,
            "cli_runs": cli_runs,
            "batch_runs": batch_runs,
            "mcp_runs": mcp_runs,
            "batch_steps": batch_steps,
            "tool_calls_total": total_calls,
            "tool_calls_actual": actual_calls,
            "tool_calls_saved": tool_calls_saved,
            "tool_calls_saved_percent": calls_saved_pct,
            "raw_bytes": total_raw,
            "raw_bytes_human": raw_human,
            "out_bytes": total_out,
            "out_bytes_human": out_human,
            "saved_bytes": saved_bytes,
            "saved_bytes_human": saved_human,
            "saved_percent": bytes_saved_pct,
            "combined_saved_percent": combined_saved_pct,
            "estimated_tokens_total": est_tokens_total,
            "estimated_tokens_actual": est_tokens_actual,
            "estimated_tokens_saved": est_tokens_saved,
        }),
    ))
}
