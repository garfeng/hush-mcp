function match(ctx) {
  if (ctx.builtin) return false;
  if (Array.isArray(ctx.commands)) {
    return ctx.commands.some((c) => /^(?:pwsh|powershell)$/i.test(c.program || "") || /\.ps1$/i.test(c.raw || ""));
  }
  return /(?:^|[\s/\\])(?:pwsh|powershell)(?:\.exe)?(?:\s|$)|\.ps1(?:\s|$)/i.test(ctx.cmd);
}

function filter(ctx) {
  const raw = typeof ctx.combined === "string" ? ctx.combined : "";
  const maxChars = ctx.max_chars || 0;
  if (ctx.exit_code === 0) {
    if (maxChars > 0 && raw.length > maxChars) {
      return {
        text: hush.truncate(raw, maxChars),
        summary: `pwsh (${ctx.lines.length}L, truncated)`,
        truncated: true,
      };
    }
    return {
      text: raw,
      summary: `pwsh (${ctx.lines.length}L)`,
      truncated: false,
    };
  }

  const total = ctx.lines.length;
  const entries = ctx.lines.map((l, i) => [i + 1, hush.relpath(l)]);
  const g = hush.grep(
    entries,
    /(?:\berror|错误)\s+[A-Z]{2,}\d+\b|\bFAIL\b|failed to find tool|error occurred in|^(?:error(?:\[[A-Z0-9]+\])?:|thread '[^']+'(?:\s+\(\d+\))?\s+panicked at|panicked at|test .* FAILED$)|^\s*-->\s+|FullyQualifiedErrorId|CategoryInfo|At .+:\d+ char:\d+|Unhandled exception|未经处理的异常|^\s*(?:error|fatal|exception|failed)\b/i,
    { before: 1, after: 4 }
  );
  if (g.count === 0) return null;

  let finalEntries = g.matches.slice(0, 80);
  if (g.matches.length < 4) {
    const byLine = new Map();
    for (const m of finalEntries) {
      const ln = Array.isArray(m) ? m[0] : m.line;
      const txt = Array.isArray(m) ? m[1] : m.text;
      byLine.set(ln, txt);
    }
    const nonEmpty = entries.filter(([, l]) => l.trim() !== "");
    for (const entry of nonEmpty.slice(-15)) {
      byLine.set(entry[0], entry[1]);
    }
    finalEntries = Array.from(byLine.entries()).sort((a, b) => a[0] - b[0]);
  }
  const r = hush.formatChunks(finalEntries, total, maxChars);
  return {
    text: r.text,
    summary: `pwsh failed (exit=${ctx.exit_code})`,
    truncated: Boolean(r.truncated),
  };
}
