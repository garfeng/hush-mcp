use crate::chunks::{format_line_slice, normalize_lines, split_normalized_lines};
use crate::error::ApiError;
use crate::sandbox::{clean_path, is_path_within_root, is_resolved_within_canon_root, resolve_real_path};
use crate::symbols::{extract_symbols_for_lines, SymbolExtraction, SymbolInfo};
use crate::types::ExecContext;
use crate::view::LineMatcher;
use chrono::{DateTime, Utc};
use rand::RngCore;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

pub const DEFAULT_WALK_DEPTH: usize = 20;
pub const MAX_WALK_DEPTH: usize = 64;
const MAX_FIND_ENTRIES_SCANNED: usize = 20_000;
const MAX_GREP_FILES_SCANNED: usize = 10_000;
const MAX_TEXT_READ_BYTES: u64 = 32 * 1024 * 1024;

const IGNORED_DIRS: &[&str] = &[
    ".git", ".hush", "node_modules", "target", "bin", "obj", ".vs", ".idea",
    "__pycache__", ".venv", "venv", "dist", "build", ".next", ".nuxt", ".cache",
    ".turbo", ".svelte-kit", ".pytest_cache", ".mypy_cache", ".ruff_cache", ".gradle",
];

pub fn clamp_walk_depth(requested: usize, default_depth: usize) -> usize {
    if requested == 0 { default_depth } else { requested }.min(MAX_WALK_DEPTH)
}

pub fn read_text_file_bounded(path: &Path) -> Result<Vec<u8>, ApiError> {
    let meta = fs::metadata(path)?;
    if meta.len() > MAX_TEXT_READ_BYTES {
        return Err(ApiError::usage(format!(
            "file '{}' is too large to read into memory ({} > {} limit)",
            path.display(),
            format_size(meta.len()),
            format_size(MAX_TEXT_READ_BYTES)
        )));
    }
    Ok(fs::read(path)?)
}

pub fn is_ignored_dir_name(name: &str) -> bool { IGNORED_DIRS.iter().any(|&d| d.eq_ignore_ascii_case(name)) }

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    hex::encode(h.finalize())
}

pub fn parse_path_line_slice(raw: &str) -> (&str, Option<usize>, Option<usize>) {
    let Some(colon) = raw.rfind(':') else { return (raw, None, None) };
    let is_win_drive = colon == 1 && raw.as_bytes().get(2).is_some_and(|&b| b == b'\\' || b == b'/');
    if colon == 0 || is_win_drive || colon == raw.len() - 1 { return (raw, None, None); }
    let suffix = &raw[colon + 1..];
    if let Some((left, right)) = suffix.split_once('-') {
        let Ok(st) = left.parse::<usize>() else { return (raw, None, None) };
        if st == 0 { return (raw, None, None); }
        if right.is_empty() { return (&raw[..colon], Some(st), None); }
        let Ok(en) = right.parse::<usize>() else { return (raw, None, None) };
        return if en < st { (raw, None, None) } else { (&raw[..colon], Some(st), Some(en)) };
    }
    if let Ok(st) = suffix.parse::<usize>() { if st > 0 { return (&raw[..colon], Some(st), Some(st)); } }
    (raw, None, None)
}

pub fn merge_split_path_slices(paths: &[String]) -> Vec<String> {
    let mut merged: Vec<String> = Vec::with_capacity(paths.len());
    for p in paths {
        if let Some(last) = merged.last_mut().filter(|_| p.starts_with(':') && parse_path_line_slice(&format!("xx{}", p)).1.is_some()) {
            last.push_str(p);
        } else { merged.push(p.clone()); }
    }
    merged
}

struct CompiledGlob(Vec<char>);
impl CompiledGlob {
    fn new(pattern: &str) -> Self { Self(pattern.replace('\\', "/").to_lowercase().chars().collect()) }
    fn is_match(&self, text: &str) -> bool {
        let t: Vec<char> = text.replace('\\', "/").to_lowercase().chars().collect();
        let (p, mut pi, mut ti, mut star_p, mut star_t) = (&self.0, 0, 0, None, 0);
        while ti < t.len() {
            if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) { pi += 1; ti += 1; }
            else if pi < p.len() && p[pi] == '*' { star_p = Some(pi); star_t = ti; pi += 1; }
            else if let Some(sp) = star_p { pi = sp + 1; star_t += 1; ti = star_t; }
            else { return false; }
        }
        while pi < p.len() && p[pi] == '*' { pi += 1; }
        pi == p.len()
    }
}

pub fn glob_match(pattern: &str, text: &str) -> bool { CompiledGlob::new(pattern).is_match(text) }

struct GitIgnoreRule {
    negated: bool,
    dir_only: bool,
    anchored: bool,
    pattern: CompiledGlob,
    raw_pat: String,
}

#[derive(Default)]
pub struct GitIgnoreRules {
    rules: Vec<GitIgnoreRule>,
}

impl GitIgnoreRules {
    pub fn from_root(root: &Path) -> Self {
        let path = root.join(".gitignore");
        let Ok(meta) = fs::metadata(&path) else { return Self { rules: Vec::new() }; };
        if !meta.is_file() || meta.len() > 256 * 1024 {
            return Self { rules: Vec::new() };
        }
        let Ok(content) = fs::read_to_string(&path) else { return Self { rules: Vec::new() }; };
        Self::parse(&content)
    }

    pub fn parse(content: &str) -> Self {
        let mut rules = Vec::new();
        for raw_line in content.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (negated, rest) = match line.strip_prefix('!') {
                Some(r) => (true, r),
                None => (false, line),
            };
            let (dir_only, rest) = match rest.strip_suffix('/') {
                Some(r) => (true, r),
                None => (false, rest),
            };
            let (anchored, rest) = match rest.strip_prefix('/') {
                Some(r) => (true, r),
                None => (rest.contains('/'), rest),
            };
            let pat = rest.trim_matches('/');
            if pat.is_empty() {
                continue;
            }
            rules.push(GitIgnoreRule {
                negated,
                dir_only,
                anchored,
                pattern: CompiledGlob::new(pat),
                raw_pat: pat.to_string(),
            });
        }
        Self { rules }
    }

    pub fn is_ignored(&self, rel: &str, name: &str, is_dir: bool) -> bool {
        if self.rules.is_empty() {
            return false;
        }
        let mut ignored = false;
        for rule in &self.rules {
            if rule.dir_only && !is_dir {
                continue;
            }
            let matched = if rule.anchored {
                rule.pattern.is_match(rel)
                    || (is_dir && rel.eq_ignore_ascii_case(&rule.raw_pat))
            } else {
                rule.pattern.is_match(name) || rule.pattern.is_match(rel)
            };
            if matched {
                ignored = !rule.negated;
            }
        }
        ignored
    }
}

pub fn rel_display(base: &Path, path: &Path) -> String {
    path.strip_prefix(base).unwrap_or(path).to_string_lossy().replace('\\', "/")
}

#[inline]
pub fn entry_within_sandbox(canon_sb: Option<&Path>, path: &Path, is_symlink: bool) -> bool {
    let Some(sb) = canon_sb else { return true };
    if is_symlink { is_resolved_within_canon_root(sb, &resolve_real_path(path)) } else { is_resolved_within_canon_root(sb, path) }
}

fn split_glob_path(raw: &str) -> Option<(String, String)> {
    if !(raw.contains('*') || raw.contains('?') || raw.contains('[')) {
        return None;
    }
    let trimmed = raw.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.rfind(['/', '\\']) {
        Some(idx) => {
            let parent = if idx == 0 { &trimmed[..1] } else { &trimmed[..idx] };
            let pat = &trimmed[idx + 1..];
            if pat.is_empty() { None } else { Some((parent.to_string(), pat.to_string())) }
        }
        None => Some((".".to_string(), trimmed.to_string())),
    }
}

pub fn list_dir(ctx: &ExecContext, raw_path: &str, max_depth: usize, show_hidden: bool, limit: usize) -> Result<(String, Value), ApiError> {
    let (root, glob_pat) = match ctx.resolve_existing(raw_path) {
        Ok(p) => (p, None),
        Err(e) => {
            if let Some((parent_raw, pat)) = split_glob_path(raw_path) {
                let parent = ctx.resolve_existing(&parent_raw)?;
                if !parent.is_dir() {
                    return Err(ApiError::usage(format!("'{}' is not a directory", parent.display())));
                }
                (parent, Some(pat))
            } else {
                return Err(e);
            }
        }
    };
    let (depth, lim) = (clamp_walk_depth(max_depth, 1), if limit == 0 { 500 } else { limit });
    let (mut entries, mut text) = (Vec::new(), String::new());
    if root.is_file() {
        let meta = fs::metadata(&root)?;
        let name = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| root.display().to_string());
        text.push_str(&format!("{:<40} {:>10} file\n", name, meta.len()));
        entries.push(json!({ "name": name, "path": root.display().to_string(), "type": "file", "size": meta.len() }));
        return Ok((text, json!({ "path": root.display().to_string(), "entries": entries })));
    }
    let compiled_glob = glob_pat.as_deref().map(CompiledGlob::new);
    let allow_hidden = show_hidden || glob_pat.as_deref().is_some_and(|p| p.starts_with('.'));
    let walker = WalkDir::new(&root).min_depth(1).max_depth(depth).sort_by_file_name().into_iter().filter_entry(|e| {
        let name = e.file_name().to_string_lossy();
        (allow_hidden || !name.starts_with('.')) && !(e.file_type().is_dir() && e.depth() > 0 && is_ignored_dir_name(&name))
    });
    for entry in walker.flatten() {
        if entries.len() >= lim { break; }
        if !ctx.allows_entry(entry.path(), entry.file_type().is_symlink()) { continue; }
        let (rel, is_dir, meta) = (rel_display(&root, entry.path()), entry.file_type().is_dir(), entry.metadata().ok());
        if let Some(g) = &compiled_glob {
            let fname = entry.file_name().to_string_lossy();
            if !g.is_match(&fname) && !g.is_match(&rel) { continue; }
        }
        let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
        let mtime = meta.and_then(|m| m.modified().ok()).map(|t| DateTime::<Utc>::from(t).to_rfc3339()).unwrap_or_default();
        if is_dir { text.push_str(&format!("{}/\n", rel)); } else { text.push_str(&format!("{}  ({})\n", rel, format_size(size))); }
        entries.push(json!({ "name": rel, "type": if is_dir { "dir" } else { "file" }, "size": size, "modified_utc": mtime }));
    }
    if let Some(pat) = glob_pat {
        if entries.is_empty() {
            let parent_disp = rel_display(&ctx.effective_cwd(), &root);
            let parent_label = if parent_disp.is_empty() { "." } else { &parent_disp };
            text.push_str(&format!("(no matches for pattern '{}' in {})\n", pat, parent_label));
        }
        return Ok((text, json!({ "path": root.display().to_string(), "pattern": pat, "count": entries.len(), "entries": entries })));
    }
    Ok((text, json!({ "path": root.display().to_string(), "count": entries.len(), "entries": entries })))
}

pub fn tree_dir(ctx: &ExecContext, raw_path: &str, max_depth: usize, max_entries: usize, show_hidden: bool) -> Result<(String, Value), ApiError> {
    tree_dir_opts(ctx, raw_path, max_depth, max_entries, show_hidden, false)
}

pub fn tree_dir_opts(ctx: &ExecContext, raw_path: &str, max_depth: usize, max_entries: usize, show_hidden: bool, dirs_only: bool) -> Result<(String, Value), ApiError> {
    let root = ctx.resolve_existing(raw_path)?;
    if !root.is_dir() { return Err(ApiError::usage(format!("'{}' is not a directory", root.display()))); }
    let (depth, cap) = (clamp_walk_depth(max_depth, 3), if max_entries == 0 { 200 } else { max_entries });
    let mut out = format!("{}/\n", root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| root.display().to_string()));
    let (mut count, mut truncated) = (0usize, false);

    struct TreeCfg<'a> { ctx: &'a ExecContext, max_depth: usize, cap: usize, hidden: bool, dirs_only: bool }
    fn walk(cfg: &TreeCfg<'_>, dir: &Path, prefix: &str, cur_depth: usize, out: &mut String, count: &mut usize, trunc: &mut bool) {
        if cur_depth > cfg.max_depth || *count >= cfg.cap { return; }
        let Ok(rd) = fs::read_dir(dir) else { return };
        let mut items: Vec<(String, PathBuf, bool, u64)> = rd.flatten().filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let ft = e.file_type().ok()?;
            let p = e.path();
            if (!cfg.hidden && name.starts_with('.')) || !cfg.ctx.allows_entry(&p, ft.is_symlink()) { return None; }
            let is_dir = ft.is_dir();
            if (is_dir && is_ignored_dir_name(&name)) || (cfg.dirs_only && !is_dir) { return None; }
            let size = if is_dir { 0 } else { e.metadata().map(|m| m.len()).unwrap_or(0) };
            Some((name, p, is_dir, size))
        }).collect();
        items.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.to_ascii_lowercase().cmp(&b.0.to_ascii_lowercase())));
        let total = items.len();
        for (i, (name, p, is_dir, size)) in items.into_iter().enumerate() {
            if *count >= cfg.cap { *trunc = true; return; }
            *count += 1;
            let is_last = i + 1 == total;
            let branch = if is_last { "└── " } else { "├── " };
            if is_dir {
                out.push_str(&format!("{}{}{}/\n", prefix, branch, name));
                walk(cfg, &p, &format!("{}{}", prefix, if is_last { "    " } else { "│   " }), cur_depth + 1, out, count, trunc);
            } else {
                out.push_str(&format!("{}{}{} ({})\n", prefix, branch, name, format_size(size)));
            }
        }
    }

    walk(&TreeCfg { ctx, max_depth: depth, cap, hidden: show_hidden, dirs_only }, &root, "", 1, &mut out, &mut count, &mut truncated);
    if truncated { out.push_str(&format!("... (truncated at {} entries)\n", cap)); }
    let json_val = json!({ "path": root.display().to_string(), "entries": count, "truncated": truncated, "tree": &out });
    Ok((out, json_val))
}

pub fn find_files(ctx: &ExecContext, raw_path: &str, pattern: &str, fuzzy_query: &str, kind: &str, max_depth: usize, limit: usize) -> Result<(String, Value), ApiError> {
    find_files_opts(ctx, raw_path, pattern, fuzzy_query, kind, max_depth, limit, false)
}

pub fn find_files_opts(ctx: &ExecContext, raw_path: &str, pattern: &str, fuzzy_query: &str, kind: &str, max_depth: usize, limit: usize, include_hidden: bool) -> Result<(String, Value), ApiError> {
    let root = ctx.resolve_existing(raw_path)?;
    let lim = if limit == 0 { 200 } else { limit };
    let norm_kind = match kind { "f" | "file" => "file", "d" | "dir" | "directory" => "dir", o => o };
    let has_wild = pattern.contains('*') || pattern.contains('?') || pattern.contains('[');
    let compiled_glob = (!pattern.is_empty() && has_wild).then(|| CompiledGlob::new(pattern));
    let pat_lower = (!pattern.is_empty() && !has_wild).then(|| pattern.to_ascii_lowercase());
    let fuzzy_q = fuzzy_query.trim().to_lowercase();
    let (fuzzy_chars, fuzzy_toks): (Vec<char>, Vec<&str>) = (fuzzy_q.chars().collect(), fuzzy_q.split_whitespace().collect());

    let effective_depth = clamp_walk_depth(max_depth, DEFAULT_WALK_DEPTH);
    let gitignore = if include_hidden { GitIgnoreRules::default() } else { GitIgnoreRules::from_root(&root) };
    let allow_hidden = include_hidden || pattern.starts_with('.');
    let walker = WalkDir::new(&root).min_depth(1).max_depth(effective_depth);
    let mut matches: Vec<(i32, String, bool, PathBuf)> = Vec::new();
    let (mut scanned, mut scan_capped) = (0usize, false);
    for entry in walker.into_iter().filter_entry(|e| {
        if e.depth() == 0 { return true; }
        let name = e.file_name().to_string_lossy();
        let is_dir = e.file_type().is_dir();
        if is_dir && is_ignored_dir_name(&name) { return false; }
        if !allow_hidden && name.starts_with('.') { return false; }
        if !include_hidden {
            let rel = rel_display(&root, e.path());
            if gitignore.is_ignored(&rel, &name, is_dir) { return false; }
        }
        true
    }).flatten() {
        scanned += 1;
        if scanned > MAX_FIND_ENTRIES_SCANNED { scan_capped = true; break; }
        let (path, ft) = (entry.path(), entry.file_type());
        let is_dir = ft.is_dir();
        if !ctx.allows_entry(path, ft.is_symlink()) || (norm_kind == "file" && is_dir) || (norm_kind == "dir" && !is_dir) { continue; }
        let (rel, name) = (rel_display(&root, path), entry.file_name().to_string_lossy());
        if let Some(g) = &compiled_glob { if !g.is_match(&name) && !g.is_match(&rel) { continue; } }
        else if let Some(pl) = &pat_lower { if !name.to_ascii_lowercase().contains(pl) && !rel.to_ascii_lowercase().contains(pl) { continue; } }
        let score = if !fuzzy_q.is_empty() {
            let s = fuzzy_path_score(&rel, &name, &fuzzy_q, &fuzzy_chars, &fuzzy_toks);
            if s <= 0 { continue; }
            s
        } else { 1 };
        matches.push((score, rel, is_dir, path.to_path_buf()));
    }

    if !fuzzy_q.is_empty() { matches.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1))); }
    else { matches.sort_by(|a, b| a.1.cmp(&b.1)); }
    let total = matches.len();
    matches.truncate(lim);
    let (mut text, mut arr) = (String::new(), Vec::with_capacity(matches.len()));
    for (score, rel, is_dir, path) in matches {
        let size = if is_dir { 0 } else { fs::metadata(&path).map(|m| m.len()).unwrap_or(0) };
        text.push_str(&format!("{}{}\n", rel, if is_dir { "/" } else { "" }));
        arr.push(json!({ "path": rel, "type": if is_dir { "dir" } else { "file" }, "size": size, "score": score }));
    }
    if scan_capped { text.push_str(&format!("... [scan capped at {} entries (max_depth={}); narrow path]\n", MAX_FIND_ENTRIES_SCANNED, effective_depth)); }
    else if total > lim { text.push_str(&format!("... [showing {} of {} matches; use -n N or narrow path]\n", lim, total)); }
    Ok((text, json!({ "root": root.display().to_string(), "total": total, "max_depth": effective_depth, "scan_capped": scan_capped, "matches": arr })))
}

fn fuzzy_path_score(rel: &str, name: &str, q: &str, q_chars: &[char], tokens: &[&str]) -> i32 {
    let (rel_l, name_l) = (rel.to_lowercase(), name.to_lowercase());
    if name_l == q { return 1000; }
    if name_l.contains(q) { return 600 - (name_l.len() as i32 - q.len() as i32).min(200); }
    if rel_l.contains(q) { return 400 - (rel_l.len() as i32 - q.len() as i32).min(200); }
    if tokens.len() > 1 && tokens.iter().all(|t| rel_l.contains(t)) { return 300; }
    let (mut qi, mut consec, mut score) = (0usize, 0i32, 0i32);
    for ch in rel_l.chars() {
        if qi < q_chars.len() && ch == q_chars[qi] { qi += 1; consec += 1; score += 10 + consec * 3; } else { consec = 0; }
    }
    if qi == q_chars.len() { score } else { 0 }
}

pub struct GrepOptions {
    pub pattern: String, pub path: String, pub paths: Vec<String>, pub glob: String,
    pub kind: String,
    pub ignore_case: bool, pub fixed: bool,
    pub context: usize, pub before_context: usize, pub after_context: usize,
    pub explicit_context: bool,
    pub limit: usize, pub max_depth: usize, pub files_only: bool, pub count_only: bool,
    pub line_numbers: bool, pub raw: bool, pub include_hidden: bool,
}
impl Default for GrepOptions {
    fn default() -> Self {
        Self {
            pattern: String::new(), path: ".".into(), paths: Vec::new(), glob: String::new(),
            kind: "all".into(),
            ignore_case: false, fixed: false,
            context: 1, before_context: 0, after_context: 0,
            explicit_context: false,
            limit: 200, max_depth: DEFAULT_WALK_DEPTH, files_only: false, count_only: false,
            line_numbers: false, raw: false, include_hidden: false,
        }
    }
}
impl GrepOptions {
    pub fn resolve_context(explicit_c: Option<usize>, before: usize, after: usize) -> usize {
        explicit_c.unwrap_or(if before > 0 || after > 0 { 0 } else { 1 })
    }
}

struct MatchedGrepFile {
    rel: String,
    full_path: String,
    ext: String,
    lines: Vec<String>,
    hit_lines: Vec<usize>, // 1-based sorted
}

const GREP_EXPAND_MAX_CHUNKS: usize = 2;

struct GrepChunk {
    file_idx: usize,
    start: usize, // 1-based inclusive
    end: usize,   // 1-based inclusive
    full_end_line: Option<usize>, // true symbol end when capped by maxLines
    match_lines: Vec<usize>, // 1-based sorted unique
}

fn format_grep_chunk(file: &MatchedGrepFile, chunk: &GrepChunk) -> String {
    let total = file.lines.len();
    let start = chunk.start.max(1).min(total);
    let end = chunk.end.max(start).min(total);
    let matches_str = chunk
        .match_lines
        .iter()
        .map(|l| format!("L{}", l))
        .collect::<Vec<_>>()
        .join(",");
    let mut out = format!("@@ {}:{}-{} / {} (match: {}) @@\n", file.rel, start, end, total, matches_str);
    for line in &file.lines[(start - 1)..end] {
        out.push_str(line);
        out.push('\n');
    }
    if let Some(full_end) = chunk.full_end_line.filter(|&fe| fe > end) {
        out.push_str(&format!(
            "... [truncated: symbol continues to L{} ({} more lines)]\n",
            full_end,
            full_end - end
        ));
    }
    out
}

fn format_compact_grep_groups(matched_files: &[MatchedGrepFile], chunks: &[&GrepChunk]) -> String {
    let mut order: Vec<usize> = Vec::new();
    let mut by_file: HashMap<usize, Vec<usize>> = HashMap::new();
    for ch in chunks {
        let entry = by_file.entry(ch.file_idx).or_insert_with(|| {
            order.push(ch.file_idx);
            Vec::new()
        });
        entry.extend(ch.match_lines.iter().copied());
    }
    let mut out = String::new();
    for fi in order {
        let mf = &matched_files[fi];
        let Some(lines) = by_file.get_mut(&fi) else { continue };
        lines.sort_unstable();
        lines.dedup();
        if lines.is_empty() { continue; }
        let first = lines[0];
        let noun = if lines.len() == 1 { "match" } else { "matches" };
        out.push_str(&format!("@@ {} ({} {}, first: L{}) @@\n", mf.rel, lines.len(), noun, first));
        for &ln in lines.iter() {
            if let Some(txt) = mf.lines.get(ln.saturating_sub(1)) {
                out.push_str(&format!("{}|{}\n", ln, txt));
            }
        }
    }
    out
}

fn build_explicit_chunks(file_idx: usize, file: &MatchedGrepFile, before_ctx: usize, after_ctx: usize) -> Vec<GrepChunk> {
    let total = file.lines.len();
    if total == 0 || file.hit_lines.is_empty() {
        return Vec::new();
    }
    let mut out: Vec<GrepChunk> = Vec::new();
    for &hit in &file.hit_lines {
        let lo = hit.saturating_sub(before_ctx).max(1);
        let hi = hit.saturating_add(after_ctx).min(total);
        if let Some(last) = out.last_mut() {
            if lo <= last.end + 1 {
                last.end = last.end.max(hi);
                if !last.match_lines.contains(&hit) {
                    last.match_lines.push(hit);
                }
                continue;
            }
        }
        out.push(GrepChunk { file_idx, start: lo, end: hi, full_end_line: None, match_lines: vec![hit] });
    }
    out
}

fn line_paren_bracket_delta(line: &str) -> (i32, i32) {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    let mut paren = 0i32;
    let mut bracket = 0i32;
    let mut in_str: Option<u8> = None;
    let mut esc = false;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = in_str {
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == q {
                in_str = None;
            }
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            break;
        }
        if b == b'"' || b == b'\'' {
            in_str = Some(b);
            i += 1;
            continue;
        }
        match b {
            b'(' => paren += 1,
            b')' => paren -= 1,
            b'[' => bracket += 1,
            b']' => bracket -= 1,
            _ => {}
        }
        i += 1;
    }
    (paren, bracket)
}

fn line_looks_continued(line: &str) -> bool {
    let t = line.trim_end();
    t.ends_with(',') || t.ends_with('(') || t.ends_with('[') || t.ends_with('\\')
}

fn extend_unclosed_ref_chunk(lines: &[String], lo: usize, hi: usize) -> usize {
    const MAX_REF_EXTEND: usize = 8;
    let total = lines.len();
    if total == 0 || lo == 0 || hi >= total {
        return hi.min(total);
    }
    let mut paren = 0i32;
    let mut bracket = 0i32;
    for line in &lines[(lo - 1)..hi] {
        let (dp, db) = line_paren_bracket_delta(line);
        paren = (paren + dp).max(0);
        bracket = (bracket + db).max(0);
    }
    if paren == 0 && bracket == 0 && !line_looks_continued(&lines[hi - 1]) {
        return hi;
    }
    let limit = (hi + MAX_REF_EXTEND).min(total);
    let mut cur = hi;
    while cur < limit {
        cur += 1;
        let line = &lines[cur - 1];
        let (dp, db) = line_paren_bracket_delta(line);
        paren = (paren + dp).max(0);
        bracket = (bracket + db).max(0);
        if paren == 0 && bracket == 0 && !line_looks_continued(line) {
            break;
        }
    }
    cur
}

fn classify_file_chunks(
    file_idx: usize,
    file: &MatchedGrepFile,
    ext_res: &SymbolExtraction,
    req_kind: &str,
) -> (Vec<GrepChunk>, Vec<GrepChunk>) {
    let total = file.lines.len();
    if total == 0 || file.hit_lines.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let mut sym_by_line: HashMap<usize, &SymbolInfo> = HashMap::new();
    for s in &ext_res.symbols {
        sym_by_line.entry(s.line).or_insert(s);
    }
    let is_all = req_kind == "all";
    let is_def = req_kind == "def";
    let is_ref = req_kind == "ref";
    let target_kinds: Vec<String> = if !is_all && !is_def && !is_ref {
        ext_res.resolve_kind_targets(req_kind)
    } else {
        Vec::new()
    };

    let mut def_chunks: Vec<GrepChunk> = Vec::new();
    let mut ref_hits: Vec<usize> = Vec::new();

    for &hit in &file.hit_lines {
        if let Some(sym) = sym_by_line.get(&hit) {
            let include_def = if is_all || is_def {
                true
            } else if is_ref {
                false
            } else {
                target_kinds.iter().any(|tk| tk == &sym.kind)
            };
            if include_def {
                let dcfg = ext_res.defaults.def_for_kind(&sym.kind);
                let lo = sym.line.saturating_sub(dcfg.before).max(1);
                let true_end = sym.end_line.max(sym.line).min(total);
                let max_end = sym.line.saturating_add(dcfg.max_lines.saturating_sub(1)).min(total);
                let hi = true_end.min(max_end);
                def_chunks.push(GrepChunk {
                    file_idx,
                    start: lo,
                    end: hi,
                    full_end_line: (true_end > hi).then_some(true_end),
                    match_lines: vec![hit],
                });
            }
        } else if is_all || is_ref {
            ref_hits.push(hit);
        }
    }

    // For `all`, fold ref hits that already fall inside an emitted def chunk into that def chunk's match_lines.
    let mut remaining_ref_hits = Vec::with_capacity(ref_hits.len());
    for hit in ref_hits {
        if is_all {
            if let Some(dc) = def_chunks.iter_mut().find(|c| hit >= c.start && hit <= c.end) {
                if !dc.match_lines.contains(&hit) {
                    dc.match_lines.push(hit);
                    dc.match_lines.sort_unstable();
                }
                continue;
            }
        }
        remaining_ref_hits.push(hit);
    }

    let rcfg = ext_res.defaults.ref_ctx;
    let mut ref_chunks: Vec<GrepChunk> = Vec::new();
    for hit in remaining_ref_hits {
        let lo = hit.saturating_sub(rcfg.before).max(1);
        let hi_base = hit.saturating_add(rcfg.after).min(total);
        let hi = extend_unclosed_ref_chunk(&file.lines, lo, hi_base);
        if let Some(last) = ref_chunks.last_mut() {
            if lo <= last.end + 1 {
                last.end = last.end.max(hi);
                if !last.match_lines.contains(&hit) {
                    last.match_lines.push(hit);
                }
                continue;
            }
        }
        ref_chunks.push(GrepChunk { file_idx, start: lo, end: hi, full_end_line: None, match_lines: vec![hit] });
    }

    (def_chunks, ref_chunks)
}

pub fn grep_search(ctx: &ExecContext, opts: &GrepOptions) -> Result<(String, Value), ApiError> {
    if opts.pattern.is_empty() { return Err(ApiError::usage("grep requires a search pattern")); }
    let raw_paths: Vec<&str> = if !opts.paths.is_empty() {
        opts.paths.iter().map(|s| s.as_str()).filter(|s| !s.trim().is_empty()).collect()
    } else {
        vec![opts.path.as_str()]
    };
    let raw_paths = if raw_paths.is_empty() { vec!["."] } else { raw_paths };
    let mut roots = Vec::with_capacity(raw_paths.len());
    let mut seen_roots = HashSet::new();
    for raw in raw_paths {
        let resolved = ctx.resolve_existing(raw)?;
        let key = resolve_real_path(&resolved);
        if seen_roots.insert(key) {
            roots.push(resolved);
        }
    }
    let (before_ctx, after_ctx) = (opts.before_context.max(opts.context), opts.after_context.max(opts.context));
    let base_cwd = ctx.effective_cwd();
    let matcher = LineMatcher::new(&opts.pattern, opts.ignore_case, opts.fixed);
    let literal_fallback = !matches!(matcher, LineMatcher::Regex(_));
    let compiled_glob = (!opts.glob.is_empty()).then(|| CompiledGlob::new(&opts.glob));
    let lim = if opts.limit == 0 { 200 } else { opts.limit };

    let req_kind_raw = opts.kind.trim();
    let req_kind = if req_kind_raw.is_empty() { "all".to_string() } else { req_kind_raw.to_ascii_lowercase() };

    let (mut text, mut results, mut matched_files_set, mut truncated) = (String::new(), Vec::new(), HashSet::new(), false);
    let mut matched_files: Vec<MatchedGrepFile> = Vec::new();
    let dedup_files = roots.len() > 1;
    let mut seen_files = HashSet::new();

    let mut scan_file = |file: &Path, is_symlink: bool| -> bool {
        if !ctx.allows_entry(file, is_symlink) { return false; }
        if dedup_files && !seen_files.insert(resolve_real_path(file)) { return false; }
        let rel = rel_display(&base_cwd, file);
        if let Some(g) = &compiled_glob {
            let fname = file.file_name().map(|n| n.to_string_lossy()).unwrap_or_default();
            if !g.is_match(&fname) && !g.is_match(&rel) { return false; }
        }
        if fs::metadata(file).map(|m| m.len()).unwrap_or(u64::MAX) > 4 * 1024 * 1024 { return false; }
        let Ok(bytes) = fs::read(file) else { return false };
        if bytes.iter().take(8192).any(|&b| b == 0) { return false; }
        let content = String::from_utf8_lossy(&bytes);
        let norm = normalize_lines(&content);
        let lines = split_normalized_lines(&norm);
        let mut file_hits = Vec::new();
        for (i, line) in lines.iter().enumerate() {
            if !matcher.is_match(line) { continue; }
            if opts.files_only {
                if matched_files_set.insert(rel.clone()) {
                    text.push_str(&format!("{}\n", rel));
                    results.push(json!({ "file": rel }));
                    if results.len() >= lim { truncated = true; return true; }
                }
                break;
            }
            file_hits.push(i + 1);
            results.push(json!({ "file": rel, "line": i + 1, "text": line }));
            if results.len() >= lim { truncated = true; break; }
        }
        if opts.count_only && !file_hits.is_empty() {
            text.push_str(&format!("{}:{}\n", rel, file_hits.len()));
        } else if !opts.files_only && !file_hits.is_empty() {
            let ext = file.extension().and_then(|e| e.to_str()).map(|s| s.to_ascii_lowercase()).unwrap_or_default();
            matched_files.push(MatchedGrepFile {
                rel,
                full_path: clean_path(file).display().to_string(),
                ext,
                lines: lines.into_iter().map(|s| s.to_string()).collect(),
                hit_lines: file_hits,
            });
        }
        results.len() >= lim
    };

    let effective_depth = clamp_walk_depth(opts.max_depth, DEFAULT_WALK_DEPTH);
    let (mut scanned_files, mut scan_capped) = (0usize, false);
    'root_loop: for root in &roots {
        if root.is_file() {
            scanned_files += 1;
            if scanned_files > MAX_GREP_FILES_SCANNED { scan_capped = true; break 'root_loop; }
            if scan_file(root, false) { break 'root_loop; }
        } else {
            let gitignore = if opts.include_hidden { GitIgnoreRules::default() } else { GitIgnoreRules::from_root(root) };
            for e in WalkDir::new(root).max_depth(effective_depth).sort_by_file_name().into_iter()
                .filter_entry(|e| {
                    if e.depth() == 0 { return true; }
                    let name = e.file_name().to_string_lossy();
                    let is_dir = e.file_type().is_dir();
                    if is_dir && is_ignored_dir_name(&name) { return false; }
                    if opts.include_hidden { return true; }
                    if name.starts_with('.') { return false; }
                    let rel = rel_display(root, e.path());
                    !gitignore.is_ignored(&rel, &name, is_dir)
                })
                .flatten().filter(|e| e.file_type().is_file())
            {
                scanned_files += 1;
                if scanned_files > MAX_GREP_FILES_SCANNED { scan_capped = true; break 'root_loop; }
                if scan_file(e.path(), e.file_type().is_symlink()) { break 'root_loop; }
            }
        }
    }

    let mut kind_fallback = false;
    let mut def_files: Vec<String> = Vec::new();
    let mut def_files_seen: HashSet<String> = HashSet::new();
    if !opts.files_only && !opts.count_only && !matched_files.is_empty() {
        if opts.raw {
            let multi_target = roots.len() > 1 || roots.iter().any(|r| r.is_dir());
            let (raw_b, raw_a) = if opts.explicit_context { (before_ctx, after_ctx) } else { (0, 0) };
            for mf in &matched_files {
                let mut emitted = std::collections::BTreeSet::new();
                for &h1 in &mf.hit_lines {
                    let h = h1.saturating_sub(1);
                    let lo = h.saturating_sub(raw_b);
                    let hi = (h + raw_a).min(mf.lines.len().saturating_sub(1));
                    for idx in lo..=hi {
                        if emitted.insert(idx) {
                            let line = &mf.lines[idx];
                            match (multi_target, opts.line_numbers) {
                                (true, true) => text.push_str(&format!("{}:{}:{}\n", mf.rel, idx + 1, line)),
                                (true, false) => text.push_str(&format!("{}:{}\n", mf.rel, line)),
                                (false, true) => text.push_str(&format!("{}:{}\n", idx + 1, line)),
                                (false, false) => { text.push_str(line); text.push('\n'); }
                            }
                        }
                    }
                }
            }
        } else if opts.explicit_context {
            let mut explicit_chunks = Vec::new();
            for (fi, mf) in matched_files.iter().enumerate() {
                explicit_chunks.extend(build_explicit_chunks(fi, mf, before_ctx, after_ctx));
            }
            let total_hits: usize = explicit_chunks.iter().map(|c| c.match_lines.len()).sum();
            if before_ctx == 0 && after_ctx == 0 && total_hits > GREP_EXPAND_MAX_CHUNKS {
                let refs: Vec<&GrepChunk> = explicit_chunks.iter().collect();
                text.push_str(&format_compact_grep_groups(&matched_files, &refs));
            } else {
                for ch in &explicit_chunks {
                    text.push_str(&format_grep_chunk(&matched_files[ch.file_idx], ch));
                }
            }
        } else {
            // Invoke JS extract() at most ONCE per matched file.
            let extractions: Vec<SymbolExtraction> = matched_files
                .iter()
                .map(|mf| {
                    let refs: Vec<&str> = mf.lines.iter().map(|s| s.as_str()).collect();
                    extract_symbols_for_lines(&base_cwd, &mf.rel, &mf.ext, &refs)
                })
                .collect();

            let mut all_defs = Vec::new();
            let mut all_refs = Vec::new();
            for (fi, (mf, ex)) in matched_files.iter().zip(extractions.iter()).enumerate() {
                let (mut ds, mut rs) = classify_file_chunks(fi, mf, ex, &req_kind);
                all_defs.append(&mut ds);
                all_refs.append(&mut rs);
            }

            if all_defs.is_empty() && all_refs.is_empty() && req_kind != "all" {
                kind_fallback = true;
                for (fi, (mf, ex)) in matched_files.iter().zip(extractions.iter()).enumerate() {
                    let (mut ds, mut rs) = classify_file_chunks(fi, mf, ex, "all");
                    all_defs.append(&mut ds);
                    all_refs.append(&mut rs);
                }
            }

            for ch in &all_defs {
                let mf = &matched_files[ch.file_idx];
                if def_files_seen.insert(mf.full_path.clone()) {
                    def_files.push(mf.full_path.clone());
                }
            }

            let total_chunks = all_defs.len() + all_refs.len();
            if total_chunks > GREP_EXPAND_MAX_CHUNKS {
                let ordered: Vec<&GrepChunk> = all_defs.iter().chain(all_refs.iter()).collect();
                text.push_str(&format_compact_grep_groups(&matched_files, &ordered));
            } else {
                for ch in &all_defs {
                    text.push_str(&format_grep_chunk(&matched_files[ch.file_idx], ch));
                }
                for ch in &all_refs {
                    text.push_str(&format_grep_chunk(&matched_files[ch.file_idx], ch));
                }
            }

            if kind_fallback {
                let mut avail_by_ext: BTreeMap<String, Vec<String>> = BTreeMap::new();
                for (mf, ex) in matched_files.iter().zip(extractions.iter()) {
                    let ext_key = if mf.ext.is_empty() { "plain".into() } else { mf.ext.clone() };
                    avail_by_ext.entry(ext_key).or_insert_with(|| ex.available_kinds.clone());
                }
                let avail_desc = avail_by_ext
                    .into_iter()
                    .map(|(ext, kinds)| {
                        let ks = if kinds.is_empty() { "none".into() } else { kinds.join(", ") };
                        format!("available for .{}: {}", ext, ks)
                    })
                    .collect::<Vec<_>>()
                    .join("; ");
                let display_kind = if req_kind_raw.is_empty() { req_kind.as_str() } else { req_kind_raw };
                text.push_str(&format!(
                    "[note: kind '{}' had no symbol match ({}); showing all matches]\n",
                    display_kind, avail_desc
                ));
            }
        }
    }

    if results.is_empty() && !opts.raw {
        text.push_str("(0 matches)\n");
        if !opts.fixed && opts.pattern.contains("\\|") {
            text.push_str("[hint: hush grep uses ERE regex — use '|' instead of '\\|' for alternation]\n");
        }
    }

    if !opts.fixed && literal_fallback {
        text.push_str("[note: invalid regex, fell back to literal search]\n");
    }

    if scan_capped { text.push_str(&format!("... [grep scan capped at {} files (max_depth={}); narrow path/glob]\n", MAX_GREP_FILES_SCANNED, effective_depth)); }
    else if truncated { text.push_str(&format!("... [match limit {} reached; narrow path/glob or pass -m N]\n", lim)); }
    Ok((text, json!({
        "pattern": opts.pattern,
        "kind": req_kind,
        "kind_fallback": kind_fallback,
        "literal_fallback": literal_fallback,
        "def_files": def_files,
        "count": results.len(),
        "max_depth": effective_depth,
        "truncated": truncated || scan_capped,
        "matches": results
    })))
}

pub fn read_file_lines(ctx: &ExecContext, raw_spec: &str, start_override: Option<usize>, end_override: Option<usize>, line_numbers: bool) -> Result<(String, Value), ApiError> {
    let (raw_path, slice_start, slice_end) = parse_path_line_slice(raw_spec);
    let path = ctx.resolve_existing(raw_path)?;
    if path.is_dir() { return Err(ApiError::usage(format!("'{}' is a directory", path.display()))); }
    let bytes = read_text_file_bounded(&path)?;
    if bytes.iter().take(8192).any(|&b| b == 0) {
        return Err(ApiError::new("INVALID_ENCODING", format!("refusing to cat binary file: {} ({} bytes)", path.display(), bytes.len())));
    }
    let (sha, content) = (sha256_hex(&bytes), String::from_utf8_lossy(&bytes));
    let norm = normalize_lines(&content);
    let lines = split_normalized_lines(&norm);
    let total = lines.len();
    let is_sliced = start_override.is_some() || end_override.is_some() || slice_start.is_some() || slice_end.is_some();
    let (start, end) = (start_override.or(slice_start).unwrap_or(1).max(1), end_override.or(slice_end).unwrap_or(total).min(total));
    let (out, j_start, j_end) = if start <= total && end >= start {
        (format_line_slice(&lines[(start - 1)..end], start, total, line_numbers), start, end)
    } else if is_sliced && start > total {
        (format!("(EOF: file has {} lines)\n", total), 0, 0)
    } else {
        (String::new(), 0, 0)
    };
    let val = json!({ "path": path.display().to_string(), "sha256": sha, "total_lines": total, "start_line": j_start, "end_line": j_end, "content": &out });
    Ok((out, val))
}

pub fn write_bytes_atomic(path: &Path, bytes: &[u8], #[allow(unused_variables)] owner_only_mode: bool) -> Result<(), ApiError> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) { fs::create_dir_all(parent)?; }
    let mut nonce = [0u8; 8];
    rand::thread_rng().fill_bytes(&mut nonce);
    let tmp = PathBuf::from(format!("{}.hush.tmp.{}.{:016x}", path.display(), std::process::id(), u64::from_le_bytes(nonce)));
    let write_tmp = || -> std::io::Result<()> {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if owner_only_mode { use std::os::unix::fs::OpenOptionsExt; opts.mode(0o600); }
        let mut f = opts.open(&tmp)?;
        f.write_all(bytes)?;
        let _ = f.sync_all();
        Ok(())
    };
    if let Err(e) = write_tmp() { let _ = fs::remove_file(&tmp); return Err(e.into()); }
    if let Err(rename_err) = fs::rename(&tmp, path) {
        if fs::symlink_metadata(path).map(|m| m.file_type().is_symlink()).unwrap_or(false) {
            let _ = fs::remove_file(&tmp);
            return Err(rename_err.into());
        }
        let fallback = fs::write(path, bytes);
        let _ = fs::remove_file(&tmp);
        fallback?;
    }
    #[cfg(unix)]
    if owner_only_mode { use std::os::unix::fs::PermissionsExt; let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600)); }
    Ok(())
}

fn verify_expected_sha(bytes: &[u8], expected: Option<&str>) -> Result<String, ApiError> {
    let cur = sha256_hex(bytes);
    if let Some(exp) = expected.filter(|s| !s.is_empty()) {
        if !cur.eq_ignore_ascii_case(exp) { return Err(ApiError::new("HASH_MISMATCH", format!("sha256 mismatch: expected {}, got {}", exp, cur))); }
    }
    Ok(cur)
}

fn create_backup_if_requested(ctx: &ExecContext, path: &Path, backup: bool) -> Result<(), ApiError> {
    if !backup || !path.exists() { return Ok(()); }
    let bak = PathBuf::from(format!("{}.bak", path.display()));
    ctx.validate_path(&bak)?;
    fs::copy(path, &bak)?;
    Ok(())
}

pub fn sniff_file_eol(path: &Path) -> Option<&'static str> {
    use std::io::Read;
    let mut buf = [0u8; 8192];
    let n = fs::File::open(path).ok()?.read(&mut buf).ok()?;
    if buf[..n].windows(2).any(|w| w == b"\r\n") { Some("\r\n") } else if buf[..n].contains(&b'\n') { Some("\n") } else { None }
}

pub fn normalize_write_eol(ctx: &ExecContext, raw_path: &str, mut body: String, eol_mode: &str) -> Result<String, ApiError> {
    let mode = eol_mode.trim().to_ascii_lowercase();
    if !matches!(mode.as_str(), "" | "keep" | "crlf" | "lf") {
        return Err(ApiError::usage(format!("write: invalid --eol '{}' (expected keep|crlf|lf)", mode)));
    }
    let target_eol = match mode.as_str() {
        "crlf" => Some("\r\n"),
        "lf" => Some("\n"),
        _ => ctx.resolve_path(raw_path).ok().and_then(|rp| sniff_file_eol(&rp)),
    };
    if let Some(eol) = target_eol {
        let ok = if eol == "\r\n" {
            !body.bytes().enumerate().any(|(i, b)| b == b'\n' && (i == 0 || body.as_bytes()[i - 1] != b'\r'))
        } else {
            !body.contains('\r')
        };
        if !ok {
            let norm = body.replace("\r\n", "\n").replace('\r', "\n");
            body = if eol == "\r\n" { norm.replace('\n', "\r\n") } else { norm };
        }
    }
    Ok(body)
}

pub fn write_file_atomic(ctx: &ExecContext, raw_path: &str, content: &str, expected_sha256: Option<&str>, backup: bool) -> Result<Value, ApiError> {
    ctx.check_readonly("write")?;
    let path = ctx.resolve_path(raw_path)?;
    if let Some(exp) = expected_sha256.filter(|s| !s.is_empty()) {
        if !path.exists() { return Err(ApiError::new("HASH_MISMATCH", format!("sha256 mismatch: expected {}, but file does not exist", exp))); }
        verify_expected_sha(&fs::read(&path)?, Some(exp))?;
    }
    create_backup_if_requested(ctx, &path, backup)?;
    write_bytes_atomic(&path, content.as_bytes(), false)?;
    let line_count = split_normalized_lines(&normalize_lines(content)).len();
    Ok(json!({ "path": path.display().to_string(), "bytes": content.len(), "lines": line_count, "sha256": sha256_hex(content.as_bytes()) }))
}

pub fn format_write_summary(display_path: &str, val: &Value) -> String {
    format!(
        "wrote {} ({} bytes, {} lines)\n",
        display_path,
        val["bytes"].as_u64().unwrap_or(0),
        val["lines"].as_u64().unwrap_or(0)
    )
}

fn detect_line_ending(s: &str) -> &'static str { if s.contains("\r\n") { "\r\n" } else { "\n" } }

#[derive(Debug, Clone)]
pub struct ReplaceEdit<'a> {
    pub old_text: &'a str,
    pub new_text: &'a str,
    pub replace_all: bool,
}

fn edit_file_with<F>(ctx: &ExecContext, raw_path: &str, expected_sha256: Option<&str>, dry_run: bool, backup: bool, transform: F) -> Result<Value, ApiError>
where F: FnOnce(&str) -> Result<String, ApiError> {
    ctx.check_readonly("edit")?;
    let path = ctx.resolve_existing(raw_path)?;
    let bytes = fs::read(&path)?;
    let cur_sha = verify_expected_sha(&bytes, expected_sha256)?;
    if bytes.contains(&0) { return Err(ApiError::new("INVALID_ENCODING", format!("refusing to edit binary file (contains NUL): {}", path.display()))); }
    let orig = String::from_utf8(bytes).map_err(|_| ApiError::new("INVALID_ENCODING", format!("refusing to edit non-UTF-8 or binary file: {}", path.display())))?;
    let updated = match transform(&orig) {
        Ok(u) => u,
        Err(mut err) => {
            match err.details.as_mut().and_then(|v| v.as_object_mut()) {
                Some(map) => { map.entry("sha256".to_string()).or_insert_with(|| json!(cur_sha)); }
                None => { err.details = Some(json!({ "sha256": cur_sha })); }
            }
            return Err(err);
        }
    };
    let changed = updated != orig;
    if !dry_run && changed { create_backup_if_requested(ctx, &path, backup)?; write_bytes_atomic(&path, updated.as_bytes(), false)?; }
    Ok(json!({
        "path": path.display().to_string(), "changed": changed, "dry_run": dry_run,
        "sha256": sha256_hex(updated.as_bytes()), "diff": if changed { unified_line_diff(&orig, &updated, 2) } else { String::new() },
    }))
}

pub fn edit_file_batch_replace(
    ctx: &ExecContext, raw_path: &str, edits: &[ReplaceEdit<'_>],
    expected_sha256: Option<&str>, dry_run: bool, backup: bool,
) -> Result<Value, ApiError> {
    if edits.is_empty() { return Err(ApiError::usage("edits array cannot be empty")); }
    for (idx, edit) in edits.iter().enumerate() {
        if edit.old_text.is_empty() {
            return Err(ApiError::usage(if edits.len() == 1 {
                "edit --old-text cannot be empty".to_string()
            } else {
                format!("edits[{}].old_text cannot be empty", idx)
            }));
        }
    }
    let is_batch = edits.len() > 1;
    edit_file_with(ctx, raw_path, expected_sha256, dry_run, backup, |orig| {
        let eol = detect_line_ending(orig);
        let mut cur = orig.to_string();
        let mut failures: Vec<(usize, &'static str, String, Option<Vec<Value>>, Option<&'static str>)> = Vec::new();
        for (idx, edit) in edits.iter().enumerate() {
            let norm_new = if eol == "\r\n" { edit.new_text.replace("\r\n", "\n").replace('\n', "\r\n") } else { edit.new_text.to_string() };
            let count = cur.matches(edit.old_text).count();
            if count > 0 {
                if count > 1 && !edit.replace_all {
                    let hit_lines: Vec<String> = cur.match_indices(edit.old_text).take(10)
                        .map(|(off, _)| (cur[..off].bytes().filter(|&b| b == b'\n').count() + 1).to_string()).collect();
                    if is_batch {
                        failures.push((
                            idx,
                            "CONFLICT",
                            format!("edits[{}]: old_text matched {} times (lines: {}); pass replace_all or provide more context", idx, count, hit_lines.join(", ")),
                            None,
                            None,
                        ));
                        continue;
                    }
                    return Err(ApiError::conflict(format!("old_text matched {} times (lines: {}); pass replace_all (--all) or provide more context", count, hit_lines.join(", "))));
                }
                cur = if edit.replace_all { cur.replace(edit.old_text, &norm_new) } else { cur.replacen(edit.old_text, &norm_new, 1) };
                continue;
            }
            if let Some(next) = try_trimmed_line_replace(&cur, edit.old_text, edit.new_text, edit.replace_all) {
                cur = next;
                continue;
            }
            let nearby = find_nearby_context(&cur, edit.old_text);
            let smart = nearby.iter().any(|item| item.get("text").and_then(|v| v.as_str()).is_some_and(contains_smart_quotes))
                || (nearby.is_empty() && contains_smart_quotes(&cur));
            let hint = smart.then_some(if ctx.opts.mcp_mode {
                "target file contains smart quotes (U+201C/U+201D/U+2018/U+2019); copy the exact Unicode quote characters into old_text"
            } else {
                "target file contains smart quotes (U+201C/U+201D/U+2018/U+2019); use `hush --unescape edit ...` with \\u201c / \\u201d or `hush --from-json` to avoid host shell scanner blocks"
            });
            if is_batch {
                failures.push((
                    idx,
                    "NOT_FOUND",
                    format!("edits[{}]: old_text not found in file", idx),
                    Some(nearby),
                    hint,
                ));
                continue;
            }
            let mut details = json!({ "nearby_context": nearby });
            if let Some(h) = hint {
                details["hint"] = json!(h);
            }
            return Err(ApiError::with_details("NOT_FOUND", "old_text not found in file", details));
        }
        if failures.len() == 1 {
            let (idx, code, msg, nearby, hint) = failures.pop().unwrap();
            let mut details = json!({ "edit_index": idx });
            if let Some(nb) = nearby {
                details["nearby_context"] = json!(nb);
            }
            if let Some(h) = hint {
                details["hint"] = json!(h);
            }
            return Err(ApiError::with_details(code, format!("{} (no changes written)", msg), details));
        }
        if failures.len() > 1 {
            let code = failures[0].1;
            let failed_count = failures.len();
            let items: Vec<Value> = failures.into_iter().map(|(idx, fcode, fmsg, nearby, hint)| {
                let mut obj = json!({
                    "edit_index": idx,
                    "code": fcode,
                    "message": fmsg,
                });
                if let Some(nb) = nearby {
                    obj["nearby_context"] = json!(nb);
                }
                if let Some(h) = hint {
                    obj["hint"] = json!(h);
                }
                obj
            }).collect();
            return Err(ApiError::with_details(
                code,
                format!("{} of {} edits failed (no changes written)", failed_count, edits.len()),
                json!({
                    "failed_count": failed_count,
                    "total_edits": edits.len(),
                    "failures": items,
                }),
            ));
        }
        Ok(cur)
    })
}

pub fn edit_file_replace(
    ctx: &ExecContext, raw_path: &str, old_str: &str, new_str: &str,
    replace_all: bool, expected_sha256: Option<&str>, dry_run: bool, backup: bool,
) -> Result<Value, ApiError> {
    let single = [ReplaceEdit { old_text: old_str, new_text: new_str, replace_all }];
    edit_file_batch_replace(ctx, raw_path, &single, expected_sha256, dry_run, backup)
}

/// Format a compact MCP status line for a successful edit (omitting full diff and hash).
pub fn format_edit_compact_summary(target_disp: &str, val: &Value) -> String {
    let diff = val["diff"].as_str().unwrap_or("");
    if val["changed"].as_bool() != Some(true) || diff.is_empty() {
        return format!("OK {} (no changes)\n", target_disp);
    }
    let (mut added, mut deleted) = (0usize, 0usize);
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut cur_new: usize = 1;
    let mut hunk_span: Option<(usize, usize)> = None;
    let push_span = |spans: &mut Vec<(usize, usize)>, span: &mut Option<(usize, usize)>| {
        if let Some(s) = span.take() {
            spans.push(s);
        }
    };
    for line in diff.lines() {
        if let Some(rest) = line.strip_prefix("@@ ") {
            push_span(&mut spans, &mut hunk_span);
            if let Some(plus_part) = rest.split_whitespace().find(|t| t.starts_with('+')) {
                let start_s = plus_part[1..].split(',').next().unwrap_or("1");
                cur_new = start_s.parse::<usize>().unwrap_or(1).max(1);
            }
            continue;
        }
        if line.starts_with("+++") || line.starts_with("---") {
            continue;
        }
        if line.starts_with('+') {
            added += 1;
            let ln = cur_new.max(1);
            hunk_span = Some(match hunk_span {
                Some((lo, hi)) => (lo.min(ln), hi.max(ln)),
                None => (ln, ln),
            });
            cur_new += 1;
        } else if line.starts_with('-') {
            deleted += 1;
            let ln = cur_new.max(1);
            hunk_span = Some(match hunk_span {
                Some((lo, hi)) => (lo.min(ln), hi.max(ln)),
                None => (ln, ln),
            });
        } else if line.starts_with(' ') {
            cur_new += 1;
        }
    }
    push_span(&mut spans, &mut hunk_span);
    let range_str = if spans.is_empty() {
        String::new()
    } else if spans.len() <= 3 {
        spans.iter().map(|&(lo, hi)| if lo == hi { format!("L{}", lo) } else { format!("L{}-L{}", lo, hi) }).collect::<Vec<_>>().join(",")
    } else {
        format!("L{}-L{}", spans.first().unwrap().0, spans.last().unwrap().1)
    };
    if range_str.is_empty() {
        format!("OK {} (+{} -{})\n", target_disp, added, deleted)
    } else {
        format!("OK {} (+{} -{} @ {})\n", target_disp, added, deleted, range_str)
    }
}

fn try_trimmed_line_replace(orig: &str, old_str: &str, new_str: &str, replace_all: bool) -> Option<String> {
    let (old_lines, orig_lines): (Vec<&str>, Vec<&str>) = (old_str.lines().map(str::trim).collect(), orig.lines().collect());
    if old_lines.is_empty() || orig_lines.len() < old_lines.len() { return None; }
    let (mut hits, mut i) = (Vec::new(), 0);
    while i + old_lines.len() <= orig_lines.len() {
        if (0..old_lines.len()).all(|j| orig_lines[i + j].trim() == old_lines[j]) { hits.push(i); i += old_lines.len(); } else { i += 1; }
    }
    if hits.is_empty() || (hits.len() > 1 && !replace_all) { return None; }
    let (eol, new_lines, mut out, mut pos) = (detect_line_ending(orig), new_str.lines().collect::<Vec<_>>(), Vec::new(), 0usize);
    for idx in hits { out.extend_from_slice(&orig_lines[pos..idx]); out.extend_from_slice(&new_lines); pos = idx + old_lines.len(); }
    out.extend_from_slice(&orig_lines[pos..]);
    let mut res = out.join(eol);
    if orig.ends_with('\n') && !out.is_empty() { res.push_str(eol); }
    Some(res)
}

fn contains_smart_quotes(s: &str) -> bool {
    s.chars().any(|c| matches!(c, '\u{201C}' | '\u{201D}' | '\u{2018}' | '\u{2019}' | '\u{201E}' | '\u{201A}'))
}

fn is_low_signal_anchor(trimmed_lower: &str) -> bool {
    if !trimmed_lower.chars().any(|c| c.is_alphanumeric()) {
        return true;
    }
    if trimmed_lower.len() <= 3 {
        return true;
    }
    matches!(
        trimmed_lower,
        "#[test]" | "#[cfg(test)]" | "else {" | "} else {" | "return;" | "break;" | "continue;" | "ok(())"
    )
}

fn find_nearby_context(orig: &str, needle: &str) -> Vec<Value> {
    let orig_lines: Vec<&str> = orig.lines().collect();
    if orig_lines.is_empty() { return Vec::new(); }
    let orig_norm: Vec<String> = orig_lines.iter().map(|l| l.trim().to_lowercase()).collect();
    let orig_keys: Vec<String> = orig_norm.iter().map(|l| l.chars().take(64).collect()).collect();

    struct Cand {
        offset: usize,
        key: String,
        probe: String,
        low_signal: bool,
        hits: Vec<usize>,
    }

    let mut cands: Vec<Cand> = Vec::new();
    for (offset, raw) in needle.lines().enumerate() {
        let trimmed = raw.trim().to_lowercase();
        if trimmed.is_empty() { continue; }
        let key: String = trimmed.chars().take(64).collect();
        let probe: String = trimmed.chars().take(24).collect();
        let low_signal = is_low_signal_anchor(&trimmed);
        let hits: Vec<usize> = orig_keys.iter().enumerate()
            .filter_map(|(idx, k)| (k == &key).then_some(idx))
            .collect();
        cands.push(Cand { offset, key, probe, low_signal, hits });
    }
    if cands.is_empty() { return Vec::new(); }

    let score_window = |anchor_line: usize, anchor_offset: usize| -> usize {
        let base = anchor_line as isize - anchor_offset as isize;
        let mut score = 0usize;
        for c in &cands {
            let target = base + c.offset as isize;
            if target >= 0 && (target as usize) < orig_keys.len() {
                let ti = target as usize;
                if orig_keys[ti] == c.key {
                    score += 3;
                    continue;
                }
                if !c.probe.is_empty() && orig_norm[ti].contains(&c.probe) {
                    score += 2;
                    continue;
                }
            }
            for delta in [-1isize, 1isize] {
                let nb = target + delta;
                if nb >= 0 && (nb as usize) < orig_keys.len() && orig_keys[nb as usize] == c.key {
                    score += 1;
                    break;
                }
            }
        }
        score
    };

    let pick_best_hit = |hits: &[usize], offset: usize| -> Option<(usize, usize, usize)> {
        hits.iter()
            .take(1000)
            .copied()
            .map(|line| (line, offset, score_window(line, offset)))
            .max_by(|a, b| a.2.cmp(&b.2).then_with(|| b.0.cmp(&a.0)))
    };

    // Tier 1: exact trimmed match on non-low-signal lines (rarest first, tie-break longest)
    let best_strong_exact = cands.iter()
        .filter(|c| !c.low_signal && !c.hits.is_empty())
        .min_by(|a, b| a.hits.len().cmp(&b.hits.len()).then_with(|| b.key.len().cmp(&a.key.len())));

    let exact_pick = best_strong_exact.and_then(|anchor| {
        pick_best_hit(&anchor.hits, anchor.offset).map(|(line, off, score)| (line, off, score, anchor.hits.len()))
    });

    // Tier 2: substring (first 24 chars) match on non-low-signal lines.
    // Run when Tier 1 missed OR when Tier 1's rarest anchor is high-frequency boilerplate (>10 hits).
    let sub_pick = if exact_pick.is_none_or(|(_, _, _, freq)| freq > 10) {
        let strong_sub = cands.iter()
            .filter(|c| !c.low_signal && !c.probe.is_empty())
            .filter_map(|c| {
                let sub_hits: Vec<usize> = orig_norm.iter().enumerate()
                    .filter_map(|(idx, l)| l.contains(&c.probe).then_some(idx))
                    .collect();
                (!sub_hits.is_empty()).then_some((c, sub_hits))
            })
            .min_by(|(a, ha), (b, hb)| ha.len().cmp(&hb.len()).then_with(|| b.key.len().cmp(&a.key.len())));
        strong_sub.and_then(|(anchor, sub_hits)| {
            pick_best_hit(&sub_hits, anchor.offset).map(|(line, off, score)| (line, off, score, sub_hits.len()))
        })
    } else {
        None
    };

    let best_anchor = match (exact_pick, sub_pick) {
        (Some(e), Some(s)) => {
            if s.2 > e.2 || (s.2 == e.2 && s.3 < e.3) {
                Some((s.0, s.1))
            } else {
                Some((e.0, e.1))
            }
        }
        (Some(e), None) => Some((e.0, e.1)),
        (None, Some(s)) => Some((s.0, s.1)),
        (None, None) => {
            // Tier 3: fallback to low-signal exact matches (e.g. needle only has boilerplate lines)
            let best_low = cands.iter()
                .filter(|c| !c.hits.is_empty())
                .min_by(|a, b| a.hits.len().cmp(&b.hits.len()).then_with(|| b.key.len().cmp(&a.key.len())));
            best_low
                .and_then(|anchor| pick_best_hit(&anchor.hits, anchor.offset))
                .map(|(line, off, _)| (line, off))
        }
    };

    let Some((best_line, best_offset)) = best_anchor else { return Vec::new() };
    const MAX_NEARBY_LINES: usize = 24;
    let needle_lines = needle.lines().count().max(1);
    let (mut win_start, mut win_end) = if needle_lines <= 2 {
        (best_line.saturating_sub(4), (best_line + 6).min(orig_lines.len()))
    } else {
        let est_start = best_line.saturating_sub(best_offset);
        let est_end = (est_start + needle_lines).min(orig_lines.len());
        (est_start.saturating_sub(3), (est_end + 3).min(orig_lines.len()))
    };
    if win_end.saturating_sub(win_start) > MAX_NEARBY_LINES {
        win_start = best_line.saturating_sub(8);
        win_end = (win_start + MAX_NEARBY_LINES).min(orig_lines.len());
        if win_end - win_start < MAX_NEARBY_LINES {
            win_start = win_end.saturating_sub(MAX_NEARBY_LINES);
        }
    }
    (win_start..win_end)
        .map(|i| json!({ "line_number": i + 1, "text": orig_lines[i] }))
        .collect()
}

pub fn edit_file_lines(
    ctx: &ExecContext, raw_path: &str, start_line: usize, end_line: usize,
    new_content: &str, expected_sha256: Option<&str>, dry_run: bool, backup: bool,
) -> Result<Value, ApiError> {
    edit_file_with(ctx, raw_path, expected_sha256, dry_run, backup, |orig| {
        let (eol, lines): (&str, Vec<&str>) = (detect_line_ending(orig), orig.lines().collect());
        if start_line == 0 || end_line < start_line || start_line > lines.len() + 1 { return Err(ApiError::usage("invalid line range")); }
        let mut out: Vec<&str> = Vec::with_capacity(lines.len());
        out.extend_from_slice(&lines[..(start_line - 1).min(lines.len())]);
        if !new_content.is_empty() { out.extend(new_content.lines()); }
        out.extend_from_slice(&lines[end_line.min(lines.len())..]);
        let mut updated = out.join(eol);
        if orig.ends_with('\n') && !out.is_empty() { updated.push_str(eol); }
        Ok(updated)
    })
}

#[derive(Clone, Copy)]
enum DiffOp { Eq(usize, usize), Del(usize), Add(usize) }

fn diff_segment<'a>(a: &[&'a str], b: &[&'a str], a_off: usize, b_off: usize, ops: &mut Vec<DiffOp>) {
    let mut pre = 0;
    while pre < a.len() && pre < b.len() && a[pre] == b[pre] {
        ops.push(DiffOp::Eq(a_off + pre, b_off + pre));
        pre += 1;
    }
    let mut suf = 0;
    while suf < a.len() - pre && suf < b.len() - pre && a[a.len() - 1 - suf] == b[b.len() - 1 - suf] {
        suf += 1;
    }
    let (am, bm) = (&a[pre..a.len() - suf], &b[pre..b.len() - suf]);
    let (am_off, bm_off) = (a_off + pre, b_off + pre);

    if am.is_empty() {
        ops.extend((0..bm.len()).map(|j| DiffOp::Add(bm_off + j)));
    } else if bm.is_empty() {
        ops.extend((0..am.len()).map(|i| DiffOp::Del(am_off + i)));
    } else if am.len().saturating_mul(bm.len()) <= 250_000 {
        let (m, n, w) = (am.len(), bm.len(), bm.len() + 1);
        let mut dp = vec![0u32; (m + 1) * w];
        for i in (0..m).rev() {
            for j in (0..n).rev() {
                dp[i * w + j] = if am[i] == bm[j] {
                    dp[(i + 1) * w + j + 1] + 1
                } else {
                    dp[(i + 1) * w + j].max(dp[i * w + j + 1])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < m && j < n {
            if am[i] == bm[j] {
                ops.push(DiffOp::Eq(am_off + i, bm_off + j));
                i += 1;
                j += 1;
            } else if dp[(i + 1) * w + j] >= dp[i * w + j + 1] {
                ops.push(DiffOp::Del(am_off + i));
                i += 1;
            } else {
                ops.push(DiffOp::Add(bm_off + j));
                j += 1;
            }
        }
        ops.extend((i..m).map(|k| DiffOp::Del(am_off + k)));
        ops.extend((j..n).map(|k| DiffOp::Add(bm_off + k)));
    } else {
        // Patience unique-line anchor splitting + LIS (O(N log N)) before recursing into small gaps.
        let mut a_pos: std::collections::HashMap<&str, Option<usize>> = std::collections::HashMap::with_capacity(am.len());
        for (i, &line) in am.iter().enumerate() {
            a_pos.entry(line).and_modify(|v| *v = None).or_insert(Some(i));
        }
        let mut b_pos: std::collections::HashMap<&str, Option<usize>> = std::collections::HashMap::with_capacity(bm.len());
        for (j, &line) in bm.iter().enumerate() {
            b_pos.entry(line).and_modify(|v| *v = None).or_insert(Some(j));
        }
        let mut pairs: Vec<(usize, usize)> = Vec::new();
        for (i, &line) in am.iter().enumerate() {
            if let Some(Some(_)) = a_pos.get(line) {
                if let Some(Some(j)) = b_pos.get(line) {
                    pairs.push((i, *j));
                }
            }
        }
        if pairs.is_empty() {
            ops.extend((0..am.len()).map(|i| DiffOp::Del(am_off + i)));
            ops.extend((0..bm.len()).map(|j| DiffOp::Add(bm_off + j)));
        } else {
            let mut tails: Vec<usize> = Vec::new();
            let mut prev: Vec<Option<usize>> = vec![None; pairs.len()];
            for (idx, &(_, bj)) in pairs.iter().enumerate() {
                let pos = tails.partition_point(|&ti| pairs[ti].1 < bj);
                if pos > 0 { prev[idx] = Some(tails[pos - 1]); }
                if pos == tails.len() { tails.push(idx); } else { tails[pos] = idx; }
            }
            let mut anchors: Vec<(usize, usize)> = Vec::with_capacity(tails.len());
            let mut cur = tails.last().copied();
            while let Some(idx) = cur {
                anchors.push(pairs[idx]);
                cur = prev[idx];
            }
            anchors.reverse();

            let (mut ai, mut bj) = (0usize, 0usize);
            for (next_a, next_b) in anchors {
                diff_segment(&am[ai..next_a], &bm[bj..next_b], am_off + ai, bm_off + bj, ops);
                ops.push(DiffOp::Eq(am_off + next_a, bm_off + next_b));
                ai = next_a + 1;
                bj = next_b + 1;
            }
            diff_segment(&am[ai..], &bm[bj..], am_off + ai, bm_off + bj, ops);
        }
    }

    for k in 0..suf {
        ops.push(DiffOp::Eq(a_off + a.len() - suf + k, b_off + b.len() - suf + k));
    }
}

/// Fast native unified diff (`-U<ctx>`) with prefix/suffix trimming, Patience unique-line anchoring, and LCS edit script.
pub fn unified_line_diff(old: &str, new: &str, ctx: usize) -> String {
    if old == new { return String::new(); }
    let (old_l, new_l): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
    let mut ops: Vec<DiffOp> = Vec::with_capacity(old_l.len().max(new_l.len()) + 16);
    diff_segment(&old_l, &new_l, 0, 0, &mut ops);

    let mut hunks: Vec<(usize, usize)> = Vec::new();
    for (idx, o) in ops.iter().enumerate() {
        if matches!(o, DiffOp::Eq(_, _)) { continue; }
        let (lo, hi) = (idx.saturating_sub(ctx), (idx + ctx + 1).min(ops.len()));
        if let Some(last) = hunks.last_mut().filter(|l| lo <= l.1) { last.1 = last.1.max(hi); } else { hunks.push((lo, hi)); }
    }
    let mut out = String::new();
    for (lo, hi) in hunks {
        let slice = &ops[lo..hi];
        let old_cnt = slice.iter().filter(|o| matches!(o, DiffOp::Eq(_, _) | DiffOp::Del(_))).count();
        let new_cnt = slice.iter().filter(|o| matches!(o, DiffOp::Eq(_, _) | DiffOp::Add(_))).count();
        let old_start = slice.iter().find_map(|o| match o { DiffOp::Eq(i, _) | DiffOp::Del(i) => Some(*i + 1), _ => None }).unwrap_or(1);
        let new_start = slice.iter().find_map(|o| match o { DiffOp::Eq(_, j) | DiffOp::Add(j) => Some(*j + 1), _ => None }).unwrap_or(1);
        out.push_str(&format!("@@ -{},{} +{},{} @@\n", old_start, old_cnt, new_start, new_cnt));
        for &o in slice {
            let (sig, line) = match o { DiffOp::Eq(i, _) => (' ', old_l[i]), DiffOp::Del(i) => ('-', old_l[i]), DiffOp::Add(j) => ('+', new_l[j]) };
            out.push(sig); out.push_str(line); out.push('\n');
        }
    }
    out
}

pub fn stat_path(ctx: &ExecContext, raw_path: &str) -> Result<(String, Value), ApiError> {
    stat_path_opts(ctx, raw_path, false)
}

pub fn stat_path_opts(ctx: &ExecContext, raw_path: &str, include_sha256: bool) -> Result<(String, Value), ApiError> {
    let path = ctx.resolve_path(raw_path)?;
    if !path.exists() { return Ok((format!("{}: not found\n", path.display()), json!({ "path": path.display().to_string(), "exists": false }))); }
    let meta = fs::metadata(&path)?;
    let (is_dir, size) = (meta.is_dir(), meta.len());
    let mtime = meta.modified().ok().map(|t| DateTime::<Utc>::from(t).to_rfc3339()).unwrap_or_default();
    let sha = (include_sha256 && !is_dir && size <= 16 * 1024 * 1024).then(|| fs::read(&path).ok().map(|b| sha256_hex(&b))).flatten();
    let typ = if is_dir { "dir" } else { "file" };
    let mut text = format!("path: {}\ntype: {}\nsize: {} ({})\nmodified: {}\n", path.display(), typ, size, format_size(size), mtime);
    if let Some(h) = &sha { text.push_str(&format!("sha256: {}\n", h)); }
    Ok((text, json!({ "path": path.display().to_string(), "exists": true, "type": typ, "size": size, "modified_utc": mtime, "sha256": sha })))
}

pub fn mkdir_path(ctx: &ExecContext, raw_path: &str) -> Result<Value, ApiError> {
    ctx.check_readonly("mkdir")?;
    let path = ctx.resolve_path(raw_path)?;
    fs::create_dir_all(&path)?;
    Ok(json!({ "path": path.display().to_string(), "created": true }))
}

pub fn delete_path(ctx: &ExecContext, raw_path: &str) -> Result<Value, ApiError> {
    ctx.check_readonly("rm")?;
    let path = ctx.resolve_path_nofollow(raw_path)?;
    let meta = fs::symlink_metadata(&path).map_err(|e| if e.kind() == std::io::ErrorKind::NotFound { ApiError::not_found(format!("path not found: {}", path.display())) } else { e.into() })?;
    let (pc, pr, cwd) = (clean_path(&path), resolve_real_path(&path), ctx.effective_cwd());
    if path.parent().is_none() || pc == clean_path(&cwd) || pr == resolve_real_path(&cwd)
        || ctx.sandbox_root.as_deref().is_some_and(|r| pc == clean_path(r) || pr == resolve_real_path(r))
    {
        return Err(ApiError::denied(format!("refusing to delete sandbox, working directory, or filesystem root: {}", path.display())));
    }
    if meta.file_type().is_symlink() {
        if let Err(e) = fs::remove_file(&path) { if fs::remove_dir(&path).is_err() { return Err(e.into()); } }
    } else if meta.is_dir() { fs::remove_dir_all(&path)?; } else { fs::remove_file(&path)?; }
    Ok(json!({ "path": path.display().to_string(), "deleted": true }))
}

fn validate_final_dst(ctx: &ExecContext, src: &Path, dst: &Path) -> Result<PathBuf, ApiError> {
    let final_dst = if dst.is_dir() { dst.join(src.file_name().unwrap_or_default()) } else { dst.to_path_buf() };
    ctx.validate_path(&final_dst)?;
    Ok(final_dst)
}

pub fn copy_path(ctx: &ExecContext, src_raw: &str, dst_raw: &str) -> Result<Value, ApiError> {
    ctx.check_readonly("cp")?;
    let (src, dst) = (ctx.resolve_path(src_raw)?, ctx.resolve_path(dst_raw)?);
    let src_meta = fs::symlink_metadata(&src).map_err(|e| if e.kind() == std::io::ErrorKind::NotFound { ApiError::not_found(format!("source not found: {}", src.display())) } else { e.into() })?;
    let src_real = resolve_real_path(&src);
    ctx.validate_path(&src_real)?;
    if src_meta.is_dir() || (src_meta.file_type().is_symlink() && src_real.is_dir()) {
        if is_path_within_root(&src_real, &resolve_real_path(&dst)) {
            return Err(ApiError::usage(format!("cannot copy directory into itself: {} -> {}", src.display(), dst.display())));
        }
        copy_dir_recursive(ctx, &src, &dst, &mut HashSet::from([src_real]), 0)?;
    } else {
        let final_dst = validate_final_dst(ctx, &src, &dst)?;
        if let Some(p) = final_dst.parent() { fs::create_dir_all(p)?; }
        fs::copy(&src, &final_dst)?;
    }
    Ok(json!({ "src": src.display().to_string(), "dst": dst.display().to_string(), "copied": true }))
}

fn copy_dir_recursive(ctx: &ExecContext, src: &Path, dst: &Path, visited: &mut HashSet<PathBuf>, depth: usize) -> Result<(), ApiError> {
    if depth > MAX_WALK_DEPTH {
        return Err(ApiError::usage(format!("directory copy exceeded max recursion depth ({}): {}", MAX_WALK_DEPTH, src.display())));
    }
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)?.flatten() {
        let (s, d, ft) = (entry.path(), dst.join(entry.file_name()), entry.file_type()?);
        ctx.validate_path(&d)?;
        if ft.is_symlink() {
            let real = resolve_real_path(&s);
            ctx.validate_path(&real)?;
            if !real.is_dir() { fs::copy(&real, &d)?; }
        } else if ft.is_dir() {
            let real = resolve_real_path(&s);
            if !visited.insert(real.clone()) { return Err(ApiError::usage(format!("detected directory cycle while copying: {}", s.display()))); }
            let res = copy_dir_recursive(ctx, &s, &d, visited, depth + 1);
            visited.remove(&real);
            res?;
        } else { fs::copy(&s, &d)?; }
    }
    Ok(())
}

pub fn move_path(ctx: &ExecContext, src_raw: &str, dst_raw: &str) -> Result<Value, ApiError> {
    ctx.check_readonly("mv")?;
    let (src, dst) = (ctx.resolve_existing(src_raw)?, ctx.resolve_path(dst_raw)?);
    let final_dst = validate_final_dst(ctx, &src, &dst)?;
    if let Some(p) = final_dst.parent() { fs::create_dir_all(p)?; }
    if fs::rename(&src, &final_dst).is_err() {
        if src.is_dir() {
            let src_real = resolve_real_path(&src);
            if is_path_within_root(&src_real, &resolve_real_path(&final_dst)) {
                return Err(ApiError::usage(format!("cannot move directory into itself: {} -> {}", src.display(), final_dst.display())));
            }
            copy_dir_recursive(ctx, &src, &final_dst, &mut HashSet::from([src_real]), 0)?;
            fs::remove_dir_all(&src)?;
        } else { fs::copy(&src, &final_dst)?; fs::remove_file(&src)?; }
    }
    Ok(json!({ "src": src.display().to_string(), "dst": final_dst.display().to_string(), "moved": true }))
}

pub fn which_cmd(name: &str) -> Option<PathBuf> {
    let trimmed = name.trim();
    if trimmed.is_empty() { return None; }
    let p = Path::new(trimmed);
    if p.is_absolute() && p.is_file() { return Some(clean_path(p)); }
    let path_var = std::env::var_os("PATH")?;
    let exts: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD;.PS1".into())
            .split(';').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
    } else { Vec::new() };
    let has_ext = p.extension().is_some();
    for dir in std::env::split_paths(&path_var) {
        if cfg!(windows) && !has_ext {
            for ext in &exts {
                let c = dir.join(format!("{}{}", trimmed, ext));
                if c.is_file() { return Some(c); }
            }
            continue;
        }
        let direct = dir.join(trimmed);
        let ok = fs::metadata(&direct).is_ok_and(|m| {
            if !m.is_file() { return false; }
            #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; m.permissions().mode() & 0o111 != 0 }
            #[cfg(not(unix))] { true }
        });
        if ok { return Some(direct); }
        for ext in &exts { let c = dir.join(format!("{}{}", trimmed, ext)); if c.is_file() { return Some(c); } }
    }
    None
}

pub fn which_cmds(names: &[String]) -> (String, Value) {
    let (mut text, mut results) = (String::new(), Vec::new());
    for name in names {
        let found = which_cmd(name).map(|p| p.display().to_string());
        text.push_str(&format!("{}: {}\n", name, found.as_deref().unwrap_or("not found")));
        results.push(json!({ "name": name, "path": found.as_deref().unwrap_or(""), "found": found.is_some() }));
    }
    (text, json!({ "results": results }))
}

pub fn sysinfo(ctx: &ExecContext) -> (String, Value) {
    let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
    let cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    let (cwd, shell) = (ctx.effective_cwd().display().to_string(), crate::shell::resolve_shell(&ctx.opts.shell));
    (format!("os: {}\narch: {}\ncpus: {}\ncwd: {}\nshell: {}\n", os, arch, cpus, cwd, shell), json!({ "os": os, "arch": arch, "cpus": cpus, "cwd": cwd, "shell": shell }))
}

pub fn format_size(bytes: u64) -> String {
    if bytes < 1024 { format!("{}B", bytes) }
    else if bytes < 1024 * 1024 { format!("{:.1}KB", bytes as f64 / 1024.0) }
    else { format!("{:.1}MB", bytes as f64 / (1024.0 * 1024.0)) }
}
