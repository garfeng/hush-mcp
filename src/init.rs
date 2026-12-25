use crate::error::ApiError;
use crate::types::{home_dir, ExecContext};
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;

/// Evergreen, version-invariant rule card embedded directly from `AGENT_USAGE.md` (strictly <= 25 lines).
pub const AGENT_RULE_CARD: &str = include_str!("../AGENT_USAGE.md");

const RULE_HEADER: &str = "# lsh Agent Shell Rules";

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

/// Replace an existing `# lsh Agent Shell Rules` section in-place (up to the next `# ` heading or EOF),
/// or append/create with optional frontmatter.
fn merge_rule_card(existing: &str, frontmatter: &str) -> String {
    let card = AGENT_RULE_CARD.trim_end();
    if existing.trim().is_empty() {
        return format!("{}{}\n", frontmatter, card);
    }

    let norm = existing.replace("\r\n", "\n");
    let lines: Vec<&str> = norm.lines().collect();
    if let Some(start_idx) = lines.iter().position(|l| l.trim() == RULE_HEADER) {
        let mut end_idx = lines.len();
        for (i, line) in lines.iter().enumerate().skip(start_idx + 1) {
            if line.starts_with("# ") {
                end_idx = i;
                break;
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
        out.push_str(card);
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

    // No existing lsh section: append cleanly.
    let mut out = String::new();
    if !frontmatter.is_empty() && !norm.trim_start().starts_with("---") {
        out.push_str(frontmatter);
    }
    out.push_str(norm.trim_end());
    out.push_str("\n\n");
    out.push_str(card);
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

    let existing = fs::read_to_string(&dest).unwrap_or_default();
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
