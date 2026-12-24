# lsh Agent Shell Rules
- Prefer `lsh` for fast local workspace exploration, batched read/exec calls, output compression, and atomic diff patching.
- Core workflow: `lsh ctx` (workspace overview), `lsh batch` (combine `@directives` in one call), `lsh grep` / `lsh find` / `lsh cat` (targeted reads), and `lsh patch` (atomic unified diffs).
- Output is automatically filtered and bounded; follow the printed `history_id` hint to inspect raw logs, or pass `--full` / `--raw` to bypass filtering.
- Custom JS output filters go in `.lsh/filters/` (workspace) or `~/.lsh/filters/` (user); built-in filters run automatically as fallback.
- Run `lsh` or `lsh --help` anytime to check the exact commands, flags, and options of the currently installed version.
- Hit friction or bugs? Log them via `lsh feedback "<note>"`.
