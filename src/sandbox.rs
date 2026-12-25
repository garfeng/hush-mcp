use crate::error::ApiError;
use std::fs;
use std::path::{Component, Path, PathBuf};

pub fn strip_verbatim_prefix(p: PathBuf) -> PathBuf {
    #[cfg(windows)] {
        let s = p.to_string_lossy();
        if let Some(r) = s.strip_prefix(r"\\?\UNC\") { return PathBuf::from(format!(r"\\{}", r)); }
        if let Some(r) = s.strip_prefix(r"\\?\") { return PathBuf::from(r); }
    }
    p
}

pub fn clean_path(path: &Path) -> PathBuf {
    let mut comps: Vec<Component<'_>> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => match comps.last() {
                Some(Component::Normal(_)) => { comps.pop(); }
                Some(Component::RootDir) => {}
                _ => comps.push(comp),
            },
            _ => comps.push(comp),
        }
    }
    if comps.is_empty() { PathBuf::from(".") } else { comps.iter().collect() }
}

pub fn resolve_real_path(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() { clean_path(path) }
        else { std::env::current_dir().map(|c| clean_path(&c.join(path))).unwrap_or_else(|_| clean_path(path)) };
    if let Ok(canon) = fs::canonicalize(&abs) { return strip_verbatim_prefix(canon); }
    let (mut tail, mut cur) = (Vec::new(), abs.as_path());
    while let (Some(parent), Some(name)) = (cur.parent(), cur.file_name()) {
        if parent == cur { break; }
        tail.push(name.to_os_string());
        cur = parent;
        if let Ok(canon) = fs::canonicalize(cur) {
            let mut base = strip_verbatim_prefix(canon);
            for part in tail.into_iter().rev() { base.push(part); }
            return clean_path(&base);
        }
    }
    abs
}

fn comp_eq(a: Component<'_>, b: Component<'_>) -> bool {
    #[cfg(windows)] { a.as_os_str().to_string_lossy().eq_ignore_ascii_case(&b.as_os_str().to_string_lossy()) }
    #[cfg(not(windows))] { a == b }
}

pub fn is_resolved_within_canon_root(canon_root: &Path, resolved_target: &Path) -> bool {
    let (mut r, mut t) = (canon_root.components(), resolved_target.components());
    r.all(|rc| t.next().is_some_and(|tc| comp_eq(rc, tc)))
}

pub fn is_path_within_root(root: &Path, target: &Path) -> bool {
    is_resolved_within_canon_root(&resolve_real_path(root), &resolve_real_path(target))
}

pub fn validate_sandbox_path(root: &Path, target: &Path) -> Result<PathBuf, ApiError> {
    let (canon_root, resolved) = (resolve_real_path(root), resolve_real_path(target));
    if !is_resolved_within_canon_root(&canon_root, &resolved) {
        return Err(ApiError::new("SANDBOX_VIOLATION", format!("path '{}' escapes sandbox root '{}'", target.display(), root.display())));
    }
    Ok(resolved)
}

fn unquote_diff_path(s: &str) -> String {
    let t = s.trim();
    if !(t.len() >= 2 && t.starts_with('"') && t.ends_with('"')) { return t.to_string(); }
    let (bytes, mut out, mut i) = (t[1..t.len() - 1].as_bytes(), Vec::with_capacity(t.len()), 0);
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 1;
            match bytes[i] {
                b'\\' => { out.push(b'\\'); i += 1; }
                b'"' => { out.push(b'"'); i += 1; }
                b'n' => { out.push(b'\n'); i += 1; }
                b'r' => { out.push(b'\r'); i += 1; }
                b't' => { out.push(b'\t'); i += 1; }
                b'0'..=b'7' => {
                    let (mut val, mut cnt) = (0u32, 0);
                    while i < bytes.len() && cnt < 3 && (b'0'..=b'7').contains(&bytes[i]) { val = (val << 3) | (bytes[i] - b'0') as u32; i += 1; cnt += 1; }
                    out.push((val & 0xff) as u8);
                }
                b'x' if i + 2 < bytes.len() => {
                    if let Ok(v) = u8::from_str_radix(&t[2 + i..4 + i], 16) { out.push(v); i += 3; } else { out.push(b'x'); i += 1; }
                }
                o => { out.push(o); i += 1; }
            }
        } else { out.push(bytes[i]); i += 1; }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn split_diff_git_pair(rest: &str) -> Vec<String> {
    let (mut out, mut chars) = (Vec::new(), rest.trim().chars().peekable());
    while let Some(&ch) = chars.peek() {
        if ch.is_whitespace() { chars.next(); continue; }
        let mut tok = String::new();
        if ch == '"' {
            tok.push(chars.next().unwrap());
            let mut esc = false;
            for c in chars.by_ref() { tok.push(c); if esc { esc = false; } else if c == '\\' { esc = true; } else if c == '"' { break; } }
        } else {
            while let Some(&c) = chars.peek() { if c.is_whitespace() { break; } tok.push(chars.next().unwrap()); }
        }
        out.push(unquote_diff_path(&tok));
    }
    out
}

fn parse_hunk_counts(line: &str) -> Option<(usize, usize)> {
    let (old_s, after) = line.strip_prefix("@@ -")?.split_once(" +")?;
    let (new_s, _) = after.split_once(" @@")?;
    let cnt = |s: &str| s.split_once(',').and_then(|(_, c)| c.parse().ok()).unwrap_or(1);
    Some((cnt(old_s), cnt(new_s)))
}

pub fn validate_unified_diff_paths(root: &Path, cwd: &Path, patch: &str, strip: usize) -> Result<(), ApiError> {
    let canon_root = resolve_real_path(root);
    let (mut paths, mut rem_old, mut rem_new) = (Vec::<(String, bool)>::new(), 0usize, 0usize);

    for raw_line in patch.lines() {
        let line = raw_line.trim_end_matches('\r');
        if rem_old > 0 || rem_new > 0 {
            if line.starts_with("diff --git ") { rem_old = 0; rem_new = 0; }
            else if let Some((o, n)) = parse_hunk_counts(line) { rem_old = o; rem_new = n; continue; }
            else if line.starts_with('-') { rem_old = rem_old.saturating_sub(1); continue; }
            else if line.starts_with('+') { rem_new = rem_new.saturating_sub(1); continue; }
            else if line.starts_with(' ') || line.is_empty() { rem_old = rem_old.saturating_sub(1); rem_new = rem_new.saturating_sub(1); continue; }
            else if line.starts_with('\\') { continue; }
            else { rem_old = 0; rem_new = 0; }
        }
        if let Some((o, n)) = parse_hunk_counts(line) { rem_old = o; rem_new = n; }
        else if line.starts_with("new file mode 120000") || line.starts_with("new mode 120000") {
            return Err(ApiError::new("SANDBOX_VIOLATION", "creating symlinks via patch (mode 120000) is forbidden in sandbox mode"));
        } else if let Some(rest) = line.strip_prefix("diff --git ") {
            paths.extend(split_diff_git_pair(rest).into_iter().take(2).map(|p| (p, true)));
        } else if let Some(rest) = line.strip_prefix("--- ").or_else(|| line.strip_prefix("+++ ")) {
            let p = rest.split('\t').next().unwrap_or("").trim();
            if p != "/dev/null" && !p.is_empty() { paths.push((unquote_diff_path(p), true)); }
        } else if let Some(rest) = line.strip_prefix("rename from ").or_else(|| line.strip_prefix("rename to ")).or_else(|| line.strip_prefix("copy from ")).or_else(|| line.strip_prefix("copy to ")) {
            paths.push((unquote_diff_path(rest.trim()), false));
        }
    }

    for (raw, apply_strip) in paths {
        if raw.is_empty() || raw == "/dev/null" { continue; }
        if raw.starts_with('/') || raw.starts_with('\\') || (raw.len() >= 2 && raw.as_bytes()[1] == b':') {
            return Err(ApiError::new("SANDBOX_VIOLATION", format!("patch path '{}' must be relative", raw)));
        }
        let stripped = if apply_strip && strip > 0 {
            let norm = raw.replace('\\', "/");
            let parts: Vec<&str> = norm.split('/').collect();
            if parts.len() <= strip { String::new() } else { parts[strip..].join("/") }
        } else { raw.clone() };
        if stripped.is_empty() { return Err(ApiError::new("SANDBOX_VIOLATION", format!("patch path '{}' is empty after -p{}", raw, strip))); }
        let p = Path::new(&stripped);
        if p.is_absolute() || stripped.starts_with('/') || stripped.starts_with('\\') || (stripped.len() >= 2 && stripped.as_bytes()[1] == b':') {
            return Err(ApiError::new("SANDBOX_VIOLATION", format!("patch path '{}' must be relative", raw)));
        }
        if p.components().any(|c| matches!(c, Component::ParentDir)) {
            return Err(ApiError::new("SANDBOX_VIOLATION", format!("patch path '{}' contains parent traversal '..'", raw)));
        }
        if !is_resolved_within_canon_root(&canon_root, &resolve_real_path(&cwd.join(p))) {
            return Err(ApiError::new("SANDBOX_VIOLATION", format!("patch path '{}' escapes sandbox root '{}'", raw, root.display())));
        }
    }
    Ok(())
}

pub fn sanitize_subprocess_env(env: Vec<(String, String)>) -> Vec<(String, String)> {
    const EXACT: &[&str] = &["AWS_ACCESS_KEY_ID", "SSH_AUTH_SOCK", "DATABASE_URL", "REDIS_URL"];
    const SUBS: &[&str] = &["SECRET", "TOKEN", "PASSWORD", "PASSWD", "API_KEY", "APIKEY", "PRIVATE_KEY", "CREDENTIAL", "AUTH_KEY", "COOKIE", "BEARER"];
    env.into_iter().filter(|(k, _)| { let u = k.to_ascii_uppercase(); !EXACT.contains(&u.as_str()) && !SUBS.iter().any(|s| u.contains(s)) }).collect()
}

#[derive(Debug, Clone, Default)]
pub struct McpExecPolicy { pub allow: Vec<String>, pub deny: Vec<String> }

impl McpExecPolicy {
    pub fn new(allow: Vec<String>, deny: Vec<String>) -> Self {
        let norm = |v: Vec<String>| v.into_iter().map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty()).collect();
        Self { allow: norm(allow), deny: norm(deny) }
    }
    pub fn load_with_workspace(workspace: &Path, cli_allow: Vec<String>, cli_deny: Vec<String>) -> Self {
        let (mut allow, mut deny) = fs::read_to_string(workspace.join(".lsh.toml")).map(|c| parse_mcp_policy_from_toml(&c)).unwrap_or_default();
        allow.extend(cli_allow); deny.extend(cli_deny);
        Self::new(allow, deny)
    }
    pub fn is_empty(&self) -> bool { self.allow.is_empty() && self.deny.is_empty() }

    pub fn check_command(&self, command: &str) -> Result<(), ApiError> {
        if self.is_empty() { return Ok(()); }
        let lower = command.trim().to_ascii_lowercase();
        let segments = split_shell_segments(&lower);
        for d in &self.deny {
            if matches_policy_entry(&lower, d, true) || segments.iter().any(|s| matches_policy_entry(s, d, true)) {
                return Err(ApiError::new("POLICY_DENIED", format!("command blocked by exec_deny rule '{}'", d)));
            }
        }
        if !self.allow.is_empty() && (segments.is_empty() || !segments.iter().all(|s| self.allow.iter().any(|a| matches_policy_entry(s, a, false)))) {
            let fw = extract_first_command_token(&lower);
            return Err(ApiError::new("POLICY_DENIED", format!("command '{}' is not in exec_allow list", if fw.is_empty() { &lower } else { &fw })));
        }
        Ok(())
    }
}

fn is_regex_rule(r: &str) -> bool { r.chars().any(|c| matches!(c, '^' | '$' | '\\' | '(' | ')' | '[' | ']' | '|' | '+' | '?')) || r.contains(".*") }

pub fn split_shell_segments(cmd: &str) -> Vec<String> {
    let (mut segs, mut cur, bytes, mut i, mut in_s, mut in_d) = (Vec::new(), String::new(), cmd.as_bytes(), 0, false, false);
    let flush = |cur: &mut String, segs: &mut Vec<String>| { let t = cur.trim(); if !t.is_empty() { segs.push(t.to_string()); } cur.clear(); };
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' && !in_s && i + 1 < bytes.len() {
            if in_d && bytes[i + 1] == b'"' && !cmd[i + 2..].contains('"') { cur.push('\\'); i += 1; continue; }
            cur.push('\\');
            let ch = cmd[i + 1..].chars().next().unwrap();
            cur.push(ch); i += 1 + ch.len_utf8(); continue;
        }
        if b == b'\'' && !in_d { in_s = !in_s; cur.push('\''); i += 1; continue; }
        if b == b'"' && !in_s { in_d = !in_d; cur.push('"'); i += 1; continue; }
        if ((!in_s && b == b'$') || (!in_s && !in_d && matches!(b, b'<' | b'>'))) && bytes.get(i + 1) == Some(&b'(') {
            let (mut j, mut depth, mut ss, mut sd) = (i + 2, 1usize, false, false);
            while j < bytes.len() && depth > 0 {
                let c = bytes[j];
                if c == b'\\' && !ss && j + 1 < bytes.len() { j += 1 + cmd[j + 1..].chars().next().unwrap().len_utf8(); continue; }
                if c == b'\'' && !sd { ss = !ss; } else if c == b'"' && !ss { sd = !sd; }
                else if !ss && !sd { if c == b'(' { depth += 1; } else if c == b')' { depth -= 1; if depth == 0 { break; } } }
                j += 1;
            }
            segs.extend(split_shell_segments(&cmd[i + 2..j]));
            i = (j + 1).min(bytes.len()); continue;
        }
        if !in_s && b == b'`' {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j] != b'`' {
                j += if bytes[j] == b'\\' && j + 1 < bytes.len() { 1 + cmd[j + 1..].chars().next().unwrap().len_utf8() } else { 1 };
            }
            if j < bytes.len() { segs.extend(split_shell_segments(&cmd[i + 1..j])); i = j + 1; } else { i += 1; }
            continue;
        }
        if !in_s && !in_d {
            if matches!(b, b';' | b'\n' | b'\r' | b'{' | b'}') { flush(&mut cur, &mut segs); i += 1; continue; }
            if b == b'|' || b == b'&' {
                if b == b'&' && cur.trim().is_empty() && bytes.get(i + 1) != Some(&b'&') { cur.push('&'); i += 1; continue; }
                flush(&mut cur, &mut segs); i += if bytes.get(i + 1) == Some(&b) { 2 } else { 1 }; continue;
            }
        }
        let ch = cmd[i..].chars().next().unwrap();
        cur.push(ch); i += ch.len_utf8();
    }
    flush(&mut cur, &mut segs);
    segs
}

fn strip_win_ext(s: &str) -> String {
    s.strip_suffix(".exe").or_else(|| s.strip_suffix(".cmd")).or_else(|| s.strip_suffix(".bat")).or_else(|| s.strip_suffix(".ps1")).unwrap_or(s).to_string()
}

fn clean_exe(tok: &str) -> String {
    let no_esc: String = tok.trim_start_matches('&').chars().filter(|c| !matches!(c, '^' | '`' | '"' | '\'' | '(' | ')')).collect();
    // Distinguish Windows path separators (e.g. C:\bin\rm.exe) from POSIX backslash escapes (e.g. r\m, \rm).
    let is_win_path = no_esc.contains(":\\") || no_esc.starts_with(".\\") || no_esc.starts_with("..\\")
        || no_esc.ends_with(".exe") || no_esc.ends_with(".cmd") || no_esc.ends_with(".bat") || no_esc.ends_with(".ps1");
    let base = if is_win_path {
        no_esc.rsplit(|c| c == '/' || c == '\\').next().unwrap_or(&no_esc).to_string()
    } else {
        no_esc.rsplit('/').next().unwrap_or(&no_esc).replace('\\', "")
    };
    strip_win_ext(&base)
}

fn extract_effective_tokens(cmd: &str, unwrap_priv: bool) -> Vec<String> {
    let mut it = cmd.split_whitespace().peekable();
    while let Some(&t) = it.peek() {
        let is_env = t.split_once('=').is_some_and(|(k, _)| !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
        let is_wrap = matches!(t, "&" | "." | "env" | "command" | "exec" | "builtin" | "nohup" | "time")
            || (unwrap_priv && matches!(t, "sudo" | "doas" | "xargs"));
        if is_wrap || is_env { it.next(); } else { break; }
    }
    let Some(first) = it.next() else { return Vec::new() };
    let mut out = vec![clean_exe(first)];
    out.extend(it.map(str::to_string));
    out
}

pub fn extract_first_command_token(cmd: &str) -> String { extract_effective_tokens(cmd, false).into_iter().next().unwrap_or_default() }

fn matches_policy_entry(cmd_lower: &str, rule: &str, is_deny: bool) -> bool {
    if rule == "*" { return true; }
    if is_regex_rule(rule) { if let Ok(re) = regex_lite::Regex::new(&format!("(?i){}", rule)) { return re.is_match(cmd_lower); } }
    let rule_norm: String = rule.split_whitespace().collect::<Vec<_>>().join(" ");
    let check_toks = |toks: &[String]| -> bool {
        let norm_cmd = toks.join(" ");
        if rule_norm.contains(' ') { return norm_cmd == rule_norm || norm_cmd.starts_with(&format!("{} ", rule_norm)); }
        toks.first().is_some_and(|fw| *fw == clean_exe(&rule_norm)) || norm_cmd == rule_norm || norm_cmd.starts_with(&format!("{} ", rule_norm))
    };
    if check_toks(&extract_effective_tokens(cmd_lower, false)) { return true; }
    is_deny && check_toks(&extract_effective_tokens(cmd_lower, true))
}

pub fn parse_mcp_policy_from_toml(content: &str) -> (Vec<String>, Vec<String>) {
    let (mut in_mcp, mut allow, mut deny, mut pending) = (false, Vec::new(), Vec::new(), None::<(&str, String)>);
    for raw in content.lines() {
        let (mut q, mut esc, mut end) = (None, false, raw.len());
        for (i, ch) in raw.char_indices() {
            if esc { esc = false; continue; }
            if ch == '\\' && q == Some('"') { esc = true; continue; }
            match q { Some(o) if ch == o => q = None, None if ch == '"' || ch == '\'' => q = Some(ch), None if ch == '#' => { end = i; break; } _ => {} }
        }
        let line = raw[..end].trim();
        if line.is_empty() { continue; }
        if let Some((k, mut buf)) = pending.take() {
            buf.push(' '); buf.push_str(line);
            if buf.contains(']') { let v = parse_toml_string_array(&buf); if k == "exec_allow" { allow.extend(v); } else { deny.extend(v); } }
            else { pending = Some((k, buf)); }
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') { in_mcp = line[1..line.len() - 1].trim() == "mcp"; continue; }
        if !in_mcp { continue; }
        if let Some((k, v)) = line.split_once('=') {
            let (key, val) = (k.trim(), v.trim());
            if matches!(key, "exec_allow" | "exec_deny") {
                if val.starts_with('[') && !val.contains(']') { pending = Some((if key == "exec_allow" { "exec_allow" } else { "exec_deny" }, val.into())); }
                else { let vals = parse_toml_string_array(val); if key == "exec_allow" { allow.extend(vals); } else { deny.extend(vals); } }
            }
        }
    }
    (allow, deny)
}

pub fn parse_toml_string_array(raw: &str) -> Vec<String> {
    let inner = raw.trim().strip_prefix('[').and_then(|x| x.strip_suffix(']')).unwrap_or(raw.trim());
    let (mut out, mut cur, mut quote, mut esc) = (Vec::new(), String::new(), None, false);
    for ch in inner.chars() {
        if esc { cur.push(ch); esc = false; continue; }
        if ch == '\\' && quote == Some('"') { esc = true; continue; }
        if let Some(q) = quote { if ch == q { quote = None; out.push(std::mem::take(&mut cur)); } else { cur.push(ch); } }
        else if ch == '"' || ch == '\'' { quote = Some(ch); }
    }
    out
}
