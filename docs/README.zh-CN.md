# `lsh` — 面向 AI Agent 的原生本地 Shell 与 MCP 服务器

[English](../README.md) | 简体中文

`lsh` 是一个单文件、零依赖的跨平台本地 Shell 与 MCP 服务器，专门用来让 AI 编程 Agent 在本机工作得**更快、更省 Token、更可控**。它能把多步读代码/查文件合并为一次调用，自动过滤编译与测试日志中的噪音而不丢失报错，同时把完整原始日志离线归档，随时按需回查。

---

## 一句话安装（交给你的 AI Agent 自动完成）

直接把下面这句话发给你的 AI Agent（Antigravity、Claude Code、Codex、Cursor、Windsurf、Cline 等）：

```text
请帮我从 https://github.com/garfeng/lsh 安装 lsh（下载适合本机系统与架构的最新 release 或本地编译并加入 PATH），然后运行 `lsh init`，把输出的系统规则和 stdio MCP 服务器配置添加到你自己的配置中。
```

---

## 真实节省效果

以下为本机真实开发 7 天的实测统计（`lsh stats -d 7`）：

```text
lsh stats (last 7 days) — runs: 1530 (cli: 140, batch: 1211/2655, mcp: 179)
```

| Items                 | Total   | Actual  | Saved   | Saved % |
| --------------------- | ------- | ------- | ------- | ------- |
| Bytes                 | 9.87 MB | 6.54 MB | 3.33 MB | 33.7%   |
| Tool Calls            | 2974    | 1530    | 1444    | 48.6%   |
| Summary (est. tokens) | ~2.59M  | ~882.4K | ~1.71M  | 65.9%   |

---

## 为什么用 `lsh`？

- **大幅减少工具调用轮次**：用 `ctx` / `grep` / `find` / `cat` / `map` 快速探索代码库，或通过 `batch`（支持串行与 `--async` 并发）在一次调用里跑完多条命令。
- **自动降噪，同时保留完整日志**：构建、测试与 Shell 输出统一经过优先级 QuickJS 过滤链和 16K 预算压缩，原始全文自动归档到 `history_id`，随时可用 `lsh history grep/cat/tail <id>` 精准查阅。
- **单文件同时提供 CLI + MCP Server**：
  - **`stdio` 本地版（约 1.9 MB）**：本地 CLI + stdio MCP 服务器 + 内置 QuickJS 过滤器。
  - **`http` 完整版（约 3.8 MB，默认）**：在本地版基础上增加远程 Streamable HTTP MCP + OAuth 2.1 + TLS。
- **工作区护栏与原子写入**：路径边界沙箱（`--root`）、`--readonly` 只读模式、UTF-8 原子编辑与 `patch` 事务校验、目录遍历深度与扫描数量上限。（注：`lsh` 不是 OS 级容器或人工审批防火墙；如需限制命令执行，请使用 `--readonly` 或 `--exec-allow`/`--exec-deny`。）

---

## 快速上手

### 1. 运行 `lsh init` 获取配置片段

`lsh init` 只打印配置指引，不会直接修改你的 Agent 配置文件（同时会在 `~/.lsh/filters/example.js` 生成一份自定义过滤脚本范例）：

```bash
lsh init
```

将输出的规则与 MCP 配置片段直接贴给你的 AI Agent（Antigravity、Claude Code、Codex、Cursor、Windsurf、Cline 等），让它自行添加到配置中即可。

### 2. 常用命令体验

```bash
# 一键获取项目快照（目录树 + 多语言代码符号骨架）
lsh ctx

# 一次调用完成多步探索
lsh batch "@tree src -d 2" "@grep TODO src" "@cat Cargo.toml:1-30"

# 并发运行多项检查（每步独立过滤与归档）
lsh batch --async "@run cargo fmt --check" "@run cargo test"

# 查看本机近期字节、调用轮次与 Token 节省统计
lsh stats -d 7

# 按 history_id 离线检索任意一次命令的完整原始日志
lsh history grep -C 2 "error" <history_id>
```

---

## 内置 MCP 服务器（`lsh mcp`）

`lsh mcp` 提供 **7 个正交的一级工具**，自带标准 MCP `ToolAnnotations`、统一过滤链、`history_id` 归档与 `lsh stats` 统计：

| 工具 | 用途 |
| --- | --- |
| `lsh_explore` | 只读工作区探索（默认 `ctx`，支持 `grep`、`find`、`cat`、`head`、`tail`、`ls`、`tree`、`map`、`stat`） |
| `lsh_batch` | 单次调用执行多步 `@directive` 批处理（支持串行或 `async: true` 并发） |
| `lsh_edit` | 单文件 UTF-8 原子编辑（支持 `old_text`/`new_text` 替换、`lines` 行范围替换与 `write` 整文件写入） |
| `lsh_patch` | 多文件 Unified Diff 原子校验与应用（`git apply --check` + 应用） |
| `lsh_fs` | 沙箱内文件与目录管理（`mkdir`、`cp`、`mv`、`rm`） |
| `lsh_run` | 执行 Shell 命令，自动降噪过滤并归档 `history_id` |
| `lsh_meta` | 查询服务 `status`、`stats` 统计、`history` 历史日志或记录 `feedback` 反馈 |

### 本地 stdio 模式（默认，零网络零鉴权）

```bash
lsh mcp --root /path/to/workspace [--readonly]
```

日志输出到 `stderr`，`stdout` 为纯 JSON-RPC 2.0。若 `--root` 指向工作区父目录（如 `C:/work`），调用工具时传入 `cwd`（绝对路径或相对路径）即可切换到目标子项目。

### 远程 Streamable HTTP + OAuth 2.1（`http` 完整版）

```bash
# 置于反向代理后（Caddy / Nginx / Cloudflare Tunnel 负责 HTTPS）
lsh mcp --http 0.0.0.0:8443 --root /path/to/workspace \
  --public-url https://lsh.example.com --trust-reverse-proxy

# 直接启用 TLS
lsh mcp --http 0.0.0.0:8443 --root /path/to/workspace \
  --public-url https://lsh.example.com --tls-cert fullchain.pem --tls-key privkey.pem
```

安全特性：
- **OAuth 2.1 + PKCE (`S256`) + 一次性配对密钥**：启动时开放 2 分钟配对窗口（无人值守重启可加 `--no-initial-handshake`），支持交互式 `wait_handshake` / `cancel` / `clients` / `revoke` 及离线 `lsh mcp clients list|revoke`。
- **可选外部 OIDC/JWKS**：支持 `--oidc-issuer`、`--oidc-audience`、`--oidc-jwks-url`、`--oauth-allow-sub`。
- **沙箱与细粒度权限**：3 个独立权限域（`lsh:read` / `lsh:exec` / `lsh:write`），拦截路径/符号链接逃逸，支持 `--exec-allow`/`--exec-deny` 命令策略、按 IP 限流与脱敏审计日志。

---

## 自定义输出过滤器（QuickJS 零 IO 沙箱）

所有命令输出统一流经一条按优先级排序的 QuickJS 过滤链（传 `--full` 可直通原始输出；传 `--grep`/`--tail`/`--head`/`--fuzzy` 可直接做视图筛选）：

- **覆盖优先级**：项目 `.lsh/filters/*.js` > 用户 `~/.lsh/filters/*.js` > 内置默认过滤器（`cargo`、`dotnet`、`go`、`node`、`python`、`jvm`、`cpp`、`powershell`、`builtin`、`default`）。
- **零 IO 沙箱**（单次 50 ms 超时），内置 5 个纯文本辅助函数：`lsh.grep`、`lsh.formatChunks`、`lsh.relpath`、`lsh.stripAnsi`、`lsh.truncate`。
- 运行 `lsh init` 即可在 `~/.lsh/filters/example.js` 查看带详细注释的完整范例脚本。

```bash
lsh filter test mytool.js --cmd "mytool build" --exit 1 --input sample.log
lsh filter install mytool.js [--local]
```

---

## 编译与发布打包

```bash
# 默认 http 完整版：CLI + stdio MCP + Streamable HTTP MCP + OAuth 2.1
cargo build --release

# stdio 本地精简版（约 1.9 MB）：CLI + stdio MCP + QuickJS（不含 HTTP/TLS 依赖）
cargo build --release --no-default-features
```

常用脚本：
- Windows 快速测试 + 编译 + 本地安装（`~/.local/bin/lsh.exe`）：`pwsh -NoProfile -File scripts/dev-win.ps1 -Test -Install`
- 全平台发布打包（`dist/*.zip` + `SHA256SUMS.txt`）：`pwsh -File scripts/release.ps1` 或 `./scripts/release.sh`

---

## 给 AI Agent 的提示词与 MCP 配置

根据你的 Agent 是否支持 MCP，二选一贴给它即可（也可随时运行 `lsh init` 打印）：

### 方案 A：MCP 模式（推荐，支持 MCP 的 Agent）

1. 添加 stdio MCP 服务器：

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

CLI 一行添加命令：

```bash
# Claude Code
claude mcp add lsh -- lsh mcp

# Codex CLI
codex mcp add lsh -- lsh mcp
```

2. 添加纯 MCP 规则：

```markdown
# lsh MCP Rules
- Prefer `lsh` MCP tools for workspace exploration, shell commands, and file edits.
- Batch 2+ read/check steps into a single `lsh_batch` call; use `lsh_explore` for a single read, `lsh_edit` for single-file edits, and `lsh_patch` for multi-file diffs.
- Output is automatically filtered and bounded; inspect archived logs via `lsh_meta(action="history", history_id="...")`, or pass `full: true` to bypass filtering.
- Record tool friction or bugs via `lsh_meta(action="feedback", message="<note>")`.
```

### 方案 B：纯 CLI 模式（[AGENT_USAGE.md](../AGENT_USAGE.md)，不挂 MCP 的 Agent）

```markdown
# lsh Agent Shell Rules
- Prefer `lsh` for fast local workspace exploration (`ctx`, `grep`, `find`, `cat`), batched multi-step calls (`batch`), denoised shell execution, and atomic diff patching (`patch`).
- Output is automatically filtered and bounded; follow the printed `history_id` hint to inspect archived logs, or pass `--full` to bypass filtering.
- Run `lsh --help` to list all commands, and `lsh help <cmd>` (or `lsh <cmd> --help`) for exact flags, defaults, and examples of any command.
- Hit friction or bugs? Log them via `lsh feedback "<note>"`.
```
