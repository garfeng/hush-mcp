#![cfg(not(feature = "mcp"))]

use crate::error::ApiError;
use crate::types::ExecContext;

pub fn run_mcp_cli(ctx: &ExecContext, _args: &[String]) -> i32 {
    ctx.fail_error(&ApiError::usage(
        "this lsh binary was built without MCP server support (nomcp); install the full build to use 'lsh mcp'",
    ))
}
