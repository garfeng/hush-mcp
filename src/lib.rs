pub mod args;
pub mod batch;
pub mod batch_dsl;
pub mod chunks;
pub mod cli;
pub mod ctx;
pub mod denoise;
pub mod error;
pub mod feedback;
pub mod fs_ops;
pub mod history;
pub mod init;
pub mod jobs;
pub mod jsfilter;
pub mod map;
pub mod mcp;
pub mod patch;
pub mod sandbox;
pub mod shell;
pub mod stats;
pub mod symbols;
pub mod types;
pub mod version;
pub mod view;

pub fn run(args: &[String]) -> i32 {
    cli::run_cli(args)
}
