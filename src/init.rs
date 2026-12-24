use crate::error::ApiError;
use crate::jsfilter::sync_bundled_filters_to_user;
use crate::types::ExecContext;
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;

/// Rule card kept strictly <= 25 lines.
pub const AGENT_RULE_CARD: &str = "\
# lsh Agent Shell Rules
- Use `lsh ctx` to inspect workspace tree, project type, and key files first.
- Use `lsh map` for code symbols, `lsh find --fuzzy` for files, `lsh grep` for search.
- Use `lsh cat file:start-end` to read targeted line slices instead of whole files.
- Use `lsh batch` with `@ctx`/`@grep`/`@cat`/`@build`/`@test`/`@run` to combine steps.
- All built-in, shell, and batch step outputs pass through one priority-ordered JS filter chain.
- Override or add filters in `.lsh/filters/*.js` or `~/.lsh/filters/*.js` (fallback: `builtin.js`, `default.js`).
- When output is filtered/truncated, inspect raw logs via `lsh history tail|grep|cat|full <id>`.
- Pass `--full` or `--raw` to bypass JS filters and 16K truncation (or `--tail N` / `--grep PAT` for views).
- Apply multi-file edits atomically with `lsh patch` (supports `--dry-run`, `-R`, `--3way`).
- Hit lsh friction? Log: `lsh feedback \"<note>\"`.
- Run `lsh agent-guide` for the complete reference.
";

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

    let rel_dest = match t.as_str() {
        "claude" => "CLAUDE.md",
        "cursor" => ".cursor/rules/lsh.mdc",
        "codex" => "AGENTS.md",
        "gemini" => "GEMINI.md",
        "antigravity" => ".agent/rules/lsh.md",
        _ => {
            return Err(ApiError::usage(format!(
                "unsupported --target '{}' (expected antigravity|claude|cursor|codex|gemini|print)",
                target
            )));
        }
    };

    let dest: PathBuf = ctx.resolve_path(rel_dest)?;
    if dry_run {
        let copied = sync_bundled_filters_to_user(true).unwrap_or_default();
        let filter_note = if copied.is_empty() {
            String::new()
        } else {
            format!(
                "[dry-run] would copy {} filter(s) to ~/.lsh/filters/ (without overwriting): {}\n",
                copied.len(),
                copied.join(", ")
            )
        };
        let msg = format!(
            "[dry-run] would write {} ({} lines)\n{}{}",
            dest.display(),
            AGENT_RULE_CARD.lines().count(),
            filter_note,
            AGENT_RULE_CARD
        );
        return Ok((
            msg,
            json!({
                "target": t,
                "path": dest.display().to_string(),
                "dry_run": true,
                "lines": AGENT_RULE_CARD.lines().count(),
                "filters_copied": copied,
            }),
        ));
    }

    ctx.check_readonly("init")?;
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }

    let existing = fs::read_to_string(&dest).unwrap_or_default();
    let updated = if existing.contains("# lsh Agent Shell Rules") {
        existing
    } else if existing.is_empty() {
        AGENT_RULE_CARD.to_string()
    } else {
        format!("{}\n\n{}", existing.trim_end(), AGENT_RULE_CARD)
    };
    fs::write(&dest, updated.as_bytes())?;

    let copied = sync_bundled_filters_to_user(false)?;
    let filter_note = if copied.is_empty() {
        String::new()
    } else {
        format!(
            "copied {} default filter(s) to ~/.lsh/filters/: {}\n",
            copied.len(),
            copied.join(", ")
        )
    };
    let msg = format!(
        "initialized {} ({} lines)\n{}",
        dest.display(),
        AGENT_RULE_CARD.lines().count(),
        filter_note
    );
    Ok((
        msg,
        json!({
            "target": t,
            "path": dest.display().to_string(),
            "dry_run": false,
            "lines": AGENT_RULE_CARD.lines().count(),
            "filters_copied": copied,
        }),
    ))
}
