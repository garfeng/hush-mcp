# `hush` — 为 AI 编程 Agent 降噪、省 Token、减轮数

[English](../README.md) | 简体中文

面向 AI 编程 Agent 的输出降噪与代码定位工具：**可编程日志过滤**、**噪音自动压缩**，以及**一步直达目标的符号感知 `grep`** —— 全部集成在一个零依赖单文件里（CLI + 3 工具 MCP 服务器）。

---

## 真实节省效果

以下为本机真实开发 30 天的实测统计（`hush stats -d 30`）：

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

外部构建与测试命令输出平均压掉 **85.8%**（`pwsh` 省 **91.4%**、`cargo` 省 **81.1%**），同时完整保留报错与关键摘要；原始全文自动归档到 6 位 `history_id`，随时按需回查，永不丢信息。

### 10 轮 A/B 交替实测（仅自带工具 vs 仅 `hush` MCP）

真实 `.NET` / Native 互操作算法库（643 单元测试，26 失败 → 643/643 全绿；`OpenCode` `build` 模式 + `DeepSeek-V4.1-Flash`；10 轮 A/B 交替共 20 次，锁定测试集）。完整 20 次逐轮数据（英文）：[benchmarks/real-world-dotnet-10rounds.md](../benchmarks/real-world-dotnet-10rounds.md)。

| Metric | Built-in Mean (A) | `hush` Mean (B) | Mean Delta | Median Delta |
| --- | ---: | ---: | ---: | ---: |
| **Grand Total Tokens** | 6,347,642 | **4,423,836** | **-30.3%** | **-11.9%** |
| **Uncached Input** | 178,574 | **133,748** | **-25.1%** | **-24.6%** |
| **Final Context Window** | 217,953 | **170,657** | **-21.7%** | **-23.4%** |
| **Wall-Clock Time** | 386.8s | **318.3s** | **-17.7%** | **-2.9%** |
| **Input Cost (USD, Peak)** | $0.0904 | **$0.0657** | **-27.3%** | **-22.4%** |
| **Total Cost (USD, Peak)** | $0.1354 | **$0.1075** | **-20.6%** | **-7.8%** |

---

## 为什么用 `hush`？

- **可编程输出过滤与降噪，直省 80%+ 构建/测试噪音**：所有命令输出统一流经按优先级排序的 QuickJS 过滤链与可配置字符预算（`--max-chars` / `--max-total-chars`），剥离进度条和冗余日志、精准留存诊断信息；原始全文随时可用 `history grep|cat|tail|full <id>` 离线检索。
- **符号感知的一步 `grep`，大幅减少读文件轮数**：内置多语言 JS 符号插件（`rs`、`cs`、`py`、`go`、`ts`、`cpp`、`md`），支持 `-k def|ref|fn|struct|class|ns`。命中 1~2 处定义时直接展开完整函数/结构体，命中多处时自动按文件紧凑折叠，避免 Agent“先 grep 再反复 cat”的无效往返。
- **语言无关内核 + JS 双插件体系**：Rust 内核零编程语言硬编码，输出过滤器（`filters/*.js`）与符号提取器（`symbols/*.js`）全部用沙箱 JS 编写，支持项目级（`.hush/`）与用户级（`~/.hush/`）热覆盖。
- **单文件、零依赖、3 工具极简接入**：
  - **`stdio` 本地精简版（约 2.0 MB）**：CLI + 本地 stdio MCP 服务器 + QuickJS 过滤与符号引擎。
  - **`http` 完整版（约 3.8 MB，默认）**：在本地版基础上增加远程 Streamable HTTP MCP + OAuth 2.1 + TLS。
  - 工作区护栏：`--root` 路径边界沙箱、`--readonly` 只读模式、UTF-8 原子编辑与 `--exec-allow` / `--exec-deny` 命令策略。

---

## 一句话安装（交给你的 AI Agent 自动完成）

直接把下面这句话发给你的 AI Agent（Antigravity、Claude Code、Codex、Cursor、Windsurf、Cline 等）：

```text
请帮我从 https://github.com/garfeng/hush-mcp 安装 hush（下载适合本机系统与架构的最新 release 或本地编译并加入 PATH），然后运行 `hush init`，把输出的系统规则和 stdio MCP 服务器配置添加到你自己的配置中。
```

---

## 快速上手

### 1. 运行 `hush init`

`hush init` 仅打印配置指引（不会改动你的 Agent 配置文件），并自动在 `~/.hush/filters/example.js` 和 `~/.hush/symbols/example.js` 生成过滤与符号插件模板：

```bash
hush init
```

将输出的规则与 MCP 配置片段直接贴给你的 AI Agent 即可。

### 2. 常用命令体验

```bash
# 符号感知搜索：直接展开匹配的代码定义，或按类型筛选
hush grep -k def "fn main" src/ tests/

# 一键获取项目快照（目录树 + 多语言符号骨架）
hush ctx

# 直接执行命令链（支持 && / | / >，无需经过 PowerShell）
hush "cargo fmt --check && cargo test"

# 查看本机近期字节与调用轮次节省统计
hush stats -d 30

# 按 6 位 history_id 离线检索任意一次命令的完整原始日志
hush history grep -C 2 "error" <history_id>
```

---

## 内置 MCP 服务器（`hush mcp`）

`hush mcp` 提供 **3 个正交工具**，自带标准 MCP `ToolAnnotations`、零转义 `argv` 执行、按需 `--help`、统一降噪、`history_id` 归档与 `stats` 统计：

| 工具 | 用途 |
| --- | --- |
| `exec` | 通过零转义 `argv` 运行 POSIX 内置命令、hush 专属命令（`ctx`/`map`/`tree`/`history`/`stats`/`jobs`/`feedback`/`help`）或任意外部命令（支持独立操作符 `&&`/`||`/`;`/`|`/`>`/`>>`/`2>&1`/`KEY=VAL`；无参或 `["help"]` 查目录，`["<cmd>", "--help"]` 查选项） |
| `edit` | 现有文件精准局部替换或行范围编辑（单点替换与原子批量 `edits[]`） |
| `write` | 沙箱内新建、覆盖或追加文件 |

### 本地 stdio 模式（默认，零网络零鉴权）

```bash
# 10 KB 严格落盘型客户端（如 Antigravity）
hush mcp --root /path/to/workspace --max-chars 9216 --max-total-chars 9216

# 大窗口宽松型客户端（如 OpenCode / Claude Code / Codex / Cursor）
hush mcp --root /path/to/workspace --max-chars 20480 --max-total-chars 51200
```

日志输出到 `stderr`，`stdout` 为纯 JSON-RPC 2.0。若 `--root` 指向工作区父目录（如 `C:/work`），调用工具时传入 `cwd`（或执行 `exec(argv=["cd", "..."])`）即可切换子项目。

- **输出字符预算推荐**：`--max-chars`（默认 `16384`）限制单步内联输出，`--max-total-chars`（默认 `0` 不限）限制单次 MCP 调用总字符数。超过 10 KB 会强制落盘的客户端建议设为 `9216 / 9216`，宽松型客户端建议设为 `20480 / 51200`。
- **用户沙箱配置（`~/.hush/config.json`）**：首次启动或 `hush init` 时自动生成，支持 `sandbox.allow_all`（默认 `false`）、`sandbox.allow_dirs`（默认 `["$TEMP"]`）与 `sandbox.deny_dirs`（最高优先级拒绝列表，即使 `allow_all: true` 也会强制拦截）。

### 远程 Streamable HTTP + OAuth 2.1（`http` 完整版）

```bash
# 置于反向代理后（Caddy / Nginx / Cloudflare Tunnel 负责 HTTPS）
hush mcp --http 0.0.0.0:8443 --root /path/to/workspace \
  --public-url https://hush.example.com --trust-reverse-proxy

# 直接启用 TLS
hush mcp --http 0.0.0.0:8443 --root /path/to/workspace \
  --public-url https://hush.example.com --tls-cert fullchain.pem --tls-key privkey.pem
```

支持 OAuth 2.1 + PKCE (`S256`) + 一次性配对密钥、可选外部 OIDC/JWKS（`--oidc-issuer` / `--oidc-jwks-url`）、3 个独立权限域（`hush:read` / `hush:exec` / `hush:write`）、符号链接逃逸拦截、按 IP 限流与脱敏审计日志。

---

## 自定义过滤器与符号插件（QuickJS 零 IO 沙箱）

输出过滤与符号提取均运行在常驻零 IO QuickJS 沙箱中，采用相同的三级覆盖优先级：

- **输出过滤器**（`.hush/filters/*.js` > `~/.hush/filters/*.js` > 内置 `cargo`、`dotnet`、`go`、`node`、`python`、`jvm`、`cpp`、`powershell`、`builtin`、`default`）：
  - 内置 5 个纯文本辅助函数：`hush.grep`、`hush.formatChunks`、`hush.relpath`、`hush.stripAnsi`、`hush.truncate`。
  - 范例模板：`~/.hush/filters/example.js`（由 `hush init` 自动生成）。
  - 本地测试与安装：
    ```bash
    hush filter test mytool.js --cmd "mytool build" --exit 1 --input sample.log
    hush filter install mytool.js [--local]
    ```
- **符号插件**（`.hush/symbols/*.js` > `~/.hush/symbols/*.js` > 内置 `rs`、`cs`、`py`、`go`、`ts`、`cpp`、`md`）：
  - 驱动 `grep` 定义/引用识别展开、`map` 与 `ctx`。
  - 范例模板：`~/.hush/symbols/example.js`（由 `hush init` 自动生成）。

---

## 编译与发布打包

```bash
# 默认 http 完整版：CLI + stdio MCP + Streamable HTTP MCP + OAuth 2.1
cargo build --release

# stdio 本地精简版（约 2.0 MB）：CLI + stdio MCP + QuickJS（不含 HTTP/TLS 依赖）
cargo build --release --no-default-features
```

常用脚本：
- Windows 快速测试 + 编译 + 本地安装（`~/.local/bin/hush.exe`）：`pwsh -NoProfile -File scripts/dev-win.ps1 -Test -Install`
- 全平台发布打包（`dist/*.zip` + `SHA256SUMS.txt`）：`pwsh -File scripts/release.ps1` 或 `./scripts/release.sh`

---

## 给 AI Agent 的提示词与 MCP 配置

完整配置指引统一维护在 [AGENT_USAGE.md](../AGENT_USAGE.md)（包含 MCP 模式与纯 CLI 模式，也可随时运行 `hush init` 或 `hush agent-guide` 打印）。
