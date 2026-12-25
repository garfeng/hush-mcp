use crate::error::ApiError;
use crate::fs_ops::{entry_within_sandbox, is_ignored_dir_name, rel_display, DEFAULT_WALK_DEPTH};
use crate::sandbox::resolve_real_path;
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

const LANG_PATTERNS: &[(&[&str], &[&str])] = &[
    (&["rs"], &[
        r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:unsafe\s+)?(?:const\s+)?fn\s+\w+",
        r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:struct|enum|trait|type|mod)\s+\w+",
        r"^\s*(?:impl(?:<.*>)?\s+[\w:<>]+|macro_rules!\s+\w+)",
    ]),
    (&["go"], &[
        r"^func\s+(?:\([^)]*\)\s*)?\w+\s*\(",
        r"^type\s+\w+\s+(?:struct|interface|func|\[|\w)",
    ]),
    (&["py"], &[r"^\s*(?:async\s+)?def\s+\w+\s*\(", r"^\s*class\s+\w+"]),
    (&["ts", "tsx", "js", "jsx", "mjs", "cjs"], &[
        r"^\s*(?:export\s+)?(?:default\s+)?(?:async\s+)?function\s+\w+",
        r"^\s*(?:export\s+)?(?:abstract\s+)?(?:class|interface|type|enum)\s+\w+",
        r"^\s*(?:export\s+)?(?:const|let)\s+\w+\s*=\s*(?:async\s+)?\(",
    ]),
    (&["cs", "java", "kt"], &[
        r"^\s*(?:public|private|protected|internal|static|sealed|abstract|partial|override|async|virtual|\s)*(?:class|struct|interface|record|enum|namespace)\s+\w+",
        r"^\s*(?:public|private|protected|internal)\s+(?:static\s+)?(?:async\s+)?[\w<>\[\]?,\s]+\s+\w+\s*\(",
    ]),
    (&["c", "h", "cc", "cpp", "cxx", "hpp", "hh"], &[
        r"^\s*(?:template\s*<[^>]*>\s*)?(?:class|struct|enum|namespace)\s+\w+",
        r"^[A-Za-z_][\w:*&<>\s]+\s+\w+\s*\([^;]*\)\s*(?:const\s*)?(?:\{|$)",
    ]),
];

fn lang_regexes(ext: &str) -> Option<&'static [Regex]> {
    static COMPILED: OnceLock<Vec<(&'static [&'static str], Vec<Regex>)>> = OnceLock::new();
    let table = COMPILED.get_or_init(|| {
        LANG_PATTERNS
            .iter()
            .map(|(exts, pats)| (*exts, pats.iter().map(|p| Regex::new(p).unwrap()).collect()))
            .collect()
    });
    table.iter().find(|(exts, _)| exts.contains(&ext)).map(|(_, rs)| rs.as_slice())
}

pub fn extract_file_symbols(path: &Path, max_per_file: usize) -> Vec<SymbolEntry> {
    let ext = path.extension().and_then(|e| e.to_str()).map(|s| s.to_ascii_lowercase()).unwrap_or_default();
    let Some(res) = lang_regexes(&ext) else { return Vec::new() };
    // Check size BEFORE reading into RAM!
    if fs::metadata(path).map(|m| m.len()).unwrap_or(u64::MAX) > 2 * 1024 * 1024 {
        return Vec::new();
    }
    let Ok(bytes) = fs::read(path) else { return Vec::new() };
    if bytes.iter().take(4096).any(|&b| b == 0) { return Vec::new(); }
    let content = String::from_utf8_lossy(&bytes);
    let mut out = Vec::new();
    for (idx, raw) in content.lines().enumerate() {
        if out.len() >= max_per_file { break; }
        if res.iter().any(|re| re.is_match(raw)) {
            let trimmed = raw.trim().trim_end_matches('{').trim();
            let signature = if trimmed.chars().count() > 120 {
                format!("{}...", trimmed.chars().take(117).collect::<String>())
            } else {
                trimmed.to_string()
            };
            out.push(SymbolEntry { line: idx + 1, signature });
        }
    }
    out
}

pub fn build_repo_map(
    ctx: &ExecContext, raw_path: &str, max_files: usize, max_symbols_per_file: usize,
) -> Result<(String, Value), ApiError> {
    let root = ctx.resolve_existing(raw_path)?;
    let file_cap = if max_files == 0 { 80 } else { max_files };
    let sym_cap = if max_symbols_per_file == 0 { 40 } else { max_symbols_per_file };
    let canon_sb = ctx.sandbox_root.as_deref().map(resolve_real_path);

    let (mut text, mut json_files, mut included) = (String::new(), Vec::new(), 0usize);
    let mut truncated = false;

    let mut visit = |p: &Path, is_symlink: bool| -> bool {
        if !entry_within_sandbox(canon_sb.as_deref(), p, is_symlink) { return false; }
        let syms = extract_file_symbols(p, sym_cap);
        if syms.is_empty() { return false; }
        if included >= file_cap { truncated = true; return true; }
        included += 1;
        let rel = if root.is_file() {
            p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.display().to_string())
        } else {
            rel_display(&root, p)
        };
        text.push_str(&format!("{}:\n", rel));
        let sym_arr: Vec<Value> = syms.into_iter().map(|s| {
            text.push_str(&format!("  L{}: {}\n", s.line, s.signature));
            json!({ "line": s.line, "signature": s.signature })
        }).collect();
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
            .filter_entry(|e| !(e.depth() > 0 && e.file_type().is_dir() && is_ignored_dir_name(&e.file_name().to_string_lossy())))
            .flatten()
            .filter(|e| e.file_type().is_file())
        {
            scanned += 1;
            if scanned > MAX_MAP_FILES_SCANNED { truncated = true; break; }
            if visit(entry.path(), entry.file_type().is_symlink()) { break; }
        }
    }

    if text.is_empty() {
        text.push_str("(no code symbols found)\n");
    } else if truncated {
        text.push_str(&format!("... [map capped at {} files; narrow path or pass --max-files N]\n", file_cap));
    }
    Ok((text, json!({ "root": root.display().to_string(), "file_count": json_files.len(), "truncated": truncated, "files": json_files })))
}
