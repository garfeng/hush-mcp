use crate::error::ApiError;
use crate::fs_ops::write_bytes_atomic;
use crate::types::{home_dir, ExecContext};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};

/// Evergreen, version-invariant rule card embedded directly from `AGENT_USAGE.md` (strictly <= 25 lines).
pub const AGENT_RULE_CARD: &str = include_str!("../AGENT_USAGE.md");

const RULE_HEADER: &str = "# lsh Agent Shell Rules";
const LSH_START: &str = "<!-- LSH_START -->";
const LSH_END: &str = "<!-- LSH_END -->";

const HOME_TARGETS: &[(&str, &str)] = &[
    ("claude", ".claude/CLAUDE.md"),
    ("gemini", ".gemini/GEMINI.md"),
    ("antigravity", ".gemini/config/rules/lsh.md"),
    ("opencode", ".config/opencode/AGENTS.md"),
];

fn target_frontmatter(target: &str) -> &'static str {
    match target {
        "cursor" => "---\ndescription: lsh Agent Shell Rules\nalwaysApply: true\n---\n\n",
        "antigravity" => "---\ntrigger: always_on\n---\n\n",
        _ => "",
    }
}

fn resolve_init_dest(ctx: &ExecContext, target: &str) -> Result<PathBuf, ApiError> {
    let external = if let Some((_, rel)) = HOME_TARGETS.iter().find(|(k, _)| *k == target) {
        Some(home_dir().ok_or_else(|| ApiError::internal("cannot determine home directory"))?.join(rel))
    } else if target == "dsh" {
        let base = std::env::var("DSH_HOME").ok().filter(|v| !v.trim().is_empty()).map(PathBuf::from)
            .or_else(|| home_dir().map(|h| h.join(".dsh")))
            .ok_or_else(|| ApiError::internal("cannot determine home directory"))?;
        Some(base.join("AGENTS.md"))
    } else {
        None
    };
    if let Some(dest) = external {
        if let Some(sb) = &ctx.sandbox_root {
            if !crate::sandbox::is_path_within_root(sb, &dest) {
                return Err(ApiError::new("SANDBOX_VIOLATION", format!("init target '{}' resolves outside sandbox root: {}", target, dest.display())));
            }
        }
        return Ok(dest);
    }
    match target {
        "cursor" => ctx.resolve_path(".cursor/rules/lsh.mdc"),
        "codex" => ctx.resolve_path("AGENTS.md"),
        _ => Err(ApiError::usage(format!(
            "unsupported --target '{}' (expected antigravity|claude|cursor|codex|dsh|gemini|opencode|print)",
            target
        ))),
    }
}

fn read_existing_text(dest: &Path) -> Result<String, ApiError> {
    if !dest.exists() { return Ok(String::new()); }
    let bytes = fs::read(dest)?;
    if bytes.is_empty() { return Ok(String::new()); }
    if bytes.len() >= 2 && matches!((bytes[0], bytes[1]), (0xFF, 0xFE) | (0xFE, 0xFF)) {
        let le = bytes[0] == 0xFF;
        let payload = &bytes[2..];
        if payload.len() % 2 != 0 {
            return Err(ApiError::internal(format!("refusing to overwrite '{}': truncated UTF-16 byte length", dest.display())));
        }
        let u16s: Vec<u16> = payload.chunks_exact(2)
            .map(|c| if le { u16::from_le_bytes([c[0], c[1]]) } else { u16::from_be_bytes([c[0], c[1]]) })
            .collect();
        return String::from_utf16(&u16s).map_err(|e| {
            ApiError::internal(format!("refusing to overwrite '{}': invalid UTF-16{} ({})", dest.display(), if le { "LE" } else { "BE" }, e))
        });
    }
    let text = String::from_utf8(bytes).map_err(|_| {
        ApiError::internal(format!("refusing to overwrite '{}': existing file is not valid UTF-8", dest.display()))
    })?;
    Ok(text.strip_prefix('\u{feff}').unwrap_or(&text).to_string())
}

fn assemble_card(prefix: &str, suffix: &str, block: &str, frontmatter: &str) -> String {
    let mut out = String::new();
    if !prefix.trim().is_empty() {
        out.push_str(prefix.trim_end());
        out.push_str("\n\n");
    } else if !frontmatter.is_empty() {
        out.push_str(frontmatter);
    }
    out.push_str(block);
    out.push('\n');
    let s = suffix.trim_start_matches('\n');
    if !s.trim().is_empty() {
        out.push('\n');
        out.push_str(s);
        if !out.ends_with('\n') { out.push('\n'); }
    }
    out
}

/// Find `<!-- LSH_START -->`..`<!-- LSH_END -->` outside fenced code blocks.
fn find_marker_span(norm: &str) -> Option<(usize, usize)> {
    let (mut in_fence, mut start_off, mut off) = (false, None, 0usize);
    for line in norm.split_inclusive('\n') {
        let t = line.trim();
        if t.starts_with("```") || t.starts_with("~~~") {
            in_fence = !in_fence;
        } else if !in_fence {
            if start_off.is_none() && t == LSH_START {
                start_off = Some(off);
            } else if let Some(s) = start_off {
                if t == LSH_END {
                    return Some((s, off + line.trim_end_matches('\n').len()));
                }
            }
        }
        off += line.len();
    }
    None
}

pub fn merge_rule_card(existing: &str, frontmatter: &str) -> String {
    let block = format!("{}\n{}\n{}", LSH_START, AGENT_RULE_CARD.trim_end(), LSH_END);
    if existing.trim().is_empty() {
        return format!("{}{}\n", frontmatter, block);
    }
    let norm = existing.replace("\r\n", "\n");
    if let Some((s, e)) = find_marker_span(&norm) {
        return assemble_card(&norm[..s], &norm[e..], &block, frontmatter);
    }
    let lines: Vec<&str> = norm.lines().collect();
    if let Some(start_idx) = lines.iter().position(|l| l.trim() == RULE_HEADER) {
        let mut end_idx = lines.len();
        for (i, line) in lines.iter().enumerate().skip(start_idx + 1) {
            let t = line.trim();
            if t.starts_with('#') || t.starts_with("<!--") || (!t.is_empty() && !t.starts_with("- ") && !t.starts_with("* ")) {
                end_idx = i;
                break;
            }
            if t.is_empty() && lines[i + 1..].iter().find(|l| !l.trim().is_empty()).is_some_and(|nl| !nl.trim_start().starts_with("- ")) {
                end_idx = i;
                break;
            }
        }
        return assemble_card(&lines[..start_idx].join("\n"), &lines[end_idx..].join("\n"), &block, frontmatter);
    }
    let mut out = String::new();
    if !frontmatter.is_empty() && !norm.trim_start().starts_with("---") {
        out.push_str(frontmatter);
    }
    out.push_str(norm.trim_end());
    out.push_str("\n\n");
    out.push_str(&block);
    out.push('\n');
    out
}

pub fn run_init(ctx: &ExecContext, target: &str, dry_run: bool) -> Result<(String, Value), ApiError> {
    let t = target.trim().to_ascii_lowercase();
    let card_lines = AGENT_RULE_CARD.lines().count();
    if t.is_empty() || t == "print" {
        return Ok((AGENT_RULE_CARD.to_string(), json!({ "target": "print", "dry_run": dry_run, "lines": card_lines, "content": AGENT_RULE_CARD })));
    }
    let dest = resolve_init_dest(ctx, &t)?;
    let existing = read_existing_text(&dest)?;
    let updated = merge_rule_card(&existing, target_frontmatter(&t));
    if dry_run {
        let msg = format!("[dry-run] would write {} ({} lines)\n{}", dest.display(), card_lines, updated);
        return Ok((msg, json!({ "target": t, "path": dest.display().to_string(), "dry_run": true, "lines": card_lines })));
    }
    ctx.check_readonly("init")?;
    write_bytes_atomic(&dest, updated.as_bytes(), false)?;

    let mut filters_dir_str = String::new();
    let mut example_filter_str = String::new();
    if ctx.sandbox_root.is_none() {
        if let Some(home) = home_dir() {
            let fdir = home.join(".lsh").join("filters");
            let _ = fs::create_dir_all(&fdir);
            let example_path = fdir.join("example.js");
            if !example_path.exists() {
                let _ = write_bytes_atomic(&example_path, crate::jsfilter::EXAMPLE_JS_FILTER.as_bytes(), false);
            }
            filters_dir_str = fdir.display().to_string();
            example_filter_str = example_path.display().to_string();
        }
    }
    Ok((
        format!("initialized {} ({} lines)\n", dest.display(), card_lines),
        json!({ "target": t, "path": dest.display().to_string(), "dry_run": false, "lines": card_lines, "filters_dir": filters_dir_str, "example_filter": example_filter_str }),
    ))
}
