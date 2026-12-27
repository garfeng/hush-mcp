function match(ctx) {
  if (ctx.builtin) return false;
  if (Array.isArray(ctx.commands)) {
    return ctx.commands.some((c) => {
      const p = c.program || "";
      if (/^(?:tsc|jest|vitest)$/i.test(p)) return true;
      if (/^node$/i.test(p) && (c.args || []).some((a) => a === "--test" || a.startsWith("--test-"))) return true;
      const subs = (c.args || []).filter((a) => !a.startsWith("-"));
      if (/^(?:npm|pnpm|yarn)$/i.test(p)) {
        if (/^(?:test|build)$/i.test(subs[0] || "")) return true;
        return /^run$/i.test(subs[0] || "") && /^(?:test|build)$/i.test(subs[1] || "");
      }
      if (/^(?:vite|next)$/i.test(p)) return /^build$/i.test(subs[0] || "");
      return false;
    });
  }
  return /(?:^|[\s/\\])(?:tsc|jest|vitest|node(?:\.exe)?\s+.*--test|(?:npm|pnpm|yarn)(?:\.cmd)?\s+(?:run\s+)?(?:test|build)|(?:vite|next)\s+build)(?:\s|$)/i.test(ctx.cmd);
}

function filter(ctx) {
  const total = ctx.lines.length;
  const entries = ctx.lines
    .map((l, i) => [i + 1, hush.relpath(l)])
    .filter(([, l]) => !/^\s*>\s+|^\s*RUNS\s+|^\s*✓\s+|^\s*✔\s+|^added \d+ packages|^npm warn|^\s*at\s+.*\(node:/i.test(l));

  if (ctx.exit_code === 0) {
    const summary = entries.filter(([, l]) => /^\s*(?:Test Files|Tests|Test Suites|Time:|built in|compiled successfully|ℹ\s*(?:tests|pass|fail|duration_ms))/i.test(l));
    if (summary.length > 0) {
      const r = hush.formatChunks(summary, total, ctx.max_chars || 0);
      return { text: r.text, summary: summary[summary.length - 1][1].trim(), truncated: Boolean(r.truncated) };
    }
    const tail = entries.filter(([, l]) => l.trim() !== "").slice(-5);
    const r = hush.formatChunks(tail, total, ctx.max_chars || 0);
    return { text: r.text, summary: "node/ts OK", truncated: Boolean(r.truncated) };
  }

  const g = hush.grep(entries, /error TS\d+:|^\s*FAIL\s+|^\s*●\s+|^\s*[✖✘]\s+|^\s*test at\s+|AssertionError(?:\s*\[[^\]]+\])?:|SyntaxError:|TypeError:|ReferenceError:|Module not found|Found \d+ errors?|^\s*(?:actual|expected):/i, { after: 1 });
  const finalEntries = g.count === 0 ? entries.slice(-25) : g.matches.slice(0, 60);
  const r = hush.formatChunks(finalEntries, total, ctx.max_chars || 0);
  return { text: r.text, summary: `node/ts failed (exit=${ctx.exit_code})`, truncated: Boolean(r.truncated) };
}
