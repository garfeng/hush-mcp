# `lsh` — Agent-Native Local Shell & MCP Server

English | [简体中文](docs/README.zh-CN.md)

`lsh` is a single-binary, zero-dependency local shell and MCP server designed to make AI coding agents **faster, cheaper, and more predictable** on your machine. It merges multi-step workspace reads into single calls, compresses noisy build/test logs without losing diagnostics, and archives every full output locally so nothing is ever lost.

---

## One-Line Install (Let Your AI Agent Do It)

Send this sentence to your AI Agent (Antigravity, Claude Code, Codex, Cursor, Windsurf, Cline, etc.):

```text
Install `lsh` from https://github.com/garfeng/lsh (download the latest release binary for my OS/arch or build it, add it to PATH, run `lsh init`, and add the printed rules and stdio MCP server to your own config).
```

---

## Real-World Savings

Measured on a real development machine over 7 days (`lsh stats -d 7`):

```text
lsh stats (last 7 days) — runs: 1530 (cli: 140, batch: 1211/2655, mcp: 179)
```

| Items                 | Total   | Actual  | Saved   | Saved % |
| --------------------- | ------- | ------- | ------- | ------- |
| Bytes                 | 9.87 MB | 6.54 MB | 3.33 MB | 33.7%   |
| Tool Calls            | 2974    | 1530    | 1444    | 48.6%   |
| Summary (est. tokens) | ~2.59M  | ~882.4K | ~1.71M  | 65.9%   |

---

## Why `lsh`?

- **Cut tool-call round-trips in half**: Explore a repo (`ctx`, `grep`, `find`, `cat`, `map`) or run multiple read/exec steps in one call via `batch` (serial or `--async` concurrent).
- **Denoised output with full offline archive**: Compiler, test, and shell logs automatically flow through a priority-ordered QuickJS filter chain and 16K budget, while the full raw output is archived under a `history_id` (`lsh history grep/cat/tail <id>`).
- **CLI + Built-in MCP Server in one binary**:
  - **`stdio` edition (~1.9 MB)**: Local CLI + stdio MCP server + embedded QuickJS filters.
  - **`http` edition (~3.8 MB, default)**: Adds remote Streamable HTTP MCP + OAuth 2.1 + TLS.
- **Workspace guardrails**: Path-boundary sandbox (`--root`), `--readonly` mode, atomic UTF-8 file edits & unified diff patching (`patch`), and bounded directory walks. (Note: `lsh` is a local tool, not an OS-level container or interactive approval firewall—use `--readonly` or `--exec-allow`/`--exec-deny` when restricting shell execution.)

---

## Quick Start

### 1. Run `lsh init` to Get Setup Snippets

`lsh init` is a print-only setup helper (it creates `~/.lsh/filters/example.js` as a filter template if missing, and prints ready-to-paste Agent rules + MCP config):

```bash
lsh init
```

Copy the printed snippet and paste it to your AI Agent (Antigravity, Claude Code, Codex, Cursor, Windsurf, Cline, etc.) so it can configure itself.

### 2. Try Common Commands

```bash
# Instant workspace snapshot (directory tree + multi-language symbol map)
lsh ctx

# Combine multiple exploration steps in one turn
lsh batch "@tree src -d 2" "@grep TODO src" "@cat Cargo.toml:1-30"

# Run build/test checks concurrently (each step still filtered & archived)
lsh batch --async "@run cargo fmt --check" "@run cargo test"

# Inspect your own token & round-trip savings
lsh stats -d 7

# Inspect any archived full log by history_id
lsh history grep -C 2 "error" <history_id>
```

---

## Built-in MCP Server (`lsh mcp`)

`lsh mcp` exposes **7 orthogonal tools** with standard MCP `ToolAnnotations`, unified filtering, `history_id` archiving, and `lsh stats` tracking:

| Tool | Purpose |
| --- | --- |
| `lsh_explore` | Read-only explorer (default `ctx`; also `grep`, `find`, `cat`, `head`, `tail`, `ls`, `tree`, `map`, `stat`) |
| `lsh_batch` | Multi-step `@directive` DSL in one call (serial or `async: true`) |
| `lsh_edit` | Single-file UTF-8 edit (`replace` via `old_text`/`new_text`, `lines`, or `write`) |
| `lsh_patch` | Atomic multi-file unified diff (`git apply --check` + apply) |
| `lsh_fs` | Sandboxed filesystem operations (`mkdir`, `cp`, `mv`, `rm`) |
| `lsh_run` | Shell command execution with denoising, QuickJS filters, and `history_id` |
| `lsh_meta` | Server `status`, `stats`, `history`, and `feedback` |

### Local stdio Mode (Default)

```bash
lsh mcp --root /path/to/workspace [--readonly]
```

Logs go to `stderr`; `stdout` carries pure JSON-RPC 2.0. When `--root` points to a parent directory (e.g. `C:/work`), pass `cwd` on tool calls to target a specific project.

### Remote Streamable HTTP + OAuth 2.1 (`http` edition)

```bash
# Behind a reverse proxy terminating HTTPS (Caddy / Nginx / Cloudflare Tunnel)
lsh mcp --http 0.0.0.0:8443 --root /path/to/workspace \
  --public-url https://lsh.example.com --trust-reverse-proxy

# Direct TLS termination
lsh mcp --http 0.0.0.0:8443 --root /path/to/workspace \
  --public-url https://lsh.example.com --tls-cert fullchain.pem --tls-key privkey.pem
```

Security highlights:
- **OAuth 2.1 + PKCE (`S256`) + One-Time Handshake Key**: Opens a 2-minute pairing window on startup (or `--no-initial-handshake` for unattended restarts); supports interactive `wait_handshake`, `cancel`, `clients`, `revoke`, and offline `lsh mcp clients list|revoke`.
- **Optional External OIDC/JWKS**: `--oidc-issuer`, `--oidc-audience`, `--oidc-jwks-url`, `--oauth-allow-sub`.
- **Workspace Sandbox & Scopes**: 3 independent scopes (`lsh:read`, `lsh:exec`, `lsh:write`), path/symlink escape blocking, `--exec-allow`/`--exec-deny` policies, per-IP rate limiting, and secret-redacted audit logs.

---

## Custom Output Filters (QuickJS Sandbox)

All command outputs pass through a single priority-ordered QuickJS filter chain (`--full` bypasses filtering; `--grep`/`--tail`/`--head`/`--fuzzy` apply explicit views):

- **Override order**: `.lsh/filters/*.js` (workspace) > `~/.lsh/filters/*.js` (user) > embedded defaults (`cargo`, `dotnet`, `go`, `node`, `python`, `jvm`, `cpp`, `powershell`, `builtin`, `default`).
- **Zero-IO sandbox** (50 ms timeout) with 5 pure-text host helpers: `lsh.grep`, `lsh.formatChunks`, `lsh.relpath`, `lsh.stripAnsi`, `lsh.truncate`.
- Run `lsh init` to inspect the commented starter template at `~/.lsh/filters/example.js`.

```bash
lsh filter test mytool.js --cmd "mytool build" --exit 1 --input sample.log
lsh filter install mytool.js [--local]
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
- Windows fast dev test + build + install (`~/.local/bin/lsh.exe`): `pwsh -NoProfile -File scripts/dev-win.ps1 -Test -Install`
- Multi-platform release archives (`dist/*.zip` + `SHA256SUMS.txt`): `pwsh -File scripts/release.ps1` or `./scripts/release.sh`

---

## For AI Agents: System Prompt & MCP Setup

Paste either **Option A (MCP Mode, recommended)** or **Option B (CLI-Only Mode)** into your AI Agent (also printed anytime by `lsh init`):

### Option A: MCP Mode (Recommended)

1. Add the stdio MCP server:

```json
{
  "mcpServers": {
    "lsh": {
      "command": "lsh",
      "args": ["mcp", "--root", "<your-workspace-dir>"]
    }
  }
}
```

CLI one-liners:

```bash
# Claude Code
claude mcp add lsh -- lsh mcp

# Codex CLI
codex mcp add lsh -- lsh mcp
```

2. Add the pure-MCP rules:

```markdown
# lsh MCP Rules
- Prefer `lsh` MCP tools for workspace exploration, shell commands, and file edits.
- Batch 2+ read/check steps into a single `lsh_batch` call; use `lsh_explore` for a single read, `lsh_edit` for single-file edits, and `lsh_patch` for multi-file diffs.
- Output is automatically filtered and bounded; inspect archived logs via `lsh_meta(action="history", history_id="...")`, or pass `full: true` to bypass filtering.
- Record tool friction or bugs via `lsh_meta(action="feedback", message="<note>")`.
```

### Option B: CLI-Only Mode ([AGENT_USAGE.md](AGENT_USAGE.md))

```markdown
# lsh Agent Shell Rules
- Prefer `lsh` for fast local workspace exploration (`ctx`, `grep`, `find`, `cat`), batched multi-step calls (`batch`), denoised shell execution, and atomic diff patching (`patch`).
- Output is automatically filtered and bounded; follow the printed `history_id` hint to inspect archived logs, or pass `--full` to bypass filtering.
- Run `lsh --help` to list all commands, and `lsh help <cmd>` (or `lsh <cmd> --help`) for exact flags, defaults, and examples of any command.
- Hit friction or bugs? Log them via `lsh feedback "<note>"`.
```
