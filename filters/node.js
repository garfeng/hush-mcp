function match(ctx) {
  if (ctx.builtin) return false;
  return /(?:^|[\s/\\])(?:tsc|jest|vitest|(?:npm|pnpm|yarn)(?:\.cmd)?\s+(?:run\s+)?(?:test|build)|(?:vite|next)\s+build)(?:\s|$)/i.test(ctx.cmd);
}

function filter(ctx) {
  const total = ctx.lines.length;
  const entries = ctx.lines
    .map((l, i) => [i + 1, lsh.relpath(l)])
    .filter(([, l]) => !/^\s*>\s+|^\s*RUNS\s+|^\s*✓\s+|^added \d+ packages|^npm warn/i.test(l));

  if (ctx.exit_code === 0) {
    const summary = entries.filter(([, l]) => /^\s*(Test Files|Tests|Test Suites|Time:|built in|compiled successfully)/i.test(l));
    if (summary.length > 0) {
      const r = lsh.formatChunks(summary, total, ctx.max_chars || 0);
      return { text: r.text, summary: summary[summary.length - 1][1].trim(), truncated: Boolean(r.truncated) };
    }
    const tail = entries.filter(([, l]) => l.trim() !== "").slice(-5);
    const r = lsh.formatChunks(tail, total, ctx.max_chars || 0);
    return { text: r.text, summary: "node/ts OK", truncated: Boolean(r.truncated) };
  }

  const g = lsh.grep(entries, /error TS\d+:|^\s*FAIL\s+|^\s*●\s+|AssertionError:|SyntaxError:|TypeError:|ReferenceError:|Module not found|Found \d+ errors?/i, { after: 1 });
  const finalEntries = g.count === 0 ? entries.slice(-25) : g.matches.slice(0, 60);
  const r = lsh.formatChunks(finalEntries, total, ctx.max_chars || 0);
  return { text: r.text, summary: `node/ts failed (exit=${ctx.exit_code})`, truncated: Boolean(r.truncated) };
}
