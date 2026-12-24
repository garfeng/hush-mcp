//! Central software metadata and version source of truth for `lsh`.
//!
//! Convention (see `AGENTS.md`):
//! - Before every rebuild / reinstall after code changes, bump `version` in `Cargo.toml`.
//! - `build.rs` automatically appends the compile date (`+YYYYMMDD`) to produce `CLI_VERSION`,
//!   which is embedded in `lsh --version`, `lsh status`, MCP `serverInfo.version`, and
//!   `~/.lsh/feedback.jsonl` (`lsh_version`) so pre-fix and post-fix builds are distinguishable.

pub const APP_NAME: &str = "lsh";
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const BUILD_DATE: &str = env!("LSH_BUILD_DATE");
pub const CLI_VERSION: &str = env!("LSH_FULL_VERSION");
pub const REPO_URL: &str = "https://github.com/garfeng/lsh";
pub const ISSUES_URL: &str = "https://github.com/garfeng/lsh/issues";
