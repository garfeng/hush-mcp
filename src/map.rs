use crate::chunks::{normalize_lines, split_normalized_lines};
use crate::error::ApiError;
use crate::fs_ops::{is_ignored_dir_name, rel_display, GitIgnoreRules, DEFAULT_WALK_DEPTH};
use crate::symbols::extract_symbols_for_lines;
use crate::types::ExecContext;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

#[derive(Debug, Clone)]
pub struct SymbolEntry {
    pub kind: String,
    pub level: usize,
    pub line: usize,
    pub end_line: usize,
    pub signature: String,
}

pub fn extract_file_symbols_with_total(cwd: &Path, path: &Path, max_per_file: usize) -> (Vec<SymbolEntry>, usize) {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if ext.is_empty() {
        return (Vec::new(), 0);
    }
    // Check size BEFORE reading into RAM!
    if fs::metadata(path).map(|m| m.len()).unwrap_or(u64::MAX) > 2 * 1024 * 1024 {
        return (Vec::new(), 0);
    }
    let Ok(bytes) = fs::read(path) else {
        return (Vec::new(), 0);
    };
    if bytes.iter().take(4096).any(|&b| b == 0) {
        return (Vec::new(), 0);
    }
    let content = String::from_utf8_lossy(&bytes);
    let norm = normalize_lines(&content);
    let lines = split_normalized_lines(&norm);
    let path_disp = rel_display(cwd, path);
    let extracted = extract_symbols_for_lines(cwd, &path_disp, &ext, &lines);
    if !extracted.has_plugin || extracted.symbols.is_empty() {
        return (Vec::new(), 0);
    }
    let total = extracted.symbols.len();
    let entries = extracted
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
        .collect();
    (entries, total)
}

pub fn extract_file_symbols_with_cwd(cwd: &Path, path: &Path, max_per_file: usize) -> Vec<SymbolEntry> {
    extract_file_symbols_with_total(cwd, path, max_per_file).0
}

pub fn extract_file_symbols(path: &Path, max_per_file: usize) -> Vec<SymbolEntry> {
    let cwd = path.parent().unwrap_or_else(|| Path::new("."));
    extract_file_symbols_with_cwd(cwd, path, max_per_file)
}

fn is_doc_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "md" | "markdown" | "mdx"))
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

    let (mut text, mut json_files, mut included) = (String::new(), Vec::new(), 0usize);
    let mut truncated = false;

    let mut visit = |p: &Path, is_symlink: bool| -> bool {
        if !ctx.allows_entry(p, is_symlink) {
            return false;
        }
        let (syms, total_syms) = extract_file_symbols_with_total(&base_cwd, p, sym_cap);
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
        let sym_truncated = total_syms > syms.len();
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
        if sym_truncated {
            text.push_str(&format!(
                "  ... [capped at {} of {} symbols; pass --max-symbols N]\n",
                sym_arr.len(),
                total_syms
            ));
        }
        let mut file_obj = json!({ "file": rel, "symbols": sym_arr });
        if sym_truncated {
            file_obj["total_symbols"] = json!(total_syms);
            file_obj["symbols_truncated"] = json!(true);
        }
        json_files.push(file_obj);
        false
    };

    const MAX_MAP_FILES_SCANNED: usize = 10_000;
    if root.is_file() {
        visit(&root, false);
    } else {
        let gitignore = GitIgnoreRules::from_root(&root);
        let mut scanned = 0usize;
        let mut scan_truncated = false;
        let (mut code_candidates, mut doc_candidates): (Vec<(PathBuf, bool)>, Vec<(PathBuf, bool)>) =
            (Vec::new(), Vec::new());
        for entry in WalkDir::new(&root)
            .max_depth(DEFAULT_WALK_DEPTH)
            .sort_by_file_name()
            .into_iter()
            .filter_entry(|e| {
                if e.depth() == 0 {
                    return true;
                }
                let name = e.file_name().to_string_lossy();
                if name.starts_with('.') {
                    return false;
                }
                let is_dir = e.file_type().is_dir();
                if is_dir && is_ignored_dir_name(&name) {
                    return false;
                }
                let rel = rel_display(&root, e.path());
                !gitignore.is_ignored(&rel, &name, is_dir)
            })
            .flatten()
            .filter(|e| e.file_type().is_file())
        {
            scanned += 1;
            if scanned > MAX_MAP_FILES_SCANNED {
                scan_truncated = true;
                break;
            }
            let p = entry.path().to_path_buf();
            let is_sym = entry.file_type().is_symlink();
            if is_doc_extension(&p) {
                doc_candidates.push((p, is_sym));
            } else {
                code_candidates.push((p, is_sym));
            }
        }
        for (p, is_sym) in code_candidates.into_iter().chain(doc_candidates) {
            if visit(&p, is_sym) {
                break;
            }
        }
        if scan_truncated {
            truncated = true;
        }
    }

    if text.is_empty() {
        text.push_str("(no code symbols found)\n");
    } else if truncated {
        text.push_str(&format!(
            "... [map capped at {} files; narrow path or pass --max-files N]\n",
            file_cap
        ));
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
