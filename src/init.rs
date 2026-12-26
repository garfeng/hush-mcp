use crate::error::ApiError;
use crate::fs_ops::write_bytes_atomic;
use crate::types::{home_dir, ExecContext};
use serde_json::{json, Value};
use std::fs;

/// Evergreen, version-invariant rule card embedded directly from `AGENT_USAGE.md` (strictly <= 25 lines).
pub const AGENT_RULE_CARD: &str = include_str!("../AGENT_USAGE.md");

const MCP_CLAUDE_CMD: &str = "claude mcp add lsh -- lsh mcp";
const MCP_CODEX_CMD: &str = "codex mcp add lsh -- lsh mcp";

pub fn run_init(ctx: &ExecContext, dry_run: bool) -> Result<(String, Value), ApiError> {
    let card_lines = AGENT_RULE_CARD.lines().count();

    let mut filters_dir_str = String::new();
    let mut example_filter_str = String::new();
    let mut filter_status = "skipped";

    if ctx.sandbox_root.is_none() {
        if let Some(home) = home_dir() {
            let fdir = home.join(".lsh").join("filters");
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

    let mut out = String::new();
    out.push_str("=== lsh Agent Setup (copy & paste to your AI Agent) ===\n");
    out.push_str("Note: `lsh init` never modifies your Agent's config or prompt files.\n");
    out.push_str("Paste the sections below to your Agent and ask it to add them.\n\n");

    out.push_str("## 1. System Prompt / Agent Rules\n");
    out.push_str(AGENT_RULE_CARD.trim_end());
    out.push_str("\n\n");

    out.push_str("## 2. MCP Server Setup (stdio MCP)\n");
    out.push_str("Generic mcpServers JSON (Antigravity / Cursor / Claude Desktop / Cline / Windsurf):\n");
    out.push_str("```json\n");
    out.push_str("{\n");
    out.push_str("  \"mcpServers\": {\n");
    out.push_str("    \"lsh\": {\n");
    out.push_str("      \"command\": \"lsh\",\n");
    out.push_str("      \"args\": [\"mcp\", \"--root\", \"<your-workspace-dir>\"]\n");
    out.push_str("    }\n");
    out.push_str("  }\n");
    out.push_str("}\n");
    out.push_str("```\n");
    out.push_str("Tip: `--root` is optional (defaults to cwd); if set to a parent folder (e.g. `C:/work`), pass `cwd` on tool calls.\n\n");
    out.push_str("CLI one-liners:\n");
    out.push_str(&format!("  Claude Code:  {}\n", MCP_CLAUDE_CMD));
    out.push_str(&format!("  Codex CLI:    {}\n", MCP_CODEX_CMD));

    if !example_filter_str.is_empty() {
        out.push_str(&format!("\n## 3. Custom Filter Template ({})\n  {}\n", filter_status, example_filter_str));
    }

    Ok((
        out,
        json!({
            "dry_run": dry_run,
            "rule_card": AGENT_RULE_CARD,
            "rule_card_lines": card_lines,
            "mcp_stdio": {
                "command": "lsh",
                "args": ["mcp", "--root", "<your-workspace-dir>"],
                "claude_cli": MCP_CLAUDE_CMD,
                "codex_cli": MCP_CODEX_CMD,
            },
            "filters_dir": filters_dir_str,
            "example_filter": example_filter_str,
            "example_filter_status": filter_status,
        }),
    ))
}
