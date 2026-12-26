use crate::error::{parse_num_flag, ApiError};
use crate::types::CLI_VERSION;
use std::collections::HashMap;
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnknownFlagMode { Reject, Positional, Ignore }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SurfaceMode {
    Both,
    Shell,
    Mcp,
}

impl SurfaceMode {
    pub const fn supports_shell(self) -> bool { matches!(self, Self::Both | Self::Shell) }
    pub const fn supports_mcp(self) -> bool { matches!(self, Self::Both | Self::Mcp) }
}

#[derive(Debug, Clone, Copy)]
pub struct FlagDef {
    pub names: &'static [&'static str],
    pub hidden_aliases: &'static [&'static str],
    pub value: Option<&'static str>,
    pub default: Option<&'static str>,
    pub help: &'static str,
    pub surface: SurfaceMode,
}

impl FlagDef {
    pub const fn switch(names: &'static [&'static str], help: &'static str) -> Self {
        Self { names, hidden_aliases: &[], value: None, default: None, help, surface: SurfaceMode::Both }
    }
    pub const fn val(names: &'static [&'static str], value: &'static str, default: Option<&'static str>, help: &'static str) -> Self {
        Self { names, hidden_aliases: &[], value: Some(value), default, help, surface: SurfaceMode::Both }
    }
    pub const fn aliases(mut self, hidden: &'static [&'static str]) -> Self { self.hidden_aliases = hidden; self }
    pub const fn surface(mut self, surface: SurfaceMode) -> Self { self.surface = surface; self }
    pub fn canonical(&self) -> &'static str { self.names[0] }
    pub fn matches(&self, token: &str) -> bool { self.names.contains(&token) || self.hidden_aliases.contains(&token) }
    pub fn match_attached_short<'a>(&self, token: &'a str) -> Option<&'a str> {
        self.value?;
        self.names.iter().chain(self.hidden_aliases.iter()).find_map(|&n| {
            (n.len() == 2 && n.starts_with('-') && !n.starts_with("--"))
                .then(|| token.strip_prefix(n).filter(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit()))).flatten()
        })
    }
    pub fn format_label(&self) -> String {
        let joined = self.names.join(", ");
        match self.value { Some(v) => format!("{} {}", joined, v), None => joined }
    }
}

pub fn parse_bool_inline(flag: &str, v: &str) -> Result<bool, ApiError> {
    match v.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" => Ok(true),
        "false" | "0" | "no" => Ok(false),
        _ => Err(ApiError::usage(format!("invalid boolean value for {}: '{}'", flag, v))),
    }
}

/// Single-pass Unicode-only unescaper decoding `\uXXXX` (with UTF-16 surrogate pairs)
/// and `\u{X..X}` while leaving all other backslash sequences (`\n`, `\t`, `\\`, `C:\path`, `\d`) untouched.
/// To emit a literal `\uXXXX`, write `\u005cuXXXX`.
pub fn unescape_unicode(input: &str) -> String {
    if !input.contains("\\u") {
        return input.to_string();
    }
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0usize;
    let mut copy_from = 0usize;

    while i < len {
        if bytes[i] == b'\\' && i + 1 < len && bytes[i + 1] == b'u' {
            if i + 2 < len && bytes[i + 2] == b'{' {
                let mut j = i + 3;
                while j < len && j - (i + 3) < 6 && bytes[j].is_ascii_hexdigit() {
                    j += 1;
                }
                if j > i + 3 && j < len && bytes[j] == b'}' {
                    if let Ok(cp) = u32::from_str_radix(&input[i + 3..j], 16) {
                        if let Some(ch) = char::from_u32(cp) {
                            out.push_str(&input[copy_from..i]);
                            out.push(ch);
                            i = j + 1;
                            copy_from = i;
                            continue;
                        }
                    }
                }
            } else if i + 6 <= len && bytes[i + 2..i + 6].iter().all(|b| b.is_ascii_hexdigit()) {
                if let Ok(code) = u16::from_str_radix(&input[i + 2..i + 6], 16) {
                    if (0xD800..=0xDBFF).contains(&code) {
                        if i + 12 <= len
                            && bytes[i + 6] == b'\\'
                            && bytes[i + 7] == b'u'
                            && bytes[i + 8..i + 12].iter().all(|b| b.is_ascii_hexdigit())
                        {
                            if let Ok(lo) = u16::from_str_radix(&input[i + 8..i + 12], 16) {
                                if (0xDC00..=0xDFFF).contains(&lo) {
                                    let cp = 0x10000
                                        + (((code - 0xD800) as u32) << 10)
                                        + ((lo - 0xDC00) as u32);
                                    if let Some(ch) = char::from_u32(cp) {
                                        out.push_str(&input[copy_from..i]);
                                        out.push(ch);
                                        i += 12;
                                        copy_from = i;
                                        continue;
                                    }
                                }
                            }
                        }
                    } else if !(0xDC00..=0xDFFF).contains(&code) {
                        if let Some(ch) = char::from_u32(code as u32) {
                            out.push_str(&input[copy_from..i]);
                            out.push(ch);
                            i += 6;
                            copy_from = i;
                            continue;
                        }
                    }
                }
            }
        }
        i += 1;
    }
    if copy_from == 0 {
        return input.to_string();
    }
    out.push_str(&input[copy_from..]);
    out
}

#[derive(Debug, Default)]
pub struct ParsedArgs {
    values: HashMap<&'static str, String>,
    order: Vec<&'static str>,
    positionals: Vec<String>,
    pre_sep_count: usize,
}

impl ParsedArgs {
    pub fn has(&self, k: &str) -> bool { self.values.contains_key(k) }
    pub fn str_opt(&self, k: &str) -> Option<&str> { self.values.get(k).map(|s| s.as_str()) }
    pub fn str_or<'a>(&'a self, k: &str, default: &'a str) -> &'a str { self.str_opt(k).unwrap_or(default) }
    pub fn num_opt<T: FromStr>(&self, k: &str) -> Result<Option<T>, ApiError> { self.values.get(k).map(|r| parse_num_flag(k, r)).transpose() }
    pub fn num_or<T: FromStr>(&self, k: &str, default: T) -> Result<T, ApiError> { Ok(self.num_opt(k)?.unwrap_or(default)) }
    pub fn last_toggle(&self, on_key: &str, off_key: &str, default: bool) -> bool {
        self.order.iter().fold(default, |acc, &k| if k == on_key { true } else if k == off_key { false } else { acc })
    }
    pub fn pos(&self) -> &[String] { &self.positionals }
    pub fn pre_sep_pos(&self) -> &[String] { &self.positionals[..self.pre_sep_count] }
}

#[derive(Debug, Clone, Copy)]
pub struct CommandSpec {
    pub name: &'static str, pub aliases: &'static [&'static str], pub category: &'static str,
    pub summary: &'static str, pub usage: &'static str, pub flags: &'static [FlagDef],
    pub unknown_flags: UnknownFlagMode, pub examples: &'static [&'static str], pub notes: &'static str,
    pub surface: SurfaceMode,
}

impl CommandSpec {
    pub fn wants_help(&self, args: &[String]) -> bool {
        let mut i = 0;
        while i < args.len() {
            let tok = args[i].as_str();
            if tok == "--" { return false; }
            if tok == "-h" || tok == "--help" { return true; }
            let flag_part = if tok.starts_with("--") { tok.split_once('=').map(|(k, _)| k).unwrap_or(tok) } else { tok };
            if self.flags.iter().any(|f| f.surface.supports_shell() && f.matches(flag_part) && f.value.is_some() && !tok.contains('=')) { i += 2; continue; }
            i += 1;
        }
        false
    }

    pub fn parse(&self, args: &[String]) -> Result<ParsedArgs, ApiError> {
        if !self.surface.supports_shell() {
            return Err(ApiError::usage(format!("command '{}' is only available in MCP mode", self.name)));
        }
        let (mut parsed, mut i) = (ParsedArgs::default(), 0);
        while i < args.len() {
            let tok = args[i].as_str();
            if tok == "--" {
                parsed.pre_sep_count = parsed.positionals.len();
                parsed.positionals.extend(args[i + 1..].iter().cloned());
                return Ok(parsed);
            }
            let (flag_part, inline_val) = if tok.starts_with("--") { tok.split_once('=').map(|(k, v)| (k, Some(v))).unwrap_or((tok, None)) } else { (tok, None) };
            if let Some(def) = self.flags.iter().find(|f| f.surface.supports_shell() && f.matches(flag_part)) {
                let key = def.canonical();
                if def.value.is_some() {
                    let val = if let Some(v) = inline_val { i += 1; v.to_string() }
                        else if i + 1 < args.len() { let v = args[i + 1].clone(); i += 2; v }
                        else { return Err(ApiError::usage(format!("flag '{}' requires a value", flag_part))); };
                    parsed.values.insert(key, val);
                    parsed.order.push(key);
                } else {
                    let on = match inline_val { Some(v) => parse_bool_inline(flag_part, v)?, None => true };
                    if on { parsed.values.insert(key, "true".into()); parsed.order.push(key); } else { parsed.values.remove(key); }
                    i += 1;
                }
                continue;
            }
            if let Some((def, val)) = self.flags.iter().filter(|f| f.surface.supports_shell()).find_map(|f| f.match_attached_short(tok).map(|v| (f, v))) {
                parsed.values.insert(def.canonical(), val.to_string());
                parsed.order.push(def.canonical());
                i += 1;
                continue;
            }
            if tok.starts_with('-') && tok != "-" {
                match self.unknown_flags {
                    UnknownFlagMode::Ignore => { i += 1; continue; }
                    UnknownFlagMode::Reject => {
                        let key = tok.split('=').next().unwrap_or(tok);
                        if (GLOBAL_FLAGS.iter().any(|f| f.surface.supports_shell() && f.matches(key)) && key.starts_with("--")) || key == "--read-only" {
                            return Err(ApiError::usage(format!(
                                "global option '{}' must precede the subcommand (e.g. `lsh {} ... {} ...`)",
                                tok, key, self.name
                            )));
                        }
                        let hint = suggest_flag(flag_part, self.flags)
                            .map(|s| format!("; did you mean '{}'?", s))
                            .unwrap_or_default();
                        return Err(ApiError::usage(format!(
                            "unknown flag '{}' for 'lsh {}'{} (use '--' before paths/patterns starting with '-'; run 'lsh {} --help')",
                            flag_part, self.name, hint, self.name
                        )));
                    }
                    UnknownFlagMode::Positional => {}
                }
            }
            parsed.positionals.push(tok.to_string());
            i += 1;
        }
        parsed.pre_sep_count = parsed.positionals.len();
        Ok(parsed)
    }
}

fn suggest_flag(input: &str, flags: &[FlagDef]) -> Option<&'static str> {
    let mut best: Option<(&'static str, usize)> = None;
    for f in flags.iter().filter(|f| f.surface.supports_shell()) {
        for &cand in f.names.iter().chain(f.hidden_aliases.iter()) {
            let d = levenshtein(input, cand);
            if d <= 2 && best.is_none_or(|(_, bd)| d < bd) {
                best = Some((f.canonical(), d));
            }
        }
    }
    best.map(|(n, _)| n)
}

fn levenshtein(a: &str, b: &str) -> usize {
    let (ab, bb) = (a.as_bytes(), b.as_bytes());
    let mut prev: Vec<usize> = (0..=bb.len()).collect();
    let mut cur = vec![0usize; bb.len() + 1];
    for (i, &ac) in ab.iter().enumerate() {
        cur[0] = i + 1;
        for (j, &bc) in bb.iter().enumerate() {
            let cost = usize::from(ac != bc);
            cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[bb.len()]
}

macro_rules! sw {
    ($n:expr, $h:literal) => { FlagDef::switch($n, $h) };
    ($n:expr, $h:literal, $a:expr) => { FlagDef::switch($n, $h).aliases($a) };
}
macro_rules! vl {
    ($n:expr, $v:literal, $d:expr, $h:literal) => { FlagDef::val($n, $v, $d, $h) };
    ($n:expr, $v:literal, $d:expr, $h:literal, $a:expr) => { FlagDef::val($n, $v, $d, $h).aliases($a) };
}
macro_rules! cmd {
    ($id:ident, $name:literal, $cat:literal, $sum:literal, $usage:literal, flags: $flags:expr, examples: $ex:expr
     $(, aliases: $al:expr)? $(, unknown: $unk:expr)? $(, notes: $notes:literal)? $(, surface: $surf:expr)? $(,)?) => {
        pub const $id: CommandSpec = CommandSpec {
            name: $name, aliases: cmd!(@or $($al)? ; &[]), category: $cat, summary: $sum, usage: $usage,
            flags: $flags, unknown_flags: cmd!(@or $($unk)? ; UnknownFlagMode::Reject), examples: $ex, notes: cmd!(@or $($notes)? ; ""),
            surface: cmd!(@or $($surf)? ; SurfaceMode::Both),
        };
    };
    (@or $v:expr ; $_def:expr) => { $v };
    (@or ; $def:expr) => { $def };
}

pub const GLOBAL_FLAGS: &[FlagDef] = &[
    vl!(&["--cwd"], "<dir>", None, "Working directory"),
    sw!(&["--full"], "Bypass JS filters and 16K cap (raw output)"),
    vl!(&["--max-chars"], "<N>", Some("16384"), "Override inline output budget"),
    sw!(&["--readonly"], "Disable mutating filesystem & shell commands").surface(SurfaceMode::Shell),
    sw!(&["--json"], "Structured JSON output").surface(SurfaceMode::Shell),
    sw!(&["--unescape"], "Decode \\uXXXX / \\u{X..X} Unicode escapes in args & stdin (ASCII-safe transport)").surface(SurfaceMode::Shell),
    sw!(&["--from-json"], "Read structured JSON invocation {\"argv\":[...],\"stdin\"?:...} from stdin").surface(SurfaceMode::Shell),
    vl!(&["--shell"], "<name>", Some("auto"), "Shell (auto|pwsh|powershell|cmd|bash|sh)"),
    vl!(&["--env"], "<KEY=VAL>", None, "Extra environment variable").surface(SurfaceMode::Shell),
    vl!(&["--timeout"], "<sec>", None, "Command timeout in seconds", &["--job-timeout", "--timeout-sec"]),
    vl!(&["--history-dir"], "<dir>", None, "Override offline history directory").surface(SurfaceMode::Shell),
    vl!(&["--tail"], "<N>", None, "First-call tail N lines view"),
    vl!(&["--head"], "<N>", None, "First-call head N lines view"),
    vl!(&["--grep"], "<PAT>", None, "First-call grep view"),
    vl!(&["--fuzzy"], "<Q>", None, "First-call fuzzy view").surface(SurfaceMode::Shell),
    vl!(&["--view"], "<SPEC>", None, "View spec (tail:N|head:N|grep:PAT|fuzzy:Q)").surface(SurfaceMode::Shell),
    vl!(&["-C"], "<N>", Some("1"), "Context lines for --grep / --fuzzy view").surface(SurfaceMode::Shell),
    sw!(&["-i"], "Case-insensitive --grep view").surface(SurfaceMode::Shell),
    sw!(&["-F"], "Fixed-string --grep view").surface(SurfaceMode::Shell),
    sw!(&["-E"], "Regex --grep view").surface(SurfaceMode::Shell),
    vl!(&["--view-limit"], "<N>", None, "Max matches for --grep / --fuzzy view").surface(SurfaceMode::Shell),
];

const HEAD_TAIL_FLAGS: &[FlagDef] = &[
    vl!(&["-n", "--lines"], "<N>", Some("20"), "Number of lines to show (also accepts -nN or -N)"),
    sw!(&["--line-numbers"], "Prefix each line with 1-based line numbers", &["--line-number"]),
];

cmd!(CMD_CTX, "ctx", "Read", "Workspace snapshot (directory tree and optional symbol map)", "lsh ctx [options] [path]",
    flags: &[vl!(&["-d", "--depth"], "<N>", Some("2"), "Directory tree depth", &["--max-depth"]), vl!(&["-n", "--max-entries"], "<N>", Some("120"), "Max tree entries"), sw!(&["--no-map"], "Omit code symbol skeleton map")],
    examples: &["lsh ctx", "lsh ctx -d 3 src", "lsh ctx --no-map ."]);

cmd!(CMD_MAP, "map", "Read", "Multi-language code symbol skeleton with line ranges", "lsh map [options] [path]",
    flags: &[vl!(&["--max-files"], "<N>", Some("80"), "Max source files to scan"), vl!(&["--max-symbols"], "<N>", Some("40"), "Max symbols per file")],
    examples: &["lsh map", "lsh map src --max-files 40"]);

cmd!(CMD_TREE, "tree", "Read", "Compact indented directory tree with file sizes", "lsh tree [options] [path]",
    flags: &[vl!(&["-d", "--depth", "-L"], "<N>", Some("3"), "Max traversal depth", &["--max-depth"]), vl!(&["-n", "--limit"], "<N>", Some("200"), "Max entries to display"), sw!(&["-a", "--all"], "Include hidden files and directories"), sw!(&["-D", "--dirs-only"], "Show directories only")],
    examples: &["lsh tree -d 2", "lsh tree --dirs-only src"]);

cmd!(CMD_LS, "ls", "Read", "List directory entries with type, size, and mtime", "lsh ls [options] [path]",
    flags: &[vl!(&["-d", "--depth"], "<N>", Some("1"), "Listing depth", &["--max-depth"]), vl!(&["-n", "--limit"], "<N>", Some("500"), "Max entries"), sw!(&["-a", "--all"], "Include hidden entries", &["-la", "-al"]), sw!(&["-l"], "Long listing compatibility switch").surface(SurfaceMode::Shell)],
    examples: &["lsh ls", "lsh ls -d 2 src"]);

cmd!(CMD_FIND, "find", "Read", "Find files/dirs by glob, substring, or fuzzy query", "lsh find [options] [pattern] [path]",
    flags: &[
        vl!(&["--name"], "<PAT>", None, "Glob or case-insensitive substring pattern", &["-name"]),
        vl!(&["-q", "--fuzzy"], "<QUERY>", None, "Fuzzy filename query"),
        vl!(&["-t", "--type"], "<f|d>", None, "Filter by type: file (f) or dir (d)", &["-type"]),
        vl!(&["-d", "--depth"], "<N>", Some("20"), "Max depth (default 20, hard cap 64)", &["-maxdepth", "--max-depth"]),
        vl!(&["-n", "--limit"], "<N>", Some("200"), "Max matches"),
    ],
    examples: &["lsh find \"*.rs\" src", "lsh find handler src", "lsh find -t d -d 2 ."]);

cmd!(CMD_GREP, "grep", "Read", "Search file contents with symbol-aware pure chunks", "lsh grep [options] <pattern> [path]",
    flags: &[
        sw!(&["-i", "--ignore-case"], "Case-insensitive search"), sw!(&["-F", "--fixed-strings"], "Literal substring search (disable regex)"),
        sw!(&["-l", "--files-with-matches"], "Print matching file paths only"), sw!(&["-c", "--count"], "Print match count per matching file"),
        sw!(&["-n", "--line-number"], "Include line numbers (always enabled)").surface(SurfaceMode::Shell),
        vl!(&["-g", "--glob"], "<PAT>", None, "Filter files by glob (e.g. \"*.rs\")"),
        vl!(&["--kind"], "<KIND>", Some("all"), "Symbol kind filter: all|def|ref or language kind/alias"),
        vl!(&["-C", "--context"], "<N>", Some("1"), "Context lines before & after match"),
        vl!(&["-A", "--after-context"], "<N>", Some("0"), "Context lines after match"),
        vl!(&["-B", "--before-context"], "<N>", Some("0"), "Context lines before match"),
        vl!(&["-m", "--limit"], "<N>", Some("200"), "Max matching lines"),
        vl!(&["-d", "--depth"], "<N>", Some("20"), "Max directory traversal depth (hard cap 64)", &["--max-depth"]),
        sw!(&["--unescape"], "Decode \\uXXXX / \\u{X..X} escapes in pattern").surface(SurfaceMode::Shell),
    ],
    examples: &["lsh grep \"fn main\" src", "lsh grep --kind fn compute src", "lsh grep -i -C 0 TODO .", "lsh grep -g \"*.rs\" -A 3 \"pub struct\" src"],
    notes: "Use `--` before patterns starting with `-`; use `--unescape` for \\uXXXX Unicode escapes.");

cmd!(CMD_CAT, "cat", "Read", "Read file(s) or line slices with git-chunk headers", "lsh cat [options] <file[:start-end]> [...]",
    flags: &[
        vl!(&["-s", "--start"], "<N>", None, "1-based start line", &["--start-line"]), vl!(&["-e", "--end"], "<N>", None, "1-based inclusive end line", &["--end-line"]),
        sw!(&["-n", "--line-numbers"], "Prefix each line with line numbers", &["--line-number"]),
        sw!(&["--plain"], "Omit per-line numbers (default)", &["--no-line-numbers"]).surface(SurfaceMode::Shell),
    ],
    examples: &["lsh cat src/main.rs:1-80", "lsh cat -n src/cli.rs:100-140", "lsh cat Cargo.toml src/lib.rs"],
    notes: "Supports multiple files and inline `:start-end` slices in a single call.");

cmd!(CMD_HEAD, "head", "Read", "Show the first N lines of file(s)", "lsh head [options] <file> [...]", flags: HEAD_TAIL_FLAGS, examples: &["lsh head -n 40 Cargo.toml", "lsh head -40 a.rs b.rs"]);
cmd!(CMD_TAIL, "tail", "Read", "Show the last N lines of file(s)", "lsh tail [options] <file> [...]", flags: HEAD_TAIL_FLAGS, examples: &["lsh tail -n 50 app.log", "lsh tail -40 a.rs b.rs"]);
cmd!(CMD_STAT, "stat", "Read", "Show file/directory metadata (type, size, mtime, sha256)", "lsh stat <path>", flags: &[], examples: &["lsh stat Cargo.toml"]);
cmd!(CMD_WHICH, "which", "Read", "Locate executable(s) on PATH", "lsh which <cmd> [cmd...]", flags: &[], examples: &["lsh which git cargo pwsh"]);
cmd!(CMD_SYSINFO, "sysinfo", "Read", "Show host OS, arch, shell, cwd, and lsh version", "lsh sysinfo", flags: &[], examples: &["lsh sysinfo", "lsh --json sysinfo"], unknown: UnknownFlagMode::Ignore);

cmd!(CMD_WRITE, "write", "Edit", "Atomically create or overwrite a file (from --content or stdin)", "lsh write [options] <path>",
    flags: &[
        vl!(&["--content"], "<TEXT>", None, "Inline file content (reads stdin if omitted)"),
        vl!(&["--eol"], "<keep|crlf|lf>", Some("keep"), "Line ending mode (keep preserves existing file EOL)"),
        vl!(&["--sha256"], "<HASH>", None, "Optimistic lock: fail if existing sha256 differs"),
        sw!(&["--allow-empty"], "Allow writing 0 bytes when reading from empty stdin").surface(SurfaceMode::Shell),
        sw!(&["--backup"], "Save a `.bak` copy before overwriting"),
        sw!(&["--unescape"], "Decode \\uXXXX / \\u{X..X} escapes in content/stdin").surface(SurfaceMode::Shell),
    ],
    examples: &["lsh write --content \"hello\\n\" notes.txt", "echo \"hi\" | lsh write notes.txt", "lsh --unescape write --content '\\u201chi\\u201d' notes.txt"],
    notes: "Reads UTF-8 from --content or stdin (pass --allow-empty for 0-byte stdin); use --unescape or `lsh --from-json` for ASCII-safe Unicode transport.");

cmd!(CMD_EDIT, "edit", "Edit", "Edit a UTF-8 file by string replace or line range (preserves CRLF/LF)", "lsh edit [options] <path>",
    flags: &[
        vl!(&["--mode"], "<replace|lines>", Some("replace"), "Edit mode"),
        vl!(&["--old-text"], "<TEXT>", None, "Text to find (replace mode)", &["--old", "--old-str", "--old-string"]),
        vl!(&["--new-text"], "<TEXT>", None, "Replacement text (replace mode)", &["--new", "--new-str", "--new-string"]),
        sw!(&["--all", "--replace-all"], "Replace all occurrences (replace mode)"),
        vl!(&["--edits"], "<ARRAY>", None, "Atomic batch of string replacements [{old_text, new_text, replace_all?}] (applied sequentially in memory; all must match before writing)").surface(SurfaceMode::Mcp),
        vl!(&["--start"], "<N>", None, "1-based start line (lines mode)", &["--start-line"]),
        vl!(&["--end"], "<N>", None, "1-based inclusive end line (lines mode)", &["--end-line"]),
        vl!(&["--content"], "<TEXT>", None, "Replacement lines (lines mode)", &["--text"]),
        vl!(&["--sha256"], "<HASH>", None, "Optimistic lock against current file sha256"),
        sw!(&["--dry-run"], "Preview diff only"),
        sw!(&["--diff"], "Return full unified diff on success (default false: returns compact status line; always shown when dry_run=true)").surface(SurfaceMode::Mcp),
        sw!(&["--stat"], "Print compact change summary instead of full hunks").surface(SurfaceMode::Shell),
        sw!(&["--quiet", "-q"], "Suppress diff output on success").surface(SurfaceMode::Shell),
        sw!(&["--backup"], "Save a `.bak` copy before writing"),
        sw!(&["--unescape"], "Decode \\uXXXX / \\u{X..X} escapes in --old-text/--new-text/--content").surface(SurfaceMode::Shell),
    ],
    examples: &["lsh edit --old-text \"foo\" --new-text \"bar\" src/main.rs", "lsh edit --mode lines --start 10 --end 12 --content \"let x = 1;\" src/main.rs", "lsh --unescape edit --old-text '\\u201cold\\u201d' --new-text '\\u201cnew\\u201d' doc.md"],
    notes: "Supports UTF-8 text files; use --unescape or `lsh --from-json` for Unicode escapes & multi-line edits.");

cmd!(CMD_RM, "rm", "Edit", "Delete files, directories, or symlinks safely", "lsh rm <path> [path...]", flags: &[], examples: &["lsh rm temp.txt build_tmp/"], unknown: UnknownFlagMode::Ignore);
cmd!(CMD_CP, "cp", "Edit", "Copy a file or directory recursively", "lsh cp <src> <dst>", flags: &[], examples: &["lsh cp config.example.toml config.toml"], unknown: UnknownFlagMode::Ignore);
cmd!(CMD_MV, "mv", "Edit", "Move or rename a file or directory", "lsh mv <src> <dst>", flags: &[], examples: &["lsh mv old_name.rs new_name.rs"], unknown: UnknownFlagMode::Ignore);
cmd!(CMD_MKDIR, "mkdir", "Edit", "Create one or more directories (including parents)", "lsh mkdir <path> [path...]", flags: &[], examples: &["lsh mkdir src/utils tests/fixtures"], unknown: UnknownFlagMode::Ignore);

cmd!(CMD_PATCH, "patch", "Edit", "Atomically validate (`git apply --check`) and apply a unified diff", "lsh patch [options] [patch-file]",
    flags: &[
        vl!(&["-f", "--file"], "<PATH>", None, "Read unified diff from file (else stdin)").surface(SurfaceMode::Shell),
        sw!(&["--dry-run", "--check"], "Validate patch without modifying files"),
        sw!(&["-R", "--reverse"], "Apply patch in reverse"), sw!(&["-3", "--3way"], "Fall back to 3-way merge"),
        vl!(&["-p"], "<N>", Some("1"), "Strip N leading path components (also accepts -pN)"),
        sw!(&["--unescape"], "Decode \\uXXXX / \\u{X..X} escapes in patch input").surface(SurfaceMode::Shell),
    ],
    examples: &["lsh patch --dry-run fix.diff", "git diff | lsh patch -R"], unknown: UnknownFlagMode::Ignore,
    notes: "Use --unescape to decode \\uXXXX / \\u{X..X} escapes in diff input.");

cmd!(CMD_BATCH, "batch", "Exec", "Run multiple @directive steps in one call (serial or --async)", "lsh batch [options] [\"@step1\" \"@step2\" ...]  (or pipe via stdin)",
    flags: &[
        sw!(&["--full"], "Bypass per-step JS filters and 16K cap"),
        vl!(&["--max-chars"], "<N>", None, "Override per-step inline character budget"),
        sw!(&["--json"], "Emit structured JSON step results").surface(SurfaceMode::Shell),
        sw!(&["--unescape"], "Decode \\uXXXX / \\u{X..X} escapes in batch steps").surface(SurfaceMode::Shell),
        sw!(&["--async"], "Run steps concurrently", &["--parallel"]),
    ],
    examples: &["lsh batch \"@ctx\" \"@grep TODO src\" \"@cat Cargo.toml:1-30\"", "lsh batch --async \"@run cargo fmt --check\" \"@run cargo test\""],
    notes: "Supported @ops: @ctx, @map, @tree, @ls, @find, @grep, @cat, @head, @tail, @stat, @which, @sysinfo, @history, @run.");

cmd!(CMD_RUN, "run", "Exec", "Run any shell command with 3-layer denoising, JS filters & history archive", "lsh [global-options] run <command...>\n  lsh [global-options] <any-shell-command...>",
    flags: &[
        sw!(&["--background"], "Run asynchronously in background and return a job_id immediately (poll via lsh_meta action='jobs')").surface(SurfaceMode::Mcp),
        vl!(&["--wait-sec"], "<sec>", None, "Wait up to N seconds (0-30); if still running, detach to background and return job_id").surface(SurfaceMode::Mcp),
    ],
    examples: &["lsh cargo test", "lsh --grep error cargo build", "lsh --full run git log -n 5"], aliases: &["exec"], unknown: UnknownFlagMode::Positional, notes: "Global options must appear BEFORE the command name.");

cmd!(CMD_HISTORY, "history", "Meta", "Query archived full command outputs by history_id", "lsh history <list|tail|head|grep|cat|full> [options] [history_id]",
    flags: &[
        vl!(&["-n", "--lines", "--limit"], "<N>", None, "Line count (tail/head default 80) or list limit (20)"),
        vl!(&["-s", "--start"], "<N>", Some("1"), "1-based start line (cat)"), vl!(&["-e", "--end"], "<N>", None, "1-based inclusive end line (cat)"),
        vl!(&["-C", "--context"], "<N>", Some("1"), "Context lines (grep)"), vl!(&["-m"], "<N>", Some("100"), "Max matches (grep)"),
        sw!(&["-i", "--ignore-case"], "Case-insensitive search (grep)"), sw!(&["-F", "--fixed-strings"], "Literal search (grep)"),
        sw!(&["-E", "--regex"], "Regex search (grep)"),
        sw!(&["--line-numbers"], "Prefix each line with line numbers (tail/head/cat/full)").surface(SurfaceMode::Shell),
        sw!(&["--full"], "Verbatim output without chunk headers (full)").surface(SurfaceMode::Shell),
    ],
    examples: &["lsh history list -n 10", "lsh history grep -i error <history_id>", "lsh history cat -s 100 -e 160 <history_id>"],
    notes: "Passing a bare `<history_id>` defaults to `tail 80`.");

cmd!(CMD_STATS, "stats", "Meta", "Show bytes/calls/token savings table over recent days", "lsh stats [options]",
    flags: &[vl!(&["-d", "--days"], "<N>", Some("7"), "Lookback window in days"), sw!(&["--json"], "Emit JSON statistics").surface(SurfaceMode::Shell)],
    examples: &["lsh stats", "lsh stats -d 30", "lsh stats --json"], unknown: UnknownFlagMode::Ignore);

cmd!(CMD_FEEDBACK, "feedback", "Meta", "Append an issue/suggestion note to ~/.lsh/feedback.jsonl", "lsh feedback \"<message>\"  (or pipe via stdin)", flags: &[], examples: &["lsh feedback \"cargo.js hid panic backtrace\""], unknown: UnknownFlagMode::Positional);

cmd!(CMD_CD, "cd", "Meta", "Set session working directory (MCP lsh_meta action='cd')", "lsh_meta(action=\"cd\", cwd=\"...\")",
    flags: &[], examples: &[], surface: SurfaceMode::Mcp);

cmd!(CMD_JOBS, "jobs", "Meta", "Manage background jobs (MCP lsh_meta action='jobs')", "lsh_meta(action=\"jobs\", job_action=\"list|status|kill\", job_id=\"...\", wait_sec=N)",
    flags: &[
        vl!(&["--job-id"], "<ID>", None, "Background job ID (when action='jobs')").surface(SurfaceMode::Mcp),
        vl!(&["--job-action"], "<list|status|kill>", None, "Job operation (default 'status' when job_id is given, else 'list')").surface(SurfaceMode::Mcp),
        vl!(&["--wait-sec"], "<sec>", None, "Long-poll wait seconds for job completion (0-30)").surface(SurfaceMode::Mcp),
    ],
    examples: &[], surface: SurfaceMode::Mcp);

cmd!(CMD_INIT, "init", "Meta", "Print agent rules & MCP setup commands (and install example.js filter)", "lsh init [--dry-run]",
    flags: &[sw!(&["--dry-run"], "Print setup guide only")],
    examples: &["lsh init", "lsh init --dry-run", "lsh --json init"],
    unknown: UnknownFlagMode::Ignore,
    notes: "Print-only setup guide: copy & paste the rules and MCP snippet to your Agent.",
    surface: SurfaceMode::Shell);

cmd!(CMD_FILTER, "filter", "Meta", "Test or install custom QuickJS output filter scripts", "lsh filter test <script.js> [options]\n  lsh filter install <script.js> [--local]",
    flags: &[
        vl!(&["--cmd"], "<CMD>", None, "Simulated command string (filter test)"), vl!(&["--exit"], "<N>", Some("0"), "Simulated exit code (filter test)"),
        vl!(&["-i", "--input"], "<FILE>", None, "Read raw output from file instead of stdin (filter test)"),
        sw!(&["--local"], "Install into ./.lsh/filters/ instead of ~/.lsh/filters/ (filter install)"),
    ],
    examples: &["lsh filter test mytool.js --cmd \"mytool build\" -i sample.log", "lsh filter install mytool.js --local"],
    unknown: UnknownFlagMode::Ignore, notes: "Filter priority: .lsh/filters/*.js > ~/.lsh/filters/*.js > embedded.",
    surface: SurfaceMode::Shell);

cmd!(CMD_MCP, "mcp", "Meta", "Start stdio / Streamable HTTP MCP server or manage OAuth clients",
    "lsh mcp [options]\n  lsh mcp --http <addr> [options]\n  lsh mcp clients <list|revoke <id|all>> [--store <path>]",
    flags: &[
        vl!(&["--root"], "<dir>", None, "Hard workspace sandbox root (default: cwd)"),
        vl!(&["--default-cwd"], "<dir>", None, "Initial session working directory inside --root", &["--cwd"]),
        sw!(&["--readonly"], "Hide & reject write/exec tools (lsh_edit, lsh_patch, lsh_fs, lsh_run)"),
        vl!(&["--exec-allow"], "<rules>", None, "Comma-separated allowed command prefixes/regexes"), vl!(&["--exec-deny"], "<rules>", None, "Comma-separated denied command prefixes/regexes"),
        vl!(&["--http"], "<addr>", None, "Bind Streamable HTTP on <addr>"), sw!(&["--oauth"], "Enable OAuth 2.1 Authorization Server"),
        vl!(&["--public-url"], "<url>", None, "Public base URL (https:// required for non-loopback)"), vl!(&["--tls-cert"], "<file>", None, "TLS certificate PEM"),
        vl!(&["--tls-key"], "<file>", None, "TLS private key PEM"), sw!(&["--trust-reverse-proxy"], "Allow HTTP behind TLS-terminating reverse proxy"),
        vl!(&["--oidc-issuer"], "<url>", None, "External OIDC issuer URL (alias: --oauth-issuer)"), vl!(&["--oidc-jwks-url"], "<url>", None, "External OIDC JWKS URL"),
        vl!(&["--oidc-audience"], "<aud>", None, "Expected JWT audience (alias: --oauth-audience)"), vl!(&["--oauth-allow-sub"], "<subs>", None, "Comma-separated allowed JWT subjects"),
        sw!(&["--no-initial-handshake"], "Start with pairing window closed"), vl!(&["--handshake-ttl"], "<secs>", Some("120"), "Pairing window TTL in seconds"),
        vl!(&["--allow-origin"], "<origin>", None, "Additional allowed Origin header"), vl!(&["--rate-limit"], "<rpm>", Some("120"), "Max requests per minute per client IP"),
        vl!(&["--max-concurrent"], "<N>", Some("16"), "Max concurrent tool executions"), vl!(&["--store"], "<path>", None, "Custom authorized clients store path"),
        sw!(&["--no-repl"], "Disable interactive stdin REPL in HTTP mode"),
    ],
    examples: &["lsh mcp --root C:\\work\\repo", "lsh mcp --http 127.0.0.1:8787 --oauth", "lsh mcp clients list"], unknown: UnknownFlagMode::Ignore,
    notes: "Pass `cwd` (absolute or relative to --root) on tool calls when working in a subdirectory of --root.",
    surface: SurfaceMode::Shell);

cmd!(CMD_AGENT_GUIDE, "agent-guide", "Meta", "Print the embedded evergreen AGENT_USAGE.md guide", "lsh agent-guide", flags: &[], examples: &["lsh agent-guide"], unknown: UnknownFlagMode::Ignore, surface: SurfaceMode::Shell);
cmd!(CMD_STATUS, "status", "Meta", "Show lsh health status and host environment info", "lsh status", flags: &[], examples: &["lsh status", "lsh --json health"], aliases: &["health"], unknown: UnknownFlagMode::Ignore);
cmd!(CMD_VERSION, "version", "Meta", "Print lsh version and edition (http / stdio)", "lsh version | lsh --version", flags: &[], examples: &["lsh --version", "lsh --json version"], aliases: &["-v", "--version"], unknown: UnknownFlagMode::Ignore, surface: SurfaceMode::Shell);
cmd!(CMD_HELP, "help", "Meta", "Show global help or detailed help for a specific command", "lsh help [command]\n  lsh <command> --help", flags: &[], examples: &["lsh --help", "lsh help init", "lsh grep --help"], aliases: &["-h", "--help"], unknown: UnknownFlagMode::Positional, surface: SurfaceMode::Shell);

pub const COMMANDS: &[&CommandSpec] = &[
    &CMD_CTX, &CMD_MAP, &CMD_TREE, &CMD_LS, &CMD_FIND, &CMD_GREP, &CMD_CAT, &CMD_HEAD, &CMD_TAIL,
    &CMD_STAT, &CMD_WHICH, &CMD_SYSINFO, &CMD_WRITE, &CMD_EDIT, &CMD_RM, &CMD_CP, &CMD_MV, &CMD_MKDIR,
    &CMD_PATCH, &CMD_BATCH, &CMD_RUN, &CMD_HISTORY, &CMD_STATS, &CMD_FEEDBACK, &CMD_CD, &CMD_JOBS,
    &CMD_INIT, &CMD_FILTER, &CMD_MCP, &CMD_AGENT_GUIDE, &CMD_STATUS, &CMD_VERSION, &CMD_HELP,
];

pub fn find_command(name: &str) -> Option<&'static CommandSpec> {
    COMMANDS.iter().copied().find(|s| {
        s.surface.supports_shell()
            && (s.name.eq_ignore_ascii_case(name) || s.aliases.iter().any(|a| a.eq_ignore_ascii_case(name)))
    })
}

pub fn is_help_flag(args: &[String]) -> bool {
    for a in args { if a == "--" { return false; } if a == "-h" || a == "--help" { return true; } }
    false
}

fn format_flag_table(flags: &[FlagDef]) -> String {
    let shell_flags: Vec<&FlagDef> = flags.iter().filter(|f| f.surface.supports_shell()).collect();
    let labels: Vec<String> = shell_flags.iter().map(|f| f.format_label()).collect();
    let w = labels.iter().map(|l| l.len()).max().unwrap_or(0).clamp(12, 34);
    let mut out = String::new();
    for (flag, label) in shell_flags.iter().zip(&labels) {
        match flag.default {
            Some(def) => out.push_str(&format!("  {:<w$}  {} (default: {})\n", label, flag.help, def, w = w)),
            None => out.push_str(&format!("  {:<w$}  {}\n", label, flag.help, w = w)),
        }
    }
    out
}

pub fn format_global_help() -> String {
    let mut out = format!(
        "lsh {} — Cross-Language Agent-Native Local Shell\n\nUsage:\n  lsh [global-options] <command> [args...]\n  lsh [global-options] <any-shell-command...>\n  lsh help <command> | lsh <command> --help\n\nGlobal Options:\n{}",
        CLI_VERSION, format_flag_table(GLOBAL_FLAGS)
    );
    out.push_str("\nBuilt-in Commands (run `lsh <command> --help` for options & examples):\n");
    for cat in ["Read", "Edit", "Exec", "Meta"] {
        out.push_str(&format!("\n  [{}]\n", cat));
        for s in COMMANDS.iter().copied().filter(|s| s.surface.supports_shell() && s.category == cat) {
            let lbl = if s.aliases.is_empty() { s.name.to_string() } else { format!("{} ({})", s.name, s.aliases.join(", ")) };
            out.push_str(&format!("    {:<20} {}\n", lbl, s.summary));
        }
    }
    out.push_str("\nFilters (priority-ordered chain, native embedded + QuickJS custom):\n  .lsh/filters/*.js > ~/.lsh/filters/*.js > embedded (fallbacks: builtin.js, default.js)\n  Use `lsh filter --help` to test or install custom filters.\n");
    out
}

pub fn format_command_help(spec: &CommandSpec) -> String {
    let mut out = format!("lsh {} — {}\n", spec.name, spec.summary);
    if !spec.aliases.is_empty() { out.push_str(&format!("Aliases: {}\n", spec.aliases.join(", "))); }
    out.push_str(&format!("\nUsage:\n  {}\n", spec.usage));
    if spec.flags.iter().any(|f| f.surface.supports_shell()) {
        out.push_str(&format!("\nOptions:\n{}", format_flag_table(spec.flags)));
    }
    if !spec.notes.is_empty() { out.push_str(&format!("\nNotes:\n{}\n", spec.notes)); }
    if !spec.examples.is_empty() {
        out.push_str("\nExamples:\n");
        for ex in spec.examples { out.push_str(&format!("  {}\n", ex)); }
    }
    out
}

/// Derive a single MCP JSON Schema property directly from a `FlagDef` in `args.rs`
/// so CLI help and MCP `tools/list` share one single source of truth.
pub fn mcp_prop_from_flag(flags: &[FlagDef], flag_name: &str, scope: Option<&str>) -> serde_json::Value {
    let flag = flags
        .iter()
        .find(|f| f.matches(flag_name))
        .unwrap_or_else(|| panic!("unknown CLI flag '{}' referenced by MCP schema", flag_name));
    assert!(
        flag.surface.supports_mcp(),
        "Shell-only flag '{}' cannot be exposed in MCP schema",
        flag_name
    );
    let mut obj = serde_json::Map::new();
    let ty = match flag.value {
        None => "boolean",
        Some("<ARRAY>") => "array",
        Some(v) if matches!(v, "<N>" | "<sec>" | "<secs>" | "<rpm>") => "integer",
        Some(_) => "string",
    };
    obj.insert("type".into(), serde_json::Value::String(ty.into()));
    if let Some(v) = flag.value {
        if v.starts_with('<') && v.ends_with('>') && v.contains('|') && !v.contains(' ') {
            let variants: Vec<serde_json::Value> = v[1..v.len() - 1]
                .split('|')
                .map(|s| serde_json::Value::String(s.into()))
                .collect();
            if !variants.is_empty() {
                obj.insert("enum".into(), serde_json::Value::Array(variants));
            }
        }
    }
    let mut desc = flag.help.to_string();
    if let Some(def) = flag.default {
        if !desc.contains("default") {
            desc.push_str(&format!(" (default {})", def));
        }
    }
    if let Some(sc) = scope {
        if !desc.contains(sc) {
            desc.push_str(&format!(" [{}]", sc));
        }
    }
    obj.insert("description".into(), serde_json::Value::String(desc));
    serde_json::Value::Object(obj)
}

/// Derive an array MCP JSON Schema property from a `FlagDef` and attach its `items` schema.
pub fn mcp_array_prop_from_flag(flags: &[FlagDef], flag_name: &str, scope: Option<&str>, items: serde_json::Value) -> serde_json::Value {
    let mut prop = mcp_prop_from_flag(flags, flag_name, scope);
    if let Some(obj) = prop.as_object_mut() {
        obj.insert("items".into(), items);
    }
    prop
}
