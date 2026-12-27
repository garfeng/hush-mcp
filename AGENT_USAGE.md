# hush Agent Setup (Choose Option A or Option B)

## Option A: MCP Mode (Recommended)
1. Register stdio MCP server (`--root` optional; defaults to cwd):
```json
{"mcpServers": {"hush": {"command": "hush", "args": ["mcp", "--root", "<workspace-dir>"]}}}
```
CLI one-liners: `claude mcp add hush -- hush mcp` | `codex mcp add hush -- hush mcp`

2. Add these rules to your Agent:
- Prefer `hush` MCP tools for workspace exploration, shell commands, and file edits.
- Use `hush_grep` for content search (`paths`, `symbol_kind`), parallel `hush_explore` calls for multi-file `cat`/large reads (independent budgets), `hush_batch` for 2+ small read/check steps, and `hush_edit` for single-file edits.
- Output is automatically filtered and bounded; inspect archived logs via `hush_meta(action="history", history_id="...")`, or pass `full: true` to bypass filtering.
- Record tool friction or bugs via `hush_meta(action="feedback", message="<note>")`.

## Option B: CLI-Only Mode
- Prefer `hush` for fast local workspace exploration (`ctx`, `grep`, `find`, `cat`), batched multi-step calls (`batch`), denoised shell execution, and atomic diff patching (`patch`).
- Output is automatically filtered and bounded; follow the printed `history_id` hint to inspect archived logs, or pass `--full` to bypass filtering.
- Run `hush --help` to list all commands, and `hush help <cmd>` (or `hush <cmd> --help`) for exact flags, defaults, and examples of any command.
- Hit friction or bugs? Log them via `hush feedback "<note>"`.
