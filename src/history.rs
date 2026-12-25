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

pub const HISTORY_ID_LENGTH: usize = 22;
pub const HISTORY_KEEP_AGE: Duration = Duration::from_secs(24 * 60 * 60);
const BASE62: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryMeta {
    pub id: String,
    pub created_at: String,
    pub bytes: usize,
    pub lines: usize,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub request_id: String,
}

/// Generate a 22-character base62 UUIDv4 history ID (1:1 with Go `newRandomHistoryID`).
pub fn new_random_history_id() -> String {
    let mut bytes = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut bytes);
    // Set UUID v4 version & variant bits
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut val = u128::from_be_bytes(bytes);
    let mut chars = [b'0'; HISTORY_ID_LENGTH];
    for i in (0..HISTORY_ID_LENGTH).rev() {
        let rem = (val % 62) as usize;
        val /= 62;
        chars[i] = BASE62[rem];
    }
    String::from_utf8(chars.to_vec()).unwrap_or_else(|_| "0000000000000000000000".to_string())
}

pub fn is_valid_history_id(s: &str) -> bool {
    if s.is_empty() || s.len() > 64 {
        return false;
    }
    s.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub fn resolve_history_dir(opts: &GlobalOptions) -> Result<PathBuf, ApiError> {
    if !opts.history_dir.trim().is_empty() {
        return Ok(PathBuf::from(opts.history_dir.trim()));
    }
    if let Ok(env_dir) = std::env::var("LSH_HISTORY_DIR") {
        if !env_dir.trim().is_empty() {
            return Ok(PathBuf::from(env_dir.trim()));
        }
    }
    let home = home_dir().ok_or_else(|| ApiError::internal("cannot determine home directory"))?;
    Ok(home.join(".lsh").join("history"))
}

pub fn save_history_with_id(
    dir: &Path,
    content: &str,
    request_id: &str,
) -> Result<(String, PathBuf), ApiError> {
    save_history_full(dir, content, "", request_id)
}

pub fn save_history_full(
    dir: &Path,
    content: &str,
    command: &str,
    request_id: &str,
) -> Result<(String, PathBuf), ApiError> {
    fs::create_dir_all(dir)?;
    cleanup_old_history(dir);

    let id = new_random_history_id();
    let log_path = dir.join(format!("{}.log", id));
    fs::write(&log_path, content.as_bytes())?;

    let lines = content.lines().count();
    let meta = HistoryMeta {
        id: id.clone(),
        created_at: Utc::now().to_rfc3339(),
        bytes: content.len(),
        lines,
        command: command.to_string(),
        request_id: request_id.to_string(),
    };
    if let Ok(meta_json) = serde_json::to_string(&meta) {
        let _ = fs::write(dir.join(format!("{}.meta.json", id)), meta_json);
    }
    Ok((id, log_path))
}

pub fn cleanup_old_history(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let Ok(modified) = meta.modified() else {
            continue;
        };
        if let Ok(age) = now.duration_since(modified) {
            if age > HISTORY_KEEP_AGE {
                let _ = fs::remove_file(&path);
            }
        }
    }
}

pub fn load_history(dir: &Path, id: &str) -> Result<String, ApiError> {
    let trimmed = id.trim();
    if !is_valid_history_id(trimmed) {
        return Err(ApiError::usage(format!("invalid history id '{}'", trimmed)));
    }
    let exact = dir.join(format!("{}.log", trimmed));
    if exact.exists() {
        return Ok(fs::read_to_string(&exact)?);
    }
    // Prefix match fallback
    if trimmed.len() >= 6 {
        if let Ok(entries) = fs::read_dir(dir) {
            let mut matches = Vec::new();
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if let Some(stem) = name.strip_suffix(".log") {
                    if stem.starts_with(trimmed) {
                        matches.push(entry.path());
                    }
                }
            }
            if matches.len() == 1 {
                return Ok(fs::read_to_string(&matches[0])?);
            } else if matches.len() > 1 {
                return Err(ApiError::conflict(format!(
                    "ambiguous history id prefix '{}' ({} matches)",
                    trimmed,
                    matches.len()
                )));
            }
        }
    }
    Err(ApiError::not_found(format!(
        "history entry '{}' not found in {}",
        trimmed,
        dir.display()
    )))
}

pub fn list_history(dir: &Path, limit: usize) -> Result<Vec<HistoryMeta>, ApiError> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut items: Vec<(SystemTime, HistoryMeta)> = Vec::new();
    for entry in fs::read_dir(dir)?.flatten() {
        let _path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        let Some(id) = name.strip_suffix(".log") else {
            continue;
        };
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let meta_path = dir.join(format!("{}.meta.json", id));
        let meta = if let Ok(raw) = fs::read_to_string(&meta_path) {
            serde_json::from_str::<HistoryMeta>(&raw).ok()
        } else {
            None
        }
        .unwrap_or_else(|| {
            let size = entry.metadata().map(|m| m.len() as usize).unwrap_or(0);
            let dt: DateTime<Utc> = mtime.into();
            HistoryMeta {
                id: id.to_string(),
                created_at: dt.to_rfc3339(),
                bytes: size,
                lines: 0,
                command: String::new(),
                request_id: String::new(),
            }
        });
        items.push((mtime, meta));
    }
    items.sort_by(|a, b| b.0.cmp(&a.0));
    let lim = if limit == 0 { 20 } else { limit };
    Ok(items.into_iter().take(lim).map(|(_, m)| m).collect())
}

pub fn combine_client_output(stdout: &str, stderr: &str) -> String {
    if stderr.is_empty() {
        return stdout.to_string();
    }
    if stdout.is_empty() {
        return stderr.to_string();
    }
    let sep = if stdout.ends_with('\n') { "" } else { "\n" };
    format!("{}{}{}", stdout, sep, stderr)
}

pub fn format_truncation_hint(history_id: &str) -> String {
    let mut parts = Vec::new();
    if !history_id.is_empty() {
        parts.push(format!(
            "full: lsh history tail -n 80 {} | lsh history grep -C 2 <pat> {} | lsh history full {}",
            history_id, history_id, history_id
        ));
    }
    parts.push(
        "pass --full to return complete output without denoising/truncation (or --max-chars N)"
            .to_string(),
    );
    parts.push(
        "to narrow large output further, use --grep/--tail/--fuzzy or run a quick script to filter"
            .to_string(),
    );
    parts.join("; ")
}

/// Keeps head (2/5) and tail (3/5) lines within `max_chars` with an explicit omission banner.
pub fn truncate_head_tail(text: &str, max_chars: usize) -> (String, Option<Value>) {
    let total_chars = text.chars().count();
    if max_chars == 0 || total_chars <= max_chars {
        return (text.to_string(), None);
    }

    let norm = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut lines: Vec<&str> = norm.split('\n').collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }
    let total_lines = lines.len();

    const BANNER_RESERVE: usize = 160;
    let budget = if max_chars > BANNER_RESERVE + 200 {
        max_chars - BANNER_RESERVE
    } else {
        (max_chars / 2).max(40)
    };
    let head_budget = budget * 2 / 5;
    let tail_budget = budget.saturating_sub(head_budget);

    let mut head_end = 0usize;
    let mut head_used = 0usize;
    while head_end < total_lines && head_end < 40 {
        let line_len = lines[head_end].chars().count() + 1;
        if head_used + line_len > head_budget {
            break;
        }
        head_used += line_len;
        head_end += 1;
    }

    let mut tail_start = total_lines;
    let mut tail_used = 0usize;
    let mut tail_count = 0usize;
    while tail_start > head_end && tail_count < 60 {
        let line_len = lines[tail_start - 1].chars().count() + 1;
        if tail_used + line_len > tail_budget {
            break;
        }
        tail_used += line_len;
        tail_start -= 1;
        tail_count += 1;
    }

    if head_end == 0 && tail_count == 0 {
        let chars: Vec<char> = text.chars().collect();
        let h_len = (budget * 2 / 5).max(1);
        let t_len = budget.saturating_sub(h_len).max(1);
        if h_len + t_len >= chars.len() {
            return (text.to_string(), None);
        }
        let omitted_chars = chars.len() - h_len - t_len;
        let head_str: String = chars[..h_len].iter().collect();
        let tail_str: String = chars[chars.len() - t_len..].iter().collect();
        let banner = format!(
            "\n... [truncated: kept head {} + tail {} chars, omitted {} chars (total {} chars)] ...\n",
            h_len, t_len, omitted_chars, total_chars
        );
        return (
            format!("{}{}{}", head_str, banner, tail_str),
            Some(json!({
                "mode": "chars_head_tail",
                "head_chars": h_len,
                "tail_chars": t_len,
                "omitted_chars": omitted_chars,
                "total_chars": total_chars,
            })),
        );
    }

    let omitted = tail_start.saturating_sub(head_end);
    if omitted == 0 {
        return (text.to_string(), None);
    }

    let mut out = String::new();
    if head_end > 0 {
        out.push_str(&format!("@@ lines 1-{} / {} @@\n", head_end, total_lines));
        out.push_str(&lines[..head_end].join("\n"));
        out.push('\n');
    }
    out.push_str(&format!(
        "... [omitted lines {}-{} ({} lines) of {} total, {} chars] ...\n",
        head_end + 1,
        tail_start,
        omitted,
        total_lines,
        total_chars
    ));
    if tail_count > 0 {
        out.push_str(&format!(
            "@@ lines {}-{} / {} @@\n",
            tail_start + 1,
            total_lines,
            total_lines
        ));
        out.push_str(&lines[tail_start..].join("\n"));
        out.push('\n');
    }
    (
        out,
        Some(json!({
            "mode": "head_tail",
            "head_lines": head_end,
            "tail_lines": tail_count,
            "omitted_lines": omitted,
            "total_lines": total_lines,
            "total_chars": total_chars,
        })),
    )
}

/// Render `(line_no_1based, text)` entries (where `line_no == 0` denotes a synthetic annotation line)
/// as git-chunk hunks (`@@ lines A-B / total @@`) aligned to the original raw history line numbers.
///
/// - If all raw lines `1..=total_raw_lines` are present without gaps or synthetic lines and fit within
///   `max_chars`, returns plain text with no chunk headers (zero noise for unfiltered short outputs).
/// - If `max_chars > 0` and the rendered chunks exceed `max_chars`, performs head (2/5) + tail (3/5)
///   truncation while preserving the exact 1-based raw history line numbers.
pub fn format_indexed_chunks(
    items: &[(usize, String)],
    total_raw_lines: usize,
    max_chars: usize,
) -> (String, bool) {
    if items.is_empty() {
        return (String::new(), false);
    }
    let total = total_raw_lines.max(
        items.iter().map(|(n, _)| *n).max().unwrap_or(0),
    );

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
        let (trunc, info) = truncate_head_tail(&plain, max_chars);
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
            if first_line == last_line {
                out.push_str(&format!("@@ line {} / {} @@\n", first_line, total));
            } else {
                out.push_str(&format!("@@ lines {}-{} / {} @@\n", first_line, last_line, total));
            }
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
        let (trunc, _) = truncate_head_tail(&full_rendered, max_chars);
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

pub fn apply_client_output_policy(
    opts: &GlobalOptions,
    data: &mut Map<String, Value>,
) -> Result<(), ApiError> {
    let stdout = data
        .get("stdout")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let stderr = data
        .get("stderr")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let combined = combine_client_output(&stdout, &stderr);
    let received_chars = combined.chars().count();
    let max_inline = if opts.max_chars > 0 {
        opts.max_chars
    } else {
        CLIENT_INLINE_CHARS
    };

    let req_id = data
        .get("request_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let mut history_hash = String::new();
    if received_chars > max_inline || opts.view.active() {
        if let Ok(dir) = resolve_history_dir(opts) {
            if let Ok((id, _)) = save_history_with_id(&dir, &combined, &req_id) {
                history_hash = id;
                data.insert("history_id".to_string(), json!(history_hash));
            }
        }
    }

    if opts.full_output && !opts.view.active() {
        data.insert("truncated".to_string(), json!(false));
        data.insert("client_truncated".to_string(), json!(false));
        data.insert("client_filtered".to_string(), json!(false));
        data.insert("output_state".to_string(), json!("full"));
        data.insert("returned_chars".to_string(), json!(received_chars));
        data.insert(
            "returned_bytes".to_string(),
            json!(stdout.len() + stderr.len()),
        );
        return Ok(());
    }

    if opts.view.active() {
        let (view_text, mut meta) = apply_view(&combined, &opts.view)?;
        let view_chars = view_text.chars().count();
        let view_truncated = !opts.full_output && view_chars > max_inline;
        let inline = if view_truncated {
            truncate_head_tail(&view_text, max_inline).0
        } else {
            view_text
        };
        let returned_chars = inline.chars().count();
        if let Some(m) = meta.as_object_mut() {
            m.insert("view_chars".to_string(), json!(view_chars));
            m.insert("returned_chars".to_string(), json!(returned_chars));
            m.insert("view_truncated".to_string(), json!(view_truncated));
            if !history_hash.is_empty() {
                m.insert("history_id".to_string(), json!(history_hash));
            }
        }
        data.insert("stdout".to_string(), json!(inline));
        data.insert("stderr".to_string(), json!(""));
        data.insert("truncated".to_string(), json!(view_truncated));
        data.insert("client_truncated".to_string(), json!(view_truncated));
        data.insert("filtered".to_string(), json!(true));
        data.insert("client_filtered".to_string(), json!(true));
        data.insert(
            "output_state".to_string(),
            json!(if view_truncated {
                "filtered_truncated"
            } else {
                "filtered"
            }),
        );
        if view_truncated {
            data.insert(
                "truncation_hint".to_string(),
                json!(format_truncation_hint(&history_hash)),
            );
        }
        data.insert("inline_chars".to_string(), json!(max_inline));
        data.insert("returned_chars".to_string(), json!(returned_chars));
        data.insert("returned_bytes".to_string(), json!(inline.len()));
        data.insert("view".to_string(), meta);
        data.insert("view_applied".to_string(), json!(true));
        data.insert("view_mode".to_string(), json!(opts.view.mode));
        data.insert("view_truncated".to_string(), json!(view_truncated));
        if !history_hash.is_empty() {
            data.insert(
                "history_view_command".to_string(),
                json!(build_view_history_command(&history_hash, &opts.view)),
            );
        }
        return Ok(());
    }

    let client_truncated = received_chars > max_inline;
    data.insert("client_filtered".to_string(), json!(false));
    data.insert("client_truncated".to_string(), json!(client_truncated));
    if client_truncated {
        let (truncated_text, trunc_info) = truncate_head_tail(&combined, max_inline);
        let returned_chars = truncated_text.chars().count();
        data.insert("stdout".to_string(), json!(truncated_text));
        data.insert("stderr".to_string(), json!(""));
        data.insert("truncated".to_string(), json!(true));
        data.insert("output_state".to_string(), json!("truncated"));
        data.insert("inline_chars".to_string(), json!(max_inline));
        data.insert("returned_chars".to_string(), json!(returned_chars));
        data.insert("returned_bytes".to_string(), json!(truncated_text.len()));
        if let Some(ti) = trunc_info {
            data.insert("truncation".to_string(), ti);
        }
        data.insert(
            "truncation_hint".to_string(),
            json!(format_truncation_hint(&history_hash)),
        );
    } else {
        data.insert("truncated".to_string(), json!(false));
        data.insert("output_state".to_string(), json!("full"));
        data.insert("inline_chars".to_string(), json!(received_chars));
        data.insert("returned_chars".to_string(), json!(received_chars));
        data.insert(
            "returned_bytes".to_string(),
            json!(stdout.len() + stderr.len()),
        );
    }
    Ok(())
}

/// Execute `lsh history <subcmd> ...` and return rendered text output.
pub fn run_history_command(opts: &GlobalOptions, args: &[String]) -> Result<(String, Value), ApiError> {
    let dir = resolve_history_dir(opts)?;
    if args.is_empty() {
        return render_history_list(&dir, 20);
    }

    let sub = args[0].to_ascii_lowercase();
    let rest = &args[1..];
    match sub.as_str() {
        "list" | "ls" | "l" => {
            let mut limit = 20usize;
            let mut i = 0;
            while i < rest.len() {
                if (rest[i] == "-n" || rest[i] == "--limit") && i + 1 < rest.len() {
                    limit = rest[i + 1].parse().unwrap_or(20);
                    i += 2;
                } else {
                    i += 1;
                }
            }
            render_history_list(&dir, limit)
        }
        "tail" | "t" => {
            let (n, id, line_numbers) = parse_lines_and_id(rest, 80)?;
            let content = load_history(&dir, &id)?;
            let v = ViewOptions {
                mode: "tail".to_string(),
                lines: n,
                line_numbers,
                ..Default::default()
            };
            let (out, meta) = apply_view(&content, &v)?;
            Ok((out, json!({ "history_id": id, "view": meta })))
        }
        "head" | "h" => {
            let (n, id, line_numbers) = parse_lines_and_id(rest, 80)?;
            let content = load_history(&dir, &id)?;
            let v = ViewOptions {
                mode: "head".to_string(),
                lines: n,
                line_numbers,
                ..Default::default()
            };
            let (out, meta) = apply_view(&content, &v)?;
            Ok((out, json!({ "history_id": id, "view": meta })))
        }
        "grep" | "g" => {
            let mut v = ViewOptions {
                mode: "grep".to_string(),
                context: 1,
                limit: 100,
                ..Default::default()
            };
            let mut pos = Vec::new();
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "-i" | "--ignore-case" => {
                        v.ignore_case = true;
                        i += 1;
                    }
                    "-F" | "--fixed-strings" => {
                        v.fixed = true;
                        i += 1;
                    }
                    "-E" | "--regex" => {
                        v.is_regex = true;
                        i += 1;
                    }
                    "-C" | "--context" if i + 1 < rest.len() => {
                        v.context = rest[i + 1].parse().unwrap_or(1);
                        i += 2;
                    }
                    "-m" | "--limit" if i + 1 < rest.len() => {
                        v.limit = rest[i + 1].parse().unwrap_or(100);
                        i += 2;
                    }
                    s => {
                        pos.push(s.to_string());
                        i += 1;
                    }
                }
            }
            if pos.len() < 2 {
                return Err(ApiError::usage(
                    "usage: lsh history grep [-i] [-F] [-C N] <pattern> <history_id>",
                ));
            }
            v.pattern = pos[0].clone();
            let id = pos[1].clone();
            let content = load_history(&dir, &id)?;
            let (out, meta) = apply_view(&content, &v)?;
            Ok((out, json!({ "history_id": id, "view": meta })))
        }
        "cat" | "c" => {
            let mut start = 1usize;
            let mut end = 0usize;
            let mut line_numbers = false;
            let mut pos = Vec::new();
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--start" | "-s" if i + 1 < rest.len() => {
                        start = rest[i + 1].parse().unwrap_or(1).max(1);
                        i += 2;
                    }
                    "--end" | "-e" if i + 1 < rest.len() => {
                        end = rest[i + 1].parse().unwrap_or(0);
                        i += 2;
                    }
                    "-n" | "--line-number" | "--line-numbers" => {
                        line_numbers = true;
                        i += 1;
                    }
                    "--plain" | "--no-line-numbers" => {
                        line_numbers = false;
                        i += 1;
                    }
                    s => {
                        pos.push(s.to_string());
                        i += 1;
                    }
                }
            }
            if pos.is_empty() {
                return Err(ApiError::usage(
                    "usage: lsh history cat [--start N] [--end N] [-n] <history_id>",
                ));
            }
            let id = &pos[0];
            let content = load_history(&dir, id)?;
            let norm = content.replace("\r\n", "\n").replace('\r', "\n");
            let mut lines: Vec<&str> = norm.split('\n').collect();
            if lines.last() == Some(&"") {
                lines.pop();
            }
            let total_lines = lines.len();
            let s_idx = start.saturating_sub(1).min(total_lines);
            let e_idx = if end == 0 || end > total_lines {
                total_lines
            } else {
                end.max(s_idx)
            };
            let mut out = String::new();
            if s_idx < e_idx {
                out.push_str(&format!("@@ lines {}-{} / {} @@\n", s_idx + 1, e_idx, total_lines));
                for (offset, line) in lines[s_idx..e_idx].iter().enumerate() {
                    if line_numbers {
                        out.push_str(&format!("{}|{}\n", s_idx + offset + 1, line));
                    } else {
                        out.push_str(line);
                        out.push('\n');
                    }
                }
            }
            Ok((
                out,
                json!({ "history_id": id, "start_line": if s_idx < e_idx { s_idx + 1 } else { 0 }, "end_line": e_idx, "total_lines": total_lines }),
            ))
        }
        "full" | "f" => {
            let mut line_numbers = false;
            let mut raw = opts.raw_output;
            let mut id = String::new();
            for a in rest {
                match a.as_str() {
                    "-n" | "--line-number" | "--line-numbers" => line_numbers = true,
                    "--raw" | "--plain" => raw = true,
                    s if id.is_empty() => id = s.to_string(),
                    _ => {}
                }
            }
            if id.is_empty() {
                return Err(ApiError::usage("usage: lsh history full [-n] [--raw] <history_id>"));
            }
            let content = load_history(&dir, &id)?;
            let norm = content.replace("\r\n", "\n").replace('\r', "\n");
            let mut lines: Vec<&str> = norm.split('\n').collect();
            if lines.last() == Some(&"") {
                lines.pop();
            }
            let total_lines = lines.len();
            let out = if raw {
                content.clone()
            } else if total_lines == 0 {
                String::new()
            } else {
                let mut buf = format!("@@ lines 1-{} / {} @@\n", total_lines, total_lines);
                for (idx, line) in lines.iter().enumerate() {
                    if line_numbers {
                        buf.push_str(&format!("{}|{}\n", idx + 1, line));
                    } else {
                        buf.push_str(line);
                        buf.push('\n');
                    }
                }
                buf
            };
            Ok((
                out,
                json!({ "history_id": id, "bytes": content.len(), "lines": total_lines, "content": content }),
            ))
        }
        _ => {
            // Treat first arg as a direct history_id -> tail 80 lines
            let id = &args[0];
            let content = load_history(&dir, id)?;
            let v = ViewOptions {
                mode: "tail".to_string(),
                lines: 80,
                ..Default::default()
            };
            let (out, meta) = apply_view(&content, &v)?;
            Ok((out, json!({ "history_id": id, "view": meta })))
        }
    }
}

fn parse_lines_and_id(args: &[String], default_lines: usize) -> Result<(usize, String, bool), ApiError> {
    let mut n = default_lines;
    let mut id = String::new();
    let mut line_numbers = false;
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--line-numbers" || args[i] == "--line-number" {
            line_numbers = true;
            i += 1;
        } else if (args[i] == "-n" || args[i] == "--lines") && i + 1 < args.len() {
            n = args[i + 1].parse().unwrap_or(default_lines);
            i += 2;
        } else if let Some(rest) = args[i].strip_prefix("-n") {
            if let Ok(v) = rest.parse::<usize>() {
                n = v;
            }
            i += 1;
        } else {
            id = args[i].clone();
            i += 1;
        }
    }
    if id.is_empty() {
        return Err(ApiError::usage("history subcommand requires <history_id>"));
    }
    Ok((n, id, line_numbers))
}

fn render_history_list(dir: &Path, limit: usize) -> Result<(String, Value), ApiError> {
    let items = list_history(dir, limit)?;
    let mut out = String::new();
    if items.is_empty() {
        out.push_str("(no history entries)\n");
    } else {
        for it in &items {
            out.push_str(&format!(
                "{}  {:>6}L  {:>8}B  {}  {}\n",
                it.id, it.lines, it.bytes, it.created_at, it.command
            ));
        }
    }
    Ok((out, json!({ "entries": items })))
}
