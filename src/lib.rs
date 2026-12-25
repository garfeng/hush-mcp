pub mod batch;
pub mod batch_dsl;
pub mod check;
pub mod chunks;
pub mod cli;
pub mod ctx;
pub mod denoise;
pub mod error;
pub mod feedback;
pub mod fs_ops;
pub mod help;
pub mod history;
pub mod init;
pub mod jsfilter;
pub mod map;
#[cfg(feature = "mcp")]
pub mod mcp;
#[cfg(not(feature = "mcp"))]
pub mod mcp_stub;
pub mod patch;
pub mod project;
pub mod sandbox;
pub mod shell;
pub mod stats;
pub mod types;
pub mod version;
pub mod view;

pub fn run(args: &[String]) -> i32 {
    cli::run_cli(args)
}
