function match(ctx) {
  if (ctx.builtin) return false;
  return /(?:^|[\s/\\])(?:mvn|mvnw|gradle|gradlew)(?:\.cmd|\.bat)?(?:\s|$)/i.test(ctx.cmd);
}

function filter(ctx) {
  const lines = ctx.lines
    .map(l => lsh.relpath(l))
    .filter(l => !/^\[INFO\]\s+Downloading|^\[INFO\]\s+Downloaded|^>\s+Task\s+:\S+\s+(?:UP-TO-DATE|FROM-CACHE)/.test(l));

  if (ctx.exit_code === 0) {
    const summary = lines.filter(l => /BUILD SUCCESS|Tests run:/i.test(l));
    if (summary.length > 0) {
      return { text: summary.slice(-6).join("\n"), summary: summary[summary.length - 1].trim() };
    }
    return { text: lines.filter(l => l.trim() !== "").slice(-6).join("\n"), summary: "jvm build OK" };
  }

  const kept = lines.filter(l => /^\[ERROR\]|^>\s+Task\s+.*FAILED|BUILD FAILURE|Exception:|^\s*at\s+/.test(l));
  if (kept.length === 0) {
    return { text: lines.slice(-25).join("\n"), summary: `jvm build failed (exit=${ctx.exit_code})` };
  }
  return { text: kept.slice(0, 60).join("\n"), summary: `jvm build failed (exit=${ctx.exit_code})` };
}
