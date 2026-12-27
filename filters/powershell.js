function match(ctx) {
  if (ctx.builtin) return false;
  if (Array.isArray(ctx.commands)) {
    return ctx.commands.some((c) => /^(?:pwsh|powershell)$/i.test(c.program || "") || /\.ps1$/i.test(c.raw || ""));
  }
  return /(?:^|[\s/\\])(?:pwsh|powershell)(?:\.exe)?(?:\s|$)|\.ps1(?:\s|$)/i.test(ctx.cmd);
}

function filter(ctx) {
  const total = ctx.lines.length;
  const entries = ctx.lines.map((l, i) => [i + 1, hush.relpath(l)]);

  if (ctx.exit_code === 0) {
    const pester = entries.filter(([, l]) => /Tests completed|Passed:\s*\d+|Failed:\s*0|\[\+\]/i.test(l));
    if (pester.length > 0) {
      const slice = pester.slice(-6);
      const r = hush.formatChunks(slice, total, ctx.max_chars || 0);
      return { text: r.text, summary: slice[slice.length - 1][1].trim(), truncated: Boolean(r.truncated) };
    }
    const nonEmpty = entries.filter(([, l]) => l.trim() !== "");
    if (nonEmpty.length <= 80) return null;
    const r = hush.formatChunks(nonEmpty.slice(-6), total, ctx.max_chars || 0);
    return { text: r.text, summary: `pwsh OK (${nonEmpty.length}L -> 6L)`, truncated: Boolean(r.truncated) };
  }

  const g = hush.grep(entries, /^\s*Line\s*\||^\s*\[-\]|^(?:Exception|ParserError|RuntimeException|InvalidOperation):|^\s*error(?:\[[^\]]+\])?:|^\s*-->\s|\bFAILED\b|\bthrow\b|\berror\b/i, { before: 1, after: 3 });
  if (g.count === 0) return null;
  const r = hush.formatChunks(g.matches.slice(0, 80), total, ctx.max_chars || 0);
  return { text: r.text, summary: `pwsh failed (exit=${ctx.exit_code})`, truncated: Boolean(r.truncated) };
}
