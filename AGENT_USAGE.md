# hush Agent Setup (Choose Option A or Option B)

## Option A: MCP Mode (Recommended)
1. Register stdio MCP server (`--root` optional; defaults to cwd):
```json
{"mcpServers": {"hush": {"command": "hush", "args": ["mcp", "--root", "<workspace-dir>"]}}}
```
CLI one-liners: `claude mcp add hush -- hush mcp` | `codex mcp add hush -- hush mcp`
Output budget flags (optional): `--max-chars 9216 --max-total-chars 9216` for 10 KB-capped clients (e.g. Antigravity), or `--max-chars 20480 --max-total-chars 51200` for larger-context clients (e.g. OpenCode, Claude Code, Codex, Cursor).

2. Add these rules to your Agent:
- Use `hush` MCP `exec(argv=[...])` (zero-escape array) for workspace exploration, file management, and external commands; builtin flags differ from GNU/Linux, so you MUST run `exec(argv=["<cmd>", "--help"])` before first use of each builtin (`exec(argv=["help"])` lists all builtins). Issue parallel calls for independent multi-file reads.
- Use `hush` MCP `edit` for targeted edits and `write` for creating, overwriting, or appending files.
- Output is filtered and bounded; follow the footer `history` hint or pass `full: true` when needed, and log tool friction via `exec(argv=["feedback", "<note>"])`.

## Option B: CLI-Only Mode
- Prefer `hush` for local exploration (`ctx`, `map`, `grep`, `find`, `cat`), denoised execution, and atomic file edits (`edit`, `write`).
- Output is automatically filtered and bounded; follow the printed `history_id` hint to inspect archived logs, or pass `--full` to bypass filtering.
- Builtin flags differ from GNU/Linux: you MUST run `hush <cmd> --help` (or `hush help <cmd>`) before first use of each builtin, and `hush --help` to list all commands.
- Hit friction or bugs? Log them via `hush feedback "<note>"`.
