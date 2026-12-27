# `hush` — Agent-Native Local Shell & MCP Server

English | [简体中文](docs/README.zh-CN.md)

`hush` is a single-binary, zero-dependency local shell and MCP server designed to make AI coding agents **faster, cheaper, and more predictable** on your machine. It merges multi-step workspace reads into single calls, compresses noisy build/test logs without losing diagnostics, and archives every full output locally so nothing is ever lost.

---

## One-Line Install (Let Your AI Agent Do It)

Send this sentence to your AI Agent (Antigravity, Claude Code, Codex, Cursor, Windsurf, Cline, etc.):

```text
Install `hush` from https://github.com/garfeng/hush-mcp (download the latest release binary for my OS/arch or build it, add it to PATH, run `hush init`, and add the printed rules and stdio MCP server to your own config).
```

---

## Real-World Savings

Measured on a real development machine over 7 days (`hush stats -d 7`):

```text
hush stats (last 7 days) — runs: 1530 (cli: 140, batch: 1211/2655, mcp: 179)
```

| Items                 | Total   | Actual  | Saved   | Saved % |
| --------------------- | ------- | ------- | ------- | ------- |
| Bytes                 | 9.87 MB | 6.54 MB | 3.33 MB | 33.7%   |
| Tool Calls            | 2974    | 1530    | 1444    | 48.6%   |
| Summary (est. tokens) | ~2.59M  | ~882.4K | ~1.71M  | 65.9%   |

---

## Why `hush`?

- **Cut tool-call round-trips in half**: Explore a repo (`ctx`, `grep`, `find`, `cat`, `map`) or run multiple read/exec steps in one call via `batch` (serial or `--async` concurrent).
- **Denoised output with full offline archive**: Compiler, test, and shell logs automatically flow through a priority-ordered QuickJS filter chain and 16K budget, while the full raw output is archived under a `history_id` (`hush history grep/cat/tail <id>`).
- **CLI + Built-in MCP Server in one binary**:
  - **`stdio` edition (~1.9 MB)**: Local CLI + stdio MCP server + embedded QuickJS filters.
  - **`http` edition (~3.8 MB, default)**: Adds remote Streamable HTTP MCP + OAuth 2.1 + TLS.
- **Workspace guardrails**: Path-boundary sandbox (`--root`), `--readonly` mode, atomic UTF-8 file edits & unified diff patching (`patch`), and bounded directory walks. (Note: `hush` is a local tool, not an OS-level container or interactive approval firewall—use `--readonly` or `--exec-allow`/`--exec-deny` when restricting shell execution.)

---

## Quick Start

### 1. Run `hush init` to Get Setup Snippets

`hush init` is a print-only setup helper (it creates `~/.hush/filters/example.js` as a filter template if missing, and prints ready-to-paste Agent rules + MCP config):

```bash
hush init
```

Copy the printed snippet and paste it to your AI Agent (Antigravity, Claude Code, Codex, Cursor, Windsurf, Cline, etc.) so it can configure itself.

### 2. Try Common Commands

```bash
# Instant workspace snapshot (directory tree + multi-language symbol map)
hush ctx

# Combine multiple exploration steps in one turn
hush batch "@tree src -d 2" "@grep TODO src" "@cat Cargo.toml:1-30"

# Run build/test checks concurrently (each step still filtered & archived)
hush batch --async "@run cargo fmt --check" "@run cargo test"

# Inspect your own token & round-trip savings
hush stats -d 7

# Inspect any archived full log by history_id
hush history grep -C 2 "error" <history_id>
```

---

## Built-in MCP Server (`hush mcp`)

`hush mcp` exposes **7 orthogonal tools** with standard MCP `ToolAnnotations`, unified filtering, `history_id` archiving, and `hush stats` tracking:

| Tool | Purpose |
| --- | --- |
| `hush_explore` | Read-only explorer (default `ctx`; also `grep`, `find`, `cat`, `head`, `tail`, `ls`, `tree`, `map`, `stat`) |
| `hush_batch` | Multi-step `@directive` DSL in one call (serial or `async: true`) |
| `hush_edit` | Single-file UTF-8 edit (`replace` via `old_text`/`new_text`, `lines`, or `write`) |
| `hush_patch` | Atomic multi-file unified diff (`git apply --check` + apply) |
| `hush_fs` | Sandboxed filesystem operations (`mkdir`, `cp`, `mv`, `rm`) |
| `hush_run` | Shell command execution with denoising, QuickJS filters, and `history_id` |
| `hush_meta` | Server `status`, `stats`, `history`, and `feedback` |

### Local stdio Mode (Default)

```bash
hush mcp --root /path/to/workspace [--readonly]
```

Logs go to `stderr`; `stdout` carries pure JSON-RPC 2.0. When `--root` points to a parent directory (e.g. `C:/work`), pass `cwd` on tool calls to target a specific project.

### Remote Streamable HTTP + OAuth 2.1 (`http` edition)

```bash
# Behind a reverse proxy terminating HTTPS (Caddy / Nginx / Cloudflare Tunnel)
hush mcp --http 0.0.0.0:8443 --root /path/to/workspace \
  --public-url https://hush.example.com --trust-reverse-proxy

# Direct TLS termination
hush mcp --http 0.0.0.0:8443 --root /path/to/workspace \
  --public-url https://hush.example.com --tls-cert fullchain.pem --tls-key privkey.pem
```

Security highlights:
- **OAuth 2.1 + PKCE (`S256`) + One-Time Handshake Key**: Opens a 2-minute pairing window on startup (or `--no-initial-handshake` for unattended restarts); supports interactive `wait_handshake`, `cancel`, `clients`, `revoke`, and offline `hush mcp clients list|revoke`.
- **Optional External OIDC/JWKS**: `--oidc-issuer`, `--oidc-audience`, `--oidc-jwks-url`, `--oauth-allow-sub`.
- **Workspace Sandbox & Scopes**: 3 independent scopes (`hush:read`, `hush:exec`, `hush:write`), path/symlink escape blocking, `--exec-allow`/`--exec-deny` policies, per-IP rate limiting, and secret-redacted audit logs.

---

## Custom Output Filters (QuickJS Sandbox)

All command outputs pass through a single priority-ordered QuickJS filter chain (`--full` bypasses filtering; `--grep`/`--tail`/`--head`/`--fuzzy` apply explicit views):

- **Override order**: `.hush/filters/*.js` (workspace) > `~/.hush/filters/*.js` (user) > embedded defaults (`cargo`, `dotnet`, `go`, `node`, `python`, `jvm`, `cpp`, `powershell`, `builtin`, `default`).
- **Zero-IO sandbox** (50 ms timeout) with 5 pure-text host helpers: `hush.grep`, `hush.formatChunks`, `hush.relpath`, `hush.stripAnsi`, `hush.truncate`.
- Run `hush init` to inspect the commented starter template at `~/.hush/filters/example.js`.

```bash
hush filter test mytool.js --cmd "mytool build" --exit 1 --input sample.log
hush filter install mytool.js [--local]
```

---

## Building & Packaging

```bash
# Default http (full) edition: CLI + stdio MCP + Streamable HTTP MCP + OAuth 2.1
cargo build --release

# Local stdio edition (~1.9 MB): CLI + stdio MCP + QuickJS (no HTTP/TLS stack)
cargo build --release --no-default-features
```

Release scripts:
- Windows fast dev test + build + install (`~/.local/bin/hush.exe`): `pwsh -NoProfile -File scripts/dev-win.ps1 -Test -Install`
- Multi-platform release archives (`dist/*.zip` + `SHA256SUMS.txt`): `pwsh -File scripts/release.ps1` or `./scripts/release.sh`

---

## For AI Agents: System Prompt & MCP Setup

See [AGENT_USAGE.md](AGENT_USAGE.md) (also printed anytime by `hush init` or `hush agent-guide`) for both **Option A (MCP Mode)** and **Option B (CLI-Only Mode)** setup instructions.
