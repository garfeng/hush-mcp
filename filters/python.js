function match(ctx) {
  if (ctx.builtin) return false;
  return /(?:^|[\s/\\])(?:pytest(?:\.exe)?|python(?:\d+(?:\.\d+)?)?(?:\.exe)?\s+-m\s+(?:pytest|unittest))(?:\s|$)/i.test(ctx.cmd);
}

function filter(ctx) {
  const total = ctx.lines.length;
  const entries = ctx.lines
    .map((l, i) => [i + 1, lsh.relpath(l)])
    .filter(([, l]) => !/^(platform |cachedir:|rootdir:|plugins:|collecting \.\.\.)/i.test(l));

  if (ctx.exit_code === 0) {
    const summary = entries.filter(([, l]) => /={3,}\s+.*(passed|skipped|xfailed).*={3,}|^Ran \d+ test|^OK$/i.test(l.trim()));
    if (summary.length > 0) {
      const r = lsh.formatChunks(summary, total, ctx.max_chars || 0);
      return { text: r.text, summary: summary[summary.length - 1][1].replace(/=+/g, "").trim(), truncated: Boolean(r.truncated) };
    }
    const tail = entries.filter(([, l]) => l.trim() !== "").slice(-5);
    const r = lsh.formatChunks(tail, total, ctx.max_chars || 0);
    return { text: r.text, summary: "python tests OK", truncated: Boolean(r.truncated) };
  }

  const g = lsh.grep(entries, /^(?:_{3,}|={3,}\s*(?:FAILURES|ERRORS)|E\s{2,}|FAILED\s+|ERROR\s+|Traceback|File\s+"|\w*Error:|\w*Exception:)/);
  const finalEntries = g.count === 0 ? entries.slice(-25) : g.matches.slice(0, 60);
  const r = lsh.formatChunks(finalEntries, total, ctx.max_chars || 0);
  return { text: r.text, summary: `python tests failed (exit=${ctx.exit_code})`, truncated: Boolean(r.truncated) };
}
