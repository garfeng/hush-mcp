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
                    batch_runs += 1;
                    batch_steps += rec.batch_steps;
                    tool_calls_saved += rec.batch_steps.saturating_sub(1);
                } else if rec.source == "mcp" {
                    mcp_runs += 1;
                } else {
                    cli_runs += 1;
                }
            }
        }
    }

    let saved = total_raw.saturating_sub(total_out);
    let pct = if total_raw > 0 {
        (saved as f64 / total_raw as f64) * 100.0
    } else {
        0.0
    };
    let est_tokens_saved = saved / 4;

    let mut text = format!(
        "lsh stats (last {} days)\n  runs: {} (cli: {}, batch: {}, mcp: {})\n  raw_bytes: {}\n  out_bytes: {}\n  saved_bytes: {} ({:.1}%, ~{} tokens)\n",
        window_days, total_runs, cli_runs, batch_runs, mcp_runs, total_raw, total_out, saved, pct, est_tokens_saved
    );
    if batch_runs > 0 {
        text.push_str(&format!(
            "  batch_steps: {} (tool_calls_saved: {})\n",
            batch_steps, tool_calls_saved
        ));
    }
    Ok((
        text,
        json!({
            "days": window_days,
            "runs": total_runs,
            "cli_runs": cli_runs,
            "batch_runs": batch_runs,
            "mcp_runs": mcp_runs,
            "batch_steps": batch_steps,
            "tool_calls_saved": tool_calls_saved,
            "raw_bytes": total_raw,
            "out_bytes": total_out,
            "saved_bytes": saved,
            "saved_percent": pct,
            "estimated_tokens_saved": est_tokens_saved,
        }),
    ))
}
