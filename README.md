# `lsh` — Cross-Language Agent-Native Local Shell

`lsh` is a single-binary, zero-dependency local shell built for AI coding agents. It reduces tool-call round-trips with multi-step read/exec batching and compresses noisy compiler/test output by 85–95% without losing diagnostics.

---

## 30-Second Quickstart

### 1. One-Command Agent Setup (`lsh init`)

Inject the concise `lsh` workflow rule (≤ 25 lines) into your agent of choice:

```bash
lsh init --target antigravity   # ~/.gemini/config/rules/lsh.md (trigger: always_on)
lsh init --target claude        # ~/.claude/CLAUDE.md
lsh init --target cursor        # .cursor/rules/lsh.mdc
lsh init --target codex         # ./AGENTS.md
lsh init --target gemini        # ~/.gemini/GEMINI.md
lsh init --target print         # preview to stdout
```

Add `--dry-run` to preview the target path and content before writing.

### 2. Explore & Execute in One Turn

```bash
lsh ctx
```

```powershell
@'
@tree src -d 2
@find Config -t file src
@grep -i -l "Handler" src/App*.cs
@cat src/A.cs:1-120 src/B.cs:80-200
@build
@test
'@ | lsh batch
```

- Read-only steps (`@ctx`, `@tree`, `@ls`, `@find`, `@grep`, `@cat`, `@stat`) continue on error and share a 16K per-step character budget so middle files are never swallowed.
- Pass `--full` (before or after `batch`) to bypass denoising and truncation, or inspect full output offline via `lsh history tail -n 80 <id>` / `lsh history grep -C 2 "error" <id>`.

---

## Three-Layer Denoising Engine

1. **Layer 1 (Universal Cleanup)**:
   - Strips ANSI escape codes, `\r` spinner/progress overwrites, and consecutive duplicate lines.
   - Relativizes workspace absolute paths (e.g. `C:\work\repo\src\Foo.cs` → `src/Foo.cs`).
   - Aggregates repeated compiler warnings (`warning CS8602 × 14 (first: src/Foo.cs:42)`).
   - Splits by exit code: `exit == 0` emits a compact summary + stats; `exit != 0` enters error-focus mode with context lines.
2. **Layer 2 (Declarative Rules + `.lsh.toml`)**:
   - Define custom rules via `~/.lsh/filters/*.toml` or project-root `.lsh.toml` (when no custom `.js`/`.toml` rule matches, `lsh` falls back to the universal generic denoiser and hints how to inspect full output or write a tailored `.js` filter):

```toml
[[filter]]
name = "custom_build"
match = 'tools/build\.ps1'
drop = ['Restoring NuGet packages', '^\s*Copying ']
summary = ['Build succeeded', 'Passed!']
error = ['\berror\s+[A-Z]+\d+', 'FAILED']
max_lines = 40
```

3. **Layer 3 (Generic Compiler Diagnostics)**:
   - Automatically extracts `path:line:col: (error|warning|note): message` (gcc/clang/rustc/go/tsc) and `path(line,col): (error|warning) CODE: message` (msbuild/dotnet/msvc) even for unrecognized tools.

---

## Programmable JS Filters (`grafana/sobek`, Zero-CGO Sandbox)

For multi-line stack merging, stateful aggregation, or JSON/XML report parsing, bind a sandboxed ES6+ JS filter in `.lsh.toml` or drop `*.js` into `.lsh/filters/` (project) / `~/.lsh/filters/` (user).

- **First-Match-Wins (Short-Circuit)**: Custom filters receive the full output (only ANSI and `\r` progress bars stripped, with `ctx.raw_stdout`/`ctx.raw_stderr` preserved). Once a custom filter returns a non-null result, built-in denoisers are skipped. Returning `null`/`undefined`, throwing, or timing out (default `50ms`) falls back cleanly to the built-in denoiser.
- **Zero-IO Sandbox**: No `fs`/`net`/`os`/`exec`/`require`; only pure-text `lsh.relpath(p)` and `lsh.stripAnsi(s)` helpers are injected.

```toml
# .lsh.toml
[[filter]]
name = "mybuild"
match = '^mybuild\b'
script = "filters/mybuild.js"
timeout_ms = 50
```

```js
// .lsh/filters/mybuild.js
function match(ctx) {
  return /^mybuild\b/.test(ctx.cmd);
}

function filter(ctx) {
  const byFile = new Map();
  for (const line of ctx.lines) {
    const m = line.match(/^(.+?):(\d+): error: (.+)$/);
    if (m) {
      const f = lsh.relpath(m[1]);
      byFile.set(f, (byFile.get(f) || 0) + 1);
    }
  }
  if (byFile.size === 0) return null; // fall back to built-in denoiser
  const rows = [...byFile.entries()].map(([f, n]) => `${f}: ${n} error(s)`);
  return { text: rows.join("\n"), summary: `${byFile.size} file(s) with errors` };
}
```

Test or install the default language filters (`dotnet`, `go`, `python`, `node`, `powershell`, `cargo`, `cpp`, `jvm`):

```bash
lsh filter install [--force]              # installs bundled filters/*.js into ~/.lsh/filters/
lsh filter install myrule.js myrule.toml  # installs specific .js or .toml filter file(s)
lsh filter test .lsh/filters/mybuild.js --cmd "mybuild" --exit-code 1 --file sample.log
```

---

## Safety, Observability & Automation

- **Read-Only Sandbox (`--readonly` / `LSH_READONLY=1`)**:
  Allows `@ctx`, `@map`, `@tree`, `@ls`, `@find`, `@grep`, `@cat`, `@stat`, `@which`, `@sysinfo`, `@history`; blocks `@run`, `@build`, `@test`, `patch`, and shell execution with `READONLY_MODE`.
- **Token Savings (`lsh stats [--days N] [--json]`)**:
  Example output from a multi-step session:
  ```text
  lsh stats (last 30 days)
  calls: 42 (batch: 18, turns_saved: 67)
  bytes: 482310 raw -> 31420 emitted (saved 450890, 93.5%)
  est_tokens: ~120577 raw -> ~7855 emitted (saved ~112722)
  top_denoised:
    batch        calls=18   saved=341200B (92.8%)
    dotnet       calls=14   saved=98400B (96.1%)
  ```
- **Machine-Readable JSON (`--json`)**:
  `lsh batch --json`, `lsh stats --json`, and wrapped commands (`lsh --json <cmd>`) emit structured JSON with `exit_code`, `duration_ms`, `raw_bytes`, `emitted_bytes`, `truncated`, `history_id`, and `steps[]`.
