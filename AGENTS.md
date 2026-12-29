# `hush` 仓库开发规范

## 0. 全程使用 `hush` MCP（Dogfooding 铁律）
- **禁止绕过 `hush`**：在工作区（`c:\work\lsh` 及沙箱根目录内）进行探索、读文件、改文件、写文件、运行测试/构建/Git 命令时，**必须全程使用 `hush` MCP 工具**（`exec` / `edit` / `write`），严禁回退到宿主内置的 shell / 文件读写工具（除非目标路径位于 `hush` MCP 沙箱根目录之外，如 `~/.gemini`、`~/.hush/debug` 等）。
- **善用 `hush` 快捷内置命令**：查结构优先 `ctx` / `map`，搜索用 `grep`，看代码用 `cat <path>:<start-end>`，避免用外部 shell 绕路，以便在开发过程中真实暴露并修复 `hush` 自身摩擦点。

## 1. 设计与改动前确认
- **唯一真数据源**：核心逻辑、参数定义与文档描述只维护一份，CLI / MCP stdio / MCP HTTP 三端统一复用。
- **通用单路径**：所有功能抽取通用核心逻辑一条路走通，严格依赖显式输入与标准协议（不做项目类型、编译命令或本地 Agent 配置的隐式推断）；若需大量分支特判才能勉强工作，先质疑需求本身是否合理。
- **改前展示三端输出**：改动前先向用户展示改动后的真实输出样例，覆盖 **CLI / MCP stdio / MCP HTTP** 三种模式（含正常输出、错误输出与边界契约），获确认后再改代码。

## 2. 文档边界
- **`AGENT_USAGE.md` 保持冻结**：仅在用户明确要求时修改；命令与参数说明直接维护在 `hush --help` 及工具/命令输出本身。

## 3. 构建、测试与交付
- **递增版本号**：每次代码改动后重新构建或安装前，递增 `Cargo.toml` 中的 `version`（`build.rs` 会自动附加 `+YYYYMMDD` 构建日期）。
- **双版本零警告通过**：默认特性（`mcp-http`）与 `--no-default-features`（`stdio`）的构建和测试均须零警告通过。
  - Windows 本地测试、构建并安装：`pwsh -NoProfile -File scripts/dev-win.ps1 -Test -Install`
  - 多平台打包：`pwsh -NoProfile -File scripts/release.ps1`（Linux/macOS：`./scripts/release.sh`）
- **自动提交**：测试通过、版本号更新完成后，自动 `git add` 并 `git commit` 全部相关修改，附清晰提交信息。

## 4. 使用 OpenCode 分析 Debug 日志

### 踩坑清单（必守）
- **必须关闭 `stdin`（`stdin=subprocess.DEVNULL`）**：在 Windows PowerShell / 非交互子进程中直接调用 `opencode run`，若不关闭 `stdin` 会无限期挂起且无输出；统一通过 Python `subprocess.run(["opencode.cmd", "run", ...], stdin=subprocess.DEVNULL, ...)` 调用。
- **必须附带 `--auto --archived --format json -m <provider/model>`**：缺 `--auto` 会卡权限确认；缺 `--archived` 会污染 `opencode session list`；`--format json` 可稳定流式输出并解析 `type == "text"` 事件。
- **先压缩再附文件，禁止让 OpenCode 自行调工具**：先运行 `python scripts/analyze_debug.py --latest <N>`（或 `--file <jsonl>`）生成紧凑摘要，通过 `-f <digest>` 传入，并在提示词中明确**禁止调用任何工具**，避免长日志撑爆上下文或触发工具权限卡顿；切勿将多行大文本直接拼进 PowerShell 参数（易被引号/转义破坏）。
- **聚焦增量日志**：仅传入上次分析后的新增 session / seq，避免把已修复的历史问题重复计入待办。
- **读取历史导出注意**：`opencode session export <id>` 的助手正文位于 `messages[i].content[]`（`type == "text"` / `"reasoning"`），而非 `messages[i].text`。

### 标准调用命令与复用提示词
```powershell
python -c "
import subprocess, pathlib
digest = pathlib.Path('debug_digest.txt')
out = pathlib.Path('opencode_analysis.jsonl')
digest.write_text(subprocess.check_output(['python', 'scripts/analyze_debug.py', '--latest', '2'], text=True, encoding='utf-8'), encoding='utf-8')
prompt = '请直接基于附件中的最新 hush MCP 调试日志摘要（禁止调用任何工具，直接输出分析报告），重点关注尚未修复的新增行为，按 P0 致命 / P1 高频摩擦 / P2 小瑕疵 整理出所有异常行为、过滤器误伤、工具报错、模型绕路/重试摩擦点，每条附 session 名、seq 与具体可落地的改进建议。'
with out.open('w', encoding='utf-8') as f:
    subprocess.run(['opencode.cmd', 'run', '--auto', '--archived', '--format', 'json', '-m', 'minimax-cn-coding-plan/DeepSeek-Flash', '-f', str(digest), prompt], stdin=subprocess.DEVNULL, stdout=f, stderr=subprocess.STDOUT, timeout=180, check=True)
"
```
