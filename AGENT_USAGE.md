# hush Agent Setup (Choose Option A or Option B)

## Option A: MCP Mode (Recommended)
1. Register stdio MCP server (`--root` optional; defaults to cwd):
```json
{"mcpServers": {"hush": {"command": "hush", "args": ["mcp", "--root", "<workspace-dir>"]}}}
```
CLI one-liners: `claude mcp add hush -- hush mcp` | `codex mcp add hush -- hush mcp`

2. Add these rules to your Agent:
- Prefer `hush` MCP tools (`hush`, `hush_edit`, `hush_write`) for workspace exploration, shell commands, and file edits.
- Use `hush(argv=[...])` (zero-escape array) for all builtin commands (`cat`, `head`, `tail`, `ls`, `tree`, `find`, `grep`, `map`, `ctx`, `stat`, `rm`, `cp`, `mv`, `mkdir`, `touch`, `wc`, `sort`, `uniq`, `cd`, `status`, `history`, `stats`, `jobs`, `feedback`, `help`) and external commands (`git`, `cargo`, `pwsh`, `python`...). Standalone `&&`/`||`/`;`/`|`/`>`/`>>`/`2>&1` elements work inside `argv` (set `raw: true` to pass literal operators).
- Run `hush(argv=["<cmd>", "--help"])` or `hush(argv=["help"])` on demand for exact flags and examples; use parallel `hush` calls for multi-file reads so each gets an independent budget.
- Use `hush_edit` for targeted search-and-replace edits and `hush_write` for creating/overwriting/appending files.
- Output is automatically filtered and bounded; inspect archived logs via `hush(argv=["history", "cat"|"grep"|"full", "<id>"])` or pass `full: true`. Record tool friction via `hush(argv=["feedback", "<note>"])`.

## Option B: CLI-Only Mode
- Prefer `hush` for fast local workspace exploration (`ctx`, `grep`, `find`, `cat`), batched multi-step calls (`batch`), denoised shell execution, and atomic diff patching (`patch`).
- Output is automatically filtered and bounded; follow the printed `history_id` hint to inspect archived logs, or pass `--full` to bypass filtering.
- Run `hush --help` to list all commands, and `hush help <cmd>` (or `hush <cmd> --help`) for exact flags, defaults, and examples of any command.
- Hit friction or bugs? Log them via `hush feedback "<note>"`.
