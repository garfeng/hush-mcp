use crate::error::ApiError;
use crate::types::{home_dir, ExecContext};
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;

/// Evergreen, version-invariant rule card embedded directly from `AGENT_USAGE.md` (strictly <= 25 lines).
pub const AGENT_RULE_CARD: &str = include_str!("../AGENT_USAGE.md");

const RULE_HEADER: &str = "# lsh Agent Shell Rules";
const LSH_START_MARKER: &str = "<!-- LSH_START -->";
const LSH_END_MARKER: &str = "<!-- LSH_END -->";

const CURSOR_FRONTMATTER: &str = "\
---
description: lsh Agent Shell Rules
alwaysApply: true
---

";

const ANTIGRAVITY_FRONTMATTER: &str = "\
---
trigger: always_on
---

";

fn target_frontmatter(target: &str) -> &'static str {
    match target {
        "cursor" => CURSOR_FRONTMATTER,
        "antigravity" => ANTIGRAVITY_FRONTMATTER,
        _ => "",
    }
}

fn resolve_init_dest(ctx: &ExecContext, target: &str) -> Result<PathBuf, ApiError> {
    let external_dest = match target {
        "claude" => Some(
            home_dir()
                .ok_or_else(|| ApiError::internal("cannot determine home directory"))?
                .join(".claude/CLAUDE.md"),
        ),
        "gemini" => Some(
            home_dir()
                .ok_or_else(|| ApiError::internal("cannot determine home directory"))?
                .join(".gemini/GEMINI.md"),
        ),
        "antigravity" => Some(
            home_dir()
                .ok_or_else(|| ApiError::internal("cannot determine home directory"))?
                .join(".gemini/config/rules/lsh.md"),
        ),
        "opencode" => Some(
            home_dir()
                .ok_or_else(|| ApiError::internal("cannot determine home directory"))?
                .join(".config/opencode/AGENTS.md"),
        ),
        "dsh" => {
            let base = std::env::var("DSH_HOME")
                .ok()
                .filter(|v| !v.trim().is_empty())
                .map(PathBuf::from)
                .or_else(|| home_dir().map(|h| h.join(".dsh")))
                .ok_or_else(|| ApiError::internal("cannot determine home directory"))?;
            Some(base.join("AGENTS.md"))
        }
        _ => None,
    };
    if let Some(dest) = external_dest {
        if let Some(sb) = &ctx.sandbox_root {
            if !crate::sandbox::is_path_within_root(sb, &dest) {
                return Err(ApiError::new(
                    "SANDBOX_VIOLATION",
                    format!(
                        "init target '{}' resolves outside sandbox root: {}",
                        target,
                        dest.display()
                    ),
                ));
            }
        }
        return Ok(dest);
    }

    let workspace_rel = match target {
        "cursor" => ".cursor/rules/lsh.mdc",
        "codex" => "AGENTS.md",
        _ => {
            return Err(ApiError::usage(format!(
                "unsupported --target '{}' (expected antigravity|claude|cursor|codex|dsh|gemini|opencode|print)",
                target
            )));
        }
    };
    ctx.resolve_path(workspace_rel)
}

/// Read an existing target file safely without silently wiping non-UTF-8 files.
/// Supports UTF-8 (with optional BOM) and UTF-16LE/BE with BOM; refuses to overwrite unreadable/GBK/binary files.
fn read_existing_text(dest: &std::path::Path) -> Result<String, ApiError> {
    if !dest.exists() {
        return Ok(String::new());
    }
    let bytes = fs::read(dest)?;
    if bytes.is_empty() {
        return Ok(String::new());
    }
    // UTF-16LE BOM
    if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xFE {
        let u16s: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16(&u16s).map_err(|e| {
            ApiError::internal(format!(
                "refusing to overwrite '{}': invalid UTF-16LE ({})",
                dest.display(),
                e
            ))
        });
    }
    // UTF-16BE BOM
    if bytes.len() >= 2 && bytes[0] == 0xFE && bytes[1] == 0xFF {
        let u16s: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16(&u16s).map_err(|e| {
            ApiError::internal(format!(
                "refusing to overwrite '{}': invalid UTF-16BE ({})",
                dest.display(),
                e
            ))
        });
    }
    // UTF-8 (strip optional UTF-8 BOM)
    let text = String::from_utf8(bytes).map_err(|_| {
        ApiError::internal(format!(
            "refusing to overwrite '{}': existing file is not valid UTF-8 (convert to UTF-8 or back it up first)",
            dest.display()
        ))
    })?;
    Ok(text.strip_prefix('\u{feff}').unwrap_or(&text).to_string())
}

fn wrapped_rule_block() -> String {
    format!(
        "{}\n{}\n{}",
        LSH_START_MARKER,
        AGENT_RULE_CARD.trim_end(),
        LSH_END_MARKER
    )
}

/// Replace an existing `<!-- LSH_START -->...<!-- LSH_END -->` block (or legacy `# lsh Agent Shell Rules`
/// bullet block) in-place without ever swallowing subsequent `##` headings or user prose.
fn merge_rule_card(existing: &str, frontmatter: &str) -> String {
    let block = wrapped_rule_block();
    if existing.trim().is_empty() {
        return format!("{}{}\n", frontmatter, block);
    }

    let norm = existing.replace("\r\n", "\n");

    // 1. Preferred: exact HTML comment markers `<!-- LSH_START -->` .. `<!-- LSH_END -->`
    if let Some(s_pos) = norm.find(LSH_START_MARKER) {
        if let Some(e_rel) = norm[s_pos..].find(LSH_END_MARKER) {
            let e_end = s_pos + e_rel + LSH_END_MARKER.len();
            let prefix = norm[..s_pos].trim_end();
            let suffix = norm[e_end..].trim_start_matches('\n');
            let mut out = String::new();
            if !prefix.is_empty() {
                out.push_str(prefix);
                out.push_str("\n\n");
            } else if !frontmatter.is_empty() {
                out.push_str(frontmatter);
            }
            out.push_str(&block);
            out.push('\n');
            if !suffix.trim().is_empty() {
                out.push('\n');
                out.push_str(suffix);
                if !out.ends_with('\n') {
                    out.push('\n');
                }
            }
            return out;
        }
    }

    // 2. Legacy unmarked `# lsh Agent Shell Rules` section: stop at any heading (`#`, `##`, ...),
    //    HTML comment (`<!--`), or blank line followed by non-bullet content.
    let lines: Vec<&str> = norm.lines().collect();
    if let Some(start_idx) = lines.iter().position(|l| l.trim() == RULE_HEADER) {
        let mut end_idx = lines.len();
        for (i, line) in lines.iter().enumerate().skip(start_idx + 1) {
            let t = line.trim();
            if t.starts_with('#') || t.starts_with("<!--") {
                end_idx = i;
                break;
            }
            if t.is_empty() {
                // If the next non-empty line is not a bullet item of the lsh card, end here.
                let next_non_empty = lines[i + 1..].iter().find(|l| !l.trim().is_empty());
                match next_non_empty {
                    Some(nl) if !nl.trim_start().starts_with("- ") => {
                        end_idx = i;
                        break;
                    }
                    _ => {}
                }
            }
        }
        let mut out = String::new();
        let prefix = lines[..start_idx].join("\n");
        let suffix = lines[end_idx..].join("\n");
        if !prefix.trim().is_empty() {
            out.push_str(prefix.trim_end());
            out.push_str("\n\n");
        } else if !frontmatter.is_empty() {
            out.push_str(frontmatter);
        }
        out.push_str(&block);
        out.push('\n');
        if !suffix.trim().is_empty() {
            out.push('\n');
            out.push_str(suffix.trim_start_matches('\n'));
            if !out.ends_with('\n') {
                out.push('\n');
            }
        }
        return out;
    }

    // 3. No existing lsh section: append cleanly.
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

pub fn run_init(
    ctx: &ExecContext,
    target: &str,
    dry_run: bool,
) -> Result<(String, Value), ApiError> {
    let t = target.trim().to_ascii_lowercase();
    if t.is_empty() || t == "print" {
        return Ok((
            AGENT_RULE_CARD.to_string(),
            json!({
                "target": "print",
                "dry_run": dry_run,
                "lines": AGENT_RULE_CARD.lines().count(),
                "content": AGENT_RULE_CARD,
            }),
        ));
    }

    let dest = resolve_init_dest(ctx, &t)?;
    let frontmatter = target_frontmatter(&t);
    let rendered = format!("{}{}", frontmatter, AGENT_RULE_CARD);

    if dry_run {
        let msg = format!(
            "[dry-run] would write {} ({} lines)\n{}",
            dest.display(),
            AGENT_RULE_CARD.lines().count(),
            rendered
        );
        return Ok((
            msg,
            json!({
                "target": t,
                "path": dest.display().to_string(),
                "dry_run": true,
                "lines": AGENT_RULE_CARD.lines().count(),
            }),
        ));
    }

    ctx.check_readonly("init")?;
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }

    let existing = read_existing_text(&dest)?;
    let updated = merge_rule_card(&existing, frontmatter);
    fs::write(&dest, updated.as_bytes())?;

    // Ensure ~/.lsh/filters/ exists (empty) for user custom filters without copying embedded defaults.
    let mut filters_dir_str = String::new();
    if let Some(home) = home_dir() {
        let fdir = home.join(".lsh").join("filters");
        let _ = fs::create_dir_all(&fdir);
        filters_dir_str = fdir.display().to_string();
    }

    let msg = format!(
        "initialized {} ({} lines)\n",
        dest.display(),
        AGENT_RULE_CARD.lines().count()
    );
    Ok((
        msg,
        json!({
            "target": t,
            "path": dest.display().to_string(),
            "dry_run": false,
            "lines": AGENT_RULE_CARD.lines().count(),
            "filters_dir": filters_dir_str,
        }),
    ))
}
