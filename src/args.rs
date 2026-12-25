use crate::error::{parse_num_flag, ApiError};
use crate::types::CLI_VERSION;
use std::collections::HashMap;
use std::str::FromStr;

/// How a command handles unrecognized `-flag` tokens during argument parsing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnknownFlagMode {
    /// Treat unrecognized tokens as positional arguments (e.g. grep pattern, file paths).
    Positional,
    /// Silently ignore unrecognized `-flag` tokens (e.g. Unix muscle memory like `rm -rf`, `mkdir -p`).
    Ignore,
}

/// Declarative flag schema: serves as the single source of truth for BOTH
/// runtime argument parsing (`CommandSpec::parse`) AND auto-generated `--help`.
#[derive(Debug, Clone, Copy)]
pub struct FlagDef {
    /// Primary flag spellings displayed in `--help` (first entry is the canonical key).
    pub names: &'static [&'static str],
    /// Additional accepted spellings not repeated in `--help` (e.g. legacy aliases).
    pub hidden_aliases: &'static [&'static str],
    /// `None` => boolean switch; `Some("<N>")` => expects a value argument.
    pub value: Option<&'static str>,
    /// Optional default value displayed automatically in `--help`.
    pub default: Option<&'static str>,
    /// Help text registered directly on the parameter definition.
    pub help: &'static str,
}

impl FlagDef {
    pub const fn switch(names: &'static [&'static str], help: &'static str) -> Self {
        Self {
            names,
            hidden_aliases: &[],
            value: None,
            default: None,
            help,
        }
    }

    pub const fn switch_with_aliases(
        names: &'static [&'static str],
        hidden_aliases: &'static [&'static str],
        help: &'static str,
    ) -> Self {
        Self {
            names,
            hidden_aliases,
            value: None,
            default: None,
            help,
        }
    }

    pub const fn val(
        names: &'static [&'static str],
        value: &'static str,
        default: Option<&'static str>,
        help: &'static str,
    ) -> Self {
        Self {
            names,
            hidden_aliases: &[],
            value: Some(value),
            default,
            help,
        }
    }

    pub const fn val_with_aliases(
        names: &'static [&'static str],
        hidden_aliases: &'static [&'static str],
        value: &'static str,
        default: Option<&'static str>,
        help: &'static str,
    ) -> Self {
        Self {
            names,
            hidden_aliases,
            value: Some(value),
            default,
            help,
        }
    }

    pub fn canonical(&self) -> &'static str {
        self.names[0]
    }

    pub fn matches(&self, token: &str) -> bool {
        self.names.contains(&token) || self.hidden_aliases.contains(&token)
    }

    /// Match attached short numeric form like `-n20` or `-p1` against a 2-char short flag (`-n`, `-p`).
    pub fn match_attached_short<'a>(&self, token: &'a str) -> Option<&'a str> {
        self.value?;
        for &name in self.names.iter().chain(self.hidden_aliases.iter()) {
            if name.len() == 2 && name.starts_with('-') && !name.starts_with("--") {
                if let Some(rest) = token.strip_prefix(name) {
                    if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
                        return Some(rest);
                    }
                }
            }
        }
        None
    }

    pub fn format_label(&self) -> String {
        let joined = self.names.join(", ");
        match self.value {
            Some(v) => format!("{} {}", joined, v),
            None => joined,
        }
    }
}

/// Result of parsing `args` against a `CommandSpec`'s `FlagDef` list.
#[derive(Debug, Default)]
pub struct ParsedArgs {
    values: HashMap<&'static str, String>,
    order: Vec<&'static str>,
    positionals: Vec<String>,
}

impl ParsedArgs {
    pub fn has(&self, canonical: &str) -> bool {
        self.values.contains_key(canonical)
    }

    pub fn str_opt(&self, canonical: &str) -> Option<&str> {
        self.values.get(canonical).map(|s| s.as_str())
    }

    pub fn str_or<'a>(&'a self, canonical: &str, default: &'a str) -> &'a str {
        self.values.get(canonical).map(|s| s.as_str()).unwrap_or(default)
    }

    pub fn num_opt<T: FromStr>(&self, canonical: &str) -> Result<Option<T>, ApiError> {
        match self.values.get(canonical) {
            Some(raw) => Ok(Some(parse_num_flag(canonical, raw)?)),
            None => Ok(None),
        }
    }

    pub fn num_or<T: FromStr>(&self, canonical: &str, default: T) -> Result<T, ApiError> {
        match self.values.get(canonical) {
            Some(raw) => parse_num_flag(canonical, raw),
            None => Ok(default),
        }
    }

    /// Resolve two opposing boolean switches (e.g. `-n` vs `--plain`) using last-one-wins order.
    pub fn last_toggle(&self, on_key: &str, off_key: &str, default: bool) -> bool {
        let mut state = default;
        for &k in &self.order {
            if k == on_key {
                state = true;
            } else if k == off_key {
                state = false;
            }
        }
        state
    }

    pub fn pos(&self) -> &[String] {
        &self.positionals
    }
}

#[derive(Debug, Clone, Copy)]
pub struct CommandSpec {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    pub category: &'static str,
    pub summary: &'static str,
    pub usage: &'static str,
    pub flags: &'static [FlagDef],
    pub unknown_flags: UnknownFlagMode,
    pub examples: &'static [&'static str],
    pub notes: &'static str,
}

impl CommandSpec {
    /// Parse raw CLI arguments using this command's registered `FlagDef` schema.
    pub fn parse(&self, args: &[String]) -> Result<ParsedArgs, ApiError> {
        let mut parsed = ParsedArgs::default();
        let mut i = 0usize;
        while i < args.len() {
            let tok = args[i].as_str();
            if tok == "--" {
                parsed.positionals.extend(args[i + 1..].iter().cloned());
                break;
            }

            // Support `--flag=value` inline form for registered value flags.
            let (flag_part, inline_val) = if tok.starts_with("--") {
                match tok.split_once('=') {
                    Some((k, v)) => (k, Some(v)),
                    None => (tok, None),
                }
            } else {
                (tok, None)
            };

            if let Some(def) = self.flags.iter().find(|f| f.matches(flag_part)) {
                let key = def.canonical();
                if def.value.is_some() {
                    let val = if let Some(v) = inline_val {
                        i += 1;
                        v.to_string()
                    } else if i + 1 < args.len() {
                        let v = args[i + 1].clone();
                        i += 2;
                        v
                    } else {
                        return Err(ApiError::usage(format!(
                            "flag '{}' requires a value",
                            flag_part
                        )));
                    };
                    parsed.values.insert(key, val);
                    parsed.order.push(key);
                } else {
                    parsed.values.insert(key, "true".to_string());
                    parsed.order.push(key);
                    i += 1;
                }
                continue;
            }

            // Support attached short numeric form like `-n20` or `-p1`.
            if let Some((def, val)) = self
                .flags
                .iter()
                .find_map(|f| f.match_attached_short(tok).map(|v| (f, v)))
            {
                let key = def.canonical();
                parsed.values.insert(key, val.to_string());
                parsed.order.push(key);
                i += 1;
                continue;
            }

            if tok.starts_with('-') && tok != "-" && self.unknown_flags == UnknownFlagMode::Ignore {
                i += 1;
                continue;
            }

            parsed.positionals.push(tok.to_string());
            i += 1;
        }
        Ok(parsed)
    }
}

// ============================================================================
// Global Flag Definitions (single source of truth for global help)
// ============================================================================

pub const GLOBAL_FLAGS: &[FlagDef] = &[
    FlagDef::val(&["--cwd"], "<dir>", None, "Working directory"),
    FlagDef::switch(&["--full"], "Bypass JS filters and 16K cap (raw output)"),
    FlagDef::val(&["--max-chars"], "<N>", Some("16384"), "Override inline output budget"),
    FlagDef::switch(&["--readonly"], "Disable mutating filesystem & shell commands"),
    FlagDef::switch(&["--json"], "Structured JSON output"),
    FlagDef::val(&["--shell"], "<name>", Some("auto"), "Shell (auto|pwsh|powershell|cmd|bash|sh)"),
    FlagDef::val(&["--env"], "<KEY=VAL>", None, "Extra environment variable"),
    FlagDef::val_with_aliases(&["--timeout"], &["--job-timeout"], "<sec>", None, "Command timeout in seconds"),
    FlagDef::val(&["--history-dir"], "<dir>", None, "Override offline history directory"),
    FlagDef::val(&["--tail"], "<N>", None, "First-call tail N lines view"),
    FlagDef::val(&["--head"], "<N>", None, "First-call head N lines view"),
    FlagDef::val(&["--grep"], "<PAT>", None, "First-call grep view"),
    FlagDef::val(&["--fuzzy"], "<Q>", None, "First-call fuzzy view"),
    FlagDef::val(&["--view"], "<SPEC>", None, "View spec (tail:N|head:N|grep:PAT|fuzzy:Q)"),
    FlagDef::val(&["-C"], "<N>", Some("1"), "Context lines for --grep / --fuzzy view"),
    FlagDef::switch(&["-i"], "Case-insensitive --grep view"),
    FlagDef::switch(&["-F"], "Fixed-string --grep view"),
    FlagDef::switch(&["-E"], "Regex --grep view"),
    FlagDef::val(&["--view-limit"], "<N>", None, "Max matches for --grep / --fuzzy view"),
];

// ============================================================================
// Built-in Command Registry (Schema = Parser + Auto-Generated Help)
// ============================================================================

pub const CMD_CTX: CommandSpec = CommandSpec {
    name: "ctx",
    aliases: &[],
    category: "Read",
    summary: "Workspace snapshot (project type, key files, tree, optional symbol map)",
    usage: "lsh ctx [options] [path]",
    flags: &[
        FlagDef::val(&["-d", "--depth"], "<N>", Some("2"), "Directory tree depth"),
        FlagDef::val(&["-n", "--max-entries"], "<N>", Some("120"), "Max tree entries"),
        FlagDef::switch(&["--no-map"], "Omit code symbol skeleton map"),
    ],
    unknown_flags: UnknownFlagMode::Positional,
    examples: &["lsh ctx", "lsh ctx -d 3 src", "lsh ctx --no-map ."],
    notes: "",
};

pub const CMD_MAP: CommandSpec = CommandSpec {
    name: "map",
    aliases: &[],
    category: "Read",
    summary: "Multi-language code symbol skeleton with line ranges",
    usage: "lsh map [options] [path]",
    flags: &[
        FlagDef::val(&["--max-files"], "<N>", Some("80"), "Max source files to scan"),
        FlagDef::val(&["--max-symbols"], "<N>", Some("40"), "Max symbols per file"),
    ],
    unknown_flags: UnknownFlagMode::Positional,
    examples: &["lsh map", "lsh map src --max-files 40"],
    notes: "",
};

pub const CMD_TREE: CommandSpec = CommandSpec {
    name: "tree",
    aliases: &[],
    category: "Read",
    summary: "Compact indented directory tree with file sizes",
    usage: "lsh tree [options] [path]",
    flags: &[
        FlagDef::val(&["-d", "--depth", "-L"], "<N>", Some("3"), "Max traversal depth"),
        FlagDef::val(&["-n", "--limit"], "<N>", Some("200"), "Max entries to display"),
        FlagDef::switch(&["-a", "--all"], "Include hidden files and directories"),
        FlagDef::switch(&["-D", "--dirs-only"], "Show directories only"),
    ],
    unknown_flags: UnknownFlagMode::Positional,
    examples: &["lsh tree -d 2", "lsh tree --dirs-only src"],
    notes: "",
};

pub const CMD_LS: CommandSpec = CommandSpec {
    name: "ls",
    aliases: &[],
    category: "Read",
    summary: "List directory entries with type, size, and mtime",
    usage: "lsh ls [options] [path]",
    flags: &[
        FlagDef::val(&["-d", "--depth"], "<N>", Some("1"), "Listing depth"),
        FlagDef::val(&["-n", "--limit"], "<N>", Some("500"), "Max entries"),
        FlagDef::switch_with_aliases(&["-a", "--all"], &["-la", "-al"], "Include hidden entries"),
        FlagDef::switch(&["-l"], "Long listing compatibility switch"),
    ],
    unknown_flags: UnknownFlagMode::Positional,
    examples: &["lsh ls", "lsh ls -d 2 src"],
    notes: "",
};

pub const CMD_FIND: CommandSpec = CommandSpec {
    name: "find",
    aliases: &[],
    category: "Read",
    summary: "Find files/dirs by glob, substring, or fuzzy query",
    usage: "lsh find [options] [pattern] [path]",
    flags: &[
        FlagDef::val_with_aliases(&["--name"], &["-name"], "<PAT>", None, "Glob or case-insensitive substring pattern"),
        FlagDef::val(&["-q", "--fuzzy"], "<QUERY>", None, "Fuzzy filename query"),
        FlagDef::val_with_aliases(&["-t", "--type"], &["-type"], "<f|d>", None, "Filter by type: file (f) or dir (d)"),
        FlagDef::val_with_aliases(&["-d", "--depth"], &["-maxdepth"], "<N>", Some("0"), "Max depth (0 = unlimited)"),
        FlagDef::val(&["-n", "--limit"], "<N>", Some("200"), "Max matches"),
    ],
    unknown_flags: UnknownFlagMode::Positional,
    examples: &["lsh find \"*.rs\" src", "lsh find handler src", "lsh find -t d -d 2 ."],
    notes: "",
};

pub const CMD_GREP: CommandSpec = CommandSpec {
    name: "grep",
    aliases: &[],
    category: "Read",
    summary: "Search file contents with default 1-line context & merged hunks",
    usage: "lsh grep [options] <pattern> [path]",
    flags: &[
        FlagDef::switch(&["-i", "--ignore-case"], "Case-insensitive search"),
        FlagDef::switch(&["-F", "--fixed-strings"], "Literal substring search (disable regex)"),
        FlagDef::switch(&["-l", "--files-with-matches"], "Print matching file paths only"),
        FlagDef::switch(&["-c", "--count"], "Print match count per matching file"),
        FlagDef::switch(&["-n", "--line-number"], "Include line numbers (always enabled)"),
        FlagDef::val(&["-g", "--glob"], "<PAT>", None, "Filter files by glob (e.g. \"*.rs\")"),
        FlagDef::val(&["-C", "--context"], "<N>", Some("1"), "Context lines before & after match"),
        FlagDef::val(&["-A", "--after-context"], "<N>", Some("0"), "Context lines after match"),
        FlagDef::val(&["-B", "--before-context"], "<N>", Some("0"), "Context lines before match"),
        FlagDef::val(&["-m", "--limit"], "<N>", Some("200"), "Max matching lines"),
    ],
    unknown_flags: UnknownFlagMode::Positional,
    examples: &[
        "lsh grep \"fn main\" src",
        "lsh grep -i -C 0 TODO .",
        "lsh grep -g \"*.rs\" -A 3 \"pub struct\" src",
    ],
    notes: "Specifying -A or -B without -C sets symmetric context to 0. Use `--` before patterns starting with `-`.",
};

pub const CMD_CAT: CommandSpec = CommandSpec {
    name: "cat",
    aliases: &[],
    category: "Read",
    summary: "Read file(s) or line slices with git-chunk headers",
    usage: "lsh cat [options] <file[:start-end]> [...]",
    flags: &[
        FlagDef::val(&["-s", "--start"], "<N>", None, "1-based start line"),
        FlagDef::val(&["-e", "--end"], "<N>", None, "1-based inclusive end line"),
        FlagDef::switch_with_aliases(&["-n", "--line-numbers"], &["--line-number"], "Prefix each line with line numbers"),
        FlagDef::switch_with_aliases(&["--plain"], &["--no-line-numbers"], "Omit per-line numbers (default)"),
    ],
    unknown_flags: UnknownFlagMode::Positional,
    examples: &[
        "lsh cat src/main.rs:1-80",
        "lsh cat -n src/cli.rs:100-140",
        "lsh cat Cargo.toml src/lib.rs",
    ],
    notes: "Supports multiple files and inline `:start-end` slices in a single call.",
};

pub const CMD_HEAD: CommandSpec = CommandSpec {
    name: "head",
    aliases: &[],
    category: "Read",
    summary: "Show the first N lines of file(s)",
    usage: "lsh head [options] <file> [...]",
    flags: &[
        FlagDef::val(&["-n", "--lines"], "<N>", Some("20"), "Number of lines to show (also accepts -nN or -N)"),
        FlagDef::switch_with_aliases(&["--line-numbers"], &["--line-number"], "Prefix each line with 1-based line numbers"),
    ],
    unknown_flags: UnknownFlagMode::Positional,
    examples: &["lsh head -n 40 Cargo.toml", "lsh head -40 a.rs b.rs"],
    notes: "",
};

pub const CMD_TAIL: CommandSpec = CommandSpec {
    name: "tail",
    aliases: &[],
    category: "Read",
    summary: "Show the last N lines of file(s)",
    usage: "lsh tail [options] <file> [...]",
    flags: &[
        FlagDef::val(&["-n", "--lines"], "<N>", Some("20"), "Number of lines to show (also accepts -nN or -N)"),
        FlagDef::switch_with_aliases(&["--line-numbers"], &["--line-number"], "Prefix each line with 1-based line numbers"),
    ],
    unknown_flags: UnknownFlagMode::Positional,
    examples: &["lsh tail -n 50 app.log", "lsh tail -40 a.rs b.rs"],
    notes: "",
};

pub const CMD_STAT: CommandSpec = CommandSpec {
    name: "stat",
    aliases: &[],
    category: "Read",
    summary: "Show file/directory metadata (type, size, mtime, sha256)",
    usage: "lsh stat <path>",
    flags: &[],
    unknown_flags: UnknownFlagMode::Positional,
    examples: &["lsh stat Cargo.toml"],
    notes: "",
};

pub const CMD_WHICH: CommandSpec = CommandSpec {
    name: "which",
    aliases: &[],
    category: "Read",
    summary: "Locate executable(s) on PATH",
    usage: "lsh which <cmd> [cmd...]",
    flags: &[],
    unknown_flags: UnknownFlagMode::Positional,
    examples: &["lsh which git cargo pwsh"],
    notes: "",
};

pub const CMD_SYSINFO: CommandSpec = CommandSpec {
    name: "sysinfo",
    aliases: &[],
    category: "Read",
    summary: "Show host OS, arch, shell, cwd, and lsh version",
    usage: "lsh sysinfo",
    flags: &[],
    unknown_flags: UnknownFlagMode::Ignore,
    examples: &["lsh sysinfo", "lsh --json sysinfo"],
    notes: "",
};

pub const CMD_WRITE: CommandSpec = CommandSpec {
    name: "write",
    aliases: &[],
    category: "Edit",
    summary: "Atomically create or overwrite a file (from --content or stdin)",
    usage: "lsh write [options] <path>",
    flags: &[
        FlagDef::val(&["--content"], "<TEXT>", None, "Inline file content (reads stdin if omitted)"),
        FlagDef::val(&["--eol"], "<keep|crlf|lf>", Some("keep"), "Line ending mode (keep preserves existing file EOL)"),
        FlagDef::val(&["--sha256"], "<HASH>", None, "Optimistic lock: fail if existing sha256 differs"),
        FlagDef::switch(&["--allow-empty"], "Allow writing 0 bytes when reading from empty stdin"),
        FlagDef::switch(&["--backup"], "Save a `.bak` copy before overwriting"),
    ],
    unknown_flags: UnknownFlagMode::Positional,
    examples: &[
        "lsh write --content \"hello\\n\" notes.txt",
        "echo \"hi\" | lsh write notes.txt",
    ],
    notes: "When reading from stdin without --allow-empty, empty or non-UTF-8 stdin fails with a non-zero exit code instead of silently writing 0 bytes.",
};

pub const CMD_EDIT: CommandSpec = CommandSpec {
    name: "edit",
    aliases: &[],
    category: "Edit",
    summary: "Edit a UTF-8 file by string replace or line range (preserves CRLF/LF)",
    usage: "lsh edit [options] <path>",
    flags: &[
        FlagDef::val(&["--mode"], "<replace|lines>", Some("replace"), "Edit mode"),
        FlagDef::val(&["--old"], "<TEXT>", None, "Text to find (replace mode)"),
        FlagDef::val(&["--new"], "<TEXT>", None, "Replacement text (replace mode)"),
        FlagDef::switch(&["--all", "--replace-all"], "Replace all occurrences (replace mode)"),
        FlagDef::val(&["--start"], "<N>", None, "1-based start line (lines mode)"),
        FlagDef::val(&["--end"], "<N>", None, "1-based inclusive end line (lines mode)"),
        FlagDef::val(&["--content"], "<TEXT>", None, "Replacement lines (lines mode)"),
        FlagDef::val(&["--sha256"], "<HASH>", None, "Optimistic lock against current file sha256"),
        FlagDef::switch(&["--dry-run"], "Preview diff without modifying the file"),
        FlagDef::switch(&["--stat"], "Print compact change summary instead of full hunks"),
        FlagDef::switch(&["--quiet", "-q"], "Suppress diff output on success"),
        FlagDef::switch(&["--backup"], "Save a `.bak` copy before writing"),
    ],
    unknown_flags: UnknownFlagMode::Positional,
    examples: &[
        "lsh edit --old \"foo\" --new \"bar\" src/main.rs",
        "lsh edit --mode lines --start 10 --end 12 --content \"let x = 1;\" src/main.rs",
    ],
    notes: "Refuses to edit non-UTF-8 / binary files to avoid data corruption.",
};

pub const CMD_RM: CommandSpec = CommandSpec {
    name: "rm",
    aliases: &[],
    category: "Edit",
    summary: "Delete file(s) or directories (unlinks symlinks safely; blocks roots)",
    usage: "lsh rm <path> [path...]",
    flags: &[],
    unknown_flags: UnknownFlagMode::Ignore,
    examples: &["lsh rm temp.txt build_tmp/"],
    notes: "Refuses to delete filesystem root, sandbox root, or current working directory.",
};

pub const CMD_CP: CommandSpec = CommandSpec {
    name: "cp",
    aliases: &[],
    category: "Edit",
    summary: "Copy a file or directory recursively",
    usage: "lsh cp <src> <dst>",
    flags: &[],
    unknown_flags: UnknownFlagMode::Ignore,
    examples: &["lsh cp config.example.toml config.toml"],
    notes: "Blocks copying a directory into itself and skips directory symlinks.",
};

pub const CMD_MV: CommandSpec = CommandSpec {
    name: "mv",
    aliases: &[],
    category: "Edit",
    summary: "Move or rename a file or directory",
    usage: "lsh mv <src> <dst>",
    flags: &[],
    unknown_flags: UnknownFlagMode::Ignore,
    examples: &["lsh mv old_name.rs new_name.rs"],
    notes: "",
};

pub const CMD_MKDIR: CommandSpec = CommandSpec {
    name: "mkdir",
    aliases: &[],
    category: "Edit",
    summary: "Create one or more directories (including parents)",
    usage: "lsh mkdir <path> [path...]",
    flags: &[],
    unknown_flags: UnknownFlagMode::Ignore,
    examples: &["lsh mkdir src/utils tests/fixtures"],
    notes: "",
};

pub const CMD_PATCH: CommandSpec = CommandSpec {
    name: "patch",
    aliases: &[],
    category: "Edit",
    summary: "Atomically validate (`git apply --check`) and apply a unified diff",
    usage: "lsh patch [options] [patch-file]",
    flags: &[
        FlagDef::val(&["-f", "--file"], "<PATH>", None, "Read unified diff from file (else stdin)"),
        FlagDef::switch(&["--dry-run", "--check"], "Validate patch without modifying files"),
        FlagDef::switch(&["-R", "--reverse"], "Apply patch in reverse"),
        FlagDef::switch(&["-3", "--3way"], "Fall back to 3-way merge"),
        FlagDef::val(&["-p"], "<N>", Some("1"), "Strip N leading path components (also accepts -pN)"),
    ],
    unknown_flags: UnknownFlagMode::Ignore,
    examples: &["lsh patch --dry-run fix.diff", "git diff | lsh patch -R"],
    notes: "",
};

pub const CMD_BATCH: CommandSpec = CommandSpec {
    name: "batch",
    aliases: &[],
    category: "Exec",
    summary: "Run multiple @directive steps (or JSON array) in one call",
    usage: "lsh batch [options] [\"@step1\" \"@step2\" ...]  (or pipe via stdin)",
    flags: &[
        FlagDef::switch(&["--full"], "Bypass per-step JS filters and 16K cap"),
        FlagDef::val(&["--max-chars"], "<N>", None, "Override per-step inline character budget"),
        FlagDef::switch(&["--json"], "Emit structured JSON step results"),
    ],
    unknown_flags: UnknownFlagMode::Positional,
    examples: &[
        "lsh batch \"@ctx\" \"@grep TODO src\" \"@cat Cargo.toml:1-30\"",
        "printf \"@tree -d 2\\n@test\\n\" | lsh batch",
    ],
    notes: "Supported @ops: @ctx, @map, @tree, @ls, @find, @grep, @cat, @stat, @which, @sysinfo, @history, @build, @test, @run.\nRead-only steps continue on error; mutating/exec steps stop on first failure.",
};

pub const CMD_CHECK: CommandSpec = CommandSpec {
    name: "check",
    aliases: &[],
    category: "Exec",
    summary: "Run one or more shell test cases in parallel and summarize pass/fail",
    usage: "lsh check [\"label::command\" | \"command\"] ...",
    flags: &[],
    unknown_flags: UnknownFlagMode::Positional,
    examples: &["lsh check \"fmt::cargo fmt --check\" \"test::cargo test\""],
    notes: "",
};

pub const CMD_BUILD: CommandSpec = CommandSpec {
    name: "build",
    aliases: &[],
    category: "Exec",
    summary: "Auto-detect project type and run its build command with denoising",
    usage: "lsh build [extra-args...]",
    flags: &[],
    unknown_flags: UnknownFlagMode::Positional,
    examples: &["lsh build", "lsh build --release"],
    notes: "",
};

pub const CMD_TEST: CommandSpec = CommandSpec {
    name: "test",
    aliases: &[],
    category: "Exec",
    summary: "Auto-detect project type and run its test command with denoising",
    usage: "lsh test [extra-args...]",
    flags: &[],
    unknown_flags: UnknownFlagMode::Positional,
    examples: &["lsh test", "lsh test core_tests"],
    notes: "",
};

pub const CMD_RUN: CommandSpec = CommandSpec {
    name: "run",
    aliases: &["exec"],
    category: "Exec",
    summary: "Run any shell command with 3-layer denoising, JS filters & history archive",
    usage: "lsh [global-options] run <command...>\n  lsh [global-options] <any-shell-command...>",
    flags: &[],
    unknown_flags: UnknownFlagMode::Positional,
    examples: &[
        "lsh cargo test",
        "lsh --grep error cargo build",
        "lsh --full run git log -n 5",
    ],
    notes: "Global options (--full, --timeout, --shell, --grep, --tail, etc.) must appear BEFORE the command name.",
};

pub const CMD_HISTORY: CommandSpec = CommandSpec {
    name: "history",
    aliases: &[],
    category: "Meta",
    summary: "Query archived full command outputs by history_id",
    usage: "lsh history <list|tail|head|grep|cat|full> [options] [history_id]",
    flags: &[
        FlagDef::val(&["-n", "--lines", "--limit"], "<N>", None, "Line count (tail/head default 80) or list limit (20)"),
        FlagDef::val(&["-s", "--start"], "<N>", Some("1"), "1-based start line (cat)"),
        FlagDef::val(&["-e", "--end"], "<N>", None, "1-based inclusive end line (cat)"),
        FlagDef::val(&["-C", "--context"], "<N>", Some("1"), "Context lines (grep)"),
        FlagDef::val(&["-m"], "<N>", Some("100"), "Max matches (grep)"),
        FlagDef::switch(&["-i", "--ignore-case"], "Case-insensitive search (grep)"),
        FlagDef::switch(&["-F", "--fixed-strings"], "Literal search (grep)"),
        FlagDef::switch(&["-E", "--regex"], "Regex search (grep)"),
        FlagDef::switch(&["--line-numbers"], "Prefix each line with line numbers (tail/head/cat/full)"),
        FlagDef::switch(&["--full"], "Verbatim output without chunk headers (full)"),
    ],
    unknown_flags: UnknownFlagMode::Positional,
    examples: &[
        "lsh history list -n 10",
        "lsh history grep -i error <history_id>",
        "lsh history cat -s 100 -e 160 <history_id>",
    ],
    notes: "Passing a bare `<history_id>` defaults to `tail 80`.",
};

pub const CMD_STATS: CommandSpec = CommandSpec {
    name: "stats",
    aliases: &[],
    category: "Meta",
    summary: "Show bytes/calls/token savings table over recent days",
    usage: "lsh stats [options]",
    flags: &[
        FlagDef::val(&["-d", "--days"], "<N>", Some("7"), "Lookback window in days"),
        FlagDef::switch(&["--json"], "Emit JSON statistics"),
    ],
    unknown_flags: UnknownFlagMode::Ignore,
    examples: &["lsh stats", "lsh stats -d 30", "lsh stats --json"],
    notes: "",
};

pub const CMD_FEEDBACK: CommandSpec = CommandSpec {
    name: "feedback",
    aliases: &[],
    category: "Meta",
    summary: "Append an issue/suggestion note to ~/.lsh/feedback.jsonl",
    usage: "lsh feedback \"<message>\"  (or pipe via stdin)",
    flags: &[],
    unknown_flags: UnknownFlagMode::Positional,
    examples: &["lsh feedback \"cargo.js hid panic backtrace\""],
    notes: "",
};

pub const CMD_INIT: CommandSpec = CommandSpec {
    name: "init",
    aliases: &[],
    category: "Meta",
    summary: "Install or print the evergreen lsh agent rule card",
    usage: "lsh init [options] [antigravity|claude|cursor|codex|dsh|gemini|opencode|print]",
    flags: &[
        FlagDef::val(&["-t", "--target"], "<AGENT>", Some("print"), "Target agent rule file"),
        FlagDef::switch(&["--dry-run"], "Preview destination path & content without writing"),
    ],
    unknown_flags: UnknownFlagMode::Ignore,
    examples: &[
        "lsh init --target codex",
        "lsh init --target opencode",
        "lsh init --target dsh --dry-run",
        "lsh init claude",
    ],
    notes: "Targets:\n  print        Print rule card to stdout (default)\n  codex        ./AGENTS.md\n  cursor       ./.cursor/rules/lsh.mdc\n  claude       ~/.claude/CLAUDE.md\n  gemini       ~/.gemini/GEMINI.md\n  antigravity  ~/.gemini/config/rules/lsh.md\n  opencode     ~/.config/opencode/AGENTS.md\n  dsh          ~/.dsh/AGENTS.md (or $DSH_HOME/AGENTS.md)",
};

pub const CMD_FILTER: CommandSpec = CommandSpec {
    name: "filter",
    aliases: &[],
    category: "Meta",
    summary: "Test or install custom QuickJS output filter scripts",
    usage: "lsh filter test <script.js> [options]\n  lsh filter install <script.js> [--local]",
    flags: &[
        FlagDef::val(&["--cmd"], "<CMD>", None, "Simulated command string (filter test)"),
        FlagDef::val(&["--exit"], "<N>", Some("0"), "Simulated exit code (filter test)"),
        FlagDef::val(&["-i", "--input"], "<FILE>", None, "Read raw output from file instead of stdin (filter test)"),
        FlagDef::switch(&["--local"], "Install into ./.lsh/filters/ instead of ~/.lsh/filters/ (filter install)"),
    ],
    unknown_flags: UnknownFlagMode::Ignore,
    examples: &[
        "lsh filter test mytool.js --cmd \"mytool build\" -i sample.log",
        "lsh filter install mytool.js --local",
    ],
    notes: "Filter priority: .lsh/filters/*.js > ~/.lsh/filters/*.js > embedded.",
};

pub const CMD_MCP: CommandSpec = CommandSpec {
    name: "mcp",
    aliases: &[],
    category: "Meta",
    summary: "Start stdio / Streamable HTTP MCP server or manage OAuth clients",
    usage: "lsh mcp [options]\n  lsh mcp --http <addr> [options]\n  lsh mcp clients <list|revoke <id|all>> [--store <path>]",
    flags: &[
        FlagDef::val(&["--root"], "<dir>", None, "Hard workspace sandbox root (default: cwd)"),
        FlagDef::switch(&["--readonly"], "Hide & reject lsh_patch and lsh_run"),
        FlagDef::val(&["--exec-allow"], "<rules>", None, "Comma-separated allowed command prefixes/regexes"),
        FlagDef::val(&["--exec-deny"], "<rules>", None, "Comma-separated denied command prefixes/regexes"),
        FlagDef::val(&["--http"], "<addr>", None, "Bind Streamable HTTP on <addr>"),
        FlagDef::switch(&["--oauth"], "Enable OAuth 2.1 Authorization Server"),
        FlagDef::val(&["--public-url"], "<url>", None, "Public base URL (https:// required for non-loopback)"),
        FlagDef::val(&["--tls-cert"], "<file>", None, "TLS certificate PEM"),
        FlagDef::val(&["--tls-key"], "<file>", None, "TLS private key PEM"),
        FlagDef::switch(&["--trust-reverse-proxy"], "Allow HTTP behind TLS-terminating reverse proxy"),
        FlagDef::val(&["--oidc-issuer"], "<url>", None, "External OIDC issuer URL (alias: --oauth-issuer)"),
        FlagDef::val(&["--oidc-jwks-url"], "<url>", None, "External OIDC JWKS URL"),
        FlagDef::val(&["--oidc-audience"], "<aud>", None, "Expected JWT audience (alias: --oauth-audience)"),
        FlagDef::val(&["--oauth-allow-sub"], "<subs>", None, "Comma-separated allowed JWT subjects"),
        FlagDef::switch(&["--no-initial-handshake"], "Start with pairing window closed"),
        FlagDef::val(&["--handshake-ttl"], "<secs>", Some("120"), "Pairing window TTL in seconds"),
        FlagDef::val(&["--allow-origin"], "<origin>", None, "Additional allowed Origin header"),
        FlagDef::val(&["--rate-limit"], "<rpm>", Some("120"), "Max requests per minute per client IP"),
        FlagDef::val(&["--max-concurrent"], "<N>", Some("16"), "Max concurrent tool executions"),
        FlagDef::val(&["--store"], "<path>", None, "Custom authorized clients store path"),
        FlagDef::switch(&["--no-repl"], "Disable interactive stdin REPL in HTTP mode"),
    ],
    unknown_flags: UnknownFlagMode::Ignore,
    examples: &[
        "lsh mcp --root C:\\work\\repo",
        "lsh mcp --http 127.0.0.1:8787 --oauth",
        "lsh mcp clients list",
    ],
    notes: "",
};

pub const CMD_AGENT_GUIDE: CommandSpec = CommandSpec {
    name: "agent-guide",
    aliases: &[],
    category: "Meta",
    summary: "Print the embedded evergreen AGENT_USAGE.md guide",
    usage: "lsh agent-guide",
    flags: &[],
    unknown_flags: UnknownFlagMode::Ignore,
    examples: &["lsh agent-guide"],
    notes: "",
};

pub const CMD_STATUS: CommandSpec = CommandSpec {
    name: "status",
    aliases: &["health"],
    category: "Meta",
    summary: "Show lsh health status and host environment info",
    usage: "lsh status",
    flags: &[],
    unknown_flags: UnknownFlagMode::Ignore,
    examples: &["lsh status", "lsh --json health"],
    notes: "",
};

pub const CMD_VERSION: CommandSpec = CommandSpec {
    name: "version",
    aliases: &["-v", "--version"],
    category: "Meta",
    summary: "Print lsh version and edition (mcp / nomcp)",
    usage: "lsh version | lsh --version",
    flags: &[],
    unknown_flags: UnknownFlagMode::Ignore,
    examples: &["lsh --version", "lsh --json version"],
    notes: "",
};

pub const CMD_HELP: CommandSpec = CommandSpec {
    name: "help",
    aliases: &["-h", "--help"],
    category: "Meta",
    summary: "Show global help or detailed help for a specific command",
    usage: "lsh help [command]\n  lsh <command> --help",
    flags: &[],
    unknown_flags: UnknownFlagMode::Positional,
    examples: &["lsh --help", "lsh help init", "lsh grep --help"],
    notes: "",
};

pub const COMMANDS: &[&CommandSpec] = &[
    &CMD_CTX,
    &CMD_MAP,
    &CMD_TREE,
    &CMD_LS,
    &CMD_FIND,
    &CMD_GREP,
    &CMD_CAT,
    &CMD_HEAD,
    &CMD_TAIL,
    &CMD_STAT,
    &CMD_WHICH,
    &CMD_SYSINFO,
    &CMD_WRITE,
    &CMD_EDIT,
    &CMD_RM,
    &CMD_CP,
    &CMD_MV,
    &CMD_MKDIR,
    &CMD_PATCH,
    &CMD_BATCH,
    &CMD_CHECK,
    &CMD_BUILD,
    &CMD_TEST,
    &CMD_RUN,
    &CMD_HISTORY,
    &CMD_STATS,
    &CMD_FEEDBACK,
    &CMD_INIT,
    &CMD_FILTER,
    &CMD_MCP,
    &CMD_AGENT_GUIDE,
    &CMD_STATUS,
    &CMD_VERSION,
    &CMD_HELP,
];

const CATEGORIES: &[&str] = &["Read", "Edit", "Exec", "Meta"];

pub fn find_command(name: &str) -> Option<&'static CommandSpec> {
    let lower = name.to_ascii_lowercase();
    COMMANDS.iter().copied().find(|spec| {
        spec.name == lower || spec.aliases.iter().any(|&alias| alias == lower)
    })
}

/// True if `-h` or `--help` appears in `args` before any `--` sentinel.
pub fn is_help_flag(args: &[String]) -> bool {
    for a in args {
        if a == "--" {
            return false;
        }
        if a == "-h" || a == "--help" {
            return true;
        }
    }
    false
}

fn format_flag_table(flags: &[FlagDef]) -> String {
    let labels: Vec<String> = flags.iter().map(|f| f.format_label()).collect();
    let max_w = labels
        .iter()
        .map(|l| l.len())
        .max()
        .unwrap_or(0)
        .clamp(12, 34);
    let mut out = String::new();
    for (flag, label) in flags.iter().zip(labels.iter()) {
        if let Some(def) = flag.default {
            out.push_str(&format!(
                "  {:<width$}  {} (default: {})\n",
                label,
                flag.help,
                def,
                width = max_w
            ));
        } else {
            out.push_str(&format!(
                "  {:<width$}  {}\n",
                label,
                flag.help,
                width = max_w
            ));
        }
    }
    out
}

pub fn format_global_help() -> String {
    let mut out = format!(
        "lsh {} — Cross-Language Agent-Native Local Shell\n\
\n\
Usage:\n\
  lsh [global-options] <command> [args...]\n\
  lsh [global-options] <any-shell-command...>\n\
  lsh help <command> | lsh <command> --help\n\
\n\
Global Options:\n",
        CLI_VERSION
    );
    out.push_str(&format_flag_table(GLOBAL_FLAGS));
    out.push_str("\nBuilt-in Commands (run `lsh <command> --help` for options & examples):\n");

    for &cat in CATEGORIES {
        out.push_str(&format!("\n  [{}]\n", cat));
        for spec in COMMANDS.iter().copied().filter(|s| s.category == cat) {
            let label = if spec.aliases.is_empty() {
                spec.name.to_string()
            } else {
                format!("{} ({})", spec.name, spec.aliases.join(", "))
            };
            out.push_str(&format!("    {:<20} {}\n", label, spec.summary));
        }
    }

    out.push_str(
        "\nFilters (priority-ordered QuickJS chain, embedded defaults):\n\
  .lsh/filters/*.js > ~/.lsh/filters/*.js > embedded (fallbacks: builtin.js, default.js)\n\
  Use `lsh filter --help` to test or install custom filters.\n",
    );
    out
}

pub fn format_command_help(spec: &CommandSpec) -> String {
    let mut out = format!("lsh {} — {}\n", spec.name, spec.summary);
    if !spec.aliases.is_empty() {
        out.push_str(&format!("Aliases: {}\n", spec.aliases.join(", ")));
    }
    out.push_str(&format!("\nUsage:\n  {}\n", spec.usage));

    if !spec.flags.is_empty() {
        out.push_str("\nOptions:\n");
        out.push_str(&format_flag_table(spec.flags));
    }

    if !spec.notes.is_empty() {
        out.push_str(&format!("\nNotes:\n{}\n", spec.notes));
    }

    if !spec.examples.is_empty() {
        out.push_str("\nExamples:\n");
        for ex in spec.examples {
            out.push_str(&format!("  {}\n", ex));
        }
    }

    out
}
