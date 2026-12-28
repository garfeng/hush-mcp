# `hush` — Cut AI Coding Agent Token Burn & Tool Turns

English | [简体中文](docs/README.zh-CN.md)

Cut AI coding agent token burn and tool-call turns: **programmable output denoising**, **noise filtering**, and **symbol-aware one-shot `grep`** — shipped in a single zero-dependency binary (CLI + 3-tool MCP server).

---

## Real-World Savings

Measured on a real development machine over 30 days (`hush stats -d 30`):

```text
hush stats (last 30 days) — runs: 362 (cli: 0, batch: 0/0, mcp: 362)
```

| Items      | Total    | Actual   | Saved    | Saved % |
| ---------- | -------- | -------- | -------- | ------- |
| Bytes      | 906.0 KB | 518.8 KB | 387.2 KB | 42.7%   |
| - External | 341.0 KB | 48.3 KB  | 292.7 KB | 85.8%   |
|   - pwsh   | 316.2 KB | 27.3 KB  | 288.9 KB | 91.4%   |
|   - git    | 16.8 KB  | 16.8 KB  | 0 B      | 0.0%    |
|   - cargo  | 4.7 KB   | 899 B    | 3.8 KB   | 81.1%   |
|   - other  | 3.3 KB   | 3.3 KB   | 0 B      | 0.0%    |
| - Builtin  | 565.0 KB | 470.6 KB | 94.5 KB  | 16.7%   |
| Tool Calls | 367      | 362      | 5        | 1.4%    |

External build/test output drops by **85.8%** (`pwsh` **91.4%**, `cargo` **81.1%**) without hiding compiler errors or test failures, and every raw output is archived locally under a 6-char `history_id` so nothing is ever lost.

### 10-Round Alternating A/B Benchmark (Built-in Tools vs. `hush` MCP)

Real-world `.NET` / native-interop library (643 unit tests, 26 failing -> 643/643 passing; `OpenCode` `build` mode + `DeepSeek-V4.1-Flash`; 10 alternating rounds, 20 runs total, locked test suite). Full 20-run breakdown: [benchmarks/real-world-dotnet-10rounds.md](benchmarks/real-world-dotnet-10rounds.md).

| Metric | Built-in Mean (A) | `hush` Mean (B) | Mean Delta | Median Delta |
| --- | ---: | ---: | ---: | ---: |
| **Grand Total Tokens** | 6,347,642 | **4,423,836** | **-30.3%** | **-11.9%** |
| **Uncached Input** | 178,574 | **133,748** | **-25.1%** | **-24.6%** |
| **Final Context Window** | 217,953 | **170,657** | **-21.7%** | **-23.4%** |
| **Wall-Clock Time** | 386.8s | **318.3s** | **-17.7%** | **-2.9%** |
| **Input Cost (USD, Peak)** | $0.0904 | **$0.0657** | **-27.3%** | **-22.4%** |
| **Total Cost (USD, Peak)** | $0.1354 | **$0.1075** | **-20.6%** | **-7.8%** |

---

## Why `hush`?

- **Programmable output denoising & noise filtering**: Build, test, and shell logs flow through a priority-ordered QuickJS filter chain and configurable character budget (`--max-chars` / `--max-total-chars`). Diagnostics stay intact while repetitive noise is stripped; full raw logs remain queryable via `history grep|cat|tail|full <id>`.
- **Symbol-aware one-shot `grep` (fewer turns)**: Powered by per-language JS symbol plugins (`rs`, `cs`, `py`, `go`, `ts`, `cpp`, `md`) with `-k def|ref|fn|struct|class|ns`. Matching 1–2 definitions expands the full function/struct body in one shot; broader matches fold into compact per-file groups so agents stop burning extra `grep` + `cat` round-trips.
- **Language-agnostic core, JS-extensible plugins**: Zero language rules hardcoded in Rust. Both output filters (`filters/*.js`) and symbol extractors (`symbols/*.js`) live in sandboxed JS and can be overridden per-project (`.hush/`) or globally (`~/.hush/`).
- **Single binary, 3-tool MCP + CLI**:
  - **`stdio` edition (~2.0 MB)**: CLI + local stdio MCP server + QuickJS filter & symbol engine.
  - **`http` edition (~3.8 MB, default)**: Adds remote Streamable HTTP MCP + OAuth 2.1 + TLS.
  - Workspace guardrails: `--root` path-boundary sandbox, `--readonly` mode, atomic UTF-8 edits, and `--exec-allow` / `--exec-deny` command policies.

---

## One-Line Install (Let Your AI Agent Do It)

Send this sentence to your AI Agent (Antigravity, Claude Code, Codex, Cursor, Windsurf, Cline, etc.):

```text
Install `hush` from https://github.com/garfeng/hush-mcp (download the latest release binary for my OS/arch or build it, add it to PATH, run `hush init`, and add the printed rules and stdio MCP server to your own config).
```

---

## Quick Start

### 1. Run `hush init`

`hush init` is print-only for Agent setup rules and creates starter templates at `~/.hush/filters/example.js` and `~/.hush/symbols/example.js` if missing:

```bash
hush init
```

Paste the printed snippet into your AI Agent (or its rules/MCP config).

### 2. Try Common Commands

```bash
# Symbol-aware grep: expand matching definitions directly, or filter by kind
hush grep -k def "fn main" src/ tests/

# Instant workspace snapshot (directory tree + multi-language symbol map)
hush ctx

# Run chained commands directly with && / | / > (no PowerShell wrapper)
hush "cargo fmt --check && cargo test"

# Inspect your own token & byte savings
hush stats -d 30

# Search any archived full log by its 6-char history_id
hush history grep -C 2 "error" <history_id>
```

---

## Built-in MCP Server (`hush mcp`)

`hush mcp` exposes **3 orthogonal tools** with standard MCP `ToolAnnotations`, zero-escape `argv` execution, on-demand `--help`, unified denoising, `history_id` archiving, and `stats` tracking:

| Tool | Purpose |
| --- | --- |
| `exec` | Run POSIX builtins, hush builtins (`ctx`, `map`, `tree`, `history`, `stats`, `jobs`, `feedback`, `help`), or external commands via zero-escape `argv` (supports standalone `&&`/`||`/`;`/`|`/`>`/`>>`/`2>&1`/`KEY=VAL`; call with no args or `["help"]` for builtin index, `["<cmd>", "--help"]` for flags) |
| `edit` | Targeted search-and-replace or line-range edit on an existing file (single or atomic batch `edits[]`) |
| `write` | Create, overwrite, or append to a file inside the workspace sandbox |

### Local stdio Mode (Default)

```bash
# Strict 10 KB inline-spill clients (e.g. Antigravity)
hush mcp --root /path/to/workspace --max-chars 9216 --max-total-chars 9216

# Generous inline clients (e.g. OpenCode, Claude Code, Codex, Cursor)
hush mcp --root /path/to/workspace --max-chars 20480 --max-total-chars 51200
```

Logs go to `stderr`; `stdout` carries pure JSON-RPC 2.0. When `--root` points to a parent directory (e.g. `C:/work`), pass `cwd` on tool calls (or run `exec(argv=["cd", "..."])`) to target a specific project.

- **Output budgets**: `--max-chars` (default `16384`) caps each step's inline output; `--max-total-chars` (default `0`, unlimited) caps total chars per MCP tool call. Set both to `9216` for clients that spill >10 KB outputs to disk, or `20480` / `51200` for clients with larger inline limits.
- **Sandbox directories (`~/.hush/config.json`)**: Auto-created on first run / `hush init` with `sandbox.allow_all` (default `false`), `sandbox.allow_dirs` (default `["$TEMP"]`), and `sandbox.deny_dirs` (always denied, highest priority even when `allow_all: true`).

### Remote Streamable HTTP + OAuth 2.1 (`http` edition)

```bash
# Behind a reverse proxy terminating HTTPS (Caddy / Nginx / Cloudflare Tunnel)
hush mcp --http 0.0.0.0:8443 --root /path/to/workspace \
  --public-url https://hush.example.com --trust-reverse-proxy

# Direct TLS termination
hush mcp --http 0.0.0.0:8443 --root /path/to/workspace \
  --public-url https://hush.example.com --tls-cert fullchain.pem --tls-key privkey.pem
```

Includes OAuth 2.1 + PKCE (`S256`) + one-time pairing handshake, optional external OIDC/JWKS (`--oidc-issuer` / `--oidc-jwks-url`), 3 scopes (`hush:read`, `hush:exec`, `hush:write`), symlink escape blocking, per-IP rate limiting, and secret-redacted audit logs.

---

## Custom Filters & Symbol Plugins (QuickJS Sandbox)

Both output filters and symbol extractors run inside a persistent zero-IO QuickJS sandbox with the same override hierarchy:

- **Output Filters** (`.hush/filters/*.js` > `~/.hush/filters/*.js` > embedded `cargo`, `dotnet`, `go`, `node`, `python`, `jvm`, `cpp`, `powershell`, `builtin`, `default`):
  - 5 pure-text host helpers: `hush.grep`, `hush.formatChunks`, `hush.relpath`, `hush.stripAnsi`, `hush.truncate`.
  - Starter template: `~/.hush/filters/example.js` (generated by `hush init`).
  - Test & install locally:
    ```bash
    hush filter test mytool.js --cmd "mytool build" --exit 1 --input sample.log
    hush filter install mytool.js [--local]
    ```
- **Symbol Plugins** (`.hush/symbols/*.js` > `~/.hush/symbols/*.js` > embedded `rs`, `cs`, `py`, `go`, `ts`, `cpp`, `md`):
  - Powers `grep` definition/reference expansion, `map`, and `ctx`.
  - Starter template: `~/.hush/symbols/example.js` (generated by `hush init`).

---

## Building & Packaging

```bash
# Default http (full) edition: CLI + stdio MCP + Streamable HTTP MCP + OAuth 2.1
cargo build --release

# Local stdio edition (~2.0 MB): CLI + stdio MCP + QuickJS (no HTTP/TLS stack)
cargo build --release --no-default-features
```

Release scripts:
- Windows dev test + build + install (`~/.local/bin/hush.exe`): `pwsh -NoProfile -File scripts/dev-win.ps1 -Test -Install`
- Multi-platform release archives (`dist/*.zip` + `SHA256SUMS.txt`): `pwsh -File scripts/release.ps1` or `./scripts/release.sh`

---

## For AI Agents: System Prompt & MCP Setup

See [AGENT_USAGE.md](AGENT_USAGE.md) (also printed anytime by `hush init` or `hush agent-guide`) for both **Option A (MCP Mode)** and **Option B (CLI-Only Mode)** setup instructions.
