function match(ctx) {
  if (ctx.builtin) return false;
  return /(?:^|[\s/\\])(?:pwsh|powershell)(?:\.exe)?(?:\s|$)|\.ps1(?:\s|$)/i.test(ctx.cmd);
}

function filter(ctx) {
  const total = ctx.lines.length;
  const entries = ctx.lines.map((l, i) => [i + 1, lsh.relpath(l)]);

  if (ctx.exit_code === 0) {
    const pester = entries.filter(([, l]) => /Tests completed|Passed:\s*\d+|Failed:\s*0|\[\+\]/i.test(l));
    if (pester.length > 0) {
      const slice = pester.slice(-6);
      const r = lsh.formatChunks(slice, total, ctx.max_chars || 0);
      return { text: r.text, summary: slice[slice.length - 1][1].trim(), truncated: Boolean(r.truncated) };
    }
    const nonEmpty = entries.filter(([, l]) => l.trim() !== "");
    if (nonEmpty.length <= 12) return null;
    const r = lsh.formatChunks(nonEmpty.slice(-6), total, ctx.max_chars || 0);
    return { text: r.text, summary: `pwsh OK (${nonEmpty.length}L -> 6L)`, truncated: Boolean(r.truncated) };
  }

  const kept = [];
  const include = new Array(entries.length).fill(false);
  for (let i = 0; i < entries.length; i++) {
    if (/^\s*Line\s*\||^\s*\[-\]|^(?:Exception|ParserError|RuntimeException|InvalidOperation):|\bthrow\b|\berror\b/i.test(entries[i][1])) {
      for (let j = Math.max(0, i - 1); j <= Math.min(entries.length - 1, i + 3); j++) {
        include[j] = true;
      }
    }
  }
  for (let i = 0; i < entries.length; i++) {
    if (include[i]) kept.push(entries[i]);
  }
  if (kept.length === 0) return null;
  const r = lsh.formatChunks(kept.slice(0, 50), total, ctx.max_chars || 0);
  return { text: r.text, summary: `pwsh failed (exit=${ctx.exit_code})`, truncated: Boolean(r.truncated) };
}
