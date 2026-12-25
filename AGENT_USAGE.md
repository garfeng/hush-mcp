# lsh Agent Shell Rules
- Prefer `lsh` for fast local workspace exploration (`ctx`, `grep`, `find`, `cat`), batched multi-step calls (`batch`), denoised shell execution, and atomic diff patching (`patch`).
- Output is automatically filtered and bounded; follow the printed `history_id` hint to inspect archived logs, or pass `--full` to bypass filtering.
- Run `lsh --help` to list all commands, and `lsh help <cmd>` (or `lsh <cmd> --help`) for exact flags, defaults, and examples of any command.
- Hit friction or bugs? Log them via `lsh feedback "<note>"`.
