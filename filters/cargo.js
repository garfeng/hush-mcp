function match(ctx) {
  if (ctx.builtin) return false;
  if (Array.isArray(ctx.commands)) {
    return ctx.commands.some((c) => {
      if (c.program !== "cargo") return false;
      const sub = (c.args || []).find((a) => !a.startsWith("-") && !a.startsWith("+"));
      return /^(?:build|test|check|clippy|run|nextest)$/i.test(sub || "");
    });
  }
  return /(?:^|[\s/\\])cargo(?:\.exe)?\s+(build|test|check|clippy|run)(?:\s|$)/i.test(ctx.cmd);
}

function filter(ctx) {
  const total = ctx.lines.length;
  const entries = ctx.lines
    .map((l, i) => [i + 1, hush.relpath(l)])
    .filter(([, l]) => !/^\s*(Compiling|Downloading|Downloaded|Checking|Fresh)\s+/.test(l));

  if (ctx.exit_code === 0) {
    const summary = entries.filter(([, l]) => /^\s*(Finished|test result:|running \d+ test)/i.test(l));
    if (summary.length > 0) {
      const r = hush.formatChunks(summary, total, ctx.max_chars || 0);
      return { text: r.text, summary: summary[summary.length - 1][1].trim(), truncated: Boolean(r.truncated) };
    }
    const tail = entries.filter(([, l]) => l.trim() !== "").slice(-6);
    const r = hush.formatChunks(tail, total, ctx.max_chars || 0);
    return { text: r.text, summary: "cargo OK", truncated: Boolean(r.truncated) };
  }

  const g = hush.grep(
    entries,
    /^(?:error(?:\[[A-Z0-9]+\])?:|thread '[^']+'(?:\s+\(\d+\))?\s+panicked at|panicked at|test .* FAILED$)|^\s*-->\s+|error occurred in|failed to find tool|could not compile|linker .* not found|Caused by:|^\s*cargo:warning=.*(?:error|failed)/i,
    { before: 1, after: 4 }
  );
  const finalEntries = g.count === 0 ? entries.slice(-40) : g.matches.slice(0, 80);
  const r = hush.formatChunks(finalEntries, total, ctx.max_chars || 0);
  return { text: r.text, summary: `cargo failed (exit=${ctx.exit_code})`, truncated: Boolean(r.truncated) };
}
