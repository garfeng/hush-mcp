function match(ctx) {
  if (ctx.builtin) return false;
  return /(?:^|[\s/\\])cargo(?:\.exe)?\s+(build|test|check|clippy|run)(?:\s|$)/i.test(ctx.cmd);
}

function filter(ctx) {
  const total = ctx.lines.length;
  const entries = ctx.lines
    .map((l, i) => [i + 1, lsh.relpath(l)])
    .filter(([, l]) => !/^\s*(Compiling|Downloading|Downloaded|Checking|Fresh)\s+/.test(l));

  if (ctx.exit_code === 0) {
    const summary = entries.filter(([, l]) => /^\s*(Finished|test result:|running \d+ test)/i.test(l));
    if (summary.length > 0) {
      const r = lsh.formatChunks(summary, total, ctx.max_chars || 0);
      return { text: r.text, summary: summary[summary.length - 1][1].trim(), truncated: Boolean(r.truncated) };
    }
    const tail = entries.filter(([, l]) => l.trim() !== "").slice(-6);
    const r = lsh.formatChunks(tail, total, ctx.max_chars || 0);
    return { text: r.text, summary: "cargo OK", truncated: Boolean(r.truncated) };
  }

  const kept = [];
  const include = new Array(entries.length).fill(false);
  for (let i = 0; i < entries.length; i++) {
    if (/^(?:error(?:\[[A-Z0-9]+\])?:|panicked at|test .* FAILED$)|^\s*-->\s+/.test(entries[i][1])) {
      for (let j = Math.max(0, i - 1); j <= Math.min(entries.length - 1, i + 3); j++) {
        include[j] = true;
      }
    }
  }
  for (let i = 0; i < entries.length; i++) {
    if (include[i]) kept.push(entries[i]);
  }
  const finalEntries = kept.length === 0 ? entries.slice(-25) : kept.slice(0, 60);
  const r = lsh.formatChunks(finalEntries, total, ctx.max_chars || 0);
  return { text: r.text, summary: `cargo failed (exit=${ctx.exit_code})`, truncated: Boolean(r.truncated) };
}
