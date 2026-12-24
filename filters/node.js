function match(ctx) {
  if (ctx.builtin) return false;
  return /(?:^|[\s/\\])(?:tsc|jest|vitest|(?:npm|pnpm|yarn)(?:\.cmd)?\s+(?:run\s+)?(?:test|build)|(?:vite|next)\s+build)(?:\s|$)/i.test(ctx.cmd);
}

function filter(ctx) {
  const lines = ctx.lines
    .map(l => lsh.relpath(l))
    .filter(l => !/^\s*>\s+|^\s*RUNS\s+|^\s*✓\s+|^added \d+ packages|^npm warn/i.test(l));

  if (ctx.exit_code === 0) {
    const summary = lines.filter(l => /^\s*(Test Files|Tests|Test Suites|Time:|built in|compiled successfully)/i.test(l));
    if (summary.length > 0) {
      return { text: summary.join("\n"), summary: summary[summary.length - 1].trim() };
    }
    const tail = lines.filter(l => l.trim() !== "").slice(-5);
    return { text: tail.join("\n"), summary: "node/ts OK" };
  }

  const kept = [];
  for (let i = 0; i < lines.length; i++) {
    const l = lines[i];
    if (/error TS\d+:|^\s*FAIL\s+|^\s*●\s+|AssertionError:|SyntaxError:|TypeError:|ReferenceError:|Module not found|Found \d+ errors?/i.test(l)) {
      kept.push(l);
      if (i + 1 < lines.length && /^\s+/.test(lines[i + 1])) {
        kept.push(lines[i + 1]);
      }
    }
  }
  if (kept.length === 0) {
    return { text: lines.slice(-25).join("\n"), summary: `node/ts failed (exit=${ctx.exit_code})` };
  }
  return { text: kept.slice(0, 60).join("\n"), summary: `node/ts failed (exit=${ctx.exit_code})` };
}
