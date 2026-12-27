use crate::args::{
    self, parse_bool_inline, CMD_BATCH, CMD_CAT, CMD_CP, CMD_CTX, CMD_EDIT, CMD_FILTER, CMD_FIND,
    CMD_GREP, CMD_HEAD, CMD_INIT, CMD_LS, CMD_MAP, CMD_MKDIR, CMD_MV, CMD_RM, CMD_STATS,
    CMD_TAIL, CMD_TREE, CMD_WRITE, GLOBAL_FLAGS,
};
use crate::batch::execute_batch_opts;
use crate::ctx::build_workspace_ctx;
use crate::denoise::{process_output, OutputRequest};
use crate::error::{parse_num_flag, ApiError};
use crate::feedback::record_feedback;
use crate::fs_ops::{
    copy_path, delete_path, edit_file_lines, edit_file_replace, find_files, format_write_summary, grep_search, list_dir,
    merge_split_path_slices, mkdir_path, move_path, normalize_write_eol, read_file_lines,
    read_text_file_bounded, stat_path, sysinfo, tree_dir_opts, which_cmds, write_file_atomic,
    GrepOptions, DEFAULT_WALK_DEPTH,
};
use crate::history::run_history_command;
use crate::init::run_init;
use crate::jsfilter::{cmd_filter_install, cmd_filter_test};
use crate::map::build_repo_map;
use crate::shell::{build_command_string, exec_direct_chain, exec_shell_raw, format_direct_chain_output, resolve_shell, ShellExecRequest};
use crate::stats::{record_stat_ext, record_stat_full, run_stats};
use crate::types::{ExecContext, GlobalOptions, ViewOptions, CLI_NAME, CLI_VERSION};
use crate::view::{apply_view, parse_view_spec};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{self, IsTerminal, Read};

pub use crate::init::AGENT_RULE_CARD as AGENT_USAGE_MD;

pub fn run_cli(args: &[String]) -> i32 {
    run_cli_with_stdin(args, None)
}

pub fn run_cli_with_stdin(args: &[String], stdin_override: Option<String>) -> i32 {
    run_cli_inner(args, stdin_override, false, false)
}

fn run_cli_inner(args: &[String], stdin_override: Option<String>, from_json_nested: bool, force_readonly: bool) -> i32 {
    let (mut opts, mut rest, saw_sep) = match parse_global_options(args) {
        Ok(v) => v,
        Err(e) => {
            let mut fb = GlobalOptions::default();
            fb.json_mode = args.iter().take_while(|a| a.as_str() != "--").any(|a| a == "--json");
            return ExecContext::new(fb).fail_error(&e);
        }
    };
    if force_readonly { opts.readonly = true; }
    if opts.from_json {
        if from_json_nested {
            return ExecContext::new(opts).fail_error(&ApiError::usage("--from-json cannot be nested"));
        }
        if !rest.is_empty() {
            return ExecContext::new(opts).fail_error(&ApiError::usage("--from-json reads command argv from stdin; do not pass positional subcommand arguments"));
        }
        return run_from_json_invocation(opts, stdin_override);
    }
    if opts.unescape {
        if !opts.view.pattern.is_empty() {
            opts.view.pattern = args::unescape_unicode(&opts.view.pattern);
        }
        for a in &mut rest {
            *a = args::unescape_unicode(a);
        }
    }
    if rest.is_empty() {
        println!(
            "hush {} — Cross-Language Agent-Native Local Shell\n\
Usage: hush [options] <command> [args...] | hush [options] <shell-cmd...>\n\
Core:  ctx | map | tree | ls | find | grep | cat | edit | batch | history\n\
More:  hush --help (full options) | hush agent-guide (AI rules) | hush init (setup & MCP) | hush feedback \"<note>\"",
            CLI_VERSION
        );
        return 0;
    }

    let mut ctx = ExecContext::new(opts);
    ctx.stdin_override = stdin_override;
    if saw_sep { return run_wrapped_shell(&ctx, &rest); }
    let (cmd, sub) = (rest[0].as_str(), &rest[1..]);
    let wants_sub_help = if matches!(cmd, "run" | "exec") {
        sub.first().is_some_and(|a| a == "-h" || a == "--help")
    } else if !matches!(cmd, "help" | "-h" | "--help") {
        args::find_command(cmd).filter(|s| s.name == cmd || s.aliases.contains(&cmd)).is_some_and(|s| s.wants_help(sub))
    } else { false };
    if wants_sub_help {
        if let Some(spec) = args::find_command(cmd) { print!("{}", args::format_command_help(spec)); return 0; }
    }
    dispatch_cmd(&ctx, cmd, sub, &rest).unwrap_or_else(|e| ctx.fail_error(&e))
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum JsonInvocation {
    Argv(Vec<String>),
    Obj {
        #[serde(alias = "args")]
        argv: Vec<String>,
        #[serde(default)]
        stdin: Option<String>,
    },
}

fn run_from_json_invocation(outer_opts: GlobalOptions, stdin_override: Option<String>) -> i32 {
    let mut tmp_ctx = ExecContext::new(outer_opts.clone());
    tmp_ctx.stdin_override = stdin_override;
    let raw = match read_stdin_utf8(&tmp_ctx, false) {
        Ok(s) => s,
        Err(e) => return tmp_ctx.fail_error(&e),
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return tmp_ctx.fail_error(&ApiError::usage("--from-json expects JSON array [\"cmd\", ...] or object {\"argv\":[...],\"stdin\"?:...} on stdin"));
    }
    let parsed: JsonInvocation = match serde_json::from_str(trimmed) {
        Ok(v) => v,
        Err(e) => return tmp_ctx.fail_error(&ApiError::usage(format!("invalid --from-json payload: {}", e))),
    };
    let (inner_argv, inner_stdin) = match parsed {
        JsonInvocation::Argv(a) => (a, None),
        JsonInvocation::Obj { argv, stdin } => (argv, stdin),
    };
    if inner_argv.is_empty() {
        return tmp_ctx.fail_error(&ApiError::usage("--from-json argv cannot be empty"));
    }
    let force_readonly = outer_opts.readonly;
    let mut merged_args = Vec::new();
    if !outer_opts.cwd.is_empty() { merged_args.push("--cwd".into()); merged_args.push(outer_opts.cwd); }
    if outer_opts.full_output { merged_args.push("--full".into()); }
    if outer_opts.readonly { merged_args.push("--readonly".into()); }
    if outer_opts.max_chars > 0 { merged_args.push("--max-chars".into()); merged_args.push(outer_opts.max_chars.to_string()); }
    if outer_opts.json_mode { merged_args.push("--json".into()); }
    if outer_opts.unescape { merged_args.push("--unescape".into()); }
    if !outer_opts.shell.is_empty() { merged_args.push("--shell".into()); merged_args.push(outer_opts.shell); }
    for (k, v) in outer_opts.env { merged_args.push("--env".into()); merged_args.push(format!("{}={}", k, v)); }
    if outer_opts.job_timeout >= 0 { merged_args.push("--timeout".into()); merged_args.push(outer_opts.job_timeout.to_string()); }
    if !outer_opts.history_dir.is_empty() { merged_args.push("--history-dir".into()); merged_args.push(outer_opts.history_dir); }
    merged_args.extend(inner_argv);
    run_cli_inner(&merged_args, inner_stdin, true, force_readonly)
}

fn dispatch_cmd(ctx: &ExecContext, cmd: &str, sub: &[String], rest: &[String]) -> Result<i32, ApiError> {
    let builtin = |name: &str, (t, v): (String, Value)| -> Result<i32, ApiError> { Ok(emit_builtin_output(ctx, &fmt_cmd(name, sub), &t, &v)) };
    match cmd {
        "help" | "-h" | "--help" => {
            if let Some(target) = sub.first() {
                let spec = args::find_command(target).ok_or_else(|| ApiError::usage(format!("unknown command '{}' (run `hush --help` to list commands)", target)))?;
                print!("{}", args::format_command_help(spec));
            } else { print!("{}", args::format_global_help()); }
            Ok(0)
        }
        "version" | "-v" | "--version" => {
            let ed = if cfg!(feature = "mcp-http") { "http" } else { "stdio" };
            emit_text_or_json(ctx, &format!("{} {} ({})\n", CLI_NAME, CLI_VERSION, ed), &json!({ "name": CLI_NAME, "version": CLI_VERSION, "edition": ed }))
        }
        "agent-guide" => { print!("{}", AGENT_USAGE_MD); Ok(0) }
        "status" | "health" => {
            let (t, mut v) = sysinfo(ctx);
            if let Some(m) = v.as_object_mut() { m.insert("ok".into(), json!(true)); m.insert("version".into(), json!(CLI_VERSION)); }
            emit_text_or_json(ctx, &format!("hush {} OK\n{}", CLI_VERSION, t), &v)
        }
        "sysinfo" => builtin("sysinfo", sysinfo(ctx)),
        "ctx" => { let p = CMD_CTX.parse(sub)?; builtin("ctx", build_workspace_ctx(ctx, p.pos().last().map(|s| s.as_str()).unwrap_or(""), p.num_or("-d", 2)?, p.num_or("-n", 120)?, !p.has("--no-map"))?) }
        "map" => { let p = CMD_MAP.parse(sub)?; builtin("map", build_repo_map(ctx, p.pos().last().map(|s| s.as_str()).unwrap_or(""), p.num_or("--max-files", 80)?, p.num_or("--max-symbols", 40)?)?) }
        "tree" => { let p = CMD_TREE.parse(sub)?; builtin("tree", tree_dir_opts(ctx, p.pos().last().map(|s| s.as_str()).unwrap_or(""), p.num_or("-d", 3)?, p.num_or("-n", 200)?, p.has("-a"), p.has("-D"))?) }
        "ls" => { let p = CMD_LS.parse(sub)?; builtin("ls", list_dir(ctx, p.pos().last().map(|s| s.as_str()).unwrap_or(""), p.num_or("-d", 1)?, p.has("-a"), p.num_or("-n", 500)?)?) }
        "find" => cmd_find(ctx, sub),
        "grep" => cmd_grep(ctx, sub),
        "cat" => cmd_cat(ctx, sub),
        "head" => cmd_head_tail(ctx, sub, true),
        "tail" => cmd_head_tail(ctx, sub, false),
        "stat" => { let p = sub.first().ok_or_else(|| ApiError::usage("usage: hush stat <path>"))?; builtin("stat", stat_path(ctx, p)?) }
        "which" => { if sub.is_empty() { return Err(ApiError::usage("usage: hush which <cmd> [cmd...]")); } builtin("which", which_cmds(sub)) }
        "write" => cmd_write(ctx, sub),
        "edit" => cmd_edit(ctx, sub),
        "rm" => cmd_rm_or_mkdir(ctx, sub, true),
        "mkdir" => cmd_rm_or_mkdir(ctx, sub, false),
        "cp" | "mv" => {
            let is_mv = cmd == "mv";
            let p = if is_mv { CMD_MV.parse(sub)? } else { CMD_CP.parse(sub)? };
            let pos = p.pos();
            if pos.len() != 2 { return Err(ApiError::usage(format!("usage: hush {} <src> <dst>", cmd))); }
            let val = if is_mv { move_path(ctx, &pos[0], &pos[1])? } else { copy_path(ctx, &pos[0], &pos[1])? };
            let out = format!("{}: {} -> {}\n", if is_mv { "moved" } else { "copied" }, pos[0], pos[1]);
            record_stat_ext(cmd, out.len(), out.len(), "builtin", 0, "cli", 0);
            emit_text_or_json(ctx, &out, &val)
        }
        "batch" => cmd_batch(ctx, sub),
        "history" => {
            let (t, v) = run_history_command(&ctx.opts, sub)?;
            record_stat_ext("history", t.len(), t.len(), "builtin", 0, "cli", 0);
            emit_text_or_json(ctx, &t, &v)
        }
        "stats" => {
            let p = CMD_STATS.parse(sub)?;
            let mut lc = ctx.clone();
            if p.has("--json") { lc.opts.json_mode = true; }
            let (t, v) = run_stats(p.num_or("-d", 7i64)?)?;
            emit_text_or_json(&lc, &t, &v)
        }
        "feedback" => {
            let (local_unesc, msg_args) = if sub.first().is_some_and(|a| a == "--unescape") {
                (true, &sub[1..])
            } else {
                (false, sub)
            };
            let raw_msg = if !msg_args.is_empty() {
                let joined = msg_args.join(" ");
                if local_unesc && !ctx.opts.unescape { args::unescape_unicode(&joined) } else { joined }
            } else if has_stdin(ctx) {
                read_stdin_utf8(ctx, local_unesc)?
            } else {
                String::new()
            };
            let (t, v) = record_feedback(ctx, &raw_msg)?;
            emit_text_or_json(ctx, &t, &v)
        }
        "init" => {
            let p = CMD_INIT.parse(sub)?;
            let (t, v) = run_init(ctx, p.has("--dry-run"))?;
            emit_text_or_json(ctx, &t, &v)
        }
        "filter" => cmd_filter(ctx, sub),
        "mcp" => Ok(crate::mcp::run_mcp_cli(ctx, sub)),
        "exec" | "run" => {
            if sub.is_empty() { return Err(ApiError::usage("usage: hush run <command...>")); }
            Ok(run_wrapped_shell(ctx, sub))
        }
        _ => Ok(run_wrapped_shell(ctx, rest)),
    }
}

pub fn parse_global_options(args: &[String]) -> Result<(GlobalOptions, Vec<String>, bool), ApiError> {
    let mut opts = GlobalOptions::default();
    let (mut explicit_view_ctx, mut i) = (false, 0usize);
    while i < args.len() {
        let a = args[i].as_str();
        if a == "--" { return Ok((opts, args[i + 1..].to_vec(), true)); }
        if !a.starts_with('-') || a == "-" { break; }
        let (flag, inline_val) = a.split_once('=').map(|(k, v)| (k, Some(v))).unwrap_or((a, None));
        let mut next_val = |name: &str| -> Result<String, ApiError> {
            if let Some(v) = inline_val { return Ok(v.to_string()); }
            if i + 1 >= args.len() { return Err(ApiError::usage(format!("flag '{}' requires a value", name))); }
            i += 1;
            Ok(args[i].clone())
        };
        let bool_val = || match inline_val { Some(v) => parse_bool_inline(flag, v), None => Ok(true) };
        match flag {
            "--cwd" => opts.cwd = next_val("--cwd")?,
            "-C" => { opts.view.context = parse_num_flag("-C", &next_val("-C")?)?; explicit_view_ctx = true; }
            "--full" => opts.full_output = bool_val()?,
            "--readonly" => opts.readonly = bool_val()?,
            "--max-chars" => opts.max_chars = parse_num_flag("--max-chars", &next_val("--max-chars")?)?,
            "--json" => opts.json_mode = bool_val()?,
            "--unescape" => opts.unescape = bool_val()?,
            "--from-json" => opts.from_json = bool_val()?,
            "--shell" => opts.shell = next_val("--shell")?,
            "--env" => {
                let kv = next_val("--env")?;
                let (k, v) = kv.split_once('=').ok_or_else(|| ApiError::usage("--env requires KEY=VAL"))?;
                opts.env.insert(k.into(), v.into());
            }
            "--job-timeout" | "--timeout" | "--timeout-sec" => opts.job_timeout = parse_num_flag(flag, &next_val(flag)?)?,
            "--history-dir" => opts.history_dir = next_val("--history-dir")?,
            "--tail" | "--head" => { opts.view.lines = parse_num_flag(flag, &next_val(flag)?)?; opts.view.mode = flag.trim_start_matches('-').into(); }
            "--grep" | "--fuzzy" => {
                opts.view.pattern = next_val(flag)?;
                opts.view.mode = flag.trim_start_matches('-').into();
                if !explicit_view_ctx { opts.view.context = 1; }
            }
            "--view" => {
                let (prev, mut parsed) = (opts.view.clone(), parse_view_spec(&next_val("--view")?)?);
                parsed.ignore_case |= prev.ignore_case;
                parsed.fixed |= prev.fixed;
                parsed.is_regex |= prev.is_regex;
                if prev.limit > 0 { parsed.limit = prev.limit; }
                parsed.context = if explicit_view_ctx { prev.context } else if matches!(parsed.mode.as_str(), "grep" | "fuzzy") { 1 } else { 0 };
                opts.view = parsed;
            }
            "-E" => opts.view.is_regex = bool_val()?,
            "-F" => opts.view.fixed = bool_val()?,
            "-i" => opts.view.ignore_case = bool_val()?,
            "--view-limit" => opts.view.limit = parse_num_flag("--view-limit", &next_val("--view-limit")?)?,
            "-h" | "--help" | "-v" | "--version" => return Ok((opts, args[i..].to_vec(), false)),
            _ => break,
        }
        i += 1;
    }
    Ok((opts, args[i..].to_vec(), false))
}

fn fmt_cmd(name: &str, args: &[String]) -> String { if args.is_empty() { name.into() } else { format!("{} {}", name, args.join(" ")) } }
fn emit_text_or_json(ctx: &ExecContext, text: &str, val: &Value) -> Result<i32, ApiError> {
    if ctx.opts.json_mode { ctx.emit_json(val); } else { print!("{}", text); }
    Ok(0)
}
fn emit_json_one_or_many(ctx: &ExecContext, items: &[Value]) {
    if items.len() == 1 { ctx.emit_json(&items[0]); } else { ctx.emit_json(&json!(items)); }
}
fn has_stdin(ctx: &ExecContext) -> bool {
    ctx.stdin_override.is_some() || !io::stdin().is_terminal()
}
fn read_stdin_utf8(ctx: &ExecContext, local_unescape: bool) -> Result<String, ApiError> {
    let raw = if let Some(s) = &ctx.stdin_override {
        s.clone()
    } else {
        let mut buf = Vec::new();
        io::stdin().read_to_end(&mut buf).map_err(|e| ApiError::internal(format!("failed reading stdin: {}", e)))?;
        String::from_utf8(buf).map_err(|e| ApiError::usage(format!("stdin is not valid UTF-8 ({})", e)))?
    };
    Ok(if ctx.opts.unescape || local_unescape { args::unescape_unicode(&raw) } else { raw })
}

fn check_misplaced_global(pre_sep_pos: &[String], subcmd: &str) -> Result<(), ApiError> {
    for tok in pre_sep_pos {
        let key = tok.split('=').next().unwrap_or(tok.as_str());
        if (GLOBAL_FLAGS.iter().any(|f| f.surface.supports_shell() && f.matches(key)) && key.starts_with("--")) || key == "--read-only" {
            return Err(ApiError::usage(format!("global option '{}' must precede the subcommand (e.g. `hush {} ... {} ...`)", tok, key, subcmd)));
        }
    }
    Ok(())
}

fn stat_meta_for_builtin(command: &str, val: &Value) -> (&'static str, Vec<String>) {
    let head = command.split_whitespace().next().unwrap_or("");
    if head == "grep" {
        let files: Vec<String> = val["def_files"]
            .as_array()
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        if !files.is_empty() {
            return ("grep_def", files);
        }
    } else if head == "cat" {
        if let Some(p) = val["path"].as_str().filter(|s| !s.is_empty()) {
            return ("cat", vec![p.to_string()]);
        }
    }
    ("", Vec::new())
}

fn emit_builtin_output(ctx: &ExecContext, command: &str, text: &str, val: &Value) -> i32 {
    if ctx.opts.json_mode { ctx.emit_json(val); return 0; }
    let cwd = ctx.effective_cwd().display().to_string();
    let (op, files) = stat_meta_for_builtin(command, val);
    let res = process_output(OutputRequest { command, stdout: text, stderr: "", cwd: &cwd, exit_code: 0, duration_ms: 0, builtin: true, opts: &ctx.opts, source_tag: "cli", record_stats: op.is_empty() });
    if !op.is_empty() {
        record_stat_full(command, res.raw_bytes, res.text.len(), &res.filter_name, 0, "cli", 0, op, files);
    }
    print!("{}", res.text);
    if !res.text.is_empty() && !res.text.ends_with('\n') { println!(); }
    0
}

fn cmd_find(ctx: &ExecContext, args: &[String]) -> Result<i32, ApiError> {
    let p = CMD_FIND.parse(args)?;
    let (mut path, mut pattern, fuzzy) = (String::new(), p.str_or("--name", "").to_string(), p.str_or("-q", ""));
    let kind = match p.str_or("-t", "") { "f" | "file" => "file", "d" | "dir" | "directory" => "dir", o => o };
    let pos = p.pos();
    if pos.len() == 1 {
        if pattern.is_empty() && fuzzy.is_empty() && !ctx.resolve_path(&pos[0]).is_ok_and(|rp| rp.is_dir()) { pattern = pos[0].clone(); }
        else { path = pos[0].clone(); }
    } else if pos.len() >= 2 {
        if pattern.is_empty() && fuzzy.is_empty() { pattern = pos[0].clone(); path = pos[1].clone(); } else { path = pos[0].clone(); }
    }
    let (t, v) = find_files(ctx, &path, &pattern, fuzzy, kind, p.num_or("-d", 0)?, p.num_or("-n", 200)?)?;
    Ok(emit_builtin_output(ctx, &fmt_cmd("find", args), &t, &v))
}

fn cmd_grep(ctx: &ExecContext, args: &[String]) -> Result<i32, ApiError> {
    let p = CMD_GREP.parse(args)?;
    check_misplaced_global(p.pre_sep_pos(), "grep")?;
    let pos = p.pos();
    if pos.is_empty() { return Err(ApiError::usage("usage: hush grep [flags] <pattern> [path...]")); }
    let (explicit_c, explicit_b, explicit_a) = (p.num_opt("-C")?, p.num_opt("-B")?, p.num_opt("-A")?);
    let (before, after) = (explicit_b.unwrap_or(0), explicit_a.unwrap_or(0));
    let explicit_context = explicit_c.is_some() || explicit_b.is_some() || explicit_a.is_some();
    let local_unesc = p.has("--unescape") && !ctx.opts.unescape;
    let pattern = if local_unesc { args::unescape_unicode(&pos[0]) } else { pos[0].clone() };
    let paths: Vec<String> = if pos.len() > 1 { pos[1..].to_vec() } else { Vec::new() };
    let gopts = GrepOptions {
        pattern, path: pos.get(1).cloned().unwrap_or_else(|| ".".into()), paths, glob: p.str_or("-g", "").into(),
        kind: p.str_or("--symbol-kind", "all").into(),
        ignore_case: p.has("-i"), fixed: p.has("-F"), files_only: p.has("-l"), count_only: p.has("-c"),
        context: GrepOptions::resolve_context(explicit_c, before, after), before_context: before, after_context: after,
        explicit_context,
        limit: p.num_or("-m", 200)?, max_depth: p.num_or("-d", DEFAULT_WALK_DEPTH)?,
    };
    let (t, v) = grep_search(ctx, &gopts)?;
    Ok(emit_builtin_output(ctx, &fmt_cmd("grep", args), &t, &v))
}

fn cmd_cat(ctx: &ExecContext, args: &[String]) -> Result<i32, ApiError> {
    let p = CMD_CAT.parse(args)?;
    check_misplaced_global(p.pre_sep_pos(), "cat")?;
    if p.pos().is_empty() { return Err(ApiError::usage("usage: hush cat <file[:start-end]> ...")); }
    let (start, end, ln, paths, mut all_json) = (p.num_opt("-s")?, p.num_opt("-e")?, p.last_toggle("-n", "--plain", false), merge_split_path_slices(p.pos()), Vec::new());
    for path in &paths {
        let (text, val) = read_file_lines(ctx, path, start, end, ln)?;
        if ctx.opts.json_mode { all_json.push(val); } else {
            if paths.len() > 1 { println!("=== {} ===", path); }
            emit_builtin_output(ctx, &format!("cat {}", path), &text, &val);
        }
    }
    if ctx.opts.json_mode { emit_json_one_or_many(ctx, &all_json); }
    Ok(0)
}

fn cmd_head_tail(ctx: &ExecContext, args: &[String], is_head: bool) -> Result<i32, ApiError> {
    let spec = if is_head { &CMD_HEAD } else { &CMD_TAIL };
    let (mut norm, mut after_sep) = (Vec::with_capacity(args.len()), false);
    for a in args {
        if a == "--" { after_sep = true; norm.push(a.clone()); }
        else if !after_sep && a.len() >= 2 && a.starts_with('-') && a[1..].bytes().all(|b| b.is_ascii_digit()) { norm.push("-n".into()); norm.push(a[1..].into()); }
        else { norm.push(a.clone()); }
    }
    let p = spec.parse(&norm)?;
    check_misplaced_global(p.pre_sep_pos(), spec.name)?;
    let (n, ln, paths, mut all_json) = (p.num_or("-n", 20usize)?, p.has("--line-numbers"), p.pos(), Vec::new());
    if paths.is_empty() { return Err(ApiError::usage(format!("usage: hush {} [-n N | -N] [--line-numbers] <file> [...]", spec.name))); }
    for raw_p in paths {
        let content = String::from_utf8_lossy(&read_text_file_bounded(&ctx.resolve_path(raw_p)?)?).into_owned();
        let (out, meta) = apply_view(&content, &ViewOptions { mode: spec.name.into(), lines: n, line_numbers: ln, ..Default::default() })?;
        let val = json!({ "path": raw_p, "start_line": meta["start_line"], "end_line": meta["end_line"], "total_lines": meta["total_lines"], "lines": meta["lines"], "content": out });
        if ctx.opts.json_mode { all_json.push(val); } else {
            if paths.len() > 1 { println!("=== {} ===", raw_p); }
            emit_builtin_output(ctx, &format!("{} {}", spec.name, raw_p), &out, &val);
        }
    }
    if ctx.opts.json_mode { emit_json_one_or_many(ctx, &all_json); }
    Ok(0)
}

fn cmd_write(ctx: &ExecContext, args: &[String]) -> Result<i32, ApiError> {
    ctx.check_readonly("write")?;
    let p = CMD_WRITE.parse(args)?;
    check_misplaced_global(p.pre_sep_pos(), "write")?;
    let pos = p.pos();
    if pos.len() != 1 { return Err(ApiError::usage(format!("write: expected 1 target path, got {} ({:?})", pos.len(), pos))); }
    let local_unesc = p.has("--unescape") && !ctx.opts.unescape;
    let body = match p.str_opt("--content") {
        Some(c) => if local_unesc { args::unescape_unicode(c) } else { c.to_string() },
        None => {
            let s = read_stdin_utf8(ctx, local_unesc)?;
            if s.is_empty() && !p.has("--allow-empty") { return Err(ApiError::usage("write: stdin is empty (refusing to write 0 bytes; pass --content TEXT or --allow-empty)")); }
            s
        }
    };
    let body = normalize_write_eol(ctx, &pos[0], body, p.str_or("--eol", "keep"))?;
    let val = write_file_atomic(ctx, &pos[0], &body, p.str_opt("--sha256"), p.has("--backup"))?;
    let out = format_write_summary(&pos[0], &val);
    record_stat_ext("write", out.len(), out.len(), "builtin", 0, "cli", 0);
    emit_text_or_json(ctx, &out, &val)
}

fn cmd_edit(ctx: &ExecContext, args: &[String]) -> Result<i32, ApiError> {
    let p = CMD_EDIT.parse(args)?;
    check_misplaced_global(p.pre_sep_pos(), "edit")?;
    let pos = p.pos();
    if pos.len() != 1 { return Err(ApiError::usage(format!("edit: expected 1 target path, got {} ({:?})", pos.len(), pos))); }
    let (sha, dry_run, backup) = (p.str_opt("--sha256"), p.has("--dry-run"), p.has("--backup"));
    let local_unesc = p.has("--unescape") && !ctx.opts.unescape;
    let dec = |s: &str| if local_unesc { args::unescape_unicode(s) } else { s.to_string() };
    let val = match p.str_or("--mode", "replace").to_ascii_lowercase().as_str() {
        "replace" => edit_file_replace(ctx, &pos[0], &dec(p.str_or("--old-text", "")), &dec(p.str_or("--new-text", "")), p.has("--all"), sha, dry_run, backup)?,
        "lines" => edit_file_lines(ctx, &pos[0], p.num_or("--start-line", 0)?, p.num_or("--end-line", 0)?, &dec(p.str_or("--content", "")), sha, dry_run, backup)?,
        _ => return Err(ApiError::usage("edit --mode must be replace or lines")),
    };
    let diff_len = val["diff"].as_str().map(|s| s.len()).unwrap_or(0);
    let edit_files = val["path"].as_str().filter(|s| !s.is_empty()).map(|s| vec![s.to_string()]).unwrap_or_default();
    record_stat_full("edit", diff_len, diff_len, "builtin", 0, "cli", 0, "edit", edit_files);
    if ctx.opts.json_mode { ctx.emit_json(&val); return Ok(0); }
    if !p.has("--quiet") {
        if val["dry_run"].as_bool() == Some(true) { println!("dry_run=true (no file written)"); }
        let diff = val["diff"].as_str().unwrap_or("");
        if p.has("--stat") {
            let add = diff.lines().filter(|l| l.starts_with('+') && !l.starts_with("+++")).count();
            let del = diff.lines().filter(|l| l.starts_with('-') && !l.starts_with("---")).count();
            println!("{}: +{} -{} lines (sha256={})", pos[0], add, del, val["sha256"].as_str().unwrap_or(""));
        } else if !diff.is_empty() { print!("{}", diff); } else { println!("no changes"); }
    }
    Ok(0)
}

fn cmd_rm_or_mkdir(ctx: &ExecContext, args: &[String], is_rm: bool) -> Result<i32, ApiError> {
    let p = if is_rm { CMD_RM.parse(args)? } else { CMD_MKDIR.parse(args)? };
    if p.pos().is_empty() { return Err(ApiError::usage(format!("usage: hush {} <path> [path...]", if is_rm { "rm" } else { "mkdir" }))); }
    let mut results = Vec::new();
    for t in p.pos() {
        let val = if is_rm { delete_path(ctx, t)? } else { mkdir_path(ctx, t)? };
        if !ctx.opts.json_mode { println!("{}: {}", if is_rm { "removed" } else { "created" }, val["path"].as_str().unwrap_or(t)); }
        results.push(val);
    }
    if ctx.opts.json_mode { emit_json_one_or_many(ctx, &results); }
    record_stat_ext(if is_rm { "rm" } else { "mkdir" }, 0, 0, "builtin", 0, "cli", 0);
    Ok(0)
}

fn cmd_batch(ctx: &ExecContext, args: &[String]) -> Result<i32, ApiError> {
    let p = CMD_BATCH.parse(args)?;
    let mut lc = ctx.clone();
    if p.has("--full") { lc.opts.full_output = true; }
    if p.has("--json") { lc.opts.json_mode = true; }
    if let Some(mc) = p.num_opt("--max-chars")? { lc.opts.max_chars = mc; }
    let local_unesc = p.has("--unescape") && !ctx.opts.unescape;
    let input = if !p.pos().is_empty() {
        let joined = p.pos().join("\n");
        if local_unesc { args::unescape_unicode(&joined) } else { joined }
    } else if has_stdin(ctx) {
        read_stdin_utf8(ctx, local_unesc)?
    } else {
        return Err(ApiError::usage("batch requires step arguments or piped stdin"));
    };
    let (t, v, ok) = execute_batch_opts(&lc, &input, p.has("--parallel"), None)?;
    emit_text_or_json(&lc, &t, &v)?;
    Ok(if ok { 0 } else { 1 })
}

fn cmd_filter(ctx: &ExecContext, args: &[String]) -> Result<i32, ApiError> {
    let sub = args.first().ok_or_else(|| ApiError::usage("usage: hush filter <test|install> <script.js> [flags]"))?;
    let (cwd, p) = (ctx.resolve_cwd()?, CMD_FILTER.parse(&args[1..])?);
    let script = p.pos().first().map(|s| s.as_str()).unwrap_or("");
    if script.is_empty() { return Err(ApiError::usage(format!("usage: hush filter {} <script.js> [flags]", sub))); }
    let script_path = ctx.resolve_path(script)?;
    let (t, v) = match sub.as_str() {
        "test" => {
            let input_file = p.str_or("-i", "");
            let raw = if !input_file.is_empty() { std::fs::read_to_string(ctx.resolve_path(input_file)?)? }
                else if has_stdin(ctx) { read_stdin_utf8(ctx, false)? } else { String::new() };
            cmd_filter_test(&script_path, p.str_or("--cmd", ""), p.num_or("--exit", 0)?, &raw, &cwd)?
        }
        "install" => cmd_filter_install(&script_path, p.has("--local"), &cwd)?,
        other => return Err(ApiError::usage(format!("unknown filter subcommand '{}' (expected test|install)", other))),
    };
    emit_text_or_json(ctx, &t, &v)
}

pub fn run_wrapped_shell(ctx: &ExecContext, args: &[String]) -> i32 {
    let shell = resolve_shell(&ctx.opts.shell);
    let command_text = build_command_string(args, &shell);
    let req = ShellExecRequest { command: command_text.clone(), shell: Some(shell.clone()), cwd: None, env: HashMap::new(), timeout_sec: None };
    if shell == "direct" && !ctx.opts.json_mode {
        let chain = match exec_direct_chain(ctx, &req, None) { Ok(c) => c, Err(e) => return ctx.fail_error(&e) };
        if chain.total_steps > 1 {
            let formatted = format_direct_chain_output(ctx, &chain, "cli", true);
            if !formatted.is_empty() {
                print!("{}", formatted);
                if !formatted.ends_with('\n') { println!(); }
            }
            return chain.exit_code;
        }
        if let Some(st) = chain.steps.first() {
            let processed = process_output(OutputRequest {
                command: &st.raw,
                stdout: &st.stdout,
                stderr: &st.stderr,
                cwd: &chain.cwd,
                exit_code: st.exit_code,
                duration_ms: st.duration_ms,
                builtin: st.is_builtin,
                opts: &ctx.opts,
                source_tag: "cli",
                record_stats: true,
            });
            if !processed.text.is_empty() {
                print!("{}", processed.text);
                if !processed.text.ends_with('\n') { println!(); }
            } else if st.exit_code != 0 {
                eprintln!("[exit={}] {}", st.exit_code, processed.summary);
            }
            return st.exit_code;
        }
        return chain.exit_code;
    }
    let mut data = match exec_shell_raw(ctx, &req, None) { Ok(d) => d, Err(e) => return ctx.fail_error(&e) };
    let exit_code = data.get("exit_code").and_then(|v| v.as_i64()).unwrap_or(1) as i32;
    let duration_ms = data.get("duration_ms").and_then(|v| v.as_i64()).unwrap_or(0);
    let processed = process_output(OutputRequest {
        command: &command_text,
        stdout: data.get("stdout").and_then(|v| v.as_str()).unwrap_or(""),
        stderr: data.get("stderr").and_then(|v| v.as_str()).unwrap_or(""),
        cwd: data.get("cwd").and_then(|v| v.as_str()).unwrap_or(""),
        exit_code, duration_ms, builtin: false, opts: &ctx.opts, source_tag: "cli", record_stats: true,
    });
    if ctx.opts.json_mode {
        data.insert("denoised".into(), json!(processed.filter_name != "raw"));
        data.insert("filter".into(), json!(processed.filter_name));
        data.insert("summary".into(), json!(processed.summary));
        data.insert("output".into(), json!(processed.text));
        data.insert("truncated".into(), json!(processed.truncated));
        if !processed.history_id.is_empty() { data.insert("history_id".into(), json!(processed.history_id)); }
        ctx.emit_json(&Value::Object(data));
    } else if !processed.text.is_empty() {
        print!("{}", processed.text);
        if !processed.text.ends_with('\n') { println!(); }
    } else if exit_code != 0 { eprintln!("[exit={}] {}", exit_code, processed.summary); }
    exit_code
}
