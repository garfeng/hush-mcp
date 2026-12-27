# `hush` 仓库开发规范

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
