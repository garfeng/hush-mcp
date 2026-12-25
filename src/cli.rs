use crate::batch::execute_batch;
use crate::check::{run_check_cases, CheckCase};
use crate::ctx::build_workspace_ctx;
use crate::denoise::{process_output, OutputRequest};
use crate::error::{format_edit_nearby_context, ApiError};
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
use crate::types::{ExecContext, GlobalOptions, CLI_NAME, CLI_VERSION};
use crate::view::parse_view_spec;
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

    match cmd {
        "help" | "-h" | "--help" => {
            print_help();
            0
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
                opts.view.context = v
                    .parse()
                    .map_err(|_| ApiError::usage(format!("invalid -C value: {}", v)))?;
                explicit_view_ctx = true;
            }
            "--full" => opts.full_output = true,
            "--readonly" => opts.readonly = true,
            "--max-chars" => {
                let v = next_val("--max-chars")?;
                opts.max_chars = v
                    .parse()
                    .map_err(|_| ApiError::usage(format!("invalid --max-chars: {}", v)))?;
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
                opts.job_timeout = v
                    .parse()
                    .map_err(|_| ApiError::usage(format!("invalid timeout: {}", v)))?;
            }
            "--history-dir" => opts.history_dir = next_val("--history-dir")?,
            "--sync" => opts.sync = true,
            "--tail" => {
                let v = next_val("--tail")?;
                opts.view.mode = "tail".to_string();
                opts.view.lines = v
                    .parse()
                    .map_err(|_| ApiError::usage(format!("invalid --tail: {}", v)))?;
            }
            "--head" => {
                let v = next_val("--head")?;
                opts.view.mode = "head".to_string();
                opts.view.lines = v
                    .parse()
                    .map_err(|_| ApiError::usage(format!("invalid --head: {}", v)))?;
            }
            "--grep" => {
                opts.view.mode = "grep".to_string();
                opts.view.pattern = next_val("--grep")?;
                if !explicit_view_ctx {
                    opts.view.context = 1;
                }
            }
            "--fuzzy" => {
                opts.view.mode = "fuzzy".to_string();
                opts.view.pattern = next_val("--fuzzy")?;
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
                opts.view.limit = v
                    .parse()
                    .map_err(|_| ApiError::usage(format!("invalid --view-limit: {}", v)))?;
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

fn parse_num_flag<T: std::str::FromStr>(flag: &str, val: &str) -> Result<T, ApiError> {
    val.parse::<T>()
        .map_err(|_| ApiError::usage(format!("invalid numeric value for {}: '{}'", flag, val)))
}

fn cmd_ctx(ctx: &ExecContext, args: &[String]) -> i32 {
    let mut path = String::new();
    let mut depth = 2usize;
    let mut max_entries = 120usize;
    let mut include_map = true;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-d" | "--depth" if i + 1 < args.len() => {
                match parse_num_flag(&args[i], &args[i + 1]) {
                    Ok(v) => depth = v,
                    Err(e) => return ctx.fail_error(&e),
                }
                i += 2;
            }
            "-n" | "--max-entries" if i + 1 < args.len() => {
                match parse_num_flag(&args[i], &args[i + 1]) {
                    Ok(v) => max_entries = v,
                    Err(e) => return ctx.fail_error(&e),
                }
                i += 2;
            }
            "--no-map" => {
                include_map = false;
                i += 1;
            }
            p => {
                path = p.to_string();
                i += 1;
            }
        }
    }
    match build_workspace_ctx(ctx, &path, depth, max_entries, include_map) {
        Ok((text, val)) => emit_builtin_output(ctx, &format_builtin_cmd("ctx", args), &text, &val),
        Err(e) => ctx.fail_error(&e),
    }
}

fn cmd_map(ctx: &ExecContext, args: &[String]) -> i32 {
    let mut path = String::new();
    let mut max_files = 80usize;
    let mut max_syms = 40usize;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--max-files" if i + 1 < args.len() => {
                match parse_num_flag(&args[i], &args[i + 1]) {
                    Ok(v) => max_files = v,
                    Err(e) => return ctx.fail_error(&e),
                }
                i += 2;
            }
            "--max-symbols" if i + 1 < args.len() => {
                match parse_num_flag(&args[i], &args[i + 1]) {
                    Ok(v) => max_syms = v,
                    Err(e) => return ctx.fail_error(&e),
                }
                i += 2;
            }
            p => {
                path = p.to_string();
                i += 1;
            }
        }
    }
    match build_repo_map(ctx, &path, max_files, max_syms) {
        Ok((text, val)) => emit_builtin_output(ctx, &format_builtin_cmd("map", args), &text, &val),
        Err(e) => ctx.fail_error(&e),
    }
}

fn cmd_tree(ctx: &ExecContext, args: &[String]) -> i32 {
    let mut path = String::new();
    let mut depth = 3usize;
    let mut max_entries = 200usize;
    let mut show_hidden = false;
    let mut dirs_only = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-d" | "--depth" | "-L" if i + 1 < args.len() => {
                match parse_num_flag(&args[i], &args[i + 1]) {
                    Ok(v) => depth = v,
                    Err(e) => return ctx.fail_error(&e),
                }
                i += 2;
            }
            "-n" | "--limit" if i + 1 < args.len() => {
                match parse_num_flag(&args[i], &args[i + 1]) {
                    Ok(v) => max_entries = v,
                    Err(e) => return ctx.fail_error(&e),
                }
                i += 2;
            }
            "-a" | "--all" => {
                show_hidden = true;
                i += 1;
            }
            "--dirs-only" | "-D" => {
                dirs_only = true;
                i += 1;
            }
            p => {
                path = p.to_string();
                i += 1;
            }
        }
    }
    match crate::fs_ops::tree_dir_opts(ctx, &path, depth, max_entries, show_hidden, dirs_only) {
        Ok((text, val)) => emit_builtin_output(ctx, &format_builtin_cmd("tree", args), &text, &val),
        Err(e) => ctx.fail_error(&e),
    }
}

fn cmd_ls(ctx: &ExecContext, args: &[String]) -> i32 {
    let mut path = String::new();
    let mut depth = 1usize;
    let mut show_hidden = false;
    let mut limit = 500usize;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-d" | "--depth" if i + 1 < args.len() => {
                match parse_num_flag(&args[i], &args[i + 1]) {
                    Ok(v) => depth = v,
                    Err(e) => return ctx.fail_error(&e),
                }
                i += 2;
            }
            "-a" | "--all" => {
                show_hidden = true;
                i += 1;
            }
            "-n" | "--limit" if i + 1 < args.len() => {
                match parse_num_flag(&args[i], &args[i + 1]) {
                    Ok(v) => limit = v,
                    Err(e) => return ctx.fail_error(&e),
                }
                i += 2;
            }
            "-l" | "-la" | "-al" => {
                if args[i].contains('a') {
                    show_hidden = true;
                }
                i += 1;
            }
            p => {
                path = p.to_string();
                i += 1;
            }
        }
    }
    match list_dir(ctx, &path, depth, show_hidden, limit) {
        Ok((text, val)) => emit_builtin_output(ctx, &format_builtin_cmd("ls", args), &text, &val),
        Err(e) => ctx.fail_error(&e),
    }
}

fn cmd_find(ctx: &ExecContext, args: &[String]) -> i32 {
    let mut path = String::new();
    let mut pattern = String::new();
    let mut fuzzy = String::new();
    let mut kind = String::new();
    let mut depth = 0usize;
    let mut limit = 200usize;
    let mut pos = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--fuzzy" | "-q" if i + 1 < args.len() => {
                fuzzy = args[i + 1].clone();
                i += 2;
            }
            "--name" | "-name" if i + 1 < args.len() => {
                pattern = args[i + 1].clone();
                i += 2;
            }
            "--type" | "-t" | "-type" if i + 1 < args.len() => {
                kind = match args[i + 1].as_str() {
                    "f" | "file" => "file".to_string(),
                    "d" | "dir" | "directory" => "dir".to_string(),
                    other => other.to_string(),
                };
                i += 2;
            }
            "-d" | "--depth" | "-maxdepth" if i + 1 < args.len() => {
                match parse_num_flag(&args[i], &args[i + 1]) {
                    Ok(v) => depth = v,
                    Err(e) => return ctx.fail_error(&e),
                }
                i += 2;
            }
            "-n" | "--limit" if i + 1 < args.len() => {
                match parse_num_flag(&args[i], &args[i + 1]) {
                    Ok(v) => limit = v,
                    Err(e) => return ctx.fail_error(&e),
                }
                i += 2;
            }
            s => {
                pos.push(s.to_string());
                i += 1;
            }
        }
    }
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
    match find_files(ctx, &path, &pattern, &fuzzy, &kind, depth, limit) {
        Ok((text, val)) => emit_builtin_output(ctx, &format_builtin_cmd("find", args), &text, &val),
        Err(e) => ctx.fail_error(&e),
    }
}

fn cmd_grep(ctx: &ExecContext, args: &[String]) -> i32 {
    let mut gopts = GrepOptions::default();
    let mut explicit_c = false;
    let mut explicit_ab = false;
    let mut pos = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-i" | "--ignore-case" => {
                gopts.ignore_case = true;
                i += 1;
            }
            "-F" | "--fixed-strings" => {
                gopts.fixed = true;
                i += 1;
            }
            "-l" | "--files-with-matches" => {
                gopts.files_only = true;
                i += 1;
            }
            "-n" | "--line-number" => {
                i += 1;
            }
            "-g" | "--glob" if i + 1 < args.len() => {
                gopts.glob = args[i + 1].clone();
                i += 2;
            }
            "-C" | "--context" if i + 1 < args.len() => {
                match parse_num_flag(&args[i], &args[i + 1]) {
                    Ok(v) => gopts.context = v,
                    Err(e) => return ctx.fail_error(&e),
                }
                explicit_c = true;
                i += 2;
            }
            "-A" | "--after-context" if i + 1 < args.len() => {
                match parse_num_flag(&args[i], &args[i + 1]) {
                    Ok(v) => gopts.after_context = v,
                    Err(e) => return ctx.fail_error(&e),
                }
                explicit_ab = true;
                i += 2;
            }
            "-B" | "--before-context" if i + 1 < args.len() => {
                match parse_num_flag(&args[i], &args[i + 1]) {
                    Ok(v) => gopts.before_context = v,
                    Err(e) => return ctx.fail_error(&e),
                }
                explicit_ab = true;
                i += 2;
            }
            "-m" | "--limit" if i + 1 < args.len() => {
                match parse_num_flag(&args[i], &args[i + 1]) {
                    Ok(v) => gopts.limit = v,
                    Err(e) => return ctx.fail_error(&e),
                }
                i += 2;
            }
            "--" => {
                pos.extend(args[i + 1..].iter().cloned());
                break;
            }
            s => {
                pos.push(s.to_string());
                i += 1;
            }
        }
    }
    if explicit_ab && !explicit_c {
        gopts.context = 0;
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
    let mut start = None;
    let mut end = None;
    let mut line_numbers = false;
    let mut raw_paths = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--start" | "-s" if i + 1 < args.len() => {
                match parse_num_flag(&args[i], &args[i + 1]) {
                    Ok(v) => start = Some(v),
                    Err(e) => return ctx.fail_error(&e),
                }
                i += 2;
            }
            "--end" | "-e" if i + 1 < args.len() => {
                match parse_num_flag(&args[i], &args[i + 1]) {
                    Ok(v) => end = Some(v),
                    Err(e) => return ctx.fail_error(&e),
                }
                i += 2;
            }
            "--no-line-numbers" | "--plain" => {
                line_numbers = false;
                i += 1;
            }
            "-n" | "--line-number" | "--line-numbers" => {
                line_numbers = true;
                i += 1;
            }
            p => {
                raw_paths.push(p.to_string());
                i += 1;
            }
        }
    }
    if raw_paths.is_empty() {
        return ctx.fail_error(&ApiError::usage("usage: lsh cat <file[:start-end]> ..."));
    }
    let paths = merge_split_path_slices(&raw_paths);
    let mut all_json = Vec::new();
    for p in &paths {
        match read_file_lines(ctx, p, start, end, line_numbers) {
            Ok((text, val)) => {
                if ctx.opts.json_mode {
                    all_json.push(val);
                } else {
                    if paths.len() > 1 {
                        println!("=== {} ===", p);
                    }
                    let cmd_str = format!("cat {}", p);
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

fn cmd_head_tail(ctx: &ExecContext, args: &[String], is_head: bool) -> i32 {
    let mut n = 20usize;
    let mut line_numbers = false;
    let mut paths = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--line-numbers" || args[i] == "--line-number" {
            line_numbers = true;
            i += 1;
        } else if (args[i] == "-n" || args[i] == "--lines") && i + 1 < args.len() {
            match parse_num_flag(&args[i], &args[i + 1]) {
                Ok(v) => n = v,
                Err(e) => return ctx.fail_error(&e),
            }
            i += 2;
        } else if let Some(rest) = args[i].strip_prefix("-n") {
            if !rest.is_empty() {
                match parse_num_flag("-n", rest) {
                    Ok(v) => n = v,
                    Err(e) => return ctx.fail_error(&e),
                }
            }
            i += 1;
        } else {
            paths.push(args[i].clone());
            i += 1;
        }
    }
    if paths.is_empty() {
        return ctx.fail_error(&ApiError::usage(format!(
            "usage: lsh {} [-n N] [--line-numbers] <file>",
            if is_head { "head" } else { "tail" }
        )));
    }
    let path = match ctx.resolve_path(&paths[0]) {
        Ok(p) => p,
        Err(e) => return ctx.fail_error(&e),
    };
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) => return ctx.fail_error(&ApiError::from(e)),
    };
    let content = String::from_utf8_lossy(&bytes);
    let norm = crate::chunks::normalize_lines(&content);
    let lines = crate::chunks::split_normalized_lines(&norm);
    let total_lines = lines.len();
    let (start_idx, end_idx) = if is_head {
        (0, n.min(total_lines))
    } else {
        (total_lines.saturating_sub(n), total_lines)
    };
    let slice = &lines[start_idx..end_idx];
    let out = crate::chunks::format_line_slice(slice, start_idx + 1, total_lines, line_numbers);
    let val = json!({
        "path": paths[0],
        "start_line": if slice.is_empty() { 0 } else { start_idx + 1 },
        "end_line": end_idx,
        "total_lines": total_lines,
        "lines": slice.len(),
        "content": out
    });
    let name = if is_head { "head" } else { "tail" };
    emit_builtin_output(ctx, &format_builtin_cmd(name, args), &out, &val)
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
    let mut content: Option<String> = None;
    let mut sha: Option<String> = None;
    let mut backup = false;
    let mut pos = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--content" if i + 1 < args.len() => {
                content = Some(args[i + 1].clone());
                i += 2;
            }
            "--sha256" if i + 1 < args.len() => {
                sha = Some(args[i + 1].clone());
                i += 2;
            }
            "--backup" => {
                backup = true;
                i += 1;
            }
            s => {
                pos.push(s.to_string());
                i += 1;
            }
        }
    }
    if pos.len() != 1 {
        return ctx.fail_error(&ApiError::usage(
            "usage: lsh write [--content TEXT] [--sha256 HASH] <path>",
        ));
    }
    let body = match content {
        Some(c) => c,
        None => {
            let mut buf = String::new();
            let _ = io::stdin().read_to_string(&mut buf);
            buf
        }
    };
    match write_file_atomic(ctx, &pos[0], &body, sha.as_deref(), backup) {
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
    let mut mode = "replace".to_string();
    let mut sha = None;
    let mut dry_run = false;
    let mut backup = false;
    let mut old_str = String::new();
    let mut new_str = String::new();
    let mut replace_all = false;
    let mut start: usize = 0;
    let mut end: usize = 0;
    let mut content = String::new();
    let mut pos = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--mode" if i + 1 < args.len() => {
                mode = args[i + 1].to_ascii_lowercase();
                i += 2;
            }
            "--sha256" if i + 1 < args.len() => {
                sha = Some(args[i + 1].clone());
                i += 2;
            }
            "--dry-run" => {
                dry_run = true;
                i += 1;
            }
            "--backup" => {
                backup = true;
                i += 1;
            }
            "--old" if i + 1 < args.len() => {
                old_str = args[i + 1].clone();
                i += 2;
            }
            "--new" if i + 1 < args.len() => {
                new_str = args[i + 1].clone();
                i += 2;
            }
            "--all" | "--replace-all" => {
                replace_all = true;
                i += 1;
            }
            "--start" if i + 1 < args.len() => {
                match parse_num_flag(&args[i], &args[i + 1]) {
                    Ok(v) => start = v,
                    Err(e) => return ctx.fail_error(&e),
                }
                i += 2;
            }
            "--end" if i + 1 < args.len() => {
                match parse_num_flag(&args[i], &args[i + 1]) {
                    Ok(v) => end = v,
                    Err(e) => return ctx.fail_error(&e),
                }
                i += 2;
            }
            "--content" if i + 1 < args.len() => {
                content = args[i + 1].clone();
                i += 2;
            }
            s => {
                pos.push(s.to_string());
                i += 1;
            }
        }
    }
    if pos.len() != 1 {
        return ctx.fail_error(&ApiError::usage(
            "usage: lsh edit [--mode replace|lines] [--old A --new B] <path>",
        ));
    }
    let res = match mode.as_str() {
        "replace" => edit_file_replace(
            ctx,
            &pos[0],
            &old_str,
            &new_str,
            replace_all,
            sha.as_deref(),
            dry_run,
            backup,
        ),
        "lines" => edit_file_lines(
            ctx,
            &pos[0],
            start,
            end,
            &content,
            sha.as_deref(),
            dry_run,
            backup,
        ),
        _ => Err(ApiError::usage("edit --mode must be replace or lines")),
    };
    match res {
        Ok(val) => {
            if ctx.opts.json_mode {
                ctx.emit_json(&val);
            } else {
                if val["dry_run"].as_bool() == Some(true) {
                    println!("dry_run=true (no file written)");
                }
                let diff = val["diff"].as_str().unwrap_or("");
                if !diff.is_empty() {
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
    let targets: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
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
    let pos: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
    if pos.len() != 2 {
        return ctx.fail_error(&ApiError::usage("usage: lsh cp <src> <dst>"));
    }
    match copy_path(ctx, pos[0], pos[1]) {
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
    let pos: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
    if pos.len() != 2 {
        return ctx.fail_error(&ApiError::usage("usage: lsh mv <src> <dst>"));
    }
    match move_path(ctx, pos[0], pos[1]) {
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
    let pos: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
    if pos.is_empty() {
        return ctx.fail_error(&ApiError::usage("usage: lsh mkdir <path> [path...]"));
    }
    for p in pos {
        match mkdir_path(ctx, p) {
            Ok(val) => {
                if ctx.opts.json_mode {
                    ctx.emit_json(&val);
                } else {
                    println!("created: {}", val["path"].as_str().unwrap_or(p));
                }
            }
            Err(e) => return ctx.fail_error(&e),
        }
    }
    0
}

fn cmd_patch(ctx: &ExecContext, args: &[String]) -> i32 {
    let mut popts = PatchOptions::default();
    let mut patch_file = String::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dry-run" | "--check" => {
                popts.dry_run = true;
                i += 1;
            }
            "-R" | "--reverse" => {
                popts.reverse = true;
                i += 1;
            }
            "--3way" | "-3" => {
                popts.three_way = true;
                i += 1;
            }
            "-p" if i + 1 < args.len() => {
                match parse_num_flag(&args[i], &args[i + 1]) {
                    Ok(v) => popts.strip = v,
                    Err(e) => return ctx.fail_error(&e),
                }
                i += 2;
            }
            s if s.starts_with("-p") && s.len() > 2 => {
                match parse_num_flag("-p", &s[2..]) {
                    Ok(v) => popts.strip = v,
                    Err(e) => return ctx.fail_error(&e),
                }
                i += 1;
            }
            "-f" | "--file" if i + 1 < args.len() => {
                patch_file = args[i + 1].clone();
                i += 2;
            }
            s if !s.starts_with('-') => {
                patch_file = s.to_string();
                i += 1;
            }
            _ => i += 1,
        }
    }
    if !patch_file.is_empty() {
        match std::fs::read_to_string(&patch_file) {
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
    let mut local_ctx = ctx.clone();
    let mut pos = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--full" => {
                local_ctx.opts.full_output = true;
                i += 1;
            }
            "--json" => {
                local_ctx.opts.json_mode = true;
                i += 1;
            }
            "--max-chars" if i + 1 < args.len() => {
                match parse_num_flag(&args[i], &args[i + 1]) {
                    Ok(v) => local_ctx.opts.max_chars = v,
                    Err(e) => return ctx.fail_error(&e),
                }
                i += 2;
            }
            s => {
                pos.push(s.to_string());
                i += 1;
            }
        }
    }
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
    let mut days = 7i64;
    let mut json_flag = ctx.opts.json_mode;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--days" | "-d" if i + 1 < args.len() => {
                match parse_num_flag(&args[i], &args[i + 1]) {
                    Ok(v) => days = v,
                    Err(e) => return ctx.fail_error(&e),
                }
                i += 2;
            }
            "--json" => {
                json_flag = true;
                i += 1;
            }
            _ => i += 1,
        }
    }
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
    let mut target = "print".to_string();
    let mut dry_run = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--target" | "-t" if i + 1 < args.len() => {
                target = args[i + 1].clone();
                i += 2;
            }
            "--dry-run" => {
                dry_run = true;
                i += 1;
            }
            s if !s.starts_with('-') => {
                target = s.to_string();
                i += 1;
            }
            _ => i += 1,
        }
    }
    match run_init(ctx, &target, dry_run) {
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
    match args[0].as_str() {
        "test" => {
            let mut script = String::new();
            let mut cmd = String::new();
            let mut exit_code = 0i32;
            let mut input_file = String::new();
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--cmd" if i + 1 < args.len() => {
                        cmd = args[i + 1].clone();
                        i += 2;
                    }
                    "--exit" if i + 1 < args.len() => {
                        match parse_num_flag(&args[i], &args[i + 1]) {
                            Ok(v) => exit_code = v,
                            Err(e) => return ctx.fail_error(&e),
                        }
                        i += 2;
                    }
                    "--input" | "-i" if i + 1 < args.len() => {
                        input_file = args[i + 1].clone();
                        i += 2;
                    }
                    s if !s.starts_with('-') && script.is_empty() => {
                        script = s.to_string();
                        i += 1;
                    }
                    _ => i += 1,
                }
            }
            if script.is_empty() {
                return ctx.fail_error(&ApiError::usage(
                    "usage: lsh filter test <script.js> --cmd \"<cmd>\" [--exit N] [--input <file>]",
                ));
            }
            let raw_input = if !input_file.is_empty() {
                match std::fs::read_to_string(&input_file) {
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
            match cmd_filter_test(&PathBuf::from(&script), &cmd, exit_code, &raw_input, &cwd) {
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
            let mut script = String::new();
            let mut local = false;
            for a in &args[1..] {
                if a == "--local" {
                    local = true;
                } else if !a.starts_with('-') && script.is_empty() {
                    script = a.clone();
                }
            }
            if script.is_empty() {
                return ctx.fail_error(&ApiError::usage(
                    "usage: lsh filter install <script.js> [--local]",
                ));
            }
            match cmd_filter_install(&PathBuf::from(&script), local, &cwd) {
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
    println!(
        "lsh {} — Cross-Language Agent-Native Local Shell\n\
\n\
Usage:\n\
  lsh [global-options] <command> [args...]\n\
  lsh [global-options] <any-shell-command...>\n\
\n\
Global Options:\n\
  --cwd <dir>            Working directory\n\
  --full                 Bypass JS filters and 16K cap (raw output)\n\
  --max-chars <N>        Override inline output budget (default 16384)\n\
  --readonly             Disable mutating filesystem & shell commands\n\
  --json                 Structured JSON output\n\
  --shell <name>         Shell (auto|pwsh|powershell|cmd|bash|sh)\n\
  --env KEY=VAL          Extra environment variable\n\
  --timeout <sec>        Command timeout in seconds\n\
  --history-dir <dir>    Override offline history directory\n\
  --tail N | --head N | --grep PAT | --fuzzy Q | --view SPEC\n\
\n\
Built-in Commands:\n\
  Read:  ctx, map, tree [--dirs-only], ls, find, grep, cat, head, tail, stat, which, sysinfo\n\
  Edit:  write, edit, rm, cp, mv, mkdir, patch [--dry-run|-R|--3way]\n\
  Exec:  batch, check, build, test, run/exec\n\
  Meta:  history, stats, feedback, init, filter <test|install>, mcp, agent-guide, status, version, help\n\
\n\
Filters (priority-ordered QuickJS chain, embedded defaults):\n\
  .lsh/filters/*.js > ~/.lsh/filters/*.js > embedded (fallbacks: builtin.js, default.js)\n\
  Use `lsh filter test|install <script.js>` to customize.",
        CLI_VERSION
    );
}
