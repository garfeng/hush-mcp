//! Property-based tests turning EVERY historical bug fix (git history) and EVERY
//! newly discovered counterexample into randomized, deterministic invariants.
//!
//! Zero external crate dependencies: self-contained SplitMix64 PRNG + generators +
//! deterministic seed reporting (`LSH_PROP_SEED=<u64>` to replay any seed).

use lsh::args::{CMD_CAT, CMD_EDIT, CMD_FIND, CMD_GREP, CMD_WRITE};
use lsh::batch_dsl::{parse_batch_input, parse_dsl_line, split_dsl_words};
use lsh::chunks::{clamp_chars_head_tail, format_grep_hunks, format_hunks};
use lsh::cli::parse_global_options;
use lsh::denoise::{normalize_cr_overwrites, strip_ansi};
use lsh::fs_ops::{
    delete_path, edit_file_lines, edit_file_replace, glob_match, parse_path_line_slice,
    unified_line_diff, write_file_atomic,
};
use lsh::history::{
    cleanup_old_history_now, is_valid_history_id, new_random_history_id, save_history_full,
    truncate_head_tail,
};
use lsh::init::{merge_rule_card, run_init};
use lsh::jsfilter::{run_js_filters, JsFilterInput};
use lsh::sandbox::{
    clean_path, is_path_within_root, validate_sandbox_path, validate_unified_diff_paths,
    McpExecPolicy,
};
use lsh::shell::{build_command_string, exec_shell_raw, ShellExecRequest};
use lsh::stats::{format_bytes_signed, format_tokens_signed};
use lsh::types::{ExecContext, GlobalOptions};
use lsh::view::LineMatcher;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

// ============================================================================
// Deterministic SplitMix64 PRNG & Generators
// ============================================================================

struct Rng(u64);

impl Rng {
    fn from_env(salt: u64) -> Self {
        let base = std::env::var("LSH_PROP_SEED")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0x517C_C1B7_2722_0A95);
        Self(base ^ salt.wrapping_mul(0x9E37_79B9_7F4A_7C15))
    }
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn range(&mut self, max_excl: usize) -> usize {
        if max_excl <= 1 { 0 } else { (self.next_u64() as usize) % max_excl }
    }
    fn bool(&mut self) -> bool { self.next_u64() & 1 == 1 }
    fn pick<'a, T>(&mut self, slice: &'a [T]) -> &'a T { &slice[self.range(slice.len())] }
    fn ascii_word(&mut self, min_len: usize, max_len: usize) -> String {
        const ALPHA: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_-";
        let len = min_len + self.range(max_len.saturating_sub(min_len) + 1);
        (0..len).map(|_| *self.pick(ALPHA) as char).collect()
    }
    fn noisy_text(&mut self, max_lines: usize) -> String {
        const CHUNKS: &[&str] = &[
            "ok ", "err ", "foo", "bar", "123", " ", "\t", "中文", "🦀",
            "\x1b[31m", "\x1b[0m", "\x1b[38:2:255:128:0m", "\x1b]0;title\x07",
            "\x1b(B", "\r", "\r\n", "\n", "   ", "Compiling crate v1.0",
        ];
        let n = 1 + self.range(max_lines.max(1));
        let mut s = String::new();
        for _ in 0..n {
            for _ in 0..(1 + self.range(5)) { s.push_str(self.pick(CHUNKS)); }
            s.push('\n');
        }
        s
    }
}

fn make_temp_dir(prefix: &str) -> PathBuf {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let dir = std::env::temp_dir().join(format!("lsh_prop_{}_{}_{}", prefix, std::process::id(), nanos));
    fs::create_dir_all(&dir).unwrap();
    dir
}

// ============================================================================
// 1. Path Normalization & Sandbox Containment Properties
// ============================================================================

#[test]
fn prop_clean_path_idempotent_and_preserves_leading_parents() {
    let mut rng = Rng::from_env(1);
    let segs = ["a", "b", "c", ".", "..", "dir_1", "sub-2"];
    for _ in 0..400 {
        let is_abs = rng.bool();
        let count = 1 + rng.range(10);
        let mut raw = if is_abs { "/".to_string() } else { String::new() };
        for j in 0..count {
            if j > 0 { raw.push(if rng.bool() { '/' } else { '\\' }); }
            raw.push_str(rng.pick(&segs));
        }
        let c1 = clean_path(&PathBuf::from(&raw));
        let c2 = clean_path(&c1);
        assert_eq!(c1, c2, "clean_path not idempotent on {:?}", raw);
        for comp in c1.components() {
            if c1 != Path::new(".") {
                assert!(!matches!(comp, std::path::Component::CurDir), "CurDir remained in {:?} -> {:?}", raw, c1);
            }
            if is_abs {
                assert!(!matches!(comp, std::path::Component::ParentDir), "ParentDir escaped root in {:?} -> {:?}", raw, c1);
            }
        }
    }
    assert_eq!(clean_path(Path::new("../..")), PathBuf::from("../.."));
    assert_eq!(clean_path(Path::new("../../a/b/..")), PathBuf::from("../../a"));
    assert_eq!(clean_path(Path::new("/..")), PathBuf::from("/"));
}

#[test]
fn prop_sandbox_path_containment() {
    let root = make_temp_dir("sb_prop");
    let mut rng = Rng::from_env(2);
    for _ in 0..200 {
        let depth = 1 + rng.range(5);
        let rel: PathBuf = (0..depth).map(|_| rng.ascii_word(1, 8)).collect();
        let inside = root.join(&rel);
        let validated = validate_sandbox_path(&root, &inside).expect("valid inside path must pass");
        assert!(is_path_within_root(&root, &validated));

        let mut escape = root.clone();
        for _ in 0..(depth + 2) { escape.push(".."); }
        escape.push(rng.ascii_word(2, 8));
        assert!(validate_sandbox_path(&root, &escape).is_err(), "escape {:?} was NOT blocked", escape);
    }
    let mut ctx = ExecContext::new(GlobalOptions::default());
    ctx.opts.cwd = root.display().to_string();
    ctx.sandbox_root = Some(root.clone());
    assert!(delete_path(&ctx, ".").is_err());
    assert!(delete_path(&ctx, &root.display().to_string()).is_err());
    let _ = fs::remove_dir_all(&root);
}

// ============================================================================
// 2. Unified Diff Path Validation Properties (Octal/Hex/Symlink/Hunk Body)
// ============================================================================

#[test]
fn prop_diff_validator_blocks_escapes_and_allows_safe_hunks() {
    let root = make_temp_dir("diff_prop");
    let mut rng = Rng::from_env(3);

    let evil_headers = [
        "--- \"a/\\056\\056/evil.txt\"\n+++ \"b/\\056\\056/evil.txt\"\n@@ -1 +1 @@\n-a\n+b\n",
        "--- \"a/\\x2e\\x2e/evil.txt\"\n+++ \"b/\\x2e\\x2e/evil.txt\"\n@@ -1 +1 @@\n-a\n+b\n",
        "diff --git a/link b/link\nnew file mode 120000\n--- /dev/null\n+++ b/link\n@@ -0,0 +1 @@\n+/etc/passwd\n",
        "diff --git a/foo b/foo\nnew mode 120000\n--- a/foo\n+++ b/foo\n@@ -1 +1 @@\n-x\n+y\n",
        "--- a/../outside.txt\n+++ b/../outside.txt\n@@ -1 +1 @@\n-x\n+y\n",
        "--- /etc/passwd\n+++ /etc/passwd\n@@ -1 +1 @@\n-x\n+y\n",
    ];
    for diff in evil_headers {
        assert!(validate_unified_diff_paths(&root, &root, diff, 1).is_err(), "evil diff was allowed:\n{}", diff);
    }

    for _ in 0..150 {
        let dir = rng.ascii_word(2, 8);
        let file = format!("{}.rs", rng.ascii_word(2, 8));
        let path_with_space = if rng.bool() { format!("{} {}", dir, file) } else { format!("{}/{}", dir, file) };
        let diff = format!(
            "diff --git \"a/{p}\" \"b/{p}\"\n--- \"a/{p}\"\n+++ \"b/{p}\"\n@@ -1,3 +1,3 @@\n context\n--- /etc/passwd in hunk body\n+++ /outside in hunk body\n-old\n+new\n",
            p = path_with_space
        );
        validate_unified_diff_paths(&root, &root, &diff, 1)
            .unwrap_or_else(|e| panic!("safe diff with hunk-body --- rejected: {} (diff={})", e, diff));
    }
    let _ = fs::remove_dir_all(&root);
}

// ============================================================================
// 3. Exec Policy Chaining, Obfuscation, Wrapper & Regex-Allow Properties
// ============================================================================

#[test]
fn prop_exec_policy_blocks_all_bypasses() {
    let mut rng = Rng::from_env(4);
    let policy_deny = McpExecPolicy::new(vec![], vec!["rm".into(), "curl".into()]);
    let policy_allow_regex = McpExecPolicy::new(vec!["^echo\\b".into()], vec![]);

    let separators = [";", "&&", "||", "|", "\n"];
    let wrappers = ["", "FOO=1 ", "A=1 B=2 ", "env ", "command ", "exec ", "nohup ", "sudo "];
    let obfuscations = ["rm", "r\\m", "r'm'", "r\"m\"", "r^m", "r`m", "&\"rm\"", "&'rm'", "/bin/rm", "C:\\bin\\rm.exe"];

    for _ in 0..300 {
        let safe = format!("echo {}", rng.ascii_word(1, 10));
        let sep = rng.pick(&separators);
        let wrap = rng.pick(&wrappers);
        let obf = rng.pick(&obfuscations);
        let cmd = format!("{} {} {}{} -rf /", safe, sep, wrap, obf);

        assert!(policy_deny.check_command(&cmd).is_err(), "deny bypass succeeded: {:?}", cmd);
        assert!(policy_allow_regex.check_command(&cmd).is_err(), "regex allow bypass succeeded: {:?}", cmd);
    }

    let tricky = [
        "echo $(rm -rf /)",
        "echo `rm -rf /`",
        "cat <(rm -rf /)",
        "tee >(rm -rf /)",
        "{ rm -rf /; }",
        "(rm -rf /)",
        "echo \"foo\\\"; rm -rf /",
    ];
    for c in tricky {
        assert!(policy_deny.check_command(c).is_err(), "tricky deny bypass: {:?}", c);
        assert!(policy_allow_regex.check_command(c).is_err(), "tricky regex allow bypass: {:?}", c);
    }

    assert!(policy_deny.check_command("echo \"hello; rm inside quotes\"").is_ok());
    assert!(policy_allow_regex.check_command("echo hello_world").is_ok());
}

// ============================================================================
// 4. ANSI Strip & Carriage-Return Overwrite Properties
// ============================================================================

#[test]
fn prop_ansi_and_cr_overwrite_idempotent_and_clean() {
    let mut rng = Rng::from_env(5);
    for _ in 0..300 {
        let raw = rng.noisy_text(12);
        let s1 = strip_ansi(&raw);
        let s2 = strip_ansi(&s1);
        assert_eq!(s1, s2, "strip_ansi not idempotent on {:?}", raw);
        assert!(!s1.contains('\x1b'), "ESC leaked in strip_ansi({:?}) -> {:?}", raw, s1);

        let n1 = normalize_cr_overwrites(&s1);
        let n2 = normalize_cr_overwrites(&n1);
        assert_eq!(n1, n2, "normalize_cr_overwrites not idempotent");
        assert!(!n1.contains('\r'), "CR leaked in {:?}", n1);
    }
    assert_eq!(normalize_cr_overwrites("loading 100%\r            \ndone\n"), "\ndone\n");
    assert_eq!(normalize_cr_overwrites("line1\r\nline2\r\n"), "line1\nline2\n");
}

// ============================================================================
// 5. Output Budget & Grep Hunk Bounds Properties (Commit 314168e + OOB fix)
// ============================================================================

#[test]
fn prop_chunk_budget_strictly_bounded_and_grep_never_panics() {
    let mut rng = Rng::from_env(6);
    for _ in 0..300 {
        let n_lines = rng.range(40);
        let lines: Vec<String> = (0..n_lines).map(|i| format!("line {} {}", i, rng.ascii_word(0, 25))).collect();
        let refs: Vec<&str> = lines.iter().map(|s| s.as_str()).collect();
        let max_chars = 1 + rng.range(400);

        // Build random disjoint/sorted (1-based line_no, text) items for format_hunks
        let mut items: Vec<(usize, String)> = Vec::new();
        for (i, line) in lines.iter().enumerate() {
            if rng.bool() { items.push((i + 1, line.clone())); }
        }
        let (out, _) = format_hunks(&items, n_lines, max_chars);
        assert!(
            out.chars().count() <= max_chars,
            "format_hunks exceeded budget: len={} > max_chars={}",
            out.chars().count(),
            max_chars
        );

        let joined = lines.join("\n");
        let (trunc, _) = truncate_head_tail(&joined, max_chars);
        assert!(
            trunc.chars().count() <= max_chars,
            "truncate_head_tail exceeded budget: len={} > max_chars={}",
            trunc.chars().count(),
            max_chars
        );
        let clamped = clamp_chars_head_tail(&joined, max_chars);
        assert!(
            clamped.chars().count() <= max_chars,
            "clamp_chars_head_tail exceeded budget: len={} > max_chars={}",
            clamped.chars().count(),
            max_chars
        );

        // format_grep_hunks NEVER panics even with OOB, unsorted, duplicate hits & huge context
        let mut hits = Vec::new();
        for _ in 0..rng.range(12) { hits.push(rng.range(n_lines + 10)); }
        let grep_out = format_grep_hunks(Some("f.rs"), &refs, &hits, rng.range(10), rng.range(10), rng.bool());
        if hits.iter().all(|&h| h >= n_lines) { assert!(grep_out.is_empty()); }
    }
}

// ============================================================================
// 6. Edit Atomicity, Encoding, CRLF & Native Diff Properties (Commits 105c4d5, 709dbad)
// ============================================================================

#[test]
fn prop_edit_and_native_diff_invariants() {
    let dir = make_temp_dir("edit_prop");
    let mut rng = Rng::from_env(7);
    let mut ctx = ExecContext::new(GlobalOptions::default());
    ctx.opts.cwd = dir.display().to_string();

    let p = dir.join("sample.txt");
    fs::write(&p, "hello\nworld\n").unwrap();
    assert!(edit_file_replace(&ctx, "sample.txt", "", "x", false, None, false, false).is_err());

    let bin = dir.join("bin.dat");
    fs::write(&bin, [0x61, 0x00, 0x62]).unwrap();
    assert!(edit_file_replace(&ctx, "bin.dat", "a", "x", false, None, false, false).is_err());
    let bad_utf8 = dir.join("bad.txt");
    fs::write(&bad_utf8, [0xFF, 0xFE, 0x80, 0x81]).unwrap();
    assert!(edit_file_lines(&ctx, "bad.txt", 1, 1, "x", None, false, false).is_err());

    // Sole-line deletion must yield empty file, never stray `\n`
    fs::write(&p, "only_line\n").unwrap();
    edit_file_lines(&ctx, "sample.txt", 1, 1, "", None, false, false).unwrap();
    assert_eq!(fs::read_to_string(&p).unwrap(), "");

    // expected_sha256 on nonexistent file MUST fail with HASH_MISMATCH
    let missing_err = write_file_atomic(&ctx, "does_not_exist.txt", "abc", Some("deadbeef"), false).unwrap_err();
    assert_eq!(missing_err.code, "HASH_MISMATCH");

    for _ in 0..200 {
        let eol = if rng.bool() { "\r\n" } else { "\n" };
        let n1 = 1 + rng.range(12);
        let n2 = 1 + rng.range(12);
        let a_lines: Vec<String> = (0..n1).map(|_| rng.ascii_word(1, 8)).collect();
        let b_lines: Vec<String> = (0..n2).map(|_| rng.ascii_word(1, 8)).collect();
        let a = format!("{}{}", a_lines.join(eol), eol);
        let b = format!("{}{}", b_lines.join(eol), eol);

        assert!(unified_line_diff(&a, &a, 2).is_empty());
        let d = unified_line_diff(&a, &b, rng.range(4));
        if a_lines == b_lines {
            assert!(d.is_empty());
        } else {
            assert!(d.starts_with("@@ "), "expected hunk header, got: {:?}", d);
        }
    }
    let _ = fs::remove_dir_all(&dir);
}

// ============================================================================
// 7. Path Line Slice, Glob & LineMatcher Properties
// ============================================================================

#[test]
fn prop_path_slice_glob_and_line_matcher() {
    let mut rng = Rng::from_env(8);
    for _ in 0..200 {
        let fname = rng.ascii_word(1, 10);
        let s = 1 + rng.range(500);
        let e = s + rng.range(500);
        let spec = format!("{}:{}-{}", fname, s, e);
        assert_eq!(parse_path_line_slice(&spec), (fname.as_str(), Some(s), Some(e)));

        if e > s {
            let rev = format!("{}:{}-{}", fname, e, s);
            assert_eq!(parse_path_line_slice(&rev), (rev.as_str(), None, None));
        }

        let win = format!("C:\\{}", fname);
        assert_eq!(parse_path_line_slice(&win), (win.as_str(), None, None));

        // Malformed regex syntax MUST NEVER panic in LineMatcher and must match exact literal substring
        let pat = format!("[({{}}*+\\{}", rng.ascii_word(1, 5));
        let m = LineMatcher::new(&pat, rng.bool(), false);
        assert!(m.is_match(&format!("prefix {} suffix", pat)));

        assert!(glob_match(&fname, &fname));
        assert!(glob_match("*", &fname));
    }
}

// ============================================================================
// 8. Init Safe Merge Idempotence, Fence Safety & UTF-16 Properties
// ============================================================================

#[test]
fn prop_init_merge_idempotent_fence_safe_and_utf16_strict() {
    let mut rng = Rng::from_env(9);
    for _ in 0..100 {
        let before = format!("# Project {}\nSome notes {}\n", rng.ascii_word(2, 8), rng.ascii_word(3, 12));
        let fenced = "```markdown\n<!-- LSH_START -->\nfake example inside fence\n<!-- LSH_END -->\n```\n";
        let after = format!("## Section {}\nKeep this {}\n", rng.ascii_word(2, 8), rng.ascii_word(3, 12));
        let doc = format!("{}\n{}\n{}", before, fenced, after);

        let m1 = merge_rule_card(&doc, "");
        let m2 = merge_rule_card(&m1, "");
        assert_eq!(m1, m2, "merge_rule_card is not idempotent!");
        assert!(m1.contains("fake example inside fence"), "fenced marker clobbered!");
        assert!(m1.contains(after.trim()), "trailing section lost!");
    }

    let dir = make_temp_dir("init_utf16");
    let target = dir.join("AGENTS.md");
    fs::write(&target, [0xFF, 0xFE, 0x41, 0x00, 0x42]).unwrap();
    let mut ctx = ExecContext::new(GlobalOptions::default());
    ctx.opts.cwd = dir.display().to_string();
    assert!(run_init(&ctx, "codex", false).is_err(), "truncated UTF-16 must fail");
    assert_eq!(fs::read(&target).unwrap(), vec![0xFF, 0xFE, 0x41, 0x00, 0x42]);
    let _ = fs::remove_dir_all(&dir);
}

// ============================================================================
// 9. CLI Args, Global Options & Batch DSL Unified Schema Properties
// ============================================================================

#[test]
fn prop_args_global_flags_and_batch_dsl() {
    let mut rng = Rng::from_env(10);
    for _ in 0..150 {
        let pat = rng.ascii_word(1, 10);
        let p = CMD_GREP.parse(&["--ignore-case=false".into(), pat.clone()]).unwrap();
        assert!(!p.has("-i"));
        assert_eq!(p.pos(), &[pat.clone()]);

        assert!(!CMD_EDIT.wants_help(&["--old".into(), "-h".into(), "f.rs".into()]));
        assert!(!CMD_GREP.wants_help(&["--".into(), "--help".into()]));
        assert!(CMD_GREP.wants_help(&["-i".into(), "--help".into()]));

        let pg = CMD_GREP.parse(&["--".into(), "--json".into(), "src".into()]).unwrap();
        assert!(pg.pre_sep_pos().is_empty());
        assert_eq!(pg.pos(), &["--json".to_string(), "src".to_string()]);

        let (gopts, rest, _) = parse_global_options(&[
            "-i".into(), "-F".into(), "--view-limit".into(), "7".into(),
            "--view".into(), format!("grep:{}", pat), "cat".into(),
        ]).unwrap();
        assert!(gopts.view.ignore_case && gopts.view.fixed && gopts.view.limit == 7);
        assert_eq!(gopts.view.mode, "grep");
        assert_eq!(gopts.view.pattern, pat);
        assert_eq!(rest, vec!["cat".to_string()]);
    }

    let step_f = parse_dsl_line("@find -t f -d 3 *.rs src").unwrap();
    assert_eq!(step_f.kind, "file");
    assert_eq!(step_f.depth, 3);
    assert_eq!(parse_dsl_line("@find -t d src").unwrap().kind, "dir");
    assert_eq!(split_dsl_words("a \"\" b ''"), vec!["a", "", "b", ""]);
    assert!(parse_batch_input("@find -d notanumber .").is_err());
    assert!(!CMD_CAT.parse(&["--line-numbers=false".into(), "a.rs".into()]).unwrap().has("-n"));
    assert!(!CMD_WRITE.parse(&["--backup=false".into(), "a.rs".into()]).unwrap().has("--backup"));
    assert!(!CMD_FIND.parse(&["-t".into(), "f".into()]).unwrap().str_or("-t", "").is_empty());
}

// ============================================================================
// 10. History, Stats, Shell Allowlist & Native Embedded Filter Properties
// ============================================================================

#[test]
fn prop_history_stats_shell_and_native_filters() {
    let mut rng = Rng::from_env(11);
    let hdir = make_temp_dir("hist_prop");
    let bystander = hdir.join("keep_me.txt");
    fs::write(&bystander, "important").unwrap();

    for _ in 0..100 {
        let id = new_random_history_id();
        assert_eq!(id.len(), 22);
        assert!(is_valid_history_id(&id));
    }
    let (_saved_id, saved_path) = save_history_full(&hdir, "p\r100%\r\x1b[32mok\x1b[0m\n", "echo hi", "req-1").unwrap();
    let stored = fs::read_to_string(&saved_path).unwrap();
    assert!(!stored.contains('\x1b') && !stored.contains('\r') && stored.contains("ok"));
    cleanup_old_history_now(&hdir, 1, 1);
    assert!(bystander.exists(), "cleanup_old_history_now deleted non-history file!");
    let _ = fs::remove_dir_all(&hdir);

    for _ in 0..200 {
        let n = (rng.next_u64() % 100_000_000) as i64;
        if n > 0 {
            assert_eq!(format_bytes_signed(-n), format!("-{}", format_bytes_signed(n)));
            assert_eq!(format_tokens_signed(-n), format!("-{}", format_tokens_signed(n)));
        }
    }

    let exec_ctx = ExecContext::new(GlobalOptions::default());
    for bad in ["python3", "perl", "ruby", "/bin/cat", "notepad.exe", "node"] {
        let req = ShellExecRequest {
            command: "echo hi".into(), shell: Some(bad.into()),
            cwd: None, env: std::collections::HashMap::new(), timeout_sec: Some(5),
        };
        assert!(exec_shell_raw(&exec_ctx, &req, None).is_err(), "non-shell '{}' was accepted by exec_shell_raw!", bad);
    }
    for _ in 0..100 {
        let args = vec!["echo".to_string(), format!("{} {}", rng.ascii_word(1, 6), rng.ascii_word(1, 6))];
        for sh in ["bash", "sh", "pwsh", "cmd"] {
            assert!(!build_command_string(&args, sh).is_empty());
        }
    }

    // Native Rust embedded filters NEVER panic on randomized noisy outputs & respect max_chars
    let empty_cwd = make_temp_dir("native_filter_cwd");
    let cmds = ["cargo test", "go test ./...", "dotnet build", "npm test", "pytest", "echo hi", "ls"];
    for _ in 0..100 {
        let raw = rng.noisy_text(20);
        let cmd = *rng.pick(&cmds);
        let cleaned = normalize_cr_overwrites(&strip_ansi(&raw));
        let lines: Vec<String> = cleaned.lines().map(str::to_string).collect();
        let input = JsFilterInput {
            cmd: cmd.into(), stdout: cleaned.clone(), stderr: String::new(), combined: cleaned,
            lines, cwd: empty_cwd.display().to_string(),
            exit_code: if rng.bool() { 0 } else { 1 },
            duration_ms: 5, builtin: cmd == "ls", max_chars: 120,
        };
        let out = run_js_filters(&input, &empty_cwd).expect("embedded filter must always match");
        assert!(out.text.chars().count() <= 120, "filter {} exceeded max_chars=120: len={}", out.filter_name, out.text.chars().count());
    }
    let _ = fs::remove_dir_all(&empty_cwd);
}

// ============================================================================
// 11. MCP / OAuth 2.1 / PKCE / Audit / Handshake Security Properties
// ============================================================================

#[cfg(feature = "mcp-http")]
mod mcp_props {
    use super::*;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64_URL;
    use base64::Engine;
    use lsh::mcp::audit::{McpAuditEvent, McpAuditLogger};
    use lsh::mcp::handshake::McpHandshakeManager;
    use lsh::mcp::oauth::{extract_url_host, is_valid_redirect_uri, verify_pkce_s256, McpOAuthServer};
    use lsh::mcp::store::McpClientStore;
    use sha2::{Digest, Sha256};
    use std::collections::HashMap;
    use std::io::{self, Write};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    struct SharedBuf(Arc<Mutex<Vec<u8>>>);
    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> { Ok(()) }
    }

    #[test]
    fn prop_mcp_redirect_uri_and_url_host_security() {
        let mut rng = Rng::from_env(101);
        for _ in 0..200 {
            let evil_host = format!("{}.evil.com", rng.ascii_word(2, 8));
            let path = rng.ascii_word(1, 8);
            let spoof1 = format!("http://localhost:@{}/{}", evil_host, path);
            let spoof2 = format!("http://127.0.0.1@{}/{}", evil_host, path);
            let spoof3 = format!("https://localhost:8080@{}/{}", evil_host, path);
            assert!(extract_url_host(&spoof1).is_none(), "userinfo accepted: {}", spoof1);
            assert!(extract_url_host(&spoof2).is_none(), "userinfo accepted: {}", spoof2);
            assert!(!is_valid_redirect_uri(&spoof1));
            assert!(!is_valid_redirect_uri(&spoof2));
            assert!(!is_valid_redirect_uri(&spoof3));

            assert!(!is_valid_redirect_uri(&format!("http://127.0.0.1:8080/{}#frag", path)));
            assert!(!is_valid_redirect_uri(&format!("https://{}/{}#frag", evil_host, path)));
            assert!(!is_valid_redirect_uri(&format!("http://{}/{}", evil_host, path)));

            assert_eq!(extract_url_host(&format!("http://[::1]:8080/{}", path)), Some(("http", "::1")));
            assert!(is_valid_redirect_uri(&format!("http://[::1]:8080/{}", path)));
            assert!(is_valid_redirect_uri(&format!("https://{}/{}", evil_host, path)));
        }
    }

    #[test]
    fn prop_mcp_pkce_s256_roundtrip_and_bounds() {
        let mut rng = Rng::from_env(102);
        for _ in 0..200 {
            let len = 43 + rng.range(86);
            let verifier = rng.ascii_word(len, len);
            let challenge = B64_URL.encode(Sha256::digest(verifier.as_bytes()));
            assert!(verify_pkce_s256(&verifier, &challenge));
            let mut bad = verifier.clone();
            bad.pop();
            bad.push(if verifier.ends_with('a') { 'b' } else { 'a' });
            assert!(!verify_pkce_s256(&bad, &challenge));
        }
        let short = "a".repeat(42);
        assert!(!verify_pkce_s256(&short, &B64_URL.encode(Sha256::digest(short.as_bytes()))));
        let long = "a".repeat(129);
        assert!(!verify_pkce_s256(&long, &B64_URL.encode(Sha256::digest(long.as_bytes()))));
        let bad_ch = format!("{} space!", "a".repeat(40));
        assert!(!verify_pkce_s256(&bad_ch, &B64_URL.encode(Sha256::digest(bad_ch.as_bytes()))));
    }

    #[test]
    fn prop_mcp_audit_secret_ring_fifo_never_wipes_recent() {
        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let audit = McpAuditLogger::new(Box::new(SharedBuf(buf.clone())));
        let mut all = Vec::new();
        for i in 0..600 {
            let sec = format!("super_secret_token_{:04}", i);
            audit.register_secret(&sec);
            all.push(sec);
        }
        // Latest 512 secrets MUST ALL remain redacted (FIFO eviction, never `.clear()` wipe!)
        for sec in &all[88..] {
            audit.log(McpAuditEvent { event: "test".into(), detail: format!("leaked={}", sec), ..Default::default() });
        }
        let logged = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
        for sec in &all[88..] {
            assert!(!logged.contains(sec), "recent secret {} leaked into audit log!", sec);
        }
    }

    #[test]
    fn prop_mcp_handshake_three_strikes_and_single_use() {
        let audit = Arc::new(McpAuditLogger::new(Box::new(io::sink())));
        let hs = McpHandshakeManager::new(Duration::from_secs(60), 3, audit);
        for _ in 0..20 {
            let (code, _) = hs.open_window();
            assert!(hs.verify_and_consume(&code).0);
            assert!(!hs.verify_and_consume(&code).0);

            let (code2, _) = hs.open_window();
            for _ in 0..3 { assert!(!hs.verify_and_consume("WRONG-CODE").0); }
            assert!(!hs.is_open());
            assert!(!hs.verify_and_consume(&code2).0);
        }
    }

    #[test]
    fn prop_mcp_consent_unchecked_never_grants_scopes() {
        let dir = make_temp_dir("oauth_consent");
        let audit = Arc::new(McpAuditLogger::new(Box::new(io::sink())));
        let store = Arc::new(McpClientStore::load_or_create(&dir.join("clients.json")).unwrap());
        let hs = Arc::new(McpHandshakeManager::new(Duration::from_secs(60), 3, audit.clone()));
        let (code, _) = hs.open_window();
        let oauth = McpOAuthServer::new(
            "http://127.0.0.1:8787".into(), dir.display().to_string(),
            store, hs, audit, None, None, None, vec![], false,
        );

        let reg = oauth.register_client(
            &serde_json::json!({ "client_name": "ConsentTest", "redirect_uris": ["http://127.0.0.1:9999/cb"] }),
        ).unwrap();
        let client_id = reg["client_id"].as_str().unwrap().to_string();
        let verifier = "v".repeat(50);
        let challenge = B64_URL.encode(Sha256::digest(verifier.as_bytes()));
        let mut q = HashMap::new();
        q.insert("response_type".into(), "code".into());
        q.insert("client_id".into(), client_id);
        q.insert("redirect_uri".into(), "http://127.0.0.1:9999/cb".into());
        q.insert("code_challenge".into(), challenge);
        q.insert("code_challenge_method".into(), "S256".into());
        q.insert("scope".into(), "lsh:read lsh:write".into());
        let html = oauth.render_authorize_page(&q).unwrap();
        let csrf = html
            .split("name=\"csrf_token\" value=\"")
            .nth(1)
            .and_then(|s| s.split('"').next())
            .unwrap()
            .to_string();

        let mut form = HashMap::new();
        form.insert("csrf_token".into(), csrf);
        form.insert("decision".into(), "approve".into());
        form.insert("handshake_code".into(), code);
        form.insert("scope_form".into(), "1".into());
        let err = oauth.handle_authorize_post(&form, "127.0.0.1").unwrap_err();
        assert!(err.1.contains("at least one scope"), "unexpected error: {:?}", err);
        let _ = fs::remove_dir_all(&dir);
    }
}
