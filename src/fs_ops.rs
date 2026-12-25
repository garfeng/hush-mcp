use crate::error::ApiError;
use crate::sandbox::{clean_path, is_path_within_root, resolve_real_path};
use crate::types::ExecContext;
use chrono::{DateTime, Utc};
use rand::RngCore;
use regex_lite::RegexBuilder;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use walkdir::WalkDir;

const IGNORED_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "bin",
    "obj",
    ".vs",
    ".idea",
    "__pycache__",
    ".venv",
    "venv",
    "dist",
    "build",
    ".next",
    ".nuxt",
    ".cache",
];

pub fn is_ignored_dir_name(name: &str) -> bool {
    IGNORED_DIRS.iter().any(|&d| d.eq_ignore_ascii_case(name))
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    hex::encode(h.finalize())
}

pub fn parse_path_line_slice(raw: &str) -> (&str, Option<usize>, Option<usize>) {
    // Safe with Windows drive letters like C:\foo\bar.rs:10-80
    let Some(colon) = raw.rfind(':') else {
        return (raw, None, None);
    };
    if colon <= 1 || colon == raw.len() - 1 {
        return (raw, None, None);
    }
    let suffix = &raw[colon + 1..];
    if let Some(dash) = suffix.find('-') {
        let left = &suffix[..dash];
        let right = &suffix[dash + 1..];
        let Ok(st) = left.parse::<usize>() else {
            return (raw, None, None);
        };
        if st == 0 {
            return (raw, None, None);
        }
        if right.is_empty() {
            return (&raw[..colon], Some(st), None);
        }
        let Ok(en) = right.parse::<usize>() else {
            return (raw, None, None);
        };
        if en < st {
            return (raw, None, None);
        }
        return (&raw[..colon], Some(st), Some(en));
    }
    if let Ok(st) = suffix.parse::<usize>() {
        if st > 0 {
            return (&raw[..colon], Some(st), Some(st));
        }
    }
    (raw, None, None)
}

pub fn merge_split_path_slices(paths: &[String]) -> Vec<String> {
    let mut merged: Vec<String> = Vec::with_capacity(paths.len());
    for p in paths {
        if let Some(last) = merged.last_mut() {
            if p.starts_with(':') {
                let probe = format!("xx{}", p);
                if parse_path_line_slice(&probe).1.is_some() {
                    last.push_str(p);
                    continue;
                }
            }
        }
        merged.push(p.clone());
    }
    merged
}

pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p = pattern.replace('\\', "/");
    let t = text.replace('\\', "/");
    let p_chars: Vec<char> = p.to_lowercase().chars().collect();
    let t_chars: Vec<char> = t.to_lowercase().chars().collect();
    glob_match_slice(&p_chars, &t_chars)
}

fn glob_match_slice(p: &[char], t: &[char]) -> bool {
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_p, mut star_t) = (None, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_p = Some(pi);
            star_t = ti;
            pi += 1;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

pub fn rel_display(base: &Path, path: &Path) -> String {
    path.strip_prefix(base)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

pub fn list_dir(
    ctx: &ExecContext,
    raw_path: &str,
    max_depth: usize,
    show_hidden: bool,
    limit: usize,
) -> Result<(String, Value), ApiError> {
    let root = ctx.resolve_path(raw_path)?;
    if !root.exists() {
        return Err(ApiError::not_found(format!(
            "path not found: {}",
            root.display()
        )));
    }
    let depth = if max_depth == 0 { 1 } else { max_depth };
    let lim = if limit == 0 { 500 } else { limit };
    let mut entries = Vec::new();
    let mut text = String::new();

    if root.is_file() {
        let meta = fs::metadata(&root)?;
        let name = root
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| root.display().to_string());
        text.push_str(&format!("{:<40} {:>10} file\n", name, meta.len()));
        entries.push(json!({
            "name": name,
            "path": root.display().to_string(),
            "type": "file",
            "size": meta.len(),
        }));
        return Ok((text, json!({ "path": root.display().to_string(), "entries": entries })));
    }

    let walker = WalkDir::new(&root)
        .min_depth(1)
        .max_depth(depth)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            if !show_hidden && name.starts_with('.') {
                return false;
            }
            if e.file_type().is_dir() && e.depth() > 0 && is_ignored_dir_name(&name) {
                return false;
            }
            true
        });

    for entry in walker.flatten() {
        if entries.len() >= lim {
            break;
        }
        let path = entry.path();
        if let Some(sb) = &ctx.sandbox_root {
            if !crate::sandbox::is_path_within_root(sb, path) {
                continue;
            }
        }
        let rel = rel_display(&root, path);
        let is_dir = entry.file_type().is_dir();
        let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
        let mtime = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .map(|t| DateTime::<Utc>::from(t).to_rfc3339())
            .unwrap_or_default();
        if is_dir {
            text.push_str(&format!("{}/\n", rel));
        } else {
            text.push_str(&format!("{}  ({})\n", rel, format_size(size)));
        }
        entries.push(json!({
            "name": rel,
            "type": if is_dir { "dir" } else { "file" },
            "size": size,
            "modified_utc": mtime,
        }));
    }

    Ok((
        text,
        json!({
            "path": root.display().to_string(),
            "count": entries.len(),
            "entries": entries,
        }),
    ))
}

pub fn tree_dir(
    ctx: &ExecContext,
    raw_path: &str,
    max_depth: usize,
    max_entries: usize,
    show_hidden: bool,
) -> Result<(String, Value), ApiError> {
    tree_dir_opts(ctx, raw_path, max_depth, max_entries, show_hidden, false)
}

pub fn tree_dir_opts(
    ctx: &ExecContext,
    raw_path: &str,
    max_depth: usize,
    max_entries: usize,
    show_hidden: bool,
    dirs_only: bool,
) -> Result<(String, Value), ApiError> {
    let root = ctx.resolve_path(raw_path)?;
    if !root.exists() {
        return Err(ApiError::not_found(format!(
            "path not found: {}",
            root.display()
        )));
    }
    let depth = if max_depth == 0 { 3 } else { max_depth };
    let cap = if max_entries == 0 { 200 } else { max_entries };

    let mut out = format!("{}/\n", root.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| root.display().to_string()));
    let mut count = 0usize;
    let mut truncated = false;

    #[allow(clippy::too_many_arguments)]
    fn walk_tree(
        ctx: &ExecContext,
        dir: &Path,
        prefix: &str,
        cur_depth: usize,
        max_depth: usize,
        max_entries: usize,
        show_hidden: bool,
        dirs_only: bool,
        out: &mut String,
        count: &mut usize,
        truncated: &mut bool,
    ) {
        if cur_depth > max_depth || *count >= max_entries {
            return;
        }
        let Ok(rd) = fs::read_dir(dir) else {
            return;
        };
        let mut items: Vec<(String, PathBuf, bool, u64)> = Vec::new();
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !show_hidden && name.starts_with('.') {
                continue;
            }
            let p = entry.path();
            if let Some(sb) = &ctx.sandbox_root {
                if !crate::sandbox::is_path_within_root(sb, &p) {
                    continue;
                }
            }
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            if is_dir && is_ignored_dir_name(&name) {
                continue;
            }
            if dirs_only && !is_dir {
                continue;
            }
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            items.push((name, p, is_dir, size));
        }
        items.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.to_lowercase().cmp(&b.0.to_lowercase())));

        let total = items.len();
        for (i, (name, p, is_dir, size)) in items.into_iter().enumerate() {
            if *count >= max_entries {
                *truncated = true;
                return;
            }
            *count += 1;
            let is_last = i + 1 == total;
            let branch = if is_last { "└── " } else { "├── " };
            if is_dir {
                out.push_str(&format!("{}{}{}/\n", prefix, branch, name));
                let next_prefix = format!("{}{}", prefix, if is_last { "    " } else { "│   " });
                walk_tree(
                    ctx,
                    &p,
                    &next_prefix,
                    cur_depth + 1,
                    max_depth,
                    max_entries,
                    show_hidden,
                    dirs_only,
                    out,
                    count,
                    truncated,
                );
            } else {
                out.push_str(&format!("{}{}{} ({})\n", prefix, branch, name, format_size(size)));
            }
        }
    }

    walk_tree(
        ctx,
        &root,
        "",
        1,
        depth,
        cap,
        show_hidden,
        dirs_only,
        &mut out,
        &mut count,
        &mut truncated,
    );
    if truncated {
        out.push_str(&format!("... (truncated at {} entries)\n", cap));
    }

    Ok((
        out.clone(),
        json!({
            "path": root.display().to_string(),
            "entries": count,
            "truncated": truncated,
            "tree": out,
        }),
    ))
}

pub fn find_files(
    ctx: &ExecContext,
    raw_path: &str,
    pattern: &str,
    fuzzy_query: &str,
    kind: &str, // "", "file", "dir"
    max_depth: usize,
    limit: usize,
) -> Result<(String, Value), ApiError> {
    let root = ctx.resolve_path(raw_path)?;
    if !root.exists() {
        return Err(ApiError::not_found(format!(
            "path not found: {}",
            root.display()
        )));
    }
    let lim = if limit == 0 { 200 } else { limit };
    let mut walker = WalkDir::new(&root).min_depth(1);
    if max_depth > 0 {
        walker = walker.max_depth(max_depth);
    }

    let mut matches: Vec<(i32, String, String, u64)> = Vec::new();
    for entry in walker
        .into_iter()
        .filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            if e.file_type().is_dir() && is_ignored_dir_name(&name) {
                return false;
            }
            true
        })
        .flatten()
    {
        let path = entry.path();
        if let Some(sb) = &ctx.sandbox_root {
            if !crate::sandbox::is_path_within_root(sb, path) {
                continue;
            }
        }
        let is_dir = entry.file_type().is_dir();
        if kind == "file" && is_dir {
            continue;
        }
        if kind == "dir" && !is_dir {
            continue;
        }
        let rel = rel_display(&root, path);
        let name = entry.file_name().to_string_lossy().to_string();

        if !pattern.is_empty() {
            let has_wildcards =
                pattern.contains('*') || pattern.contains('?') || pattern.contains('[');
            let matched = if has_wildcards {
                glob_match(pattern, &name) || glob_match(pattern, &rel)
            } else {
                let pat_l = pattern.to_ascii_lowercase();
                name.to_ascii_lowercase().contains(&pat_l)
                    || rel.to_ascii_lowercase().contains(&pat_l)
            };
            if !matched {
                continue;
            }
        }

        let score = if !fuzzy_query.is_empty() {
            let s = fuzzy_path_score(&rel, &name, fuzzy_query);
            if s <= 0 {
                continue;
            }
            s
        } else {
            1
        };

        let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
        matches.push((score, rel, if is_dir { "dir" } else { "file" }.to_string(), size));
    }

    if !fuzzy_query.is_empty() {
        matches.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    } else {
        matches.sort_by(|a, b| a.1.cmp(&b.1));
    }
    let total = matches.len();
    matches.truncate(lim);

    let mut text = String::new();
    let mut arr = Vec::with_capacity(matches.len());
    for (score, rel, typ, size) in matches {
        if typ == "dir" {
            text.push_str(&format!("{}/\n", rel));
        } else {
            text.push_str(&format!("{}\n", rel));
        }
        arr.push(json!({
            "path": rel,
            "type": typ,
            "size": size,
            "score": score,
        }));
    }

    Ok((
        text,
        json!({
            "root": root.display().to_string(),
            "total": total,
            "matches": arr,
        }),
    ))
}

fn fuzzy_path_score(rel: &str, name: &str, query: &str) -> i32 {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return 1;
    }
    let rel_l = rel.to_lowercase();
    let name_l = name.to_lowercase();
    if name_l == q {
        return 1000;
    }
    if name_l.contains(&q) {
        return 600 - (name_l.len() as i32 - q.len() as i32).min(200);
    }
    if rel_l.contains(&q) {
        return 400 - (rel_l.len() as i32 - q.len() as i32).min(200);
    }
    // Token / subsequence score
    let tokens: Vec<&str> = q.split_whitespace().collect();
    if tokens.len() > 1 && tokens.iter().all(|t| rel_l.contains(t)) {
        return 300;
    }
    // Subsequence match on filename
    let mut qi = 0usize;
    let q_chars: Vec<char> = q.chars().collect();
    let mut consecutive = 0i32;
    let mut score = 0i32;
    for ch in rel_l.chars() {
        if qi < q_chars.len() && ch == q_chars[qi] {
            qi += 1;
            consecutive += 1;
            score += 10 + consecutive * 3;
        } else {
            consecutive = 0;
        }
    }
    if qi == q_chars.len() {
        score
    } else {
        0
    }
}

pub struct GrepOptions {
    pub pattern: String,
    pub path: String,
    pub glob: String,
    pub ignore_case: bool,
    pub fixed: bool,
    pub context: usize,
    pub before_context: usize,
    pub after_context: usize,
    pub limit: usize,
    pub files_only: bool,
    pub count_only: bool,
}

impl Default for GrepOptions {
    fn default() -> Self {
        Self {
            pattern: String::new(),
            path: ".".to_string(),
            glob: String::new(),
            ignore_case: false,
            fixed: false,
            context: 1,
            before_context: 0,
            after_context: 0,
            limit: 200,
            files_only: false,
            count_only: false,
        }
    }
}

impl GrepOptions {
    /// Resolve effective `-C` context lines: explicit `-C` wins; else 0 if `-A`/`-B` was set; else default 1.
    pub fn resolve_context(explicit_c: Option<usize>, before: usize, after: usize) -> usize {
        match explicit_c {
            Some(c) => c,
            None if before > 0 || after > 0 => 0,
            None => 1,
        }
    }
}

pub fn grep_search(ctx: &ExecContext, opts: &GrepOptions) -> Result<(String, Value), ApiError> {
    if opts.pattern.is_empty() {
        return Err(ApiError::usage("grep requires a search pattern"));
    }
    let root = ctx.resolve_path(&opts.path)?;
    if !root.exists() {
        return Err(ApiError::not_found(format!(
            "path not found: {}",
            root.display()
        )));
    }

    let before_ctx = opts.before_context.max(opts.context);
    let after_ctx = opts.after_context.max(opts.context);
    let base_cwd = ctx.effective_cwd();

    // Try ripgrep acceleration when available and not in strict symlink sandbox edge cases
    if ctx.sandbox_root.is_none() && !opts.count_only {
        if let Ok(res) = try_ripgrep(&base_cwd, &root, opts, before_ctx, after_ctx) {
            return Ok(res);
        }
    }

    // Native Rust grep with default regex + automatic literal fallback on invalid regex
    let (re_opt, literal_fallback) = if opts.fixed {
        (None, true)
    } else {
        match RegexBuilder::new(&opts.pattern)
            .case_insensitive(opts.ignore_case)
            .build()
        {
            Ok(r) => (Some(r), false),
            Err(_) => (None, true),
        }
    };

    let needle = if opts.ignore_case {
        opts.pattern.to_lowercase()
    } else {
        opts.pattern.clone()
    };

    let lim = if opts.limit == 0 { 200 } else { opts.limit };
    let mut text = String::new();
    let mut results = Vec::new();
    let mut matched_files = HashSet::new();

    let files: Vec<PathBuf> = if root.is_file() {
        vec![root.clone()]
    } else {
        WalkDir::new(&root)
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

    'outer: for file in files {
        if let Some(sb) = &ctx.sandbox_root {
            if !crate::sandbox::is_path_within_root(sb, &file) {
                continue;
            }
        }
        let rel = rel_display(&base_cwd, &file);
        if !opts.glob.is_empty() {
            let fname = file
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            if !glob_match(&opts.glob, &fname) && !glob_match(&opts.glob, &rel) {
                continue;
            }
        }
        let Ok(bytes) = fs::read(&file) else {
            continue;
        };
        // Skip binary files (> 4MB or contains NUL byte in first 8KB)
        if bytes.len() > 4 * 1024 * 1024 || bytes.iter().take(8192).any(|&b| b == 0) {
            continue;
        }
        let content = String::from_utf8_lossy(&bytes);
        let lines: Vec<&str> = content.lines().collect();
        let mut file_hits: Vec<usize> = Vec::new();
        for (i, line) in lines.iter().enumerate() {
            let hit = if let Some(re) = &re_opt {
                re.is_match(line)
            } else if opts.ignore_case {
                line.to_lowercase().contains(&needle)
            } else {
                line.contains(&needle)
            };
            if !hit {
                continue;
            }
            if opts.files_only {
                if matched_files.insert(rel.clone()) {
                    text.push_str(&format!("{}\n", rel));
                    results.push(json!({ "file": rel }));
                    if results.len() >= lim {
                        break 'outer;
                    }
                }
                break;
            }
            file_hits.push(i);
            results.push(json!({
                "file": rel,
                "line": i + 1,
                "text": line,
            }));
            if results.len() >= lim {
                break;
            }
        }
        if opts.count_only && !file_hits.is_empty() {
            text.push_str(&format!("{}:{}\n", rel, file_hits.len()));
            if results.len() >= lim {
                break 'outer;
            }
        } else if !opts.files_only && !file_hits.is_empty() {
            text.push_str(&crate::chunks::format_grep_hunks(
                Some(&rel),
                &lines,
                &file_hits,
                before_ctx,
                after_ctx,
                false,
            ));
            if results.len() >= lim {
                break 'outer;
            }
        }
    }

    Ok((
        text,
        json!({
            "pattern": opts.pattern,
            "literal_fallback": literal_fallback,
            "count": results.len(),
            "matches": results,
        }),
    ))
}

fn try_ripgrep(
    base_cwd: &Path,
    root: &Path,
    opts: &GrepOptions,
    before_ctx: usize,
    after_ctx: usize,
) -> Result<(String, Value), ApiError> {
    let mut cmd = Command::new("rg");
    cmd.arg("--json").arg("--no-heading");
    if opts.ignore_case {
        cmd.arg("-i");
    }
    if opts.fixed {
        cmd.arg("-F");
    }
    if !opts.files_only {
        if before_ctx > 0 {
            cmd.arg("-B").arg(before_ctx.to_string());
        }
        if after_ctx > 0 {
            cmd.arg("-A").arg(after_ctx.to_string());
        }
    }
    if !opts.glob.is_empty() {
        cmd.arg("-g").arg(&opts.glob);
    }
    cmd.arg("--").arg(&opts.pattern).arg(root);
    let output = cmd.output().map_err(|e| ApiError::internal(e.to_string()))?;
    // rg exit code 2 means regex error or runtime error -> fall back to native
    if output.status.code() == Some(2) {
        return Err(ApiError::internal("rg returned error, fallback to native"));
    }
    let lim = if opts.limit == 0 { 200 } else { opts.limit };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut text = String::new();
    let mut results = Vec::new();
    let mut seen_files = HashSet::new();
    let has_ctx = before_ctx > 0 || after_ctx > 0;
    let mut last_file = String::new();
    let mut last_line: u64 = 0;
    let mut hit_limit = false;

    for line in stdout.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let kind = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
        if kind != "match" && kind != "context" {
            continue;
        }
        if kind == "context" && (opts.files_only || hit_limit) {
            continue;
        }
        let data = &v["data"];
        let path_str = data["path"]["text"].as_str().unwrap_or("");
        let rel = rel_display(base_cwd, Path::new(path_str));
        let line_no = data["line_number"].as_u64().unwrap_or(0);
        let line_txt = data["lines"]["text"]
            .as_str()
            .unwrap_or("")
            .trim_end_matches(&['\r', '\n'][..]);
        if opts.files_only {
            if seen_files.insert(rel.clone()) {
                text.push_str(&format!("{}\n", rel));
                results.push(json!({ "file": rel }));
                if results.len() >= lim {
                    break;
                }
            }
            continue;
        }
        if has_ctx && rel == last_file && last_line > 0 && line_no > last_line + 1 {
            text.push_str("--\n");
        }
        if kind == "match" {
            text.push_str(&format!("{}:{}:{}\n", rel, line_no, line_txt));
            results.push(json!({
                "file": rel,
                "line": line_no,
                "text": line_txt,
            }));
            if results.len() >= lim {
                hit_limit = true;
            }
        } else {
            text.push_str(&format!("{}-{}-{}\n", rel, line_no, line_txt));
        }
        last_file = rel;
        last_line = line_no;
        if hit_limit && after_ctx == 0 {
            break;
        }
    }

    Ok((
        text,
        json!({
            "pattern": opts.pattern,
            "engine": "ripgrep",
            "count": results.len(),
            "matches": results,
        }),
    ))
}

pub fn read_file_lines(
    ctx: &ExecContext,
    raw_spec: &str,
    start_override: Option<usize>,
    end_override: Option<usize>,
    line_numbers: bool,
) -> Result<(String, Value), ApiError> {
    let (raw_path, slice_start, slice_end) = parse_path_line_slice(raw_spec);
    let path = ctx.resolve_path(raw_path)?;
    if !path.exists() {
        return Err(ApiError::not_found(format!(
            "file not found: {}",
            path.display()
        )));
    }
    if path.is_dir() {
        return Err(ApiError::usage(format!(
            "'{}' is a directory",
            path.display()
        )));
    }
    let bytes = fs::read(&path)?;
    let sha = sha256_hex(&bytes);
    let content = String::from_utf8_lossy(&bytes);
    let norm = crate::chunks::normalize_lines(&content);
    let lines = crate::chunks::split_normalized_lines(&norm);
    let total_lines = lines.len();

    let start = start_override.or(slice_start).unwrap_or(1).max(1);
    let end = end_override
        .or(slice_end)
        .unwrap_or(total_lines)
        .min(total_lines);

    let out = if start <= total_lines && end >= start {
        crate::chunks::format_line_slice(&lines[(start - 1)..end], start, total_lines, line_numbers)
    } else {
        String::new()
    };

    Ok((
        out.clone(),
        json!({
            "path": path.display().to_string(),
            "sha256": sha,
            "total_lines": total_lines,
            "start_line": start,
            "end_line": end,
            "content": out,
        }),
    ))
}

/// Atomically write raw bytes to `path` via a unique PID+nonce sibling temp file.
/// When `owner_only_mode` is true on Unix, restricts file permissions to `0o600`.
pub fn write_bytes_atomic(
    path: &Path,
    bytes: &[u8],
    #[allow(unused_variables)] owner_only_mode: bool,
) -> Result<(), ApiError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut nonce_bytes = [0u8; 8];
    rand::thread_rng().fill_bytes(&mut nonce_bytes);
    let nonce = u64::from_le_bytes(nonce_bytes);
    let tmp = PathBuf::from(format!(
        "{}.lsh.tmp.{}.{:016x}",
        path.display(),
        std::process::id(),
        nonce
    ));
    fs::write(&tmp, bytes)?;
    #[cfg(unix)]
    if owner_only_mode {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    if fs::rename(&tmp, path).is_err() {
        let fallback = fs::write(path, bytes);
        let _ = fs::remove_file(&tmp);
        fallback?;
    }
    #[cfg(unix)]
    if owner_only_mode {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

pub fn write_file_atomic(
    ctx: &ExecContext,
    raw_path: &str,
    content: &str,
    expected_sha256: Option<&str>,
    backup: bool,
) -> Result<Value, ApiError> {
    ctx.check_readonly("write")?;
    let path = ctx.resolve_path(raw_path)?;
    if let Some(exp) = expected_sha256 {
        if !exp.is_empty() && path.exists() {
            let cur = fs::read(&path)?;
            let cur_sha = sha256_hex(&cur);
            if !cur_sha.eq_ignore_ascii_case(exp) {
                return Err(ApiError::new(
                    "HASH_MISMATCH",
                    format!("sha256 mismatch: expected {}, got {}", exp, cur_sha),
                ));
            }
        }
    }
    if backup && path.exists() {
        let bak = PathBuf::from(format!("{}.bak", path.display()));
        let _ = fs::copy(&path, &bak);
    }
    write_bytes_atomic(&path, content.as_bytes(), false)?;
    let sha = sha256_hex(content.as_bytes());
    Ok(json!({
        "path": path.display().to_string(),
        "bytes": content.len(),
        "sha256": sha,
    }))
}

pub fn edit_file_replace(
    ctx: &ExecContext,
    raw_path: &str,
    old_str: &str,
    new_str: &str,
    replace_all: bool,
    expected_sha256: Option<&str>,
    dry_run: bool,
    backup: bool,
) -> Result<Value, ApiError> {
    ctx.check_readonly("edit")?;
    let path = ctx.resolve_path(raw_path)?;
    if !path.exists() {
        return Err(ApiError::not_found(format!(
            "file not found: {}",
            path.display()
        )));
    }
    let bytes = fs::read(&path)?;
    let cur_sha = sha256_hex(&bytes);
    if let Some(exp) = expected_sha256 {
        if !exp.is_empty() && !cur_sha.eq_ignore_ascii_case(exp) {
            return Err(ApiError::new(
                "HASH_MISMATCH",
                format!("sha256 mismatch: expected {}, got {}", exp, cur_sha),
            ));
        }
    }
    let orig = decode_utf8_for_edit(&bytes, &path)?;
    let count = orig.matches(old_str).count();
    let updated = if count > 0 {
        if count > 1 && !replace_all {
            return Err(ApiError::conflict(format!(
                "old_string matched {} times; pass --replace-all or provide more context",
                count
            )));
        }
        if replace_all {
            orig.replace(old_str, new_str)
        } else {
            orig.replacen(old_str, new_str, 1)
        }
    } else {
        // Trimmed-line fallback match
        if let Some(replaced) = try_trimmed_line_replace(&orig, old_str, new_str) {
            replaced
        } else {
            let nearby = find_nearby_context(&orig, old_str);
            return Err(ApiError::with_details(
                "NOT_FOUND",
                "old_string not found in file",
                json!({ "nearby_context": nearby }),
            ));
        }
    };

    let changed = updated != orig;
    if !dry_run && changed {
        write_file_atomic(ctx, raw_path, &updated, Some(cur_sha.as_str()), backup)?;
    }
    let new_sha = sha256_hex(updated.as_bytes());
    Ok(json!({
        "path": path.display().to_string(),
        "changed": changed,
        "dry_run": dry_run,
        "sha256": new_sha,
        "diff": if changed { simple_line_diff(&orig, &updated) } else { String::new() },
    }))
}

fn try_trimmed_line_replace(orig: &str, old_str: &str, new_str: &str) -> Option<String> {
    let old_lines: Vec<&str> = old_str.lines().map(|l| l.trim()).collect();
    if old_lines.is_empty() {
        return None;
    }
    let orig_lines: Vec<&str> = orig.lines().collect();
    if orig_lines.len() < old_lines.len() {
        return None;
    }
    let mut hits = Vec::new();
    for i in 0..=(orig_lines.len() - old_lines.len()) {
        if (0..old_lines.len()).all(|j| orig_lines[i + j].trim() == old_lines[j]) {
            hits.push(i);
        }
    }
    if hits.len() != 1 {
        return None;
    }
    let idx = hits[0];
    let eol = detect_line_ending(orig);
    let mut out: Vec<&str> = Vec::new();
    out.extend_from_slice(&orig_lines[..idx]);
    for nl in new_str.lines() {
        out.push(nl);
    }
    out.extend_from_slice(&orig_lines[idx + old_lines.len()..]);
    let mut res = out.join(eol);
    if orig.ends_with('\n') {
        res.push_str(eol);
    }
    Some(res)
}

fn decode_utf8_for_edit(bytes: &[u8], path: &Path) -> Result<String, ApiError> {
    String::from_utf8(bytes.to_vec()).map_err(|_| {
        ApiError::new(
            "INVALID_ENCODING",
            format!("refusing to edit non-UTF-8 or binary file: {}", path.display()),
        )
    })
}

fn detect_line_ending(s: &str) -> &'static str {
    if s.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    }
}

fn find_nearby_context(orig: &str, needle: &str) -> Vec<Value> {
    let first_tok = needle
        .lines()
        .map(|l| l.trim())
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .to_lowercase();
    if first_tok.is_empty() {
        return Vec::new();
    }
    let lines: Vec<&str> = orig.lines().collect();
    let mut best_idx = None;
    let probe: String = first_tok.chars().take(16).collect();
    for (i, line) in lines.iter().enumerate() {
        if line.to_lowercase().contains(&probe) {
            best_idx = Some(i);
            break;
        }
    }
    let Some(center) = best_idx else {
        return Vec::new();
    };
    let lo = center.saturating_sub(3);
    let hi = (center + 4).min(lines.len());
    (lo..hi)
        .map(|i| json!({ "line_number": i + 1, "text": lines[i] }))
        .collect()
}

pub fn edit_file_lines(
    ctx: &ExecContext,
    raw_path: &str,
    start_line: usize,
    end_line: usize,
    new_content: &str,
    expected_sha256: Option<&str>,
    dry_run: bool,
    backup: bool,
) -> Result<Value, ApiError> {
    ctx.check_readonly("edit")?;
    let path = ctx.resolve_path(raw_path)?;
    let bytes = fs::read(&path)?;
    let cur_sha = sha256_hex(&bytes);
    if let Some(exp) = expected_sha256 {
        if !exp.is_empty() && !cur_sha.eq_ignore_ascii_case(exp) {
            return Err(ApiError::new("HASH_MISMATCH", "sha256 mismatch"));
        }
    }
    let orig = decode_utf8_for_edit(&bytes, &path)?;
    let eol = detect_line_ending(&orig);
    let lines: Vec<&str> = orig.lines().collect();
    if start_line == 0 || end_line < start_line || start_line > lines.len() + 1 {
        return Err(ApiError::usage("invalid line range"));
    }
    let s_idx = (start_line - 1).min(lines.len());
    let e_idx = end_line.min(lines.len());
    let mut out: Vec<String> = lines[..s_idx].iter().map(|s| s.to_string()).collect();
    if !new_content.is_empty() {
        for nl in new_content.lines() {
            out.push(nl.to_string());
        }
    }
    out.extend(lines[e_idx..].iter().map(|s| s.to_string()));
    let mut updated = out.join(eol);
    if orig.ends_with('\n') || !updated.is_empty() {
        updated.push_str(eol);
    }
    let changed = updated != orig;
    if !dry_run && changed {
        write_file_atomic(ctx, raw_path, &updated, Some(cur_sha.as_str()), backup)?;
    }
    Ok(json!({
        "path": path.display().to_string(),
        "changed": changed,
        "dry_run": dry_run,
        "sha256": sha256_hex(updated.as_bytes()),
        "diff": if changed { simple_line_diff(&orig, &updated) } else { String::new() },
    }))
}

/// Produce clean unified diff hunks via `git diff --no-index --no-color -U2` (stripping temp file headers).
/// Falls back to a single trimmed common-prefix/suffix hunk if `git` is unavailable.
fn simple_line_diff(old: &str, new: &str) -> String {
    if old == new {
        return String::new();
    }
    if let Some(git_hunks) = try_git_no_index_diff(old, new) {
        return git_hunks;
    }
    let old_l: Vec<&str> = old.lines().collect();
    let new_l: Vec<&str> = new.lines().collect();
    let mut prefix = 0usize;
    while prefix < old_l.len() && prefix < new_l.len() && old_l[prefix] == new_l[prefix] {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix < (old_l.len() - prefix)
        && suffix < (new_l.len() - prefix)
        && old_l[old_l.len() - 1 - suffix] == new_l[new_l.len() - 1 - suffix]
    {
        suffix += 1;
    }
    let ctx_before = prefix.saturating_sub(2);
    let old_end = old_l.len() - suffix;
    let new_end = new_l.len() - suffix;
    let ctx_after_old = (old_end + 2).min(old_l.len());
    let ctx_after_new = (new_end + 2).min(new_l.len());
    let mut out = format!(
        "@@ -{},{} +{},{} @@\n",
        ctx_before + 1,
        ctx_after_old - ctx_before,
        ctx_before + 1,
        ctx_after_new - ctx_before
    );
    for l in &old_l[ctx_before..prefix] {
        out.push_str(&format!(" {}\n", l));
    }
    for l in &old_l[prefix..old_end] {
        out.push_str(&format!("-{}\n", l));
    }
    for l in &new_l[prefix..new_end] {
        out.push_str(&format!("+{}\n", l));
    }
    for l in &old_l[old_end..ctx_after_old] {
        out.push_str(&format!(" {}\n", l));
    }
    out
}

fn try_git_no_index_diff(old: &str, new: &str) -> Option<String> {
    static DIFF_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = DIFF_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = std::env::temp_dir();
    let old_p = tmp.join(format!("lsh_diff_{}_{}_{}_a.tmp", std::process::id(), stamp, seq));
    let new_p = tmp.join(format!("lsh_diff_{}_{}_{}_b.tmp", std::process::id(), stamp, seq));

    fs::write(&old_p, old.as_bytes()).ok()?;
    if fs::write(&new_p, new.as_bytes()).is_err() {
        let _ = fs::remove_file(&old_p);
        return None;
    }

    let output = Command::new("git")
        .args(["diff", "--no-index", "--no-color", "-U2", "--"])
        .arg(&old_p)
        .arg(&new_p)
        .output();

    let _ = fs::remove_file(&old_p);
    let _ = fs::remove_file(&new_p);

    let out = output.ok()?;
    // `git diff --no-index` returns exit 0 (same) or 1 (differences); other codes indicate git error.
    let code = out.status.code().unwrap_or(2);
    if code != 0 && code != 1 {
        return None;
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    let mut hunks = String::new();
    let mut in_hunk = false;
    for line in raw.lines() {
        if line.starts_with("@@ ") {
            in_hunk = true;
        }
        if in_hunk {
            hunks.push_str(line);
            hunks.push('\n');
        }
    }
    Some(hunks)
}

pub fn stat_path(ctx: &ExecContext, raw_path: &str) -> Result<(String, Value), ApiError> {
    let path = ctx.resolve_path(raw_path)?;
    if !path.exists() {
        return Ok((
            format!("{}: not found\n", path.display()),
            json!({ "path": path.display().to_string(), "exists": false }),
        ));
    }
    let meta = fs::metadata(&path)?;
    let is_dir = meta.is_dir();
    let size = meta.len();
    let mtime = meta
        .modified()
        .ok()
        .map(|t| DateTime::<Utc>::from(t).to_rfc3339())
        .unwrap_or_default();
    let sha = if !is_dir && size <= 16 * 1024 * 1024 {
        fs::read(&path).ok().map(|b| sha256_hex(&b))
    } else {
        None
    };
    let mut text = format!(
        "path: {}\ntype: {}\nsize: {} ({})\nmodified: {}\n",
        path.display(),
        if is_dir { "dir" } else { "file" },
        size,
        format_size(size),
        mtime
    );
    if let Some(h) = &sha {
        text.push_str(&format!("sha256: {}\n", h));
    }
    Ok((
        text,
        json!({
            "path": path.display().to_string(),
            "exists": true,
            "type": if is_dir { "dir" } else { "file" },
            "size": size,
            "modified_utc": mtime,
            "sha256": sha,
        }),
    ))
}

pub fn mkdir_path(ctx: &ExecContext, raw_path: &str) -> Result<Value, ApiError> {
    ctx.check_readonly("mkdir")?;
    let path = ctx.resolve_path(raw_path)?;
    fs::create_dir_all(&path)?;
    Ok(json!({ "path": path.display().to_string(), "created": true }))
}

pub fn delete_path(ctx: &ExecContext, raw_path: &str) -> Result<Value, ApiError> {
    ctx.check_readonly("rm")?;
    let path = ctx.resolve_path(raw_path)?;
    let meta = fs::symlink_metadata(&path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            ApiError::not_found(format!("path not found: {}", path.display()))
        } else {
            ApiError::from(e)
        }
    })?;
    // Refuse deleting filesystem root, sandbox root, or current working directory
    let path_clean = clean_path(&path);
    let path_real = resolve_real_path(&path);
    let cwd = ctx.effective_cwd();
    let is_protected_root = path.parent().is_none()
        || path_clean == clean_path(&cwd)
        || path_real == resolve_real_path(&cwd)
        || ctx.sandbox_root.as_deref().is_some_and(|root| {
            path_clean == clean_path(root) || path_real == resolve_real_path(root)
        });
    if is_protected_root {
        return Err(ApiError::denied(format!(
            "refusing to delete sandbox, working directory, or filesystem root: {}",
            path.display()
        )));
    }
    // Never follow symlinks into remove_dir_all; unlink the symlink itself.
    if meta.file_type().is_symlink() {
        if let Err(e) = fs::remove_file(&path) {
            // On Windows, directory symlinks/junctions require remove_dir (non-recursive).
            if fs::remove_dir(&path).is_err() {
                return Err(e.into());
            }
        }
    } else if meta.is_dir() {
        fs::remove_dir_all(&path)?;
    } else {
        fs::remove_file(&path)?;
    }
    Ok(json!({ "path": path.display().to_string(), "deleted": true }))
}

pub fn copy_path(ctx: &ExecContext, src_raw: &str, dst_raw: &str) -> Result<Value, ApiError> {
    ctx.check_readonly("cp")?;
    let src = ctx.resolve_path(src_raw)?;
    let dst = ctx.resolve_path(dst_raw)?;
    let src_meta = fs::symlink_metadata(&src).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            ApiError::not_found(format!("source not found: {}", src.display()))
        } else {
            ApiError::from(e)
        }
    })?;
    let sandbox_real = ctx.sandbox_root.as_deref().map(resolve_real_path);
    let src_real = resolve_real_path(&src);
    if let Some(sb) = sandbox_real.as_deref() {
        if !is_path_within_root(sb, &src_real) {
            return Err(ApiError::denied(format!(
                "source escapes sandbox: {}",
                src.display()
            )));
        }
    }
    if src_meta.is_dir() || (src_meta.file_type().is_symlink() && src_real.is_dir()) {
        let dst_real = resolve_real_path(&dst);
        if is_path_within_root(&src_real, &dst_real) {
            return Err(ApiError::usage(format!(
                "cannot copy directory into itself: {} -> {}",
                src.display(),
                dst.display()
            )));
        }
        let mut visited = HashSet::new();
        visited.insert(src_real);
        copy_dir_recursive(&src, &dst, sandbox_real.as_deref(), &mut visited)?;
    } else {
        let final_dst = if dst.is_dir() {
            dst.join(src.file_name().unwrap_or_default())
        } else {
            dst.clone()
        };
        if let Some(p) = final_dst.parent() {
            fs::create_dir_all(p)?;
        }
        fs::copy(&src, &final_dst)?;
    }
    Ok(json!({
        "src": src.display().to_string(),
        "dst": dst.display().to_string(),
        "copied": true,
    }))
}

fn copy_dir_recursive(
    src: &Path,
    dst: &Path,
    sandbox_real: Option<&Path>,
    visited: &mut HashSet<PathBuf>,
) -> Result<(), ApiError> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)?.flatten() {
        let s = entry.path();
        let d = dst.join(entry.file_name());
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            let real = resolve_real_path(&s);
            if let Some(sb) = sandbox_real {
                if !is_path_within_root(sb, &real) {
                    return Err(ApiError::denied(format!(
                        "refusing to copy symlink escaping sandbox: {}",
                        s.display()
                    )));
                }
            }
            if real.is_dir() {
                // Skip directory symlinks to prevent symlink loops.
                continue;
            }
            fs::copy(&real, &d)?;
        } else if ft.is_dir() {
            let real = resolve_real_path(&s);
            if !visited.insert(real.clone()) {
                return Err(ApiError::usage(format!(
                    "detected directory cycle while copying: {}",
                    s.display()
                )));
            }
            let res = copy_dir_recursive(&s, &d, sandbox_real, visited);
            visited.remove(&real);
            res?;
        } else {
            fs::copy(&s, &d)?;
        }
    }
    Ok(())
}

pub fn move_path(ctx: &ExecContext, src_raw: &str, dst_raw: &str) -> Result<Value, ApiError> {
    ctx.check_readonly("mv")?;
    let src = ctx.resolve_path(src_raw)?;
    let dst = ctx.resolve_path(dst_raw)?;
    if !src.exists() {
        return Err(ApiError::not_found(format!(
            "source not found: {}",
            src.display()
        )));
    }
    let final_dst = if dst.is_dir() {
        dst.join(src.file_name().unwrap_or_default())
    } else {
        dst.clone()
    };
    if let Some(p) = final_dst.parent() {
        fs::create_dir_all(p)?;
    }
    if fs::rename(&src, &final_dst).is_err() {
        if src.is_dir() {
            let src_real = resolve_real_path(&src);
            let dst_real = resolve_real_path(&final_dst);
            if is_path_within_root(&src_real, &dst_real) {
                return Err(ApiError::usage(format!(
                    "cannot move directory into itself: {} -> {}",
                    src.display(),
                    final_dst.display()
                )));
            }
            let sandbox_real = ctx.sandbox_root.as_deref().map(resolve_real_path);
            let mut visited = HashSet::new();
            visited.insert(src_real);
            copy_dir_recursive(&src, &final_dst, sandbox_real.as_deref(), &mut visited)?;
            fs::remove_dir_all(&src)?;
        } else {
            fs::copy(&src, &final_dst)?;
            fs::remove_file(&src)?;
        }
    }
    Ok(json!({
        "src": src.display().to_string(),
        "dst": final_dst.display().to_string(),
        "moved": true,
    }))
}

pub fn which_cmd(name: &str) -> Option<PathBuf> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return None;
    }
    let p = Path::new(trimmed);
    if p.is_absolute() && p.is_file() {
        return Some(clean_path(p));
    }
    let path_var = std::env::var_os("PATH")?;
    let exts: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD;.PS1".to_string())
            .split(';')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    } else {
        vec![String::new()]
    };

    for dir in std::env::split_paths(&path_var) {
        let direct = dir.join(trimmed);
        if is_executable_file(&direct) {
            return Some(direct);
        }
        if cfg!(windows) {
            for ext in &exts {
                let cand = dir.join(format!("{}{}", trimmed, ext));
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
    }
    None
}

fn is_executable_file(p: &Path) -> bool {
    let Ok(meta) = fs::metadata(p) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

pub fn which_cmds(names: &[String]) -> (String, Value) {
    let mut text = String::new();
    let mut results = Vec::new();
    for name in names {
        let found = which_cmd(name).map(|p| p.display().to_string());
        let is_found = found.is_some();
        let display = found.as_deref().unwrap_or("not found");
        text.push_str(&format!("{}: {}\n", name, display));
        results.push(json!({
            "name": name,
            "path": found.unwrap_or_default(),
            "found": is_found,
        }));
    }
    (text, json!({ "results": results }))
}

pub fn sysinfo(ctx: &ExecContext) -> (String, Value) {
    let os = std::env::consts::OS;
    let arch = std::env::consts::ARCH;
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let cwd = ctx.effective_cwd().display().to_string();
    let shell = crate::shell::resolve_shell(&ctx.opts.shell);
    let text = format!(
        "os: {}\narch: {}\ncpus: {}\ncwd: {}\nshell: {}\n",
        os, arch, cpus, cwd, shell
    );
    (
        text,
        json!({
            "os": os,
            "arch": arch,
            "cpus": cpus,
            "cwd": cwd,
            "shell": shell,
        }),
    )
}

pub fn format_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{}B", bytes)
    } else if bytes < 1024 * 1024 {
        format!("{:.1}KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1}MB", bytes as f64 / (1024.0 * 1024.0))
    }
}
