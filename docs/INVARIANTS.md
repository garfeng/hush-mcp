# Formal Invariants, Counterexamples, and Proofs (`hush`)

This document catalogs every implicit safety, security, algebraic, and liveness invariant in `hush`, together with concrete **pre-fix counterexamples** (discovered via manual audit and randomized property testing), the **hardening fixes** applied, **formal proof sketches**, and corresponding executable **property tests** in [`tests/property_tests.rs`](../tests/property_tests.rs).

---

## 1. Path Normalization & Sandbox Containment (`src/sandbox.rs`, `src/fs_ops.rs`)

### `I-PATH-1`: Lexical Normalization Idempotence & Parent Preservation
- **Formal statement**: For all paths $p \in \text{Path}$:
  1. $\text{clean}(\text{clean}(p)) = \text{clean}(p)$ (idempotence).
  2. If $\text{clean}(p) \neq \text{"."}$, no `CurDir` (`.`) component occurs in $\text{clean}(p)$.
  3. If $p$ is rooted (`Prefix` or `RootDir`), no `ParentDir` (`..`) component occurs in $\text{clean}(p)$.
  4. If $p$ is relative with $k$ unmatched leading `..` components, $\text{clean}(p)$ retains all $k$ leading `..` components.
- **Pre-fix counterexamples**:
  - `clean_path("../..")` collapsed to `""` (empty path!) because `ParentDir` unconditionally popped even when the stack had no `Normal` component.
  - `clean_path("/..")` retained `..` after `RootDir`.
- **Proof sketch** (`src/sandbox.rs::clean_path`):
  - The component stack maintains the loop invariant: after processing any prefix of components, the stack has the form `[Prefix?][RootDir?][ParentDir*][Normal*]`, with `ParentDir*` empty whenever `RootDir` is present, and zero `CurDir` entries.
  - On `Normal(c)`: appends to `Normal*`. On `ParentDir`: if top is `Normal`, pops it; else if rooted (`has_root`), ignores it (root clamping); else pushes `ParentDir`. On `CurDir`: skipped. If stack is empty at exit, emits `"."`.
  - Any path already in canonical form `[Prefix?][RootDir?][ParentDir*][Normal*]` (or `"."`) is a fixed point of the transition function, proving idempotence by structural induction on component length.
- **Property test**: `prop_clean_path_idempotent_and_preserves_leading_parents`.

### `I-SB-1`: Hard Sandbox Containment (Including Non-Existent Paths & Symlinks)
- **Formal statement**: Let $R^* = \text{resolve\_real}(R)$ be the canonicalized sandbox root. For every file operation on target $p$:
  $$\text{validate\_sandbox\_path}(R, p) = \text{Ok}(q) \implies \text{resolve\_real}(q) \sqsubseteq R^*$$
  where $a \sqsubseteq b$ denotes component-wise prefix containment (case-insensitive on Windows after stripping `\\?\` verbatim prefixes).
- **Pre-fix counterexamples**:
  - `delete_path` called `ctx.resolve_path` (which follows symlinks) rather than `ctx.resolve_path_nofollow`, allowing deletion or error confusion on symlinks inside sandbox.
  - `copy_path` / `move_path` did not re-validate `final_dst` after directory-target filename joining (`dst.join(src.file_name())`), nor destination symlinks inside `copy_dir_recursive`.
  - `hush_batch` / `hush_run` in MCP joined relative `cwd` twice and skipped `resolve_cwd()`.
- **Proof sketch** (`src/sandbox.rs::resolve_real_path`, `is_resolved_within_canon_root`):
  - `resolve_real_path(p)` walks upward from `clean_path(p)` to the deepest existing ancestor $a$, canonicalizes $a$ via `fs::canonicalize` (resolving all OS symlinks/junctions), and appends the remaining clean non-existent tail $t$ (which contains no `..` by `I-PATH-1`).
  - `is_resolved_within_canon_root` compares normalized path components one-by-one (`r_comps.len() <= p_comps.len()` and pairwise equal), avoiding string-prefix false positives (e.g., `/tmp/root2` vs `/tmp/root`).
  - For walks (`list_dir`, `tree_dir_opts`, `find_files`, `grep_search`, `map`), `entry_within_sandbox` checks non-symlinks directly against pre-canonicalized $R^*$ and resolves symlinks via `resolve_real_path` before checking.
- **Property test**: `prop_sandbox_path_containment`.

---

## 2. Unified Diff & Atomic Edit/Patch Safety (`src/sandbox.rs`, `src/fs_ops.rs`, `src/patch.rs`)

### `I-DIFF-1`: Sandbox Diff Path Validation Soundness & Zero Hunk-Body False Positives
- **Formal statement**: For any unified diff $D$ and strip count $s \ge 0$, if `validate_unified_diff_paths(R, cwd, D, s) = Ok(())`, then:
  1. $D$ creates no symlinks (`new file mode 120000` / `new mode 120000` absent in file headers).
  2. Every header path (`diff --git`, `---`, `+++`, `rename/copy from/to`, excluding `/dev/null`), after full Git C-escape unquoting (`\ooo` octal, `\xhh` hex, `\"`, `\\`, etc.), is strictly relative (both before and after `-p<s>` stripping), contains no `..` component, and resolves inside $R^*$.
  3. Lines inside hunk bodies (`@@ -a,b +c,d @@` countdown $rem_{\text{old}} > 0 \lor rem_{\text{new}} > 0$) are NOT parsed as diff headers.
- **Pre-fix counterexamples**:
  1. `--- "a/\056\056/evil.txt"` bypassed naive unquoting because octal `\056` (= `.`) was not decoded.
  2. `new file mode 120000` allowed `git apply` to create a symlink pointing to `/etc/passwd` inside the sandbox.
  3. `--- /etc/passwd` with `-p1` stripped the leading empty split segment `""` from `"/etc/passwd".split('/')`, yielding relative `"etc/passwd"`! (**Caught live by `prop_diff_validator_blocks_escapes_and_allows_safe_hunks`!**)
  4. A hunk body line deleting `--- /etc/passwd` triggered a false-positive `SANDBOX_VIOLATION`.
- **Proof sketch**:
  - Hunk state machine tracks `(rem_old, rem_new)` initialized by `parse_hunk_counts`, decrementing on `-`, `+`, and context lines; header parsing is gated on `rem_old == 0 && rem_new == 0` (or explicit `diff --git ` boundary).
  - `unquote_diff_path` implements full RFC/Git C-style byte decoding (octal up to 3 digits, `\xHH`, single-char escapes) into `Vec<u8>` before UTF-8 conversion.
  - Every non-`/dev/null` path is rejected if absolute **before** `-p<s>` stripping, empty/absolute **after** stripping, containing `Component::ParentDir`, or outside $R^*$.
- **Property test**: `prop_diff_validator_blocks_escapes_and_allows_safe_hunks`.

### `I-EDIT-1`: Edit Atomicity, UTF-8/Binary Safety, Optimistic Locking & Diff Exactness
- **Formal statement**:
  1. `write_bytes_atomic(p, b)` never leaves a partially written file at `p`, creates Unix `0o600` temp files atomically on creation (`OpenOptions::mode(0o600)`), and never follows an existing symlink on rename fallback.
  2. `edit_file_replace` / `edit_file_lines` reject any file containing `NUL` (`0x00`) or invalid UTF-8 bytes without modifying disk.
  3. `write_file_atomic` with `expected_sha256 = Some(h)` fails with `HASH_MISMATCH` whenever the file does not exist or $\text{SHA256}(\text{disk}) \neq h$.
  4. `edit_file_replace` rejects empty `old_str`, preserves dominant file EOL (`\r\n` vs `\n`), and deleting the sole line in `edit_file_lines` yields `""` (not `"\n"`).
  5. For native `unified_line_diff(a, b, ctx)`: $\text{diff}(a, a) = \text{""}$, and $\text{lines}(a) \neq \text{lines}(b) \iff \text{diff}(a, b, c) \neq \text{""}$.
- **Pre-fix counterexamples**:
  - `write_file_atomic` skipped `expected_sha256` check when `!path.exists()`.
  - `edit_file_replace` with `old_str = ""` matched every char boundary.
  - `edit_file_lines` deleting line 1 of `"only\n"` wrote `"\n"` instead of `""`.
  - `git apply` in `src/patch.rs` could deadlock on patches >64KB (pipe buffer) before stdin was written on a scoped thread.
- **Property test**: `prop_edit_and_native_diff_invariants`.

---

## 3. Shell Execution Policy & Subprocess Safety (`src/sandbox.rs`, `src/shell.rs`)

### `I-EXEC-1`: Command Policy Non-Bypassability Across Chaining, Substitution, Wrappers & Obfuscation
- **Formal statement**: Let $P = (\text{allow}, \text{deny})$ be an `McpExecPolicy` and $S(c)$ be the recursive segment decomposition of shell command $c$:
  1. **Deny monotonicity**: $\forall d \in \text{deny}$, if $d$ matches $c$ or any segment $s \in S(c)$ (under either raw or privilege-unwrapped tokenization), then `P.check_command(c) = Err(POLICY_DENIED)`.
  2. **Allow universality**: If $\text{allow} \neq \emptyset$, then `P.check_command(c) = Ok(())` **only if** $S(c) \neq \emptyset$ AND **every** segment $s \in S(c)$ matches some $a \in \text{allow}$ (never unwrapping `sudo`/`doas`/`xargs` for `allow`).
- **Pre-fix counterexamples**:
  1. `exec_allow = ["^echo\\b"]` matched the whole string `"echo hi; rm -rf /"` without splitting segments!
  2. Process substitutions `<(rm)`, `>(rm)`, brace groups `{ rm; }`, and Windows `"foo\"; rm` escaped segment splitting.
  3. Command wrappers (`FOO=1 rm`, `env rm`, `command rm`, `sudo rm`) and token obfuscation (`&"rm"`, `r^m`, ``r`m``, `r\m`) bypassed first-token matching. (**`command r\m -rf /` was caught live by `prop_exec_policy_blocks_all_bypasses`!**)
- **Proof sketch**:
  - `split_shell_segments` recursively extracts all command bodies inside `;`, `&&`, `||`, `|`, `\n`, `{...}`, `$(...)`, `<(...)`, `>(...)`, and paired `` `...` `` while respecting single/double quotes and handling unbalanced trailing `\"` before `;`.
  - `clean_exe` strips PowerShell call operator `&`, shell escape/quote chars `^ \` " ' ( )`, distinguishes Windows path separators (`:\`, `.\`, `.exe`/`.cmd`/`.bat`/`.ps1`) from POSIX backslash escapes (`r\m` -> `rm`), and strips Windows executable suffixes.
  - `check_command` evaluates `deny` across the full command AND every segment in $S(c)$ (both raw and privilege-unwrapped), and evaluates `allow` universally across all $s \in S(c)$.
- **Property test**: `prop_exec_policy_blocks_all_bypasses`.

### `I-SHELL-1`: Unconditional Shell Allowlist & Bounded Subprocess Capture
- **Formal statement**: `exec_shell_raw` ONLY spawns executables in `ALLOWED_SHELLS = {"pwsh", "powershell", "cmd", "bash", "sh", "zsh"}`, caps stdout/stderr capture at 32 MiB per pipe, drains pipes with a bounded timeout (2s after kill, 5s after normal exit), and kills the entire process tree on timeout/cancellation.
- **Pre-fix counterexamples**:
  - `shell: "python3"` was passed to `Command::new("python3").args(["-c", cmd])`, bypassing shell policy semantics. (**Unscoped non-sandbox call caught live by `prop_history_stats_shell_and_native_filters`!**)
  - Pipe join `.join()` hung indefinitely when a grandchild process inherited stdout/stderr handles.
- **Property test**: `prop_history_stats_shell_and_native_filters`.

---

## 4. Denoising, Output Budgeting & History Alignment (`src/denoise.rs`, `src/chunks.rs`, `src/history.rs`)

### `I-DENOISE-1`: ANSI Stripping & CR-Overwrite Idempotence and Cleanliness
- **Formal statement**: For all strings $x$:
  1. $\text{strip\_ansi}(\text{strip\_ansi}(x)) = \text{strip\_ansi}(x)$, removing CSI (including colon-separated SGR `38:2:r:g:b`), OSC (`BEL`/`ST`), DCS/APC/PM, and 2-byte charset escapes (`\x1b(B`).
  2. $\text{norm\_cr}(\text{norm\_cr}(x)) = \text{norm\_cr}(x)$ and `'\r'` $\notin \text{norm\_cr}(x)$.
  3. A cleared progress line `"100%\r   \n"` resolves to `"\n"` (never resurrecting `"100%"`), while CRLF `"a\r\nb\r\n"` resolves to `"a\nb\n"`.
- **Pre-fix counterexamples**:
  - Colon-separated truecolor sequences `\x1b[38:2:255:0:0m` survived the CSI matcher.
  - `"100%\r   \n"` resurrected `"100%"` because the old code scanned backwards for the last *non-empty* `\r` segment.
- **Property test**: `prop_ansi_and_cr_overwrite_idempotent_and_clean`.

### `I-BUDGET-1`: Strict Inline Character Budget Bound & Panic-Free Grep Hunks
- **Formal statement**: For all inputs and all $M > 0$:
  1. $|\text{format\_hunks}(\text{items}, T, M)|_{\text{chars}} \le M$.
  2. $|\text{truncate\_head\_tail}(s, M)|_{\text{chars}} \le M$ and $|\text{clamp\_chars\_head\_tail}(s, M)|_{\text{chars}} \le M$.
  3. `format_grep_hunks(prefix, lines, hits, B, A, hdr)` never panics for any `hits: &[usize]` (including $h \ge \text{lines.len()}$, unsorted, duplicates, or `usize::MAX` context), and runs in $O(|H|\log|H| + \text{output})$.
- **Pre-fix counterexamples**:
  - Disjoint hunks in `format_hunks` could exceed `max_chars` when omission banners + chunk headers exceeded `max_chars` (especially for small `max_chars`).
  - `format_grep_hunks` indexed `lines[idx]` without bounds-filtering `matched_indices` and used `i + after_ctx + 1` (overflow risk).
- **Proof sketch**:
  - `clamp_chars_head_tail(text, M)` returns immediately when `total <= M`; for `M <= 24` takes exact `M` chars; otherwise builds head+banner+tail and verifies `out.chars().count() <= M`, falling back to `hh + 5 + tt == M` (`" ... "` is 5 chars, `avail = M - 5`, `hh + tt = avail`).
  - Both `format_hunks` and `truncate_head_tail` apply `clamp_chars_head_tail` as a final postcondition guard whenever `chars().count() > M`.
- **Property test**: `prop_chunk_budget_strictly_bounded_and_grep_never_panics`.

### `I-HIST-1`: History Line-Number Alignment & Non-Destructive Cleanup
- **Formal statement**:
  1. Every generated `history_id` is 6 lowercase base36 chars satisfying `is_valid_history_id(id)`.
  2. `save_history_full` applies `normalize_cr_overwrites(strip_ansi(content))` so offline line numbers match `denoise.rs` inline chunk headers 1-to-1.
  3. `cleanup_old_history_now` deletes ONLY files matching `<valid_history_id>.(log|meta.json)` and NEVER touches unrelated files in the directory.
- **Pre-fix counterexample**: `cleanup_old_history_now` previously deleted any file in `--history-dir` when exceeding count/byte quotas; `save_history_full` stripped ANSI without normalizing `\r` overwrites.
- **Property test**: `prop_history_stats_shell_and_native_filters`.

---

## 5. CLI Parsing, Batch DSL Parity & Init Rule Merge (`src/args.rs`, `src/cli.rs`, `src/batch_dsl.rs`, `src/init.rs`)

### `I-CLI-1`: Option Parsing Soundness & Batch DSL Schema Parity
- **Formal statement**:
  1. Inline boolean flags `--flag=false` / `=0` / `=no` NEVER enable the switch.
  2. `spec.wants_help(args)` skips value tokens following value-taking flags (so `--old -h` is data, not help) and stops at `--`.
  3. Positional arguments after `--` are excluded from `pre_sep_pos()` (so `hush grep -- --json src` is valid, not a misplaced global flag).
  4. `--view <spec>` preserves previously parsed `-i`, `-F`, `-E`, `--view-limit`, and explicit `-C` modifiers.
  5. `batch_dsl::parse_dsl_line` delegates directly to `args::CMD_*` specs, guaranteeing identical flag/type normalization (e.g., `@find -t f` $\to$ `"file"`).
- **Property test**: `prop_args_global_flags_and_batch_dsl`.

### `I-INIT-1`: Rule Card Merge Idempotence, Fence Safety & Strict Encoding
- **Formal statement**:
  1. $\text{merge\_rule\_card}(\text{merge\_rule\_card}(x, fm), fm) = \text{merge\_rule\_card}(x, fm)$.
  2. `<!-- HUSH_START -->` / `<!-- HUSH_END -->` markers inside Markdown fenced code blocks (`` ``` `` or `~~~`) are never matched or overwritten.
  3. Existing files with odd-length UTF-16 payloads or invalid UTF-8 fail cleanly before any write.
- **Property test**: `prop_init_merge_idempotent_fence_safe_and_utf16_strict`.

---

## 6. MCP Server, OAuth 2.1, PKCE, Handshake & Audit Security (`src/mcp/*`)

### `I-OAUTH-1`: Redirect URI Authority & Fragment Safety (RFC 6749 §3.1.2 / OAuth 2.1)
- **Formal statement**: `is_valid_redirect_uri(u) = true` implies:
  1. `u` contains no `#` fragment and no `@` userinfo authority component.
  2. Either scheme is `https` with non-empty host, OR scheme is `http` with host in `{"localhost", "127.0.0.1", "::1"}`.
- **Pre-fix counterexamples**:
  - `http://localhost:@evil.com/cb` fooled naive host splitting (`:` split left `"localhost"`).
  - `http://[::1]:8080/cb` broke IPv6 bracket parsing.
  - `http://127.0.0.1:8080/cb#frag` was accepted despite RFC 6749 §3.1.2 prohibiting fragments.
- **Property test**: `mcp_props::prop_mcp_redirect_uri_and_url_host_security`.

### `I-OAUTH-2`: PKCE S256 Binding & Constant-Time Comparison (RFC 7636)
- **Formal statement**: `verify_pkce_s256(v, c) = true` iff $43 \le |v| \le 128$, $v \in [\text{A-Za-z0-9.\_}\sim\text{-}]^*$, and $\text{B64URL}(\text{SHA256}(v)) \stackrel{\text{ct}}{=} c$.
- **Property test**: `mcp_props::prop_mcp_pkce_s256_roundtrip_and_bounds`.

### `I-OAUTH-3`: Explicit Consent Scope Safety & Readonly Re-Filtering
- **Formal statement**:
  1. When browser consent form submits `scope_form=1` with zero checked scopes, `handle_authorize_post` rejects with HTTP 400 (`at least one scope must be selected`), never falling back to `allowed_requested`.
  2. Token refresh re-filters scopes against `readonly_mode`, enforces constant-time refresh token hash validation, and revokes the entire client token family on refresh replay (OAuth 2.1 §4.3.1).
- **Property test**: `mcp_props::prop_mcp_consent_unchecked_never_grants_scopes`.

### `I-MCP-1`: Handshake Single-Use & 3-Strike Closure + Session/Cancel Isolation
- **Formal statement**:
  1. A handshake key succeeds at most once (destroyed immediately on verification), and 3 failed attempts close the pairing window immediately.
  2. In-flight JSON-RPC cancellation keys are scoped by `(principal.client_id, request_id)`, preventing cross-client DoS cancellation; HTTP sessions are bound to `client_id` + `subject`.
  3. `X-Forwarded-For` extraction under `--trust-reverse-proxy` selects the rightmost proxy-appended IP, preventing client-spoofed leftmost IP rate-limit bypass.
- **Property test**: `mcp_props::prop_mcp_handshake_three_strikes_and_single_use`.

### `I-AUDIT-1`: Bounded FIFO Secret Redaction Ring (No Wipe-Window)
- **Formal statement**: For any sequence of $N$ registered secrets $s_1, \dots, s_N$ (each $|s_i| \ge 6$), after $N$ registrations the most recent $\min(N, 512)$ distinct secrets are ALWAYS present in the redaction set and masked before writing any audit event.
- **Pre-fix counterexample**: Previously `if secrets.len() > 512 { secrets.clear(); }` wiped ALL active secrets on the 513th registration, creating an immediate cleartext leak window.
- **Property test**: `mcp_props::prop_mcp_audit_secret_ring_fifo_never_wipes_recent`.

---

## Summary of All Historical `fix` Commits Mapped to Property Tests

| Git Commit | Historical Bug Fixed | Property / Regression Test Guard |
|---|---|---|
| `3b73aa7` | ANSI/CR history alignment & CLI flags | `prop_ansi_and_cr_overwrite_idempotent_and_clean`, `prop_history_stats_shell_and_native_filters` |
| `69981ac` | Sandbox containment & exec policy chaining | `prop_sandbox_path_containment`, `prop_exec_policy_blocks_all_bypasses` |
| `4f40b4c`, `f7aca40` | `hush init` safe merge & UTF-16 handling | `prop_init_merge_idempotent_fence_safe_and_utf16_strict` |
| `314168e` | Per-step budget & grep context/path handling | `prop_chunk_budget_strictly_bounded_and_grep_never_panics`, `prop_args_global_flags_and_batch_dsl` |
| `ac7932c` | Batch DSL flags, exec policy & init update | `prop_args_global_flags_and_batch_dsl`, `prop_exec_policy_blocks_all_bypasses` |
| `1645159` | Stats formatting & init rule card <= 25 lines | `prop_history_stats_shell_and_native_filters`, `test_init_card_under_25_lines_and_stats_and_check` |
| `709dbad`, `105c4d5` | Edit diff hunks, CRLF/EOL, UTF-8, CLI flags | `prop_edit_and_native_diff_invariants`, `prop_path_slice_glob_and_line_matcher` |
| `f3b7840` | MCP OAuth, PKCE, 3-strike handshake, sandbox | `mcp_props::*` (all 5 MCP property tests) |
| *New Audit* | 30+ newly discovered counterexamples (octal diff, symlink 120000, `/etc/passwd` `-p1`, `command r\m`, `python3` shell, FIFO audit ring, consent checkbox, `localhost:@evil`, `../..`, OOB grep hunks, `--flag=false`, `--old -h`, fenced markers) | Covered across all 16 randomized property tests in `tests/property_tests.rs` |
