function match(ctx) {
  if (ctx.builtin) return false;
  if (Array.isArray(ctx.commands)) {
    return ctx.commands.some((c) => /^(?:cmake|ninja|make|g\+\+|clang\+\+|gcc|clang)$/i.test(c.program || ""));
  }
  return /(?:^|[\s/\\])(?:cmake|ninja|make|g\+\+|clang\+\+|gcc|clang)(?:\.exe)?(?:\s|$)/i.test(ctx.cmd);
}

function filter(ctx) {
  const total = ctx.lines.length;
  const entries = ctx.lines
    .map((l, i) => [i + 1, hush.relpath(l)])
    .filter(([, l]) => !/^\[\d+\/\d+\]\s+Building\s+|^--\s+(?:Check for|Detecting|Found)\s+/.test(l));

  if (ctx.exit_code === 0) {
    const summary = entries.filter(([, l]) => /Built target|Configuring done|Generating done|Nothing to be done/i.test(l));
    if (summary.length > 0) {
      const slice = summary.slice(-6);
      const r = hush.formatChunks(slice, total, ctx.max_chars || 0);
      return { text: r.text, summary: slice[slice.length - 1][1].trim(), truncated: Boolean(r.truncated) };
    }
    const tail = entries.filter(([, l]) => l.trim() !== "").slice(-6);
    const r = hush.formatChunks(tail, total, ctx.max_chars || 0);
    return { text: r.text, summary: "c/c++ build OK", truncated: Boolean(r.truncated) };
  }

  const g = hush.grep(entries, /^.+?:\d+:(?:\d+:)?\s*(?:fatal )?error:|undefined reference|ld returned \d+ exit|CMake Error/i, { before: 1, after: 2 });
  const finalEntries = g.count === 0 ? entries.slice(-25) : g.matches.slice(0, 60);
  const r = hush.formatChunks(finalEntries, total, ctx.max_chars || 0);
  return { text: r.text, summary: `c/c++ build failed (exit=${ctx.exit_code})`, truncated: Boolean(r.truncated) };
}
