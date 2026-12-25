use crate::args::{
    self, CMD_BATCH, CMD_CAT, CMD_CP, CMD_CTX, CMD_EDIT, CMD_FILTER, CMD_FIND, CMD_GREP, CMD_HEAD,
    CMD_INIT, CMD_LS, CMD_MAP, CMD_MKDIR, CMD_MV, CMD_PATCH, CMD_RM, CMD_STATS, CMD_TAIL, CMD_TREE,
    CMD_WRITE,
};
use crate::batch::execute_batch;
use crate::check::{run_check_cases, CheckCase};
use crate::ctx::build_workspace_ctx;
use crate::denoise::{process_output, OutputRequest};
use crate::error::{format_edit_nearby_context, parse_num_flag, ApiError};
use crate::feedback::record_feedback;
use crate::fs_ops::{
    copy_path, delete_path, edit_file_lines, edit_file_replace, find_files, grep_search, list_dir,
    merge_split_path_slices, mkdir_path, move_path, read_file_lines, stat_path, sysinfo,
    which_cmds, write_file_atomic, GrepOptions,
};
use crate::history::run_history_command;
use crate::init::run_init;
use crate::jsfilter::{cmd_filter_install, cmd_filter_test};
use crate::map::build_repo_map;
use crate::patch::{apply_patch, PatchOptions};
use crate::project::detect_project;
use crate::shell::{build_command_string, exec_shell_raw, resolve_shell, ShellExecRequest};
use crate::stats::run_stats;
use crate::types::{ExecContext, GlobalOptions, ViewOptions, CLI_NAME, CLI_VERSION};
use crate::view::{apply_view, parse_view_spec};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{self, IsTerminal, Read};
use std::path::PathBuf;

pub const AGENT_USAGE_MD: &str = include_str!("../AGENT_USAGE.md");

pub fn run_cli(args: &[String]) -> i32 {
    let (opts, rest) = match parse_global_options(args) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: {}", e);
            return e.exit_code();
        }
    };

    if rest.is_empty() {
        print_brief_usage();
        return 0;
    }

    let ctx = ExecContext::new(opts);
    let cmd = rest[0].as_str();
    let sub_args = &rest[1..];

    // Unified subcommand `--help` / `-h` dispatch via the central parameter schema (`src/args.rs`).
    // For `run`/`exec`, only intercept when `-h`/`--help` is the first argument so `lsh run git --help` passes through.
    let wants_sub_help = if matches!(cmd, "run" | "exec") {
        sub_args.first().is_some_and(|a| a == "-h" || a == "--help")
    } else if !matches!(cmd, "help" | "-h" | "--help") {
        args::is_help_flag(sub_args)
    } else {
        false
    };
    if wants_sub_help {
        if let Some(spec) = args::find_command(cmd) {
            print!("{}", args::format_command_help(spec));
            return 0;
        }
    }

    match cmd {
        "help" | "-h" | "--help" => {
            if let Some(target) = sub_args.first() {
                if let Some(spec) = args::find_command(target) {
                    print!("{}", args::format_command_help(spec));
                    0
                } else {
                    ctx.fail_error(&ApiError::usage(format!(
                        "unknown command '{}' (run `lsh --help` to list commands)",
                        target
                    )))
                }
            } else {
                print_help();
                0
            }
        }
        "version" | "-v" | "--version" => {
            let mcp_tag = if cfg!(feature = "mcp") { "mcp" } else { "nomcp" };
            if ctx.opts.json_mode {
                ctx.emit_json(&json!({
                    "name": CLI_NAME,
                    "version": CLI_VERSION,
                    "edition": mcp_tag,
                }));
            } else {
                println!("{} {} ({})", CLI_NAME, CLI_VERSION, mcp_tag);
            }
            0
        }
        "agent-guide" => {
            print!("{}", AGENT_USAGE_MD);
            0
        }
        "status" | "health" => {
            let (text, val) = sysinfo(&ctx);
            if ctx.opts.json_mode {
                ctx.emit_json(&val);
            } else {
                println!("lsh {} OK", CLI_VERSION);
                print!("{}", text);
            }
            0
        }
        "ctx" => cmd_ctx(&ctx, sub_args),
        "map" => cmd_map(&ctx, sub_args),
        "tree" => cmd_tree(&ctx, sub_args),
        "ls" => cmd_ls(&ctx, sub_args),
        "find" => cmd_find(&ctx, sub_args),
        "grep" => cmd_grep(&ctx, sub_args),
        "cat" => cmd_cat(&ctx, sub_args),
        "head" => cmd_head_tail(&ctx, sub_args, true),
        "tail" => cmd_head_tail(&ctx, sub_args, false),
        "stat" => cmd_stat(&ctx, sub_args),
        "which" => cmd_which(&ctx, sub_args),
        "sysinfo" => {
            let (text, val) = sysinfo(&ctx);
            emit_builtin_output(&ctx, "sysinfo", &text, &val)
        }
        "write" => cmd_write(&ctx, sub_args),
        "edit" => cmd_edit(&ctx, sub_args),
        "rm" => cmd_rm(&ctx, sub_args),
        "cp" => cmd_cp(&ctx, sub_args),
        "mv" => cmd_mv(&ctx, sub_args),
        "mkdir" => cmd_mkdir(&ctx, sub_args),
        "patch" => cmd_patch(&ctx, sub_args),
        "check" => cmd_check(&ctx, sub_args),
        "build" => cmd_project_action(&ctx, sub_args, false),
        "test" => cmd_project_action(&ctx, sub_args, true),
        "batch" => cmd_batch(&ctx, sub_args),
        "history" => cmd_history(&ctx, sub_args),
        "stats" => cmd_stats(&ctx, sub_args),
        "feedback" => cmd_feedback(&ctx, sub_args),
        "init" => cmd_init(&ctx, sub_args),
        "filter" => cmd_filter(&ctx, sub_args),
        "mcp" => {
            #[cfg(feature = "mcp")]
            {
                crate::mcp::run_mcp_cli(&ctx, sub_args)
            }
            #[cfg(not(feature = "mcp"))]
            {
                crate::mcp_stub::run_mcp_cli(&ctx, sub_args)
            }
        }
        "exec" | "run" => {
            if sub_args.is_empty() {
                return ctx.fail_error(&ApiError::usage("usage: lsh run <command...>"));
            }
            run_wrapped_shell(&ctx, sub_args)
        }
        _ => run_wrapped_shell(&ctx, &rest),
    }
}

pub fn parse_global_options(args: &[String]) -> Result<(GlobalOptions, Vec<String>), ApiError> {
    let mut opts = GlobalOptions::default();
    let mut explicit_view_ctx = false;
    let mut i = 0usize;

    while i < args.len() {
        let a = args[i].as_str();
        if a == "--" {
            return Ok((opts, args[i + 1..].to_vec()));
        }
        if !a.starts_with('-') || a == "-" {
            break;
        }
        // Handle --flag=value form
        let (flag, inline_val) = match a.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (a, None),
        };

        let mut next_val = |flag_name: &str| -> Result<String, ApiError> {
            if let Some(v) = inline_val {
                return Ok(v.to_string());
            }
            if i + 1 >= args.len() {
                return Err(ApiError::usage(format!("flag '{}' requires a value", flag_name)));
            }
            i += 1;
            Ok(args[i].clone())
        };

        match flag {
            "--cwd" => {
                opts.cwd = next_val("--cwd")?;
            }
            "-C" => {
                let v = next_val("-C")?;
                opts.view.context = parse_num_flag("-C", &v)?;
                explicit_view_ctx = true;
            }
            "--full" => opts.full_output = true,
            "--readonly" => opts.readonly = true,
            "--max-chars" => {
                let v = next_val("--max-chars")?;
                opts.max_chars = parse_num_flag("--max-chars", &v)?;
            }
            "--json" => opts.json_mode = true,
            "--shell" => opts.shell = next_val("--shell")?,
            "--env" => {
                let kv = next_val("--env")?;
                if let Some((k, v)) = kv.split_once('=') {
                    opts.env.insert(k.to_string(), v.to_string());
                } else {
                    return Err(ApiError::usage("--env requires KEY=VAL"));
                }
            }
            "--job-timeout" | "--timeout" => {
                let v = next_val(flag)?;
                opts.job_timeout = parse_num_flag(flag, &v)?;
            }
            "--history-dir" => opts.history_dir = next_val("--history-dir")?,
            "--sync" => opts.sync = true,
            "--tail" | "--head" => {
                let v = next_val(flag)?;
                opts.view.mode = flag.trim_start_matches('-').to_string();
                opts.view.lines = parse_num_flag(flag, &v)?;
            }
            "--grep" | "--fuzzy" => {
                opts.view.mode = flag.trim_start_matches('-').to_string();
                opts.view.pattern = next_val(flag)?;
                if !explicit_view_ctx {
                    opts.view.context = 1;
                }
            }
            "--view" => {
                let spec = next_val("--view")?;
                let prev_ctx = opts.view.context;
                opts.view = parse_view_spec(&spec)?;
                if explicit_view_ctx {
                    opts.view.context = prev_ctx;
                } else if opts.view.mode == "grep" || opts.view.mode == "fuzzy" {
                    opts.view.context = 1;
                }
            }
            "-E" => opts.view.is_regex = true,
            "-F" => opts.view.fixed = true,
            "-i" => opts.view.ignore_case = true,
            "--view-limit" => {
                let v = next_val("--view-limit")?;
                opts.view.limit = parse_num_flag("--view-limit", &v)?;
            }
            "-h" | "--help" | "-v" | "--version" => {
                return Ok((opts, args[i..].to_vec()));
            }
            _ => {
                // Stop parsing global flags; pass remaining to command/subcommand
                break;
            }
        }
        i += 1;
    }

    Ok((opts, args[i..].to_vec()))
}

fn format_builtin_cmd(name: &str, args: &[String]) -> String {
    if args.is_empty() {
        name.to_string()
    } else {
        format!("{} {}", name, args.join(" "))
    }
}

fn emit_builtin_output(ctx: &ExecContext, command: &str, text: &str, val: &Value) -> i32 {
    if ctx.opts.json_mode {
        ctx.emit_json(val);
        return 0;
    }
    let cwd_str = ctx.effective_cwd().display().to_string();
    let res = process_output(OutputRequest {
        command,
        stdout: text,
        stderr: "",
        cwd: &cwd_str,
        exit_code: 0,
        duration_ms: 0,
        builtin: true,
        opts: &ctx.opts,
        source_tag: "cli",
        record_stats: true,
    });
    print!("{}", res.text);
    if !res.text.is_empty() && !res.text.ends_with('\n') {
        println!();
    }
    0
}

fn cmd_ctx(ctx: &ExecContext, args: &[String]) -> i32 {
    let p = match CMD_CTX.parse(args) {
        Ok(v) => v,
        Err(e) => return ctx.fail_error(&e),
    };
    let depth = match p.num_or("-d", 2usize) {
        Ok(v) => v,
        Err(e) => return ctx.fail_error(&e),
    };
    let max_entries = match p.num_or("-n", 120usize) {
        Ok(v) => v,
        Err(e) => return ctx.fail_error(&e),
    };
    let path = p.pos().last().map(|s| s.as_str()).unwrap_or("");
    match build_workspace_ctx(ctx, path, depth, max_entries, !p.has("--no-map")) {
        Ok((text, val)) => emit_builtin_output(ctx, &format_builtin_cmd("ctx", args), &text, &val),
        Err(e) => ctx.fail_error(&e),
    }
}

fn cmd_map(ctx: &ExecContext, args: &[String]) -> i32 {
    let p = match CMD_MAP.parse(args) {
        Ok(v) => v,
        Err(e) => return ctx.fail_error(&e),
    };
    let max_files = match p.num_or("--max-files", 80usize) {
        Ok(v) => v,
        Err(e) => return ctx.fail_error(&e),
    };
    let max_syms = match p.num_or("--max-symbols", 40usize) {
        Ok(v) => v,
        Err(e) => return ctx.fail_error(&e),
    };
    let path = p.pos().last().map(|s| s.as_str()).unwrap_or("");
    match build_repo_map(ctx, path, max_files, max_syms) {
        Ok((text, val)) => emit_builtin_output(ctx, &format_builtin_cmd("map", args), &text, &val),
        Err(e) => ctx.fail_error(&e),
    }
}

fn cmd_tree(ctx: &ExecContext, args: &[String]) -> i32 {
    let p = match CMD_TREE.parse(args) {
        Ok(v) => v,
        Err(e) => return ctx.fail_error(&e),
    };
    let depth = match p.num_or("-d", 3usize) {
        Ok(v) => v,
        Err(e) => return ctx.fail_error(&e),
    };
    let max_entries = match p.num_or("-n", 200usize) {
        Ok(v) => v,
        Err(e) => return ctx.fail_error(&e),
    };
    let path = p.pos().last().map(|s| s.as_str()).unwrap_or("");
    match crate::fs_ops::tree_dir_opts(ctx, path, depth, max_entries, p.has("-a"), p.has("-D")) {
        Ok((text, val)) => emit_builtin_output(ctx, &format_builtin_cmd("tree", args), &text, &val),
        Err(e) => ctx.fail_error(&e),
    }
}

fn cmd_ls(ctx: &ExecContext, args: &[String]) -> i32 {
    let p = match CMD_LS.parse(args) {
        Ok(v) => v,
        Err(e) => return ctx.fail_error(&e),
    };
    let depth = match p.num_or("-d", 1usize) {
        Ok(v) => v,
        Err(e) => return ctx.fail_error(&e),
    };
    let limit = match p.num_or("-n", 500usize) {
        Ok(v) => v,
        Err(e) => return ctx.fail_error(&e),
    };
    let path = p.pos().last().map(|s| s.as_str()).unwrap_or("");
    match list_dir(ctx, path, depth, p.has("-a"), limit) {
        Ok((text, val)) => emit_builtin_output(ctx, &format_builtin_cmd("ls", args), &text, &val),
        Err(e) => ctx.fail_error(&e),
    }
}

fn cmd_find(ctx: &ExecContext, args: &[String]) -> i32 {
    let p = match CMD_FIND.parse(args) {
        Ok(v) => v,
        Err(e) => return ctx.fail_error(&e),
    };
    let depth = match p.num_or("-d", 0usize) {
        Ok(v) => v,
        Err(e) => return ctx.fail_error(&e),
    };
    let limit = match p.num_or("-n", 200usize) {
        Ok(v) => v,
        Err(e) => return ctx.fail_error(&e),
    };
    let mut path = String::new();
    let mut pattern = p.str_or("--name", "").to_string();
    let fuzzy = p.str_or("-q", "");
    let kind = match p.str_or("-t", "") {
        "f" | "file" => "file",
        "d" | "dir" | "directory" => "dir",
        other => other,
    };
    let pos = p.pos();
    if pos.len() == 1 {
        if pattern.is_empty() && fuzzy.is_empty() {
            if PathBuf::from(&pos[0]).is_dir() {
                path = pos[0].clone();
            } else {
                pattern = pos[0].clone();
            }
        } else {
            path = pos[0].clone();
        }
    } else if pos.len() >= 2 {
        if pattern.is_empty() {
            pattern = pos[0].clone();
            path = pos[1].clone();
        } else {
            path = pos[0].clone();
        }
    }
    match find_files(ctx, &path, &pattern, fuzzy, kind, depth, limit) {
        Ok((text, val)) => emit_builtin_output(ctx, &format_builtin_cmd("find", args), &text, &val),
        Err(e) => ctx.fail_error(&e),
    }
}

fn cmd_grep(ctx: &ExecContext, args: &[String]) -> i32 {
    let p = match CMD_GREP.parse(args) {
        Ok(v) => v,
        Err(e) => return ctx.fail_error(&e),
    };
    let mut gopts = GrepOptions::default();
    gopts.ignore_case = p.has("-i");
    gopts.fixed = p.has("-F");
    gopts.files_only = p.has("-l");
    gopts.count_only = p.has("-c");
    gopts.glob = p.str_or("-g", "").to_string();
    let explicit_c: Option<usize> = match p.num_opt("-C") {
        Ok(v) => v,
        Err(e) => return ctx.fail_error(&e),
    };
    gopts.after_context = match p.num_or("-A", 0usize) {
        Ok(v) => v,
        Err(e) => return ctx.fail_error(&e),
    };
    gopts.before_context = match p.num_or("-B", 0usize) {
        Ok(v) => v,
        Err(e) => return ctx.fail_error(&e),
    };
    gopts.limit = match p.num_or("-m", 200usize) {
        Ok(v) => v,
        Err(e) => return ctx.fail_error(&e),
    };
    gopts.context = GrepOptions::resolve_context(explicit_c, gopts.before_context, gopts.after_context);
    let pos = p.pos();
    if let Some(hint) = misplaced_global_option_hint(pos, "grep") {
        return ctx.fail_error(&ApiError::usage(hint));
    }
    if pos.is_empty() {
        return ctx.fail_error(&ApiError::usage("usage: lsh grep [flags] <pattern> [path]"));
    }
    gopts.pattern = pos[0].clone();
    if pos.len() >= 2 {
        gopts.path = pos[1].clone();
    }
    match grep_search(ctx, &gopts) {
        Ok((text, val)) => emit_builtin_output(ctx, &format_builtin_cmd("grep", args), &text, &val),
        Err(e) => ctx.fail_error(&e),
    }
}

fn cmd_cat(ctx: &ExecContext, args: &[String]) -> i32 {
    let p = match CMD_CAT.parse(args) {
        Ok(v) => v,
        Err(e) => return ctx.fail_error(&e),
    };
    let start: Option<usize> = match p.num_opt("-s") {
        Ok(v) => v,
        Err(e) => return ctx.fail_error(&e),
    };
    let end: Option<usize> = match p.num_opt("-e") {
        Ok(v) => v,
        Err(e) => return ctx.fail_error(&e),
    };
    let line_numbers = p.last_toggle("-n", "--plain", false);
    let raw_paths = p.pos();
    if let Some(hint) = misplaced_global_option_hint(raw_paths, "cat") {
        return ctx.fail_error(&ApiError::usage(hint));
    }
    if raw_paths.is_empty() {
        return ctx.fail_error(&ApiError::usage("usage: lsh cat <file[:start-end]> ..."));
    }
    let paths = merge_split_path_slices(raw_paths);
    let mut all_json = Vec::new();
    for path in &paths {
        match read_file_lines(ctx, path, start, end, line_numbers) {
            Ok((text, val)) => {
                if ctx.opts.json_mode {
                    all_json.push(val);
                } else {
                    if paths.len() > 1 {
                        println!("=== {} ===", path);
                    }
                    let cmd_str = format!("cat {}", path);
                    emit_builtin_output(ctx, &cmd_str, &text, &val);
                }
            }
            Err(e) => return ctx.fail_error(&e),
        }
    }
    if ctx.opts.json_mode {
        if all_json.len() == 1 {
            ctx.emit_json(&all_json[0]);
        } else {
            ctx.emit_json(&json!(all_json));
        }
    }
    0
}

fn misplaced_global_option_hint(pos: &[String], subcmd: &str) -> Option<String> {
    const GLOBAL_FLAGS: &[&str] = &[
        "--head",
        "--tail",
        "--full",
        "--cwd",
        "--json",
        "--readonly",
        "--read-only",
        "--grep",
        "--fuzzy",
        "--view",
        "--max-chars",
        "--timeout",
        "--job-timeout",
        "--shell",
        "--history-dir",
    ];
    for tok in pos {
        let key = tok.split('=').next().unwrap_or(tok.as_str());
        if GLOBAL_FLAGS.contains(&key) {
            return Some(format!(
                "global option '{}' must precede the subcommand (e.g. `lsh {} ... {} ...`)",
                tok, key, subcmd
            ));
        }
    }
    None
}

fn cmd_head_tail(ctx: &ExecContext, args: &[String], is_head: bool) -> i32 {
    let spec = if is_head { &CMD_HEAD } else { &CMD_TAIL };
    // Support Unix `-40` shorthand by normalizing leading `-<digits>` to `-n <digits>` before parsing.
    let mut norm_args: Vec<String> = Vec::with_capacity(args.len());
    let mut after_sep = false;
    for a in args {
        if a == "--" {
            after_sep = true;
            norm_args.push(a.clone());
            continue;
        }
        if !after_sep
            && a.starts_with('-')
            && a.len() >= 2
            && a[1..].chars().all(|c| c.is_ascii_digit())
        {
            norm_args.push("-n".to_string());
            norm_args.push(a[1..].to_string());
            continue;
        }
        norm_args.push(a.clone());
    }
    let p = match spec.parse(&norm_args) {
        Ok(v) => v,
        Err(e) => return ctx.fail_error(&e),
    };
    let n = match p.num_or("-n", 20usize) {
        Ok(v) => v,
        Err(e) => return ctx.fail_error(&e),
    };
    let line_numbers = p.has("--line-numbers");
    let paths = p.pos();
    if let Some(hint) = misplaced_global_option_hint(paths, spec.name) {
        return ctx.fail_error(&ApiError::usage(hint));
    }
    if paths.is_empty() {
        return ctx.fail_error(&ApiError::usage(format!(
            "usage: lsh {} [-n N | -N] [--line-numbers] <file> [...]",
            spec.name
        )));
    }
    let mut all_json = Vec::new();
    for raw_p in paths {
        let path = match ctx.resolve_path(raw_p) {
            Ok(p) => p,
            Err(e) => return ctx.fail_error(&e),
        };
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) => {
                return ctx.fail_error(&ApiError::not_found(format!(
                    "{}: cannot read '{}': {}",
                    spec.name, raw_p, e
                )))
            }
        };
        let content = String::from_utf8_lossy(&bytes);
        let vopts = ViewOptions {
            mode: spec.name.to_string(),
            lines: n,
            line_numbers,
            ..Default::default()
        };
        let (out, meta) = match apply_view(&content, &vopts) {
            Ok(v) => v,
            Err(e) => return ctx.fail_error(&e),
        };
        let val = json!({
            "path": raw_p,
            "start_line": meta["start_line"],
            "end_line": meta["end_line"],
            "total_lines": meta["total_lines"],
            "lines": meta["lines"],
            "content": out
        });
        if ctx.opts.json_mode {
            all_json.push(val);
        } else {
            if paths.len() > 1 {
                println!("=== {} ===", raw_p);
            }
            let cmd_str = format!("{} {}", spec.name, raw_p);
            emit_builtin_output(ctx, &cmd_str, &out, &val);
        }
    }
    if ctx.opts.json_mode {
        if all_json.len() == 1 {
            ctx.emit_json(&all_json[0]);
        } else {
            ctx.emit_json(&json!(all_json));
        }
    }
    0
}

fn cmd_stat(ctx: &ExecContext, args: &[String]) -> i32 {
    if args.is_empty() {
        return ctx.fail_error(&ApiError::usage("usage: lsh stat <path>"));
    }
    match stat_path(ctx, &args[0]) {
        Ok((text, val)) => emit_builtin_output(ctx, &format_builtin_cmd("stat", args), &text, &val),
        Err(e) => ctx.fail_error(&e),
    }
}

fn cmd_which(ctx: &ExecContext, args: &[String]) -> i32 {
    if args.is_empty() {
        return ctx.fail_error(&ApiError::usage("usage: lsh which <cmd> [cmd...]"));
    }
    let (text, val) = which_cmds(args);
    emit_builtin_output(ctx, &format_builtin_cmd("which", args), &text, &val)
}

fn cmd_write(ctx: &ExecContext, args: &[String]) -> i32 {
    let p = match CMD_WRITE.parse(args) {
        Ok(v) => v,
        Err(e) => return ctx.fail_error(&e),
    };
    let pos = p.pos();
    if let Some(hint) = misplaced_global_option_hint(pos, "write") {
        return ctx.fail_error(&ApiError::usage(hint));
    }
    if pos.len() != 1 {
        return ctx.fail_error(&ApiError::usage(format!(
            "write: expected 1 target path, got {} ({:?}); usage: lsh write [--content TEXT] [--eol keep|crlf|lf] [--sha256 HASH] [--allow-empty] [--backup] <path>",
            pos.len(),
            pos
        )));
    }
    let eol_mode = p.str_or("--eol", "keep").to_ascii_lowercase();
    if !matches!(eol_mode.as_str(), "keep" | "crlf" | "lf") {
        return ctx.fail_error(&ApiError::usage(format!(
            "write: invalid --eol '{}' (expected keep|crlf|lf)",
            eol_mode
        )));
    }
    let mut body = if let Some(c) = p.str_opt("--content") {
        c.to_string()
    } else {
        let mut raw = Vec::new();
        if let Err(e) = io::stdin().read_to_end(&mut raw) {
            return ctx.fail_error(&ApiError::internal(format!(
                "write: failed reading stdin: {}",
                e
            )));
        }
        if raw.is_empty() && !p.has("--allow-empty") {
            return ctx.fail_error(&ApiError::usage(
                "write: stdin is empty (refusing to write 0 bytes; pass --content TEXT or --allow-empty)",
            ));
        }
        match String::from_utf8(raw) {
            Ok(s) => s,
            Err(e) => {
                return ctx.fail_error(&ApiError::usage(format!(
                    "write: stdin is not valid UTF-8 ({}); ensure your shell pipes UTF-8 (e.g. $OutputEncoding = [Text.UTF8Encoding]::new($false) in pwsh)",
                    e
                )))
            }
        }
    };
    let effective_eol = match eol_mode.as_str() {
        "crlf" => Some("\r\n"),
        "lf" => Some("\n"),
        _ => {
            if let Ok(resolved) = ctx.resolve_path(&pos[0]) {
                if let Ok(existing) = std::fs::read(&resolved) {
                    if existing.windows(2).any(|w| w == b"\r\n") {
                        Some("\r\n")
                    } else if existing.contains(&b'\n') {
                        Some("\n")
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        }
    };
    if let Some(target_eol) = effective_eol {
        let norm = body.replace("\r\n", "\n").replace('\r', "\n");
        body = if target_eol == "\r\n" {
            norm.replace('\n', "\r\n")
        } else {
            norm
        };
    }
    match write_file_atomic(ctx, &pos[0], &body, p.str_opt("--sha256"), p.has("--backup")) {
        Ok(val) => {
            if ctx.opts.json_mode {
                ctx.emit_json(&val);
            } else {
                println!("{}", val["sha256"].as_str().unwrap_or(""));
            }
            0
        }
        Err(e) => ctx.fail_error(&e),
    }
}

fn cmd_edit(ctx: &ExecContext, args: &[String]) -> i32 {
    let p = match CMD_EDIT.parse(args) {
        Ok(v) => v,
        Err(e) => return ctx.fail_error(&e),
    };
    let start = match p.num_or("--start", 0usize) {
        Ok(v) => v,
        Err(e) => return ctx.fail_error(&e),
    };
    let end = match p.num_or("--end", 0usize) {
        Ok(v) => v,
        Err(e) => return ctx.fail_error(&e),
    };
    let pos = p.pos();
    if let Some(hint) = misplaced_global_option_hint(pos, "edit") {
        return ctx.fail_error(&ApiError::usage(hint));
    }
    if pos.len() != 1 {
        return ctx.fail_error(&ApiError::usage(format!(
            "edit: expected 1 target path, got {} ({:?}); check shell quoting for --old/--new/--content",
            pos.len(),
            pos
        )));
    }
    let mode = p.str_or("--mode", "replace").to_ascii_lowercase();
    let sha = p.str_opt("--sha256");
    let dry_run = p.has("--dry-run");
    let stat_only = p.has("--stat");
    let quiet = p.has("--quiet");
    let backup = p.has("--backup");
    let res = match mode.as_str() {
        "replace" => edit_file_replace(
            ctx,
            &pos[0],
            p.str_or("--old", ""),
            p.str_or("--new", ""),
            p.has("--all"),
            sha,
            dry_run,
            backup,
        ),
        "lines" => edit_file_lines(
            ctx,
            &pos[0],
            start,
            end,
            p.str_or("--content", ""),
            sha,
            dry_run,
            backup,
        ),
        _ => Err(ApiError::usage("edit --mode must be replace or lines")),
    };
    match res {
        Ok(val) => {
            if ctx.opts.json_mode {
                ctx.emit_json(&val);
            } else if !quiet {
                if val["dry_run"].as_bool() == Some(true) {
                    println!("dry_run=true (no file written)");
                }
                let diff = val["diff"].as_str().unwrap_or("");
                if stat_only {
                    let added = diff
                        .lines()
                        .filter(|l| l.starts_with('+') && !l.starts_with("+++"))
                        .count();
                    let removed = diff
                        .lines()
                        .filter(|l| l.starts_with('-') && !l.starts_with("---"))
                        .count();
                    println!(
                        "{}: +{} -{} lines (sha256={})",
                        pos[0],
                        added,
                        removed,
                        val["sha256"].as_str().unwrap_or("")
                    );
                } else if !diff.is_empty() {
                    print!("{}", diff);
                } else {
                    println!("no changes");
                }
            }
            0
        }
        Err(e) => {
            if !ctx.opts.json_mode {
                let nearby = format_edit_nearby_context(&e);
                if !nearby.is_empty() {
                    eprintln!("{}", nearby);
                }
            }
            ctx.fail_error(&e)
        }
    }
}

fn cmd_rm(ctx: &ExecContext, args: &[String]) -> i32 {
    let p = match CMD_RM.parse(args) {
        Ok(v) => v,
        Err(e) => return ctx.fail_error(&e),
    };
    let targets = p.pos();
    if targets.is_empty() {
        return ctx.fail_error(&ApiError::usage("usage: lsh rm <path> [path...]"));
    }
    let mut results = Vec::new();
    for t in targets {
        match delete_path(ctx, t) {
            Ok(val) => {
                if !ctx.opts.json_mode {
                    println!("removed: {}", val["path"].as_str().unwrap_or(t));
                }
                results.push(val);
            }
            Err(e) => return ctx.fail_error(&e),
        }
    }
    if ctx.opts.json_mode {
        if results.len() == 1 {
            ctx.emit_json(&results[0]);
        } else {
            ctx.emit_json(&json!(results));
        }
    }
    0
}

fn cmd_cp(ctx: &ExecContext, args: &[String]) -> i32 {
    let p = match CMD_CP.parse(args) {
        Ok(v) => v,
        Err(e) => return ctx.fail_error(&e),
    };
    let pos = p.pos();
    if pos.len() != 2 {
        return ctx.fail_error(&ApiError::usage("usage: lsh cp <src> <dst>"));
    }
    match copy_path(ctx, &pos[0], &pos[1]) {
        Ok(val) => {
            if ctx.opts.json_mode {
                ctx.emit_json(&val);
            } else {
                println!("copied: {} -> {}", pos[0], pos[1]);
            }
            0
        }
        Err(e) => ctx.fail_error(&e),
    }
}

fn cmd_mv(ctx: &ExecContext, args: &[String]) -> i32 {
    let p = match CMD_MV.parse(args) {
        Ok(v) => v,
        Err(e) => return ctx.fail_error(&e),
    };
    let pos = p.pos();
    if pos.len() != 2 {
        return ctx.fail_error(&ApiError::usage("usage: lsh mv <src> <dst>"));
    }
    match move_path(ctx, &pos[0], &pos[1]) {
        Ok(val) => {
            if ctx.opts.json_mode {
                ctx.emit_json(&val);
            } else {
                println!("moved: {} -> {}", pos[0], pos[1]);
            }
            0
        }
        Err(e) => ctx.fail_error(&e),
    }
}

fn cmd_mkdir(ctx: &ExecContext, args: &[String]) -> i32 {
    let p = match CMD_MKDIR.parse(args) {
        Ok(v) => v,
        Err(e) => return ctx.fail_error(&e),
    };
    let pos = p.pos();
    if pos.is_empty() {
        return ctx.fail_error(&ApiError::usage("usage: lsh mkdir <path> [path...]"));
    }
    for path in pos {
        match mkdir_path(ctx, path) {
            Ok(val) => {
                if ctx.opts.json_mode {
                    ctx.emit_json(&val);
                } else {
                    println!("created: {}", val["path"].as_str().unwrap_or(path));
                }
            }
            Err(e) => return ctx.fail_error(&e),
        }
    }
    0
}

fn cmd_patch(ctx: &ExecContext, args: &[String]) -> i32 {
    let p = match CMD_PATCH.parse(args) {
        Ok(v) => v,
        Err(e) => return ctx.fail_error(&e),
    };
    let mut popts = PatchOptions::default();
    popts.dry_run = p.has("--dry-run");
    popts.reverse = p.has("-R");
    popts.three_way = p.has("-3");
    popts.strip = match p.num_or("-p", 1usize) {
        Ok(v) => v,
        Err(e) => return ctx.fail_error(&e),
    };
    let patch_file = p
        .str_opt("-f")
        .or_else(|| p.pos().last().map(|s| s.as_str()))
        .unwrap_or("");
    if !patch_file.is_empty() {
        match std::fs::read_to_string(patch_file) {
            Ok(s) => popts.patch = s,
            Err(e) => return ctx.fail_error(&ApiError::from(e)),
        }
    } else if !io::stdin().is_terminal() {
        let mut buf = String::new();
        let _ = io::stdin().read_to_string(&mut buf);
        popts.patch = buf;
    }
    match apply_patch(ctx, &popts) {
        Ok((text, val)) => {
            if ctx.opts.json_mode {
                ctx.emit_json(&val);
            } else {
                print!("{}", text);
            }
            0
        }
        Err(e) => ctx.fail_error(&e),
    }
}

fn cmd_check(ctx: &ExecContext, args: &[String]) -> i32 {
    let mut cases = Vec::new();
    for (idx, a) in args.iter().enumerate() {
        if let Some((label, cmd)) = a.split_once("::") {
            cases.push(CheckCase {
                label: label.trim().to_string(),
                command: cmd.trim().to_string(),
            });
        } else {
            cases.push(CheckCase {
                label: format!("case-{}", idx + 1),
                command: a.clone(),
            });
        }
    }
    match run_check_cases(ctx, &cases) {
        Ok((text, val, ok)) => {
            if ctx.opts.json_mode {
                ctx.emit_json(&val);
            } else {
                print!("{}", text);
            }
            if ok { 0 } else { 1 }
        }
        Err(e) => ctx.fail_error(&e),
    }
}

fn cmd_project_action(ctx: &ExecContext, args: &[String], is_test: bool) -> i32 {
    let cwd = ctx.effective_cwd();
    let Some(proj) = detect_project(&cwd) else {
        return ctx.fail_error(&ApiError::not_found(format!(
            "could not auto-detect project type in {}",
            cwd.display()
        )));
    };
    let mut cmd = if is_test { proj.test_cmd } else { proj.build_cmd };
    if !args.is_empty() {
        cmd.push(' ');
        cmd.push_str(&args.join(" "));
    }
    run_wrapped_shell(ctx, &[cmd])
}

fn cmd_batch(ctx: &ExecContext, args: &[String]) -> i32 {
    let p = match CMD_BATCH.parse(args) {
        Ok(v) => v,
        Err(e) => return ctx.fail_error(&e),
    };
    let mut local_ctx = ctx.clone();
    if p.has("--full") {
        local_ctx.opts.full_output = true;
    }
    if p.has("--json") {
        local_ctx.opts.json_mode = true;
    }
    if let Some(mc) = match p.num_opt("--max-chars") {
        Ok(v) => v,
        Err(e) => return ctx.fail_error(&e),
    } {
        local_ctx.opts.max_chars = mc;
    }
    let pos = p.pos();
    let input = if !pos.is_empty() {
        pos.join("\n")
    } else {
        let mut buf = String::new();
        let _ = io::stdin().read_to_string(&mut buf);
        buf
    };
    match execute_batch(&local_ctx, &input, None) {
        Ok((text, val, ok)) => {
            if local_ctx.opts.json_mode {
                local_ctx.emit_json(&val);
            } else {
                print!("{}", text);
            }
            if ok { 0 } else { 1 }
        }
        Err(e) => local_ctx.fail_error(&e),
    }
}

fn cmd_history(ctx: &ExecContext, args: &[String]) -> i32 {
    match run_history_command(&ctx.opts, args) {
        Ok((text, val)) => {
            if ctx.opts.json_mode {
                ctx.emit_json(&val);
            } else {
                print!("{}", text);
            }
            0
        }
        Err(e) => ctx.fail_error(&e),
    }
}

fn cmd_stats(ctx: &ExecContext, args: &[String]) -> i32 {
    let p = match CMD_STATS.parse(args) {
        Ok(v) => v,
        Err(e) => return ctx.fail_error(&e),
    };
    let days = match p.num_or("-d", 7i64) {
        Ok(v) => v,
        Err(e) => return ctx.fail_error(&e),
    };
    let json_flag = ctx.opts.json_mode || p.has("--json");
    match run_stats(days) {
        Ok((text, val)) => {
            if json_flag {
                ctx.emit_json(&val);
            } else {
                print!("{}", text);
            }
            0
        }
        Err(e) => ctx.fail_error(&e),
    }
}

fn cmd_feedback(ctx: &ExecContext, args: &[String]) -> i32 {
    let msg = if !args.is_empty() {
        args.join(" ")
    } else if !io::stdin().is_terminal() {
        let mut buf = String::new();
        let _ = io::stdin().read_to_string(&mut buf);
        buf
    } else {
        String::new()
    };
    match record_feedback(ctx, &msg) {
        Ok((text, val)) => {
            if ctx.opts.json_mode {
                ctx.emit_json(&val);
            } else {
                print!("{}", text);
            }
            0
        }
        Err(e) => ctx.fail_error(&e),
    }
}

fn cmd_init(ctx: &ExecContext, args: &[String]) -> i32 {
    let p = match CMD_INIT.parse(args) {
        Ok(v) => v,
        Err(e) => return ctx.fail_error(&e),
    };
    let target = p
        .str_opt("-t")
        .or_else(|| p.pos().last().map(|s| s.as_str()))
        .unwrap_or("print");
    match run_init(ctx, target, p.has("--dry-run")) {
        Ok((text, val)) => {
            if ctx.opts.json_mode {
                ctx.emit_json(&val);
            } else {
                print!("{}", text);
            }
            0
        }
        Err(e) => ctx.fail_error(&e),
    }
}

fn cmd_filter(ctx: &ExecContext, args: &[String]) -> i32 {
    if args.is_empty() {
        return ctx.fail_error(&ApiError::usage(
            "usage: lsh filter <test|install> <script.js> [flags]",
        ));
    }
    let cwd = ctx.effective_cwd();
    let p = match CMD_FILTER.parse(&args[1..]) {
        Ok(v) => v,
        Err(e) => return ctx.fail_error(&e),
    };
    let script = p.pos().first().map(|s| s.as_str()).unwrap_or("");
    match args[0].as_str() {
        "test" => {
            let exit_code = match p.num_or("--exit", 0i32) {
                Ok(v) => v,
                Err(e) => return ctx.fail_error(&e),
            };
            if script.is_empty() {
                return ctx.fail_error(&ApiError::usage(
                    "usage: lsh filter test <script.js> --cmd \"<cmd>\" [--exit N] [--input <file>]",
                ));
            }
            let input_file = p.str_or("-i", "");
            let raw_input = if !input_file.is_empty() {
                match std::fs::read_to_string(input_file) {
                    Ok(s) => s,
                    Err(e) => return ctx.fail_error(&ApiError::from(e)),
                }
            } else if !io::stdin().is_terminal() {
                let mut buf = String::new();
                let _ = io::stdin().read_to_string(&mut buf);
                buf
            } else {
                String::new()
            };
            match cmd_filter_test(&PathBuf::from(script), p.str_or("--cmd", ""), exit_code, &raw_input, &cwd) {
                Ok((text, val)) => {
                    if ctx.opts.json_mode {
                        ctx.emit_json(&val);
                    } else {
                        print!("{}", text);
                    }
                    0
                }
                Err(e) => ctx.fail_error(&e),
            }
        }
        "install" => {
            if script.is_empty() {
                return ctx.fail_error(&ApiError::usage(
                    "usage: lsh filter install <script.js> [--local]",
                ));
            }
            match cmd_filter_install(&PathBuf::from(script), p.has("--local"), &cwd) {
                Ok((text, val)) => {
                    if ctx.opts.json_mode {
                        ctx.emit_json(&val);
                    } else {
                        print!("{}", text);
                    }
                    0
                }
                Err(e) => ctx.fail_error(&e),
            }
        }
        other => ctx.fail_error(&ApiError::usage(format!(
            "unknown filter subcommand '{}' (expected test|install)",
            other
        ))),
    }
}

pub fn run_wrapped_shell(ctx: &ExecContext, args: &[String]) -> i32 {
    let shell = resolve_shell(&ctx.opts.shell);
    let command_text = build_command_string(args, &shell);
    let req = ShellExecRequest {
        command: command_text.clone(),
        shell: if ctx.opts.shell.is_empty() {
            None
        } else {
            Some(shell)
        },
        cwd: None,
        env: HashMap::new(),
        timeout_sec: None,
    };

    let mut data = match exec_shell_raw(ctx, &req, None) {
        Ok(d) => d,
        Err(e) => return ctx.fail_error(&e),
    };

    let exit_code = data.get("exit_code").and_then(|v| v.as_i64()).unwrap_or(1) as i32;
    let duration_ms = data
        .get("duration_ms")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let raw_stdout = data
        .get("stdout")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let raw_stderr = data
        .get("stderr")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let cwd_str = data
        .get("cwd")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let processed = process_output(OutputRequest {
        command: &command_text,
        stdout: &raw_stdout,
        stderr: &raw_stderr,
        cwd: &cwd_str,
        exit_code,
        duration_ms,
        builtin: false,
        opts: &ctx.opts,
        source_tag: "cli",
        record_stats: true,
    });

    if ctx.opts.json_mode {
        data.insert("denoised".to_string(), json!(processed.filter_name != "raw"));
        data.insert("filter".to_string(), json!(processed.filter_name));
        data.insert("summary".to_string(), json!(processed.summary));
        data.insert("output".to_string(), json!(processed.text));
        data.insert("truncated".to_string(), json!(processed.truncated));
        if !processed.history_id.is_empty() {
            data.insert("history_id".to_string(), json!(processed.history_id));
        }
        ctx.emit_json(&serde_json::Value::Object(data));
    } else if !processed.text.is_empty() {
        print!("{}", processed.text);
        if !processed.text.ends_with('\n') {
            println!();
        }
    } else if exit_code != 0 {
        eprintln!("[exit={}] {}", exit_code, processed.summary);
    }
    exit_code
}

fn print_brief_usage() {
    println!(
        "lsh {} — Cross-Language Agent-Native Local Shell\n\
Usage: lsh [options] <command> [args...] | lsh [options] <shell-cmd...>\n\
Core:  ctx | map | tree | ls | find | grep | cat | patch | batch | build | test | history\n\
More:  lsh --help (full options) | lsh agent-guide (AI rules) | lsh init --target <agent> | lsh feedback \"<note>\"",
        CLI_VERSION
    );
}

fn print_help() {
    print!("{}", args::format_global_help());
}
