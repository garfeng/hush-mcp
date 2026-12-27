use crate::error::ApiError;
use crate::jsfilter::extract_command_heads;
use crate::types::home_dir;
use chrono::{Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions, TryLockError};
use std::io::Write;
use std::path::PathBuf;
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Mutex, OnceLock};

static STATS_LOCK: Mutex<()> = Mutex::new(());

enum StatsMsg {
    Write(PathBuf, String),
    Flush(mpsc::Sender<()>),
}

static STATS_TX: OnceLock<SyncSender<StatsMsg>> = OnceLock::new();

fn stats_writer_tx() -> &'static SyncSender<StatsMsg> {
    STATS_TX.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel::<StatsMsg>(512);
        let _ = std::thread::Builder::new()
            .name("hush-stats-writer".into())
            .spawn(move || {
                while let Ok(msg) = rx.recv() {
                    match msg {
                        StatsMsg::Write(path, line) => {
                            let _guard = STATS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                            if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
                                let _ = f.lock();
                                let _ = f.write_all(line.as_bytes());
                            }
                        }
                        StatsMsg::Flush(ack) => {
                            let _ = ack.send(());
                        }
                    }
                }
            });
        tx
    })
}

fn flush_stats_queue() {
    if let Some(tx) = STATS_TX.get() {
        let (ack_tx, ack_rx) = mpsc::channel();
        if tx.send(StatsMsg::Flush(ack_tx)).is_ok() {
            let _ = ack_rx.recv_timeout(std::time::Duration::from_millis(500));
        }
    }
}

fn is_shell_stat(rec: &StatRecord) -> bool {
    rec.filter != "builtin.js" && rec.filter != "batch" && !rec.filter.starts_with("hush_")
}

fn first_shell_cmd(command: &str) -> String {
    extract_command_heads(command)
        .into_iter()
        .next()
        .map(|h| h.program)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "other".into())
}

fn byte_row(label: &str, raw: u64, out: u64) -> (Vec<String>, i64, f64) {
    let saved = (raw as i128 - out as i128).clamp(i64::MIN as i128, i64::MAX as i128) as i64;
    let pct = if raw > 0 { (saved as f64 / raw as f64) * 100.0 } else { 0.0 };
    (
        vec![label.into(), format_bytes(raw as usize), format_bytes(out as usize), format_bytes_signed(saved), format!("{:.1}%", pct)],
        saved,
        pct,
    )
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatRecord {
    pub ts: String, pub command: String, pub raw_bytes: usize, pub out_bytes: usize,
    pub filter: String, pub exit_code: i32,
    #[serde(default)] pub source: String, #[serde(default)] pub batch_steps: usize,
    #[serde(default, skip_serializing_if = "String::is_empty")] pub op: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")] pub files: Vec<String>,
}

pub fn normalize_stat_file_key(raw: &str) -> String {
    let mut s = raw.trim().replace('\\', "/");
    if let Some(stripped) = s.strip_prefix("//?/") {
        s = stripped.to_string();
    }
    #[cfg(windows)]
    { s = s.to_ascii_lowercase(); }
    s
}

fn stats_disabled() -> bool {
    std::env::var("HUSH_DISABLE_STATS")
        .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

fn stats_file_path() -> Option<PathBuf> {
    if let Ok(custom) = std::env::var("HUSH_STATS_FILE") {
        let t = custom.trim();
        if !t.is_empty() {
            return Some(PathBuf::from(t));
        }
    }
    Some(home_dir()?.join(".hush").join("stats.jsonl"))
}

pub fn record_stat(command: &str, raw_bytes: usize, out_bytes: usize, filter: &str, exit_code: i32) {
    record_stat_ext(command, raw_bytes, out_bytes, filter, exit_code, "cli", 0);
}

pub fn record_stat_ext(command: &str, raw_bytes: usize, out_bytes: usize, filter: &str, exit_code: i32, source: &str, batch_steps: usize) {
    record_stat_full(command, raw_bytes, out_bytes, filter, exit_code, source, batch_steps, "", Vec::new());
}

pub fn record_stat_full(
    command: &str, raw_bytes: usize, out_bytes: usize, filter: &str, exit_code: i32,
    source: &str, batch_steps: usize, op: &str, files: Vec<String>,
) {
    if stats_disabled() { return; }
    let Some(path) = stats_file_path() else { return };
    if let Some(p) = path.parent() { let _ = fs::create_dir_all(p); }
    let norm_files: Vec<String> = files
        .into_iter()
        .map(|f| normalize_stat_file_key(&f))
        .filter(|f| !f.is_empty())
        .collect();
    let rec = StatRecord {
        ts: Utc::now().to_rfc3339(),
        command: command.chars().take(120).collect(),
        raw_bytes,
        out_bytes,
        filter: filter.into(),
        exit_code,
        source: source.into(),
        batch_steps,
        op: op.into(),
        files: norm_files,
    };
    if let Ok(mut line) = serde_json::to_string(&rec) {
        line.push('\n');
        if let Ok(_guard) = STATS_LOCK.try_lock() {
            if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
                match f.try_lock() {
                    Ok(()) => {
                        let _ = f.write_all(line.as_bytes());
                        return;
                    }
                    Err(TryLockError::WouldBlock) => {}
                    Err(_) => {
                        let _ = f.write_all(line.as_bytes());
                        return;
                    }
                }
            }
        }
        let _ = stats_writer_tx().try_send(StatsMsg::Write(path, line));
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
    flush_stats_queue();
    let content = stats_file_path().and_then(|p| fs::read_to_string(p).ok()).unwrap_or_default();
    run_stats_from_content(&content, days)
}

pub fn run_stats_from_content(content: &str, days: i64) -> Result<(String, Value), ApiError> {
    let window_days = if days <= 0 { 7 } else { days };
    let cutoff = Utc::now() - Duration::days(window_days);
    let (mut total_runs, mut cli_runs, mut mcp_runs, mut batch_runs, mut batch_steps, mut calls_saved, mut grep_edit_saved) = (0u64, 0u64, 0u64, 0u64, 0u64, 0u64, 0u64);
    let (mut shell_raw, mut shell_out, mut other_raw, mut other_out) = (0u64, 0u64, 0u64, 0u64);
    let mut shell_cmds: HashMap<String, (u64, u64)> = HashMap::new();
    let mut pending_grep_defs: HashSet<String> = HashSet::new();

    for line in content.lines() {
            let Ok(rec) = serde_json::from_str::<StatRecord>(line) else { continue };
            let Ok(dt) = chrono::DateTime::parse_from_rfc3339(&rec.ts) else { continue };
            if dt.with_timezone(&Utc) < cutoff { continue; }
            total_runs += 1;
            if is_shell_stat(&rec) {
                shell_raw = shell_raw.saturating_add(rec.raw_bytes as u64);
                shell_out = shell_out.saturating_add(rec.out_bytes as u64);
                let e = shell_cmds.entry(first_shell_cmd(&rec.command)).or_insert((0, 0));
                e.0 = e.0.saturating_add(rec.raw_bytes as u64);
                e.1 = e.1.saturating_add(rec.out_bytes as u64);
            } else {
                other_raw = other_raw.saturating_add(rec.raw_bytes as u64);
                other_out = other_out.saturating_add(rec.out_bytes as u64);
            }
            match rec.op.as_str() {
                "grep_def" => {
                    for f in &rec.files {
                        if !f.is_empty() { pending_grep_defs.insert(f.clone()); }
                    }
                }
                "cat" => {
                    for f in &rec.files {
                        pending_grep_defs.remove(f);
                    }
                }
                "edit" => {
                    for f in &rec.files {
                        if pending_grep_defs.remove(f) {
                            grep_edit_saved += 1;
                            calls_saved += 1;
                        }
                    }
                }
                _ => {}
            }
            if rec.batch_steps > 0 || rec.source == "batch" {
                let st = (rec.batch_steps as u64).max(1);
                batch_runs += 1; batch_steps += st; calls_saved += st.saturating_sub(1);
            } else if rec.source == "mcp" { mcp_runs += 1; } else { cli_runs += 1; }
    }

    let total_raw = shell_raw.saturating_add(other_raw);
    let total_out = shell_out.saturating_add(other_out);
    let (bytes_row, saved_bytes, bytes_pct) = byte_row("Bytes", total_raw, total_out);
    let (shell_row, shell_saved, shell_pct) = byte_row("- External", shell_raw, shell_out);
    let (other_row, other_saved, other_pct) = byte_row("- Builtin", other_raw, other_out);
    let total_calls = total_runs.saturating_add(calls_saved);
    let calls_pct = if total_calls > 0 { (calls_saved as f64 / total_calls as f64) * 100.0 } else { 0.0 };
    let (raw_h, out_h, saved_h) = (format_bytes(total_raw as usize), format_bytes(total_out as usize), format_bytes_signed(saved_bytes));

    let fallback_other = shell_cmds.remove("other").unwrap_or((0, 0));
    let mut ranked: Vec<(String, u64, u64)> = shell_cmds.into_iter().map(|(k, (r, o))| (k, r, o)).collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let mut rows = vec![bytes_row, shell_row];
    let mut shell_cmds_json = Vec::new();
    let (mut rest_raw, mut rest_out) = fallback_other;
    for (idx, (cmd, r, o)) in ranked.into_iter().enumerate() {
        if idx < 3 {
            let (row, sv, pct) = byte_row(&format!("  - {}", cmd), r, o);
            rows.push(row);
            shell_cmds_json.push(json!({ "command": cmd, "raw_bytes": r, "out_bytes": o, "saved_bytes": sv, "saved_percent": pct }));
        } else {
            rest_raw = rest_raw.saturating_add(r);
            rest_out = rest_out.saturating_add(o);
        }
    }
    if rest_raw > 0 || rest_out > 0 {
        let (row, sv, pct) = byte_row("  - other", rest_raw, rest_out);
        rows.push(row);
        shell_cmds_json.push(json!({ "command": "other", "raw_bytes": rest_raw, "out_bytes": rest_out, "saved_bytes": sv, "saved_percent": pct }));
    }
    rows.push(other_row);
    rows.push(vec!["Tool Calls".into(), total_calls.to_string(), total_runs.to_string(), calls_saved.to_string(), format!("{:.1}%", calls_pct)]);

    let text = format!("hush stats (last {} days) — runs: {} (cli: {}, batch: {}/{}, mcp: {})\n\n{}", window_days, total_runs, cli_runs, batch_runs, batch_steps, mcp_runs, format_md_table(&["Items", "Total", "Actual", "Saved", "Saved %"], &rows));
    Ok((text, json!({
        "days": window_days, "runs": total_runs, "cli_runs": cli_runs, "batch_runs": batch_runs, "mcp_runs": mcp_runs,
        "batch_steps": batch_steps, "tool_calls_total": total_calls, "tool_calls_actual": total_runs, "tool_calls_saved": calls_saved,
        "grep_edit_calls_saved": grep_edit_saved,
        "tool_calls_saved_percent": calls_pct,
        "raw_bytes": total_raw, "raw_bytes_human": raw_h, "out_bytes": total_out, "out_bytes_human": out_h,
        "saved_bytes": saved_bytes, "saved_bytes_human": saved_h, "saved_percent": bytes_pct,
        "shell_raw_bytes": shell_raw, "shell_out_bytes": shell_out, "shell_saved_bytes": shell_saved, "shell_saved_percent": shell_pct,
        "shell_commands": shell_cmds_json,
        "other_raw_bytes": other_raw, "other_out_bytes": other_out, "other_saved_bytes": other_saved, "other_saved_percent": other_pct,
    })))
}
