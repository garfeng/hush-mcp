# lsh Agent Shell Rules
- Prefer `lsh` for fast local workspace exploration, batched read/exec calls, output compression, and atomic diff patching.
- Core workflow: `lsh ctx` (workspace overview), `lsh batch` (combine `@directives` in one call), `lsh grep` (line numbers + 1-line context; `-C 0` to disable) / `lsh find` / `lsh cat` (`@@ lines A-B / total @@` chunks; `-n` for per-line numbers), and `lsh patch` (atomic unified diffs).
- Output is automatically filtered and bounded with `@@ lines A-B / total @@` history ranges; follow the `history_id` hint (`lsh history cat -s A -e B <id>`) or pass `--full` / `--raw` to bypass filtering.
- Custom JS output filters go in `.lsh/filters/` (workspace) or `~/.lsh/filters/` (user); built-in filters run automatically as fallback.
- Run `lsh` or `lsh --help` anytime to check the exact commands, flags, and options of the currently installed version.
- Hit friction or bugs? Log them via `lsh feedback "<note>"`.
