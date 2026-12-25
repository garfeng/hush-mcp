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
