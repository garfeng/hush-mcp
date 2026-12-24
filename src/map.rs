use crate::error::ApiError;
use crate::fs_ops::{is_ignored_dir_name, rel_display};
use crate::types::ExecContext;
use regex_lite::Regex;
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::sync::OnceLock;
use walkdir::WalkDir;

#[derive(Debug, Clone)]
pub struct SymbolEntry {
    pub line: usize,
    pub signature: String,
}

fn lang_regexes(ext: &str) -> Option<&'static Vec<Regex>> {
    match ext {
        "rs" => {
            static RE: OnceLock<Vec<Regex>> = OnceLock::new();
            Some(RE.get_or_init(|| {
                vec![
                    Regex::new(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:unsafe\s+)?(?:const\s+)?fn\s+\w+").unwrap(),
                    Regex::new(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:struct|enum|trait|type|mod)\s+\w+").unwrap(),
                    Regex::new(r"^\s*impl(?:<[^>]*>)?\s+[\w:<>]+").unwrap(),
                ]
            }))
        }
        "go" => {
            static RE: OnceLock<Vec<Regex>> = OnceLock::new();
            Some(RE.get_or_init(|| {
                vec![
                    Regex::new(r"^func\s+(?:\([^)]*\)\s*)?\w+\s*\(").unwrap(),
                    Regex::new(r"^type\s+\w+\s+(?:struct|interface|func|\[|\w)").unwrap(),
                ]
            }))
        }
        "py" => {
            static RE: OnceLock<Vec<Regex>> = OnceLock::new();
            Some(RE.get_or_init(|| {
                vec![
                    Regex::new(r"^\s*(?:async\s+)?def\s+\w+\s*\(").unwrap(),
                    Regex::new(r"^\s*class\s+\w+").unwrap(),
                ]
            }))
        }
        "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" => {
            static RE: OnceLock<Vec<Regex>> = OnceLock::new();
            Some(RE.get_or_init(|| {
                vec![
                    Regex::new(r"^\s*(?:export\s+)?(?:default\s+)?(?:async\s+)?function\s+\w+").unwrap(),
                    Regex::new(r"^\s*(?:export\s+)?(?:abstract\s+)?(?:class|interface|type|enum)\s+\w+").unwrap(),
                    Regex::new(r"^\s*(?:export\s+)?(?:const|let)\s+\w+\s*=\s*(?:async\s+)?\(").unwrap(),
                ]
            }))
        }
        "cs" | "java" | "kt" => {
            static RE: OnceLock<Vec<Regex>> = OnceLock::new();
            Some(RE.get_or_init(|| {
                vec![
                    Regex::new(r"^\s*(?:public|private|protected|internal|static|sealed|abstract|partial|override|async|virtual|\s)*(?:class|struct|interface|record|enum|namespace)\s+\w+").unwrap(),
                    Regex::new(r"^\s*(?:public|private|protected|internal)\s+(?:static\s+)?(?:async\s+)?[\w<>\[\]?,\s]+\s+\w+\s*\(").unwrap(),
                ]
            }))
        }
        "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "hh" => {
            static RE: OnceLock<Vec<Regex>> = OnceLock::new();
            Some(RE.get_or_init(|| {
                vec![
                    Regex::new(r"^\s*(?:template\s*<[^>]*>\s*)?(?:class|struct|enum|namespace)\s+\w+").unwrap(),
                    Regex::new(r"^[A-Za-z_][\w:*&<>\s]+\s+\w+\s*\([^;]*\)\s*(?:const\s*)?(?:\{|$)").unwrap(),
                ]
            }))
        }
        _ => None,
    }
}

pub fn extract_file_symbols(path: &Path, max_per_file: usize) -> Vec<SymbolEntry> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let Some(res) = lang_regexes(&ext) else {
        return Vec::new();
    };
    let Ok(bytes) = fs::read(path) else {
        return Vec::new();
    };
    if bytes.len() > 2 * 1024 * 1024 || bytes.iter().take(4096).any(|&b| b == 0) {
        return Vec::new();
    }
    let content = String::from_utf8_lossy(&bytes);
    let mut out = Vec::new();
    for (idx, raw) in content.lines().enumerate() {
        if out.len() >= max_per_file {
            break;
        }
        if res.iter().any(|re| re.is_match(raw)) {
            let trimmed = raw.trim().trim_end_matches('{').trim();
            let sig: String = if trimmed.chars().count() > 120 {
                format!("{}...", trimmed.chars().take(117).collect::<String>())
            } else {
                trimmed.to_string()
            };
            out.push(SymbolEntry {
                line: idx + 1,
                signature: sig,
            });
        }
    }
    out
}

pub fn build_repo_map(
    ctx: &ExecContext,
    raw_path: &str,
    max_files: usize,
    max_symbols_per_file: usize,
) -> Result<(String, Value), ApiError> {
    let root = ctx.resolve_path(raw_path)?;
    if !root.exists() {
        return Err(ApiError::not_found(format!(
            "path not found: {}",
            root.display()
        )));
    }
    let file_cap = if max_files == 0 { 80 } else { max_files };
    let sym_cap = if max_symbols_per_file == 0 {
        40
    } else {
        max_symbols_per_file
    };

    let mut text = String::new();
    let mut json_files = Vec::new();

    let paths: Vec<_> = if root.is_file() {
        vec![root.clone()]
    } else {
        WalkDir::new(&root)
            .sort_by_file_name()
            .into_iter()
            .filter_entry(|e| {
                let name = e.file_name().to_string_lossy();
                if e.depth() > 0 && e.file_type().is_dir() && is_ignored_dir_name(&name) {
                    return false;
                }
                true
            })
            .flatten()
            .filter(|e| e.file_type().is_file())
            .map(|e| e.into_path())
            .collect()
    };

    let mut included = 0usize;
    for p in paths {
        if included >= file_cap {
            break;
        }
        if let Some(sb) = &ctx.sandbox_root {
            if !crate::sandbox::is_path_within_root(sb, &p) {
                continue;
            }
        }
        let syms = extract_file_symbols(&p, sym_cap);
        if syms.is_empty() {
            continue;
        }
        included += 1;
        let rel = if root.is_file() {
            p.file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| p.display().to_string())
        } else {
            rel_display(&root, &p)
        };
        text.push_str(&format!("{}:\n", rel));
        let mut sym_arr = Vec::with_capacity(syms.len());
        for s in syms {
            text.push_str(&format!("  L{}: {}\n", s.line, s.signature));
            sym_arr.push(json!({ "line": s.line, "signature": s.signature }));
        }
        json_files.push(json!({ "file": rel, "symbols": sym_arr }));
    }

    if text.is_empty() {
        text.push_str("(no code symbols found)\n");
    }
    Ok((
        text,
        json!({
            "root": root.display().to_string(),
            "file_count": json_files.len(),
            "files": json_files,
        }),
    ))
}
