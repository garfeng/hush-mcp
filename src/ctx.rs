use crate::error::ApiError;
use crate::fs_ops::tree_dir;
use crate::map::build_repo_map;
use crate::types::ExecContext;
use serde_json::{json, Value};

pub fn build_workspace_ctx(
    ctx: &ExecContext, raw_path: &str, depth: usize, max_entries: usize, include_map: bool,
) -> Result<(String, Value), ApiError> {
    let root = ctx.resolve_existing(raw_path)?;
    let (d, cap) = (if depth == 0 { 2 } else { depth }, if max_entries == 0 { 120 } else { max_entries });
    let (tree_text, tree_json) = tree_dir(ctx, raw_path, d, cap, false)?;

    let mut out = format!("workspace: {}\n\n[tree]\n{}", root.display(), tree_text);
    let mut map_json = Value::Null;
    if include_map {
        if let Ok((map_text, mj)) = build_repo_map(ctx, raw_path, 30, 20) {
            out.push_str("\n[map]\n");
            out.push_str(&map_text);
            map_json = mj;
        }
    }
    Ok((out, json!({ "workspace": root.display().to_string(), "tree": tree_json, "map": map_json })))
}
