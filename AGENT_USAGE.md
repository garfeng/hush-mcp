# lsh (Pure Local Agent Shell)
Mode: pure local in-process execution (no daemon, no network).
Role: fast read/search/slice/exec/output-compression/history + atomic `lsh patch`. For file writes/edits, use the host's native write/edit tools (or `lsh patch` with unified diff).
Workflow:
1. `lsh ctx [dir]` — tree + project + key files (large repos auto-include skeletal `map`).
2. Explore & run in 1 `lsh batch` via stdin (`@' ... '@ | lsh batch` in pwsh, or `lsh batch "@tree src -d 2" "@cat src/A.cs:1-120"`; read/exec only, one `@directive` per line, NO `@write`/`@edit`/`@end` blocks, NO `; @directive` chaining; read-only steps continue on error and share the 16K budget per step):
```text
@tree src -d 2
@find bridge -t file -d 3 src
@grep -i -l "Handler" src
@cat src/A.cs:1-120 src/B.cs:80-200
@run --tail 80 python scripts/stats.py
@build
@test
```
Directives: `@ctx`, `@map [dir]`, `@tree [dir] [-d N] [--dirs-only]`, `@ls [dir] [-d N]` (default depth 1), `@find [--fuzzy Q] [-t file|dir|any] [-d N] [--exclude G] [pattern|glob] [dir]` (bare words match as `*pattern*` substring), `@cat <p[:start-end]...>`, `@grep [-i] [-l] [-F] [-C N] [-g glob] [-e pat | --] <pat> [dir|glob]` (regex by default with literal fallback on invalid regex; path globs like `dir/Foo*.cs` supported), `@stat <p...>`, `@which <cmd...>`, `@sysinfo`, `@history <args>`, `@build`, `@test`, `@run [--full|--max-chars N|--tail N|--head N|--grep PAT [-F] [-i] [-C N]|--fuzzy Q|--view SPEC] <cmd>` (supports multi-line quoted args).
- Atomic diff patching: `lsh patch [--dry-run] [-R] [--3way] [--file diff | stdin]` (runs `git apply --check` before applying).
- Output cap & full mode: default inline cap is 16K chars (enforced inside JS via `lsh.truncate` with a Rust safety cap) with per-step budgeted truncation in `batch` + `history_id`. Pass `--full` / `--no-truncate` / `--raw` (before or after `batch`, before a command, or in `@run --full <cmd>`) to bypass both JS filters and truncation for raw output.
- Unified JS filter chain: ALL built-in (`ctx`/`map`/`tree`/`ls`/`find`/`grep`/`cat`/`head`/`tail`/`stat`/`which`/`sysinfo`), shell, and batch step outputs run through one priority-ordered QuickJS filter chain (`const priority = N;` or `// @priority N`, default `0`; `builtin.js = -999999`, `default.js = -1000000`). Search order: `.lsh/filters/*.js` > `~/.lsh/filters/*.js` > embedded defaults (single-binary release; same filename overrides lower tier). Tools: `lsh filter test <js>`, `lsh filter install <js> [--local]`, `lsh init --target <agent>` (writes missing embedded filters to `~/.lsh/filters/` without overwriting), `lsh stats [--json]`, `lsh feedback "<note>"` (appends local `~/.lsh/feedback.jsonl` with embedded `feedback.md` hint), `--readonly`.
- Views (BEFORE the wrapped command): `lsh --cwd <dir> --grep "err" -E -i -C 2 <cmd>` | `--tail 80` | `--head 40` | `--fuzzy "q"` | `--view "grep:X"` | `--full <cmd>` | `--raw <cmd>`. Offline history (always raw, exempt from filtering): `lsh history tail -n 80 <id>` | `lsh history grep -C 2 pat <id>` | `lsh history full <id>`.
