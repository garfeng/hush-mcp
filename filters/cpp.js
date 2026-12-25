function match(ctx) {
  if (ctx.builtin) return false;
  return /(?:^|[\s/\\])(?:cmake|ninja|make|g\+\+|clang\+\+|gcc|clang)(?:\.exe)?(?:\s|$)/i.test(ctx.cmd);
}

function filter(ctx) {
  const total = ctx.lines.length;
  const entries = ctx.lines
    .map((l, i) => [i + 1, lsh.relpath(l)])
    .filter(([, l]) => !/^\[\d+\/\d+\]\s+Building\s+|^--\s+(?:Check for|Detecting|Found)\s+/.test(l));

  if (ctx.exit_code === 0) {
    const summary = entries.filter(([, l]) => /Built target|Configuring done|Generating done|Nothing to be done/i.test(l));
    if (summary.length > 0) {
      const slice = summary.slice(-6);
      const r = lsh.formatChunks(slice, total, ctx.max_chars || 0);
      return { text: r.text, summary: slice[slice.length - 1][1].trim(), truncated: Boolean(r.truncated) };
    }
    const tail = entries.filter(([, l]) => l.trim() !== "").slice(-6);
    const r = lsh.formatChunks(tail, total, ctx.max_chars || 0);
    return { text: r.text, summary: "c/c++ build OK", truncated: Boolean(r.truncated) };
  }

  const kept = [];
  const include = new Array(entries.length).fill(false);
  for (let i = 0; i < entries.length; i++) {
    if (/^.+?:\d+:(?:\d+:)?\s*(?:fatal )?error:|undefined reference|ld returned \d+ exit|CMake Error/i.test(entries[i][1])) {
      for (let j = Math.max(0, i - 1); j <= Math.min(entries.length - 1, i + 2); j++) {
        include[j] = true;
      }
    }
  }
  for (let i = 0; i < entries.length; i++) {
    if (include[i]) kept.push(entries[i]);
  }
  const finalEntries = kept.length === 0 ? entries.slice(-25) : kept.slice(0, 60);
  const r = lsh.formatChunks(finalEntries, total, ctx.max_chars || 0);
  return { text: r.text, summary: `c/c++ build failed (exit=${ctx.exit_code})`, truncated: Boolean(r.truncated) };
}
