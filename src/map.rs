use crate::chunks::{normalize_lines, split_normalized_lines};
use crate::error::ApiError;
use crate::fs_ops::{entry_within_sandbox, is_ignored_dir_name, rel_display, DEFAULT_WALK_DEPTH};
use crate::sandbox::resolve_real_path;
use crate::symbols::extract_symbols_for_lines;
use crate::types::ExecContext;
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use walkdir::WalkDir;

#[derive(Debug, Clone)]
pub struct SymbolEntry {
    pub kind: String,
    pub level: usize,
    pub line: usize,
    pub end_line: usize,
    pub signature: String,
}

pub fn extract_file_symbols_with_cwd(cwd: &Path, path: &Path, max_per_file: usize) -> Vec<SymbolEntry> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if ext.is_empty() {
        return Vec::new();
    }
    // Check size BEFORE reading into RAM!
    if fs::metadata(path).map(|m| m.len()).unwrap_or(u64::MAX) > 2 * 1024 * 1024 {
        return Vec::new();
    }
    let Ok(bytes) = fs::read(path) else {
        return Vec::new();
    };
    if bytes.iter().take(4096).any(|&b| b == 0) {
        return Vec::new();
    }
    let content = String::from_utf8_lossy(&bytes);
    let norm = normalize_lines(&content);
    let lines = split_normalized_lines(&norm);
    let path_disp = rel_display(cwd, path);
    let extracted = extract_symbols_for_lines(cwd, &path_disp, &ext, &lines);
    if !extracted.has_plugin || extracted.symbols.is_empty() {
        return Vec::new();
    }
    extracted
        .symbols
        .into_iter()
        .take(max_per_file)
        .map(|s| SymbolEntry {
            kind: s.kind,
            level: s.level,
            line: s.line,
            end_line: s.end_line,
            signature: s.signature,
        })
        .collect()
}

pub fn extract_file_symbols(path: &Path, max_per_file: usize) -> Vec<SymbolEntry> {
    let cwd = path.parent().unwrap_or_else(|| Path::new("."));
    extract_file_symbols_with_cwd(cwd, path, max_per_file)
}

pub fn build_repo_map(
    ctx: &ExecContext,
    raw_path: &str,
    max_files: usize,
    max_symbols_per_file: usize,
) -> Result<(String, Value), ApiError> {
    let root = ctx.resolve_existing(raw_path)?;
    let file_cap = if max_files == 0 { 80 } else { max_files };
    let sym_cap = if max_symbols_per_file == 0 { 40 } else { max_symbols_per_file };
    let base_cwd = ctx.effective_cwd();
    let canon_sb = ctx.sandbox_root.as_deref().map(resolve_real_path);

    let (mut text, mut json_files, mut included) = (String::new(), Vec::new(), 0usize);
    let mut truncated = false;

    let mut visit = |p: &Path, is_symlink: bool| -> bool {
        if !entry_within_sandbox(canon_sb.as_deref(), p, is_symlink) {
            return false;
        }
        let syms = extract_file_symbols_with_cwd(&base_cwd, p, sym_cap);
        if syms.is_empty() {
            return false;
        }
        if included >= file_cap {
            truncated = true;
            return true;
        }
        included += 1;
        let rel = if root.is_file() {
            p.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.display().to_string())
        } else {
            rel_display(&root, p)
        };
        text.push_str(&format!("{}:\n", rel));
        let sym_arr: Vec<Value> = syms
            .into_iter()
            .map(|s| {
                text.push_str(&format!("  L{}-L{} [{}]: {}\n", s.line, s.end_line, s.kind, s.signature));
                json!({
                    "line": s.line,
                    "end_line": s.end_line,
                    "kind": s.kind,
                    "level": s.level,
                    "signature": s.signature
                })
            })
            .collect();
        json_files.push(json!({ "file": rel, "symbols": sym_arr }));
        false
    };

    const MAX_MAP_FILES_SCANNED: usize = 10_000;
    if root.is_file() {
        visit(&root, false);
    } else {
        let mut scanned = 0usize;
        for entry in WalkDir::new(&root)
            .max_depth(DEFAULT_WALK_DEPTH)
            .sort_by_file_name()
            .into_iter()
            .filter_entry(|e| {
                !(e.depth() > 0 && e.file_type().is_dir() && is_ignored_dir_name(&e.file_name().to_string_lossy()))
            })
            .flatten()
            .filter(|e| e.file_type().is_file())
        {
            scanned += 1;
            if scanned > MAX_MAP_FILES_SCANNED {
                truncated = true;
                break;
            }
            if visit(entry.path(), entry.file_type().is_symlink()) {
                break;
            }
        }
    }

    if text.is_empty() {
        text.push_str("(no code symbols found)\n");
    } else if truncated {
        if ctx.opts.mcp_mode {
            text.push_str(&format!(
                "... [map capped at {} files; narrow path or pass max_files=N]\n",
                file_cap
            ));
        } else {
            text.push_str(&format!(
                "... [map capped at {} files; narrow path or pass --max-files N]\n",
                file_cap
            ));
        }
    }
    Ok((
        text,
        json!({
            "root": root.display().to_string(),
            "file_count": json_files.len(),
            "truncated": truncated,
            "files": json_files
        }),
    ))
}
