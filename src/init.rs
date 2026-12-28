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

fn install_example_template(dir: &std::path::Path, content: &str, dry_run: bool, readonly: bool) -> (String, String, &'static str) {
    let example_path = dir.join("example.js");
    let dir_str = dir.display().to_string();
    let path_str = example_path.display().to_string();
    let status = if dry_run || readonly {
        if example_path.exists() { "exists" } else { "dry-run" }
    } else {
        let _ = fs::create_dir_all(dir);
        if example_path.exists() {
            "exists"
        } else if write_bytes_atomic(&example_path, content.as_bytes(), false).is_ok() {
            "installed"
        } else {
            "skipped"
        }
    };
    (dir_str, path_str, status)
}

pub fn run_init(ctx: &ExecContext, dry_run: bool) -> Result<(String, Value), ApiError> {
    let card_lines = AGENT_RULE_CARD.lines().count();

    let (mut filters_dir_str, mut example_filter_str, mut filter_status) = (String::new(), String::new(), "skipped");
    let (mut symbols_dir_str, mut example_symbol_str, mut symbol_status) = (String::new(), String::new(), "skipped");
    let (mut user_config_str, mut user_config_status) = (String::new(), "skipped");

    if ctx.sandbox_root.is_none() {
        (user_config_str, user_config_status) =
            crate::sandbox::ensure_default_user_config(dry_run, ctx.opts.readonly);
        if let Some(home) = home_dir() {
            let hush_home = home.join(".hush");
            (filters_dir_str, example_filter_str, filter_status) = install_example_template(
                &hush_home.join("filters"),
                crate::jsfilter::EXAMPLE_JS_FILTER,
                dry_run,
                ctx.opts.readonly,
            );
            (symbols_dir_str, example_symbol_str, symbol_status) = install_example_template(
                &hush_home.join("symbols"),
                crate::symbols::EXAMPLE_SYMBOL_PLUGIN,
                dry_run,
                ctx.opts.readonly,
            );
        }
    }

    let mut out = AGENT_RULE_CARD.trim_end().to_string();
    out.push('\n');
    if !user_config_str.is_empty() {
        out.push_str(&format!("\nUser Config ({}): {}\n", user_config_status, user_config_str));
    }
    if !example_filter_str.is_empty() {
        out.push_str(&format!("Custom Filter Template ({}): {}\n", filter_status, example_filter_str));
    }
    if !example_symbol_str.is_empty() {
        out.push_str(&format!("Custom Symbol Template ({}): {}\n", symbol_status, example_symbol_str));
    }

    Ok((
        out,
        json!({
            "dry_run": dry_run,
            "rule_card": AGENT_RULE_CARD,
            "rule_card_lines": card_lines,
            "user_config": user_config_str,
            "user_config_status": user_config_status,
            "filters_dir": filters_dir_str,
            "example_filter": example_filter_str,
            "example_filter_status": filter_status,
            "symbols_dir": symbols_dir_str,
            "example_symbol": example_symbol_str,
            "example_symbol_status": symbol_status,
        }),
    ))
}
