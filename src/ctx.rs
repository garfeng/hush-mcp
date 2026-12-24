use crate::error::ApiError;
use crate::fs_ops::tree_dir;
use crate::map::build_repo_map;
use crate::project::detect_project;
use crate::types::ExecContext;
use serde_json::{json, Value};
use std::fs;

const KEY_FILES: &[&str] = &[
    "Cargo.toml",
    "go.mod",
    "package.json",
    "pyproject.toml",
    "CMakeLists.txt",
    "Makefile",
    "README.md",
    "AGENTS.md",
    ".lsh.toml",
];

pub fn build_workspace_ctx(
    ctx: &ExecContext,
    raw_path: &str,
    depth: usize,
    max_entries: usize,
    include_map: bool,
) -> Result<(String, Value), ApiError> {
    let root = ctx.resolve_path(raw_path)?;
    if !root.exists() {
        return Err(ApiError::not_found(format!(
            "path not found: {}",
            root.display()
        )));
    }
    let d = if depth == 0 { 2 } else { depth };
    let cap = if max_entries == 0 { 120 } else { max_entries };

    let project = detect_project(&root);
    let (tree_text, tree_json) = tree_dir(ctx, raw_path, d, cap, false)?;

    let mut key_files = Vec::new();
    for kf in KEY_FILES {
        let p = root.join(kf);
        if p.is_file() {
            let size = fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
            key_files.push(json!({ "name": kf, "size": size }));
        }
    }

    let mut out = String::new();
    out.push_str(&format!("workspace: {}\n", root.display()));
    if let Some(proj) = &project {
        out.push_str(&format!(
            "project: {} (manifest={}, build=`{}`, test=`{}`)\n",
            proj.kind, proj.manifest, proj.build_cmd, proj.test_cmd
        ));
    }
    if !key_files.is_empty() {
        let names: Vec<&str> = key_files
            .iter()
            .filter_map(|v| v.get("name").and_then(|n| n.as_str()))
            .collect();
        out.push_str(&format!("key_files: {}\n", names.join(", ")));
    }
    out.push_str("\n[tree]\n");
    out.push_str(&tree_text);

    let mut map_json = Value::Null;
    if include_map {
        if let Ok((map_text, mj)) = build_repo_map(ctx, raw_path, 30, 20) {
            out.push_str("\n[map]\n");
            out.push_str(&map_text);
            map_json = mj;
        }
    }

    Ok((
        out,
        json!({
            "workspace": root.display().to_string(),
            "project": project.map(|p| json!({
                "kind": p.kind,
                "manifest": p.manifest,
                "build_cmd": p.build_cmd,
                "test_cmd": p.test_cmd,
            })),
            "key_files": key_files,
            "tree": tree_json,
            "map": map_json,
        }),
    ))
}
