# Repository Conventions for AI Agents (`lsh`)

## 1. Mandatory Version Bump & Build Date Suffix
- **Every time you rebuild or reinstall `lsh` after code changes, you MUST bump `version` in `Cargo.toml`** (e.g., patch bump `2.0.1` -> `2.0.2`).
- Software metadata lives in `src/version.rs` and `build.rs`. `build.rs` automatically appends the compile date suffix (`+YYYYMMDD`) to form `CLI_VERSION` (e.g., `2.0.1+20261224`), which is reported by `lsh --version`, `lsh status`, MCP `serverInfo.version`, and `~/.lsh/feedback.jsonl` (`lsh_version`).
- Why: when reviewing user/agent feedback logs in `~/.lsh/feedback.jsonl`, the version + build date immediately identifies whether an issue occurred before or after a fix was built and installed.

## 2. Build, Test & Install Workflow
- Windows fast dev test + release build + local install (`~/.local/bin/lsh.exe`):
  `pwsh -NoProfile -File scripts/dev-win.ps1 -Test -Install`
- Multi-platform release packaging (`dist/*.zip` + `SHA256SUMS.txt`):
  `pwsh -NoProfile -File scripts/release.ps1` (or `./scripts/release.sh` on Linux/macOS)
- Both default (`mcp-http` / full HTTP+stdio) and local (`--no-default-features` / stdio) builds/tests must pass with zero warnings.

## 3. Evergreen Agent Guide Freeze
- **`AGENT_USAGE.md` 已固化为常青场景版，除非用户明确要求，禁止修改。**（具体命令与参数说明只更新在 `lsh --help` 或命令输出本身。）

## 4. Mandatory Auto-Commit After Changes
- **修改任何功能、重构或修完任何 Bug 后（在测试通过、版本号递增完成后），必须自动 `git add` 并 `git commit` 提交全部相关修改**，附上清晰准确的提交信息，禁止把已完成的工作遗留在未提交状态。

## 5. Core Engineering Principles (开发核心原则)
- **全仓唯一真数据源（Single Source of Truth）**：同样的逻辑禁止写第二次；三端（CLI / MCP stdio / MCP HTTP）必须共用同一套核心处理逻辑、参数定义与文档描述，禁止各写一套或分叉维护。
- **一条路走通，禁止猜测与特判堆砌**：
  - 禁止猜测项目类型、编译命令或本地 Agent 的配置方法。
  - 禁止写大量 `switch/case` 或 `if/else` 来硬编码各种特殊情况；所有功能必须抽取通用核心逻辑、一条路走通。
  - 如果一个功能必须靠大量特殊分支才能工作，先停下来反思：该功能是否从根子上就走偏了、是否真的有必要提供。
- **改动前先展示三端输出样例**：做出任何改动前，必须先向用户说明改动后会产生的真实输出样例，并明确涵盖 **3 种模式（CLI / MCP stdio / MCP HTTP）** 下的输出表现（含正常输出、错误输出与边界契约），获确认后再动手改代码。
