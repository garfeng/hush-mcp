//! Central software metadata and version source of truth for `hush`.
//!
//! Convention (see `AGENTS.md`):
//! - Before every rebuild / reinstall after code changes, bump `version` in `Cargo.toml`.
//! - `build.rs` automatically appends the compile date (`+YYYYMMDD`) to produce `CLI_VERSION`,
//!   which is embedded in `hush --version`, `hush status`, MCP `serverInfo.version`, and
//!   `~/.hush/feedback.jsonl` (`hush_version`) so pre-fix and post-fix builds are distinguishable.

pub const APP_NAME: &str = "hush";
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const BUILD_DATE: &str = env!("HUSH_BUILD_DATE");
pub const CLI_VERSION: &str = env!("HUSH_FULL_VERSION");
pub const REPO_URL: &str = "https://github.com/garfeng/hush-mcp";
pub const ISSUES_URL: &str = "https://github.com/garfeng/hush-mcp/issues";
