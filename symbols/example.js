// ============================================================================
// hush Custom Symbol Plugin Template (QuickJS ES2023)
// ============================================================================
// Place custom symbol plugins in:
//   1. <project>/.hush/symbols/<lang>.js   (workspace-local, highest priority)
//   2. ~/.hush/symbols/<lang>.js           (global user plugins)
//   3. Built-in plugins                    (rs, cs, md, py, go, ts, cpp)
//
// Used by `grep`, `map`, and `ctx` to classify definitions vs references and
// compute enclosing symbol spans (line..endLine).
//
// This example targets a dummy extension ("myext") so it never interferes with
// real projects. Copy & rename it (e.g. `lua.js`, `rb.js`, `kt.js`) and edit
// `extensions`, `aliases`, `defaults`, and `extract(ctx)`.
// ============================================================================

const extensions = ["myext"];

// Optional kind aliases for `grep -k <kind>` (e.g. `-k def`, `-k fn`, `-k type`)
const aliases = {
  fn: ["fn"],
  func: ["fn"],
  function: ["fn"],
  def: ["fn", "type"],
  type: ["class", "struct"],
};

// Optional default expansion budgets for `grep` chunks
const defaults = {
  ref: { before: 2, after: 2 },
  def: { before: 2, maxLines: 80, fallbackAfter: 35 },
  class: { before: 2, maxLines: 80, fallbackAfter: 35 },
};

// Input ctx: { path: string, ext: string, lines: string[] }
// Return: Array<{ kind: string, level?: number, line: number, endLine?: number, signature: string }>
// - `line` and `endLine` are 1-based inclusive line numbers.
// - `level`: 1 for top-level declarations, 2 for nested members (optional, defaults to 1).
function extract(ctx) {
  const lines = ctx.lines || [];
  const out = [];
  const reFn = /^(\s*)func\s+(\w+)/;
  const reClass = /^(\s*)class\s+(\w+)/;

  for (let i = 0; i < lines.length; i++) {
    const raw = lines[i];
    let kind = null;
    let indent = 0;
    let m;
    if ((m = reFn.exec(raw))) {
      kind = "fn";
      indent = m[1].length;
    } else if ((m = reClass.exec(raw))) {
      kind = "class";
      indent = m[1].length;
    }
    if (!kind) continue;

    out.push({
      kind,
      level: indent === 0 ? 1 : 2,
      line: i + 1,
      // Omit endLine to let hush infer it via indentation / fallbackAfter
      signature: raw.trim().slice(0, 120),
    });
  }
  return out;
}
