// ============================================================================
// hush Custom QuickJS Filter Example (Reference Template)
// ============================================================================
// Installed by `hush init` into `~/.hush/filters/example.js`.
// Copy this file to `<project>/.hush/filters/<your-tool>.js` (project-local)
// or `~/.hush/filters/<your-tool>.js` (global), then edit `priority`, `match`,
// and `filter`.
//
// Priority order:
//   Higher `priority` runs first (tie-break: .hush/filters > ~/.hush/filters > embedded).
//   Embedded language filters use priority = 0; fallback `default.js` uses -1000000.
//   This template uses -2000000 (below `default.js`) AND `match() => false` so it
//   never activates or incurs QuickJS startup cost until you customize it.
//   When writing a real filter, raise priority (e.g. `const priority = 100;` or `// @priority 100`).
//
// Test your filter locally before installing:
//   hush filter test mytool.js --cmd "mytool build" --exit 1 -i sample.log
//   hush filter install mytool.js --local
// ============================================================================

const priority = -2000000;

/**
 * Context object `ctx` passed into both `match(ctx)` and `filter(ctx)`:
 *   ctx.cmd         : string   - Full command string (e.g. "cargo test --lib")
 *   ctx.commands    : Array    - Parsed command heads [{ program, raw, args }] (ignores quoted args)
 *   ctx.stdout      : string   - Cleaned stdout (ANSI stripped, \r normalized)
 *   ctx.stderr      : string   - Cleaned stderr
 *   ctx.combined    : string   - Combined stdout + stderr
 *   ctx.lines       : string[] - `ctx.combined` split into lines
 *   ctx.cwd         : string   - Working directory path
 *   ctx.exit_code   : number   - Process exit code (0 = success)
 *   ctx.duration_ms : number   - Execution duration in milliseconds
 *   ctx.builtin     : boolean  - true for built-in hush commands (cat/grep/...)
 *   ctx.max_chars   : number   - Inline character budget (default 16384)
 */

function match(ctx) {
  // This example template always returns false so it never intercepts commands.
  // Uncomment or adapt one of the match examples below in your own filter:
  //
  // Example 1: Match by command name / subcommand (skip built-in hush commands)
  //   if (ctx.builtin) return false;
  //   return /(?:^|[\s/\\])mytool(?:\.exe)?\s+(?:build|test|lint)(?:\s|$)/i.test(ctx.cmd);
  //
  // Example 2: Match a specific script file (e.g. tools/run-tests.ps1 or scripts/ci.sh)
  //   if (ctx.builtin) return false;
  //   return /(?:^|[\s/\\'"])(?:tools[\\/])?run-tests\.ps1(?:\s|['"]|$)/i.test(ctx.cmd);
  //
  // Example 3: Match only when a command fails (exit_code !== 0)
  //   if (ctx.builtin || ctx.exit_code === 0) return false;
  //   return /\bdocker\b/i.test(ctx.cmd);
  //
  // Example 4: Match by project directory or output signature
  //   if (ctx.builtin) return false;
  //   return ctx.cwd.includes("my-service") && /MY_RUNNER_HEADER/.test(ctx.combined);

  return false;
}

/**
 * Host helper methods provided by `hush` inside the QuickJS sandbox:
 *
 * 1. hush.grep(input, pattern, opts?) -> { text, count, matches, truncated }
 *    Native Rust regex/literal matcher with merged context windows & `@@ lines A-B / N @@` headers.
 *    - input   : string | string[] | [lineNum, text][] | { line, text }[]
 *                (passing `[lineNum, text][]` preserves original 1-based line numbers
 *                 aligned 1:1 with offline `history_id`!)
 *    - pattern : string | RegExp (e.g. "ERROR|FAIL" or /error|panic/i)
 *    - opts    : number N (shorthand for `{ context: N }`), OR object:
 *                {
 *                  context / C    : number,  // symmetric lines before & after match (default 0)
 *                  before  / B    : number,  // lines before match
 *                  after   / A    : number,  // lines after match
 *                  ignoreCase / i : boolean, // case-insensitive match
 *                  fixed   / F    : boolean, // literal substring match (disable regex)
 *                  invert  / v    : boolean, // keep non-matching lines (noise stripping)
 *                  limit   / m    : number,  // max matched lines (default 200)
 *                  maxChars       : number,  // clamp output text to char budget (0 = unlimited)
 *                  total          : number   // original total line count for chunk headers
 *                }
 *    - returns : {
 *                  text      : string,                   // formatted `@@ lines ... @@` hunks
 *                  count     : number,                   // number of matched lines
 *                  matches   : [{ line, text }, ...],    // 1-based line entries
 *                  truncated : boolean
 *                }
 *
 * 2. hush.formatChunks(entries, totalLines, maxChars) -> { text, truncated }
 *    Formats `[lineNum, text]` or `{ line, text }` entries into merged `@@ lines A-B / N @@`
 *    hunks with automatic head/tail budgeting when output exceeds `maxChars`.
 *    Use `lineNum = 0` for synthetic summary lines (printed without chunk headers).
 *
 * 3. hush.relpath(line) -> string
 *    Rewrites absolute paths inside `ctx.cwd` into compact relative paths.
 *
 * 4. hush.stripAnsi(text) -> string
 *    Strips ANSI color/CSI/OSC escape sequences (note: `ctx.lines` is already stripped).
 *
 * 5. hush.truncate(text, maxChars) -> string
 *    Head/tail truncates a raw string to `maxChars` with an omission banner.
 */

function filter(ctx) {
  // Returning null falls through to the next filter in the chain.
  // Below are common filter patterns you can copy & adapt:
  //
  // --------------------------------------------------------------------------
  // Pattern A: 1-liner error extraction with `hush.grep`
  // --------------------------------------------------------------------------
  // if (ctx.exit_code !== 0) {
  //   const r = hush.grep(ctx.lines, /error|fatal|exception|panic|FAIL/i, {
  //     before: 1,
  //     after: 3,
  //     maxChars: ctx.max_chars || 0,
  //   });
  //   if (r.count > 0) {
  //     return {
  //       text: r.text,
  //       summary: `mytool failed (${r.count} hits, exit=${ctx.exit_code})`,
  //       truncated: r.truncated,
  //     };
  //   }
  // }
  //
  // --------------------------------------------------------------------------
  // Pattern B: Strip noise + preserve original line numbers + branch on exit
  // --------------------------------------------------------------------------
  // const total = ctx.lines.length;
  // const entries = ctx.lines
  //   .map((l, i) => [i + 1, hush.relpath(l)])
  //   .filter(([, l]) => !/^\s*(INFO|DEBUG|Downloading)\b/.test(l));
  //
  // if (ctx.exit_code === 0) {
  //   const sum = hush.grep(entries, /passed|succeeded|finished/i);
  //   const kept = sum.count > 0 ? sum.matches.slice(-6) : entries.slice(-6);
  //   const r = hush.formatChunks(kept, total, ctx.max_chars || 0);
  //   return { text: r.text, summary: "mytool OK", truncated: Boolean(r.truncated) };
  // }
  //
  // const err = hush.grep(entries, /error|fail|traceback/i, { before: 1, after: 2 });
  // const finalEntries = err.count > 0 ? err.matches.slice(0, 60) : entries.slice(-25);
  // const r = hush.formatChunks(finalEntries, total, ctx.max_chars || 0);
  // return { text: r.text, summary: `mytool failed (exit=${ctx.exit_code})`, truncated: Boolean(r.truncated) };

  return null;
}
