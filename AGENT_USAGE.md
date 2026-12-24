# lsh (Pure Local Agent Shell)
Mode: pure local in-process execution (no daemon, no network).
Role: fast read/search/slice/exec/output-compression/history + atomic `lsh patch`. For file writes/edits, use native tools or `lsh patch`.

Workflow:
1. `lsh ctx [dir]` — tree + project type + key files (large repos auto-include skeletal `map`).
2. Combine read/exec steps in 1 `lsh batch` via stdin (`@' ... '@ | lsh batch` in pwsh, or `lsh batch "@tree src -d 2" "@cat src/A.cs:1-120"`; one `@directive` per line, NO `@write`/`@edit`/`@end`, NO `; @directive` chaining; read-only steps continue on error and share a 16K per-step budget):
```text
@tree src -d 2 --dirs-only
@find bridge -t file -d 3 src
@grep -i -l "Handler" src
@cat src/A.cs:1-120 src/B.cs:80-200
@run --tail 80 python scripts/stats.py
@build
@test
```
Directives: `@ctx`, `@map [dir]`, `@tree [dir] [-d N] [--dirs-only]`, `@ls [dir] [-d N]` (depth 1), `@find [--fuzzy Q] [-t file|dir|any] [-d N] [--exclude G] [pat] [dir]`, `@cat <p[:start-end]...>`, `@grep [-i] [-l] [-n] [-F] [-C N] [-g glob] [-e pat | --] <pat> [dir|glob]`, `@stat <p...>`, `@which <cmd...>`, `@sysinfo`, `@history <args>`, `@build`, `@test`, `@run [--full|--max-chars N|--tail N|--head N|--grep PAT [-F] [-i] [-C N]|--fuzzy Q|--view SPEC] <cmd>`.

- Patching: `lsh patch [--dry-run] [-R] [--3way] [--file diff | stdin]` (runs `git apply --check` first).
- Views (BEFORE wrapped cmd): `lsh --cwd <dir> --grep "err" -E -i -C 2 <cmd>` | `--tail N` | `--head N` | `--fuzzy Q` | `--view SPEC` | `--full` / `--raw` (bypasses JS filters & 16K cap).
- Offline history (raw, unfiltered): `lsh history tail -n 80 <id>` | `grep -C 2 pat <id>` | `cat --start 1 --end 80 <id>` | `full <id>`.
- Unified JS filter chain: ALL built-ins, shell cmds, and batch steps flow through one priority-ordered QuickJS chain (`.lsh/filters/*.js` > `~/.lsh/filters/*.js` > embedded defaults; fallbacks: `builtin.js = -999999`, `default.js = -1000000`).
- Utilities: `lsh filter test|install <js>`, `lsh init --target <antigravity|claude|cursor|codex|gemini|print>`, `lsh stats [--json]`, `lsh feedback "<note>"`, `--readonly`.
