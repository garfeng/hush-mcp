use crate::args::{self, check_misplaced_global, parse_bool_inline, CMD_EDIT, CMD_FILTER, CMD_INIT, CMD_WRITE};
use crate::denoise::{process_output, OutputRequest};
use crate::error::{parse_num_flag, ApiError};
use crate::fs_ops::{edit_file_lines, edit_file_replace, format_write_summary, normalize_write_eol, write_file_atomic};
use crate::init::run_init;
use crate::jsfilter::{cmd_filter_install, cmd_filter_test};
use crate::shell::{
    build_command_string, direct_chain_to_raw_map, exec_builtin_command, exec_direct_argv,
    exec_direct_chain, exec_shell_raw, render_direct_chain_output, resolve_shell, ShellExecRequest,
};
use crate::stats::{record_stat_ext, record_stat_full};
use crate::types::{ExecContext, GlobalOptions, CLI_NAME, CLI_VERSION};
use crate::view::parse_view_spec;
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
    match cmd {
        "version" | "-v" | "--version" => {
            let ed = if cfg!(feature = "mcp-http") { "http" } else { "stdio" };
            return emit_text_or_json(ctx, &format!("{} {} ({})\n", CLI_NAME, CLI_VERSION, ed), &json!({ "name": CLI_NAME, "version": CLI_VERSION, "edition": ed }));
        }
        "agent-guide" => { print!("{}", AGENT_USAGE_MD); return Ok(0); }
        "write" => return cmd_write(ctx, sub),
        "edit" => return cmd_edit(ctx, sub),
        "init" => {
            let p = CMD_INIT.parse(sub)?;
            let (t, v) = run_init(ctx, p.has("--dry-run"))?;
            return emit_text_or_json(ctx, &t, &v);
        }
        "filter" => return cmd_filter(ctx, sub),
        "mcp" => return Ok(crate::mcp::run_mcp_cli(ctx, sub)),
        "exec" | "run" => {
            if sub.is_empty() { return Err(ApiError::usage("usage: hush run <command...>")); }
            return Ok(run_wrapped_shell(ctx, sub));
        }
        _ => {}
    }
    let normalized = if matches!(cmd, "-h" | "--help") { "help" } else { cmd };
    let stdin_buf = if normalized == "feedback"
        && sub.iter().all(|a| a == "--unescape")
        && has_stdin(ctx)
    {
        read_stdin_utf8(ctx, false)?.into_bytes()
    } else {
        Vec::new()
    };
    if let Some(res) = exec_builtin_command(ctx, normalized, sub, &stdin_buf, false) {
        let (t, v) = res?;
        return match normalized {
            "help" => { print!("{}", t); Ok(0) }
            "status" | "health" | "feedback" => emit_text_or_json(ctx, &t, &v),
            "stats" => {
                let mut lc = ctx.clone();
                if sub.iter().any(|a| a == "--json") { lc.opts.json_mode = true; }
                emit_text_or_json(&lc, &t, &v)
            }
            "rm" | "mkdir" | "cp" | "mv" | "history" => {
                let bytes = if matches!(normalized, "rm" | "mkdir") { 0 } else { t.len() };
                record_stat_ext(normalized, bytes, bytes, "builtin", 0, "cli", 0);
                emit_text_or_json(ctx, &t, &v)
            }
            _ => Ok(emit_builtin_output(ctx, &fmt_cmd(normalized, sub), &t, &v)),
        };
    }
    Ok(run_wrapped_shell(ctx, rest))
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
            println!("{}: +{} -{} lines", pos[0], add, del);
        } else if !diff.is_empty() { print!("{}", diff); } else { println!("no changes"); }
    }
    Ok(0)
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
    let mut data = if shell == "direct" {
        let chain_res = if args.len() > 1 {
            exec_direct_argv(ctx, args, false, None, &HashMap::new(), None, None)
        } else {
            exec_direct_chain(ctx, &req, None)
        };
        let chain = match chain_res { Ok(c) => c, Err(e) => return ctx.fail_error(&e) };
        if !ctx.opts.json_mode {
            let (text, summary) = render_direct_chain_output(ctx, &chain, "cli", false);
            if !text.is_empty() {
                print!("{}", text);
                if !text.ends_with('\n') { println!(); }
            } else if chain.exit_code != 0 && !summary.is_empty() {
                eprintln!("[exit={}] {}", chain.exit_code, summary);
            }
            return chain.exit_code;
        }
        direct_chain_to_raw_map(&chain)
    } else {
        match exec_shell_raw(ctx, &req, None) { Ok(d) => d, Err(e) => return ctx.fail_error(&e) }
    };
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
