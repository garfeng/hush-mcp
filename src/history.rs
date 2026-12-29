use crate::args::CMD_HISTORY;
use crate::chunks::{clamp_chars_head_tail, format_line_slice, normalize_lines, select_head_tail_indices, split_normalized_lines};
use crate::error::ApiError;
use crate::types::{home_dir, GlobalOptions, ViewOptions, CLIENT_INLINE_CHARS};
use crate::view::{apply_view, build_view_history_command};
use chrono::{DateTime, Utc};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

pub const HISTORY_ID_LENGTH: usize = 6;
pub const HISTORY_KEEP_AGE: Duration = Duration::from_secs(24 * 60 * 60);
pub const HISTORY_MAX_FILES: usize = 500;
pub const HISTORY_MAX_TOTAL_BYTES: u64 = 100 * 1024 * 1024;
const CLEANUP_INTERVAL: Duration = Duration::from_secs(60);
const BASE36: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryMeta {
    pub id: String, pub created_at: String, pub bytes: usize, pub lines: usize,
    #[serde(default)] pub command: String, #[serde(default)] pub request_id: String,
}

pub fn new_random_history_id() -> String {
    let mut bytes = [0u8; 8];
    rand::thread_rng().fill_bytes(&mut bytes);
    let (mut val, mut chars) = (u64::from_be_bytes(bytes), [b'0'; HISTORY_ID_LENGTH]);
    for i in (0..HISTORY_ID_LENGTH).rev() { chars[i] = BASE36[(val % 36) as usize]; val /= 36; }
    String::from_utf8(chars.to_vec()).unwrap_or_else(|_| "000000".into())
}

pub fn is_valid_history_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub fn resolve_history_dir(opts: &GlobalOptions) -> Result<PathBuf, ApiError> {
    if !opts.history_dir.trim().is_empty() { return Ok(PathBuf::from(opts.history_dir.trim())); }
    if let Ok(d) = std::env::var("HUSH_HISTORY_DIR") { if !d.trim().is_empty() { return Ok(PathBuf::from(d.trim())); } }
    Ok(home_dir().ok_or_else(|| ApiError::internal("cannot determine home directory"))?.join(".hush").join("history"))
}

pub fn save_history_with_id(dir: &Path, content: &str, request_id: &str) -> Result<(String, PathBuf), ApiError> {
    save_history_full(dir, content, "", request_id)
}

pub fn save_history_full(dir: &Path, content: &str, command: &str, request_id: &str) -> Result<(String, PathBuf), ApiError> {
    fs::create_dir_all(dir)?;
    cleanup_old_history(dir);
    let no_ansi = crate::denoise::strip_ansi_cow(content);
    let cleaned = crate::denoise::normalize_cr_overwrites_cow(&no_ansi);
    let mut id = new_random_history_id();
    for _ in 0..8 {
        if !dir.join(format!("{}.log", id)).exists() { break; }
        id = new_random_history_id();
    }
    let log_path = dir.join(format!("{}.log", id));
    fs::write(&log_path, cleaned.as_bytes())?;
    let meta = HistoryMeta { id: id.clone(), created_at: Utc::now().to_rfc3339(), bytes: cleaned.len(), lines: cleaned.lines().count(), command: command.into(), request_id: request_id.into() };
    if let Ok(j) = serde_json::to_string(&meta) { let _ = fs::write(dir.join(format!("{}.meta.json", id)), j); }
    Ok((id, log_path))
}

pub fn cleanup_old_history(dir: &Path) {
    let stamp = dir.join(".cleanup_stamp");
    if fs::metadata(&stamp).and_then(|m| m.modified()).is_ok_and(|t| SystemTime::now().duration_since(t).is_ok_and(|a| a < CLEANUP_INTERVAL)) { return; }
    let _ = fs::write(&stamp, b"");
    cleanup_old_history_now(dir, HISTORY_MAX_FILES, HISTORY_MAX_TOTAL_BYTES);
}

pub fn cleanup_old_history_now(dir: &Path, max_files: usize, max_total_bytes: u64) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    let (now, mut logs) = (SystemTime::now(), Vec::new());
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".log") && !name.ends_with(".meta.json") { continue; }
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() { continue; }
        let Ok(modified) = meta.modified() else { continue };
        if now.duration_since(modified).is_ok_and(|a| a > HISTORY_KEEP_AGE) { let _ = fs::remove_file(entry.path()); continue; }
        if let Some(stem) = name.strip_suffix(".log") { logs.push((modified, meta.len(), entry.path(), stem.to_string())); }
    }
    logs.sort_by_key(|(m, _, _, _)| *m);
    let (mut total_bytes, mut remaining) = (logs.iter().map(|(_, s, _, _)| *s).sum::<u64>(), logs.len());
    for (_, sz, lp, stem) in logs {
        if remaining <= max_files && total_bytes <= max_total_bytes { break; }
        let _ = fs::remove_file(&lp);
        let _ = fs::remove_file(dir.join(format!("{}.meta.json", stem)));
        remaining = remaining.saturating_sub(1);
        total_bytes = total_bytes.saturating_sub(sz);
    }
}

pub fn load_history(dir: &Path, id: &str) -> Result<String, ApiError> {
    let trimmed = id.trim();
    if !is_valid_history_id(trimmed) { return Err(ApiError::usage(format!("invalid history id '{}'", trimmed))); }
    let exact = dir.join(format!("{}.log", trimmed));
    if exact.exists() { return Ok(fs::read_to_string(&exact)?); }
    if trimmed.len() >= 6 {
        if let Ok(rd) = fs::read_dir(dir) {
            let matches: Vec<PathBuf> = rd.flatten().filter(|e| e.file_name().to_string_lossy().strip_suffix(".log").is_some_and(|s| s.starts_with(trimmed))).map(|e| e.path()).collect();
            if matches.len() == 1 { return Ok(fs::read_to_string(&matches[0])?); }
            if matches.len() > 1 { return Err(ApiError::conflict(format!("ambiguous history id prefix '{}' ({} matches)", trimmed, matches.len()))); }
        }
    }
    Err(ApiError::not_found(format!("history entry '{}' not found in {}", trimmed, dir.display())))
}

pub fn list_history(dir: &Path, limit: usize) -> Result<Vec<HistoryMeta>, ApiError> {
    if !dir.exists() { return Ok(Vec::new()); }
    let mut raw: Vec<(SystemTime, String, usize)> = fs::read_dir(dir)?.flatten().filter_map(|e| {
        let id = e.file_name().to_string_lossy().strip_suffix(".log")?.to_string();
        let (mt, sz) = e.metadata().map(|m| (m.modified().unwrap_or(SystemTime::UNIX_EPOCH), m.len() as usize)).unwrap_or((SystemTime::UNIX_EPOCH, 0));
        Some((mt, id, sz))
    }).collect();
    raw.sort_by(|a, b| b.0.cmp(&a.0));
    raw.truncate(if limit == 0 { 20 } else { limit });
    Ok(raw.into_iter().map(|(mt, id, sz)| {
        fs::read_to_string(dir.join(format!("{}.meta.json", id))).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_else(|| {
            let dt: DateTime<Utc> = mt.into();
            HistoryMeta { id, created_at: dt.to_rfc3339(), bytes: sz, lines: 0, command: String::new(), request_id: String::new() }
        })
    }).collect())
}

pub fn combine_client_output(stdout: &str, stderr: &str) -> String {
    if stderr.is_empty() { return stdout.into(); }
    if stdout.is_empty() { return stderr.into(); }
    format!("{}{}{}", stdout, if stdout.ends_with('\n') { "" } else { "\n" }, stderr)
}

pub fn format_truncation_hint(history_id: &str) -> String {
    let mut parts = Vec::new();
    if !history_id.is_empty() {
        parts.push(format!("full: hush history tail -n 80 {} | hush history grep -C 2 <pat> {} | hush history full {}", history_id, history_id, history_id));
    }
    parts.push("pass --full to return complete output without denoising/truncation (or --max-chars N)".into());
    parts.join("; ")
}

pub fn truncate_head_tail(text: &str, max_chars: usize) -> (String, Option<Value>) {
    if max_chars == 0 || text.len() <= max_chars { return (text.to_string(), None); }
    let total_chars = text.chars().count();

    let norm = normalize_lines(text);
    let lines = split_normalized_lines(&norm);
    let total_lines = lines.len();
    let (head_end, tail_start) = select_head_tail_indices(total_lines, max_chars.saturating_sub(190), |i| lines[i].len() + 1);
    let (tail_count, omitted) = (total_lines.saturating_sub(tail_start), tail_start.saturating_sub(head_end));

    if omitted == 0 || (head_end == 0 && tail_count == 0) {
        let clamped = clamp_chars_head_tail(text, max_chars);
        return (clamped.clone(), Some(json!({ "mode": "chars_head_tail", "kept_chars": clamped.chars().count(), "total_chars": total_chars })));
    }
    let mut out = String::new();
    if head_end > 0 { out.push_str(&format_line_slice(&lines[..head_end], 1, total_lines, false)); }
    out.push_str(&format!("... [omitted lines {}-{} ({} lines) of {} total, {} chars] ...\n", head_end + 1, tail_start, omitted, total_lines, total_chars));
    if tail_count > 0 { out.push_str(&format_line_slice(&lines[tail_start..], tail_start + 1, total_lines, false)); }
    if out.len() > max_chars { out = clamp_chars_head_tail(&out, max_chars); }
    (out, Some(json!({ "mode": "head_tail", "head_lines": head_end, "tail_lines": tail_count, "omitted_lines": omitted, "total_lines": total_lines, "total_chars": total_chars })))
}

pub fn apply_client_output_policy(opts: &GlobalOptions, data: &mut Map<String, Value>) -> Result<(), ApiError> {
    let stdout = data.get("stdout").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let stderr = data.get("stderr").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let combined = combine_client_output(&stdout, &stderr);
    let (received_chars, max_inline) = (combined.chars().count(), if opts.max_chars > 0 { opts.max_chars } else { CLIENT_INLINE_CHARS });
    let req_id = data.get("request_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let mut hid = String::new();
    if received_chars > max_inline || opts.view.active() {
        if let Ok(dir) = resolve_history_dir(opts) {
            if let Ok((id, _)) = save_history_with_id(&dir, &combined, &req_id) {
                hid = id;
                data.insert("history_id".into(), json!(hid));
            }
        }
    }
    if opts.full_output && !opts.view.active() {
        for (k, v) in [("truncated", json!(false)), ("client_truncated", json!(false)), ("client_filtered", json!(false)), ("output_state", json!("full")), ("returned_chars", json!(received_chars)), ("returned_bytes", json!(stdout.len() + stderr.len()))] { data.insert(k.into(), v); }
        return Ok(());
    }
    if opts.view.active() {
        let (vt, mut meta) = apply_view(&combined, &opts.view)?;
        let vc = vt.chars().count();
        let vtrunc = !opts.full_output && vc > max_inline;
        let inline = if vtrunc { truncate_head_tail(&vt, max_inline).0 } else { vt };
        let rc = inline.chars().count();
        if let Some(m) = meta.as_object_mut() {
            m.insert("view_chars".into(), json!(vc)); m.insert("returned_chars".into(), json!(rc)); m.insert("view_truncated".into(), json!(vtrunc));
            if !hid.is_empty() { m.insert("history_id".into(), json!(hid)); }
        }
        let ilen = inline.len();
        for (k, v) in [("stdout", json!(inline)), ("stderr", json!("")), ("truncated", json!(vtrunc)), ("client_truncated", json!(vtrunc)), ("filtered", json!(true)), ("client_filtered", json!(true)), ("output_state", json!(if vtrunc { "filtered_truncated" } else { "filtered" })), ("inline_chars", json!(max_inline)), ("returned_chars", json!(rc)), ("returned_bytes", json!(ilen)), ("view", meta), ("view_applied", json!(true)), ("view_mode", json!(opts.view.mode)), ("view_truncated", json!(vtrunc))] { data.insert(k.into(), v); }
        if vtrunc { data.insert("truncation_hint".into(), json!(format_truncation_hint(&hid))); }
        if !hid.is_empty() { data.insert("history_view_command".into(), json!(build_view_history_command(&hid, &opts.view))); }
        return Ok(());
    }
    let trunc = received_chars > max_inline;
    data.insert("client_filtered".into(), json!(false));
    data.insert("client_truncated".into(), json!(trunc));
    if trunc {
        let (tt, ti) = truncate_head_tail(&combined, max_inline);
        let (rc, tb) = (tt.chars().count(), tt.len());
        for (k, v) in [("stdout", json!(tt)), ("stderr", json!("")), ("truncated", json!(true)), ("output_state", json!("truncated")), ("inline_chars", json!(max_inline)), ("returned_chars", json!(rc)), ("returned_bytes", json!(tb)), ("truncation_hint", json!(format_truncation_hint(&hid)))] { data.insert(k.into(), v); }
        if let Some(t) = ti { data.insert("truncation".into(), t); }
    } else {
        for (k, v) in [("truncated", json!(false)), ("output_state", json!("full")), ("inline_chars", json!(received_chars)), ("returned_chars", json!(received_chars)), ("returned_bytes", json!(stdout.len() + stderr.len()))] { data.insert(k.into(), v); }
    }
    Ok(())
}

fn history_missing_arg_err(usage: &str) -> ApiError {
    ApiError::usage(usage)
}

pub fn run_history_command(opts: &GlobalOptions, args: &[String]) -> Result<(String, Value), ApiError> {
    let dir = resolve_history_dir(opts)?;
    if args.is_empty() { return render_history_list(&dir, 20); }
    let (sub, rest) = (args[0].to_ascii_lowercase(), &args[1..]);
    match sub.as_str() {
        "list" | "ls" | "l" => {
            let p = CMD_HISTORY.parse(rest)?;
            let lim = p.num_opt("--limit")?.or(p.num_opt("-n")?).unwrap_or(20);
            render_history_list(&dir, lim)
        }
        "tail" | "t" | "head" | "h" => {
            let p = CMD_HISTORY.parse(rest)?;
            let mode = if matches!(sub.as_str(), "head" | "h") { "head" } else { "tail" };
            let id = p.pos().first().ok_or_else(|| history_missing_arg_err("usage: history <tail|head> [-n N] <history_id>"))?;
            let (out, meta) = apply_view(&load_history(&dir, id)?, &ViewOptions { mode: mode.into(), lines: p.num_or("-n", 80)?, line_numbers: p.has("--line-numbers"), ..Default::default() })?;
            Ok((out, json!({ "history_id": id, "view": meta })))
        }
        "grep" | "g" => {
            let p = CMD_HISTORY.parse(rest)?;
            let pos = p.pos();
            if pos.len() < 2 {
                return Err(history_missing_arg_err("usage: history grep [-i] [-F] [-C N] <pattern> <history_id>"));
            }
            // Accept both `<pattern...> <history_id>` and `<history_id> <pattern...>` (prefer existing entry in dir)
            let has_entry = |cand: &str| is_valid_history_id(cand) && dir.join(format!("{}.log", cand.trim())).exists();
            let (pattern, id) = if has_entry(pos.last().unwrap()) {
                (pos[..pos.len() - 1].join(" "), pos.last().unwrap().clone())
            } else if has_entry(&pos[0]) {
                (pos[1..].join(" "), pos[0].clone())
            } else if is_valid_history_id(pos.last().unwrap()) {
                (pos[..pos.len() - 1].join(" "), pos.last().unwrap().clone())
            } else if is_valid_history_id(&pos[0]) {
                (pos[1..].join(" "), pos[0].clone())
            } else {
                (pos[0].clone(), pos[1].clone())
            };
            let v = ViewOptions { mode: "grep".into(), pattern, ignore_case: p.has("-i"), fixed: p.has("-F"), is_regex: false, context: p.num_or("-C", 1)?, limit: p.num_or("-m", 100)?, ..Default::default() };
            let (out, meta) = apply_view(&load_history(&dir, &id)?, &v)?;
            Ok((out, json!({ "history_id": id, "view": meta })))
        }
        "cat" | "c" => {
            // Note: in `history cat`, `-n` means `--line-numbers` (boolean), not `--lines N`!
            let (mut start, mut end, mut ln, mut pos, mut i) = (1usize, 0usize, false, Vec::new(), 0);
            while i < rest.len() {
                match rest[i].as_str() {
                    "--start-line" | "--start" | "-s" if i + 1 < rest.len() => { start = crate::error::parse_num_flag::<usize>(&rest[i], &rest[i + 1])?.max(1); i += 2; }
                    "--end-line" | "--end" | "-e" if i + 1 < rest.len() => { end = crate::error::parse_num_flag(&rest[i], &rest[i + 1])?; i += 2; }
                    "-n" | "--line-number" | "--line-numbers" => { ln = true; i += 1; }
                    "--plain" | "--no-line-numbers" => { ln = false; i += 1; }
                    s => { pos.push(s.to_string()); i += 1; }
                }
            }
            let raw_id = pos.first().ok_or_else(|| history_missing_arg_err("usage: history cat [-n] <history_id[:start-end]> [-s N] [-e N]"))?;
            // Support inline `<id>:<start>-<end>` and positional `<id> <start>-<end>`
            let parse_range = |spec: &str| -> Option<(usize, usize)> {
                let (a, b) = spec.split_once('-')?;
                let s = a.trim().parse::<usize>().ok()?.max(1);
                let e = if b.trim().is_empty() { 0 } else { b.trim().parse::<usize>().ok()? };
                Some((s, e))
            };
            let id = if let Some((head, rng)) = raw_id.split_once(':') {
                if let Some((s, e)) = parse_range(rng) {
                    if start == 1 { start = s; }
                    if end == 0 { end = e; }
                }
                head
            } else {
                if let Some(rng) = pos.get(1).and_then(|s| parse_range(s)) {
                    if start == 1 { start = rng.0; }
                    if end == 0 { end = rng.1; }
                }
                raw_id.as_str()
            };
            let content = load_history(&dir, id)?;
            let norm = normalize_lines(&content);
            let lines = split_normalized_lines(&norm);
            let total = lines.len();
            let (s_idx, e_idx) = (start.saturating_sub(1).min(total), if end == 0 || end > total { total } else { end.max(start.saturating_sub(1).min(total)) });
            let out = if s_idx < e_idx { format_line_slice(&lines[s_idx..e_idx], s_idx + 1, total, ln) } else { String::new() };
            Ok((out, json!({ "history_id": id, "start_line": if s_idx < e_idx { s_idx + 1 } else { 0 }, "end_line": e_idx, "total_lines": total })))
        }
        "full" | "f" => {
            let (mut ln, mut verbatim, mut id) = (false, opts.full_output, String::new());
            for a in rest { match a.as_str() { "-n" | "--line-number" | "--line-numbers" => ln = true, "--full" => verbatim = true, s if id.is_empty() => id = s.into(), _ => {} } }
            if id.is_empty() {
                return Err(history_missing_arg_err("usage: history full [-n] [--full] <history_id>"));
            }
            let content = load_history(&dir, &id)?;
            let norm = normalize_lines(&content);
            let lines = split_normalized_lines(&norm);
            let out = if verbatim { content.clone() } else { format_line_slice(&lines, 1, lines.len(), ln) };
            Ok((out, json!({ "history_id": id, "bytes": content.len(), "lines": lines.len(), "content": content })))
        }
        _ => {
            let (out, meta) = apply_view(&load_history(&dir, &args[0])?, &ViewOptions { mode: "tail".into(), lines: 80, ..Default::default() })?;
            Ok((out, json!({ "history_id": args[0], "view": meta })))
        }
    }
}

fn render_history_list(dir: &Path, limit: usize) -> Result<(String, Value), ApiError> {
    let items = list_history(dir, limit)?;
    let out = if items.is_empty() { "(no history entries)\n".into() }
        else { items.iter().map(|it| format!("{}  {:>6}L  {:>8}B  {}  {}\n", it.id, it.lines, it.bytes, it.created_at, it.command)).collect() };
    Ok((out, json!({ "entries": items })))
}
