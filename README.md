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

## Unified Priority-Ordered JS Filter Chain (QuickJS `rquickjs`, Zero-IO Sandbox)

ALL command outputs — built-ins (`ctx`, `map`, `tree`, `ls`, `find`, `grep`, `cat`, `head`, `tail`, `stat`, `which`, `sysinfo`), external shell commands, every individual step in `batch` (e.g. each `@cat`), and MCP `lsh_run` / `lsh_ctx` — flow through **one single priority-ordered QuickJS filter chain**. Meta-commands (`history`, `help`, `version`, `agent-guide`, `status`, `stats`, `init`, `filter`, `mcp`) and `--json` mode are exempt.

1. **Bypass (`--full` / `--no-truncate` / `--raw` / `--filter raw`)**: Skips both the JS filter chain and the 16K cap, emitting raw output verbatim.
2. **Explicit Views (`--grep` / `--tail` / `--head` / `--fuzzy` / `--view`)**: Take precedence over automatic JS filtering, capped at 16K unless `--full`.
3. **Priority-Ordered JS Chain** (no TOML filters; higher `priority` runs first, default `0`):
   - Declare `const priority = 100;` or `// @priority 100` (supports `-Infinity`).
   - Embedded directly in the binary (single-file release; works standalone with no external `filters/` folder required).
   - Search & override order: **workspace `.lsh/filters/*.js`** > **user `~/.lsh/filters/*.js`** > **embedded defaults**. Same filename in a higher tier overrides lower tiers before sorting.
   - Built-in fallbacks are ordinary editable JS scripts: `filters/builtin.js` (`priority = -999999`, passes built-ins through and calls `lsh.truncate` above `max_chars`) and `filters/default.js` (`priority = -1000000`, handles `lsh.relpath`, dedup, compiler diagnostic extraction, warning aggregation, and `lsh.truncate`).
   - **Zero-IO Sandbox**: No `fs`/`net`/`os`/`exec`/`require`; only pure-text `lsh.relpath(p)`, `lsh.stripAnsi(s)`, and `lsh.truncate(s, maxChars)` helpers are injected. User/workspace scripts run with a hard `50ms` timeout.

```js
// .lsh/filters/mybuild.js
const priority = 50;

function match(ctx) {
  return !ctx.builtin && /^mybuild\b/.test(ctx.cmd);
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
  if (byFile.size === 0) return null; // continue to lower-priority filters
  const rows = [...byFile.entries()].map(([f, n]) => `${f}: ${n} error(s)`);
  const text = rows.join("\n");
  return {
    text: text.length > ctx.max_chars ? lsh.truncate(text, ctx.max_chars) : text,
    summary: `${byFile.size} file(s) with errors`,
  };
}
```

Default filters are embedded directly in the binary (no external `filters/` copy required). To customize or add a filter, test and install it into `.lsh/filters/` or `~/.lsh/filters/`:

```bash
lsh filter test .lsh/filters/mybuild.js --cmd "mybuild" --exit 1 --input sample.log
lsh filter install myrule.js [--local]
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

---

## MCP Server (`lsh mcp`)

`lsh` ships a built-in Rust MCP Server (enabled by default; stripped cleanly with `--no-default-features`) exposing **5 orthogonal tools** with standard MCP `ToolAnnotations` (`lsh_ctx`, `lsh_history`, `lsh_batch`, `lsh_run`, `lsh_patch`), reusing the 16K budget, `history_id`, unified JS filter chain, `lsh stats`, cancellation propagation, and `notifications/progress` heartbeats. Permissions use 3 independent scopes (`lsh:read`, `lsh:exec`, `lsh:write`): `lsh_run` requires `lsh:exec`, `lsh_patch` requires `lsh:write`, and `--readonly` hides/blocks both.

### 1. Local stdio Mode (Default — Zero Network, Zero Auth)

```bash
lsh mcp --root /path/to/workspace [--readonly]
```

Logs go strictly to `stderr`; `stdout` carries pure JSON-RPC 2.0.

### 2. Remote Streamable HTTP + OAuth 2.1 + Explicit Pairing Window

For remote/internet access, bind Streamable HTTP (`/mcp`) behind TLS (or a reverse proxy terminating HTTPS such as Caddy / Nginx / Cloudflare Tunnel):

```bash
# Behind Caddy / Nginx / Cloudflare Tunnel
lsh mcp --http 0.0.0.0:8443 --root /path/to/workspace \
  --public-url https://lsh.example.com --trust-reverse-proxy

# Direct TLS termination
lsh mcp --http 0.0.0.0:8443 --root /path/to/workspace \
  --public-url https://lsh.example.com --tls-cert fullchain.pem --tls-key privkey.pem

# Unattended restart (start with pairing window CLOSED; only cached clients allowed)
lsh mcp --http 0.0.0.0:8443 --root /path/to/workspace \
  --public-url https://lsh.example.com --trust-reverse-proxy --no-initial-handshake
```

**Security model (OAuth 2.1 + PKCE `S256` + RFC 9728 + One-Time Handshake Key)**:
- **Startup Guardrails**: Binding a non-loopback address without HTTPS (`--tls-cert`/`--tls-key` or `--trust-reverse-proxy`) and OAuth (`--public-url https://...`) is refused.
- **Initial 2-Minute Pairing Window**: On startup (unless `--no-initial-handshake` is set), `lsh mcp` opens one 120-second pairing window and prints a one-time random Handshake Key (e.g. `K7M9-P4X2-Q8R5`) to the terminal.
- **Single-Use & Anti-Brute-Force**: After 1 successful authorization, 3 wrong key attempts, or 2 minutes elapsed, the key is immediately invalidated and the pairing window closes. All new registrations (`/oauth/register`) and authorizations (`/oauth/authorize`) are denied (`403`) while closed; already-authorized clients continue working and refreshing tokens normally.
- **Interactive Terminal & Offline Client Management**:
  - `wait_handshake` (aliases: `wait handshake`, `wait hand shape`, `handshake`) — open a fresh 2-minute pairing window with a new one-time key
  - `cancel` — close the active pairing window immediately
  - `status` — show pairing window state and authorized client count
  - `clients` (or `list`) — list persisted authorized clients (`~/.lsh/mcp_authorized_clients.json`, `0600`, stores SHA-256 refresh token hashes only)
  - `revoke <client_id|all>` (or `delete <client_id>`) — immediately remove client and invalidate both its Refresh Token and unexpired Access Tokens (`401`)
  - Offline CLI: `lsh mcp clients list` / `lsh mcp clients revoke <client_id|all>`
- **Optional External OIDC/JWKS**: Pass `--oauth-issuer`, `--oauth-audience`, `--oauth-jwks-url`, and `--oauth-allow-sub` to delegate auth to Auth0 / Keycloak / Cloudflare Access / Authentik.
- **Workspace Sandbox & Policy**: `--root` blocks `../` and symlink escapes (including unified diff targets in `lsh_patch`), strips `LSH_OAUTH_*`/`LSH_MCP_*` env vars from subprocesses, enforces optional `exec_allow`/`exec_deny` regex rules (CLI or `.lsh.toml` `[mcp]`), validates `Origin`, rate-limits per IP/client, and emits secret-redacted JSON audit logs.

---

## Building & Release Packaging

```powershell
# Full build (default: includes MCP stdio + Streamable HTTP + OAuth 2.1 + QuickJS)
cargo zigbuild --release --target x86_64-pc-windows-gnu

# Lite build (pure local CLI + QuickJS filters, excludes MCP/HTTP/TLS)
cargo zigbuild --release --target x86_64-pc-windows-gnu --no-default-features

# Package all platforms (windows/linux/darwin x amd64/arm64 x full/nomcp) into dist/*.zip + SHA256SUMS.txt
pwsh -File scripts/release.ps1
# or on Linux/macOS:
./scripts/release.sh
```


