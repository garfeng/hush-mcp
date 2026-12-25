function match(ctx) {
  if (ctx.builtin) return false;
  return /(?:^|[\s/\\])(?:mvn|mvnw|gradle|gradlew)(?:\.cmd|\.bat)?(?:\s|$)/i.test(ctx.cmd);
}

function filter(ctx) {
  const total = ctx.lines.length;
  const entries = ctx.lines
    .map((l, i) => [i + 1, lsh.relpath(l)])
    .filter(([, l]) => !/^\[INFO\]\s+Downloading|^\[INFO\]\s+Downloaded|^>\s+Task\s+:\S+\s+(?:UP-TO-DATE|FROM-CACHE)/.test(l));

  if (ctx.exit_code === 0) {
    const summary = entries.filter(([, l]) => /BUILD SUCCESS|Tests run:/i.test(l));
    if (summary.length > 0) {
      const slice = summary.slice(-6);
      const r = lsh.formatChunks(slice, total, ctx.max_chars || 0);
      return { text: r.text, summary: slice[slice.length - 1][1].trim(), truncated: Boolean(r.truncated) };
    }
    const tail = entries.filter(([, l]) => l.trim() !== "").slice(-6);
    const r = lsh.formatChunks(tail, total, ctx.max_chars || 0);
    return { text: r.text, summary: "jvm build OK", truncated: Boolean(r.truncated) };
  }

  const kept = entries.filter(([, l]) => /^\[ERROR\]|^>\s+Task\s+.*FAILED|BUILD FAILURE|Exception:|^\s*at\s+/.test(l));
  const finalEntries = kept.length === 0 ? entries.slice(-25) : kept.slice(0, 60);
  const r = lsh.formatChunks(finalEntries, total, ctx.max_chars || 0);
  return { text: r.text, summary: `jvm build failed (exit=${ctx.exit_code})`, truncated: Boolean(r.truncated) };
}
