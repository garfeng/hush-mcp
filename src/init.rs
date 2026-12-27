use crate::error::ApiError;
use crate::fs_ops::write_bytes_atomic;
use crate::types::{home_dir, ExecContext};
use serde_json::{json, Value};
use std::fs;

/// Single source of truth for Agent setup (MCP + CLI), embedded directly from `AGENT_USAGE.md`.
pub const AGENT_RULE_CARD: &str = include_str!("../AGENT_USAGE.md");

/// Extract the pure-MCP rule bullets from `AGENT_USAGE.md` (Option A) so MCP `initialize.instructions`
/// stays 100% in sync with `AGENT_USAGE.md` without duplicating prompt text.
pub fn mcp_rules_from_agent_usage() -> String {
    let mut in_mcp = false;
    let mut lines = Vec::new();
    for line in AGENT_RULE_CARD.lines() {
        let t = line.trim();
        if t.starts_with("## Option A:") {
            in_mcp = true;
            continue;
        }
        if in_mcp && t.starts_with("## ") {
            break;
        }
        if in_mcp && t.starts_with("- ") {
            lines.push(t);
        }
    }
    lines.join("\n")
}

pub fn run_init(ctx: &ExecContext, dry_run: bool) -> Result<(String, Value), ApiError> {
    let card_lines = AGENT_RULE_CARD.lines().count();

    let mut filters_dir_str = String::new();
    let mut example_filter_str = String::new();
    let mut filter_status = "skipped";

    if ctx.sandbox_root.is_none() {
        if let Some(home) = home_dir() {
            let fdir = home.join(".hush").join("filters");
            let example_path = fdir.join("example.js");
            filters_dir_str = fdir.display().to_string();
            example_filter_str = example_path.display().to_string();
            if dry_run || ctx.opts.readonly {
                filter_status = if example_path.exists() { "exists" } else { "dry-run" };
            } else {
                let _ = fs::create_dir_all(&fdir);
                if example_path.exists() {
                    filter_status = "exists";
                } else if write_bytes_atomic(&example_path, crate::jsfilter::EXAMPLE_JS_FILTER.as_bytes(), false).is_ok() {
                    filter_status = "installed";
                }
            }
        }
    }

    let mut out = AGENT_RULE_CARD.trim_end().to_string();
    out.push('\n');
    if !example_filter_str.is_empty() {
        out.push_str(&format!("\nCustom Filter Template ({}): {}\n", filter_status, example_filter_str));
    }

    Ok((
        out,
        json!({
            "dry_run": dry_run,
            "rule_card": AGENT_RULE_CARD,
            "rule_card_lines": card_lines,
            "filters_dir": filters_dir_str,
            "example_filter": example_filter_str,
            "example_filter_status": filter_status,
        }),
    ))
}
