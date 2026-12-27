function match(ctx) {
  if (ctx.builtin) return false;
  if (Array.isArray(ctx.commands)) {
    return ctx.commands.some((c) => {
      const p = c.program || "";
      if (p === "pytest") return true;
      if (!/^python(?:\d+(?:\.\d+)?)?$/i.test(p)) return false;
      const args = c.args || [];
      for (let i = 0; i + 1 < args.length; i++) {
        if (args[i] === "-m" && /^(?:pytest|unittest)$/i.test(args[i + 1])) return true;
      }
      return false;
    });
  }
  return /(?:^|[\s/\\])(?:pytest(?:\.exe)?|python(?:\d+(?:\.\d+)?)?(?:\.exe)?\s+-m\s+(?:pytest|unittest))(?:\s|$)/i.test(ctx.cmd);
}

function filter(ctx) {
  const total = ctx.lines.length;
  const entries = ctx.lines
    .map((l, i) => [i + 1, hush.relpath(l)])
    .filter(([, l]) => !/^(platform |cachedir:|rootdir:|plugins:|collecting \.\.\.)/i.test(l));

  if (ctx.exit_code === 0) {
    const summary = entries.filter(([, l]) => /={3,}\s+.*(passed|skipped|xfailed).*={3,}|^Ran \d+ test|^OK$/i.test(l.trim()));
    if (summary.length > 0) {
      const r = hush.formatChunks(summary, total, ctx.max_chars || 0);
      return { text: r.text, summary: summary[summary.length - 1][1].replace(/=+/g, "").trim(), truncated: Boolean(r.truncated) };
    }
    const tail = entries.filter(([, l]) => l.trim() !== "").slice(-5);
    const r = hush.formatChunks(tail, total, ctx.max_chars || 0);
    return { text: r.text, summary: "python tests OK", truncated: Boolean(r.truncated) };
  }

  const g = hush.grep(entries, /^(?:_{3,}|={3,}\s*(?:FAILURES|ERRORS)|E\s{2,}|FAIL(?:ED)?[:\s]|ERROR[:\s]|Traceback|\s*File\s+"|\w*Error:|\w*Exception:)/, { after: 1 });
  const finalEntries = g.count === 0 ? entries.slice(-25) : g.matches.slice(0, 80);
  const r = hush.formatChunks(finalEntries, total, ctx.max_chars || 0);
  return { text: r.text, summary: `python tests failed (exit=${ctx.exit_code})`, truncated: Boolean(r.truncated) };
}
