function match(ctx) {
  if (ctx.builtin) return false;
  return /(?:^|[\s/\\])cargo(?:\.exe)?\s+(build|test|check|clippy|run)(?:\s|$)/i.test(ctx.cmd);
}

function filter(ctx) {
  const lines = ctx.lines
    .map(l => lsh.relpath(l))
    .filter(l => !/^\s*(Compiling|Downloading|Downloaded|Checking|Fresh)\s+/.test(l));

  if (ctx.exit_code === 0) {
    const summary = lines.filter(l => /^\s*(Finished|test result:|running \d+ test)/i.test(l));
    if (summary.length > 0) {
      return { text: summary.join("\n"), summary: summary[summary.length - 1].trim() };
    }
    const tail = lines.filter(l => l.trim() !== "").slice(-6);
    return { text: tail.join("\n"), summary: "cargo OK" };
  }

  const kept = [];
  const include = new Array(lines.length).fill(false);
  for (let i = 0; i < lines.length; i++) {
    if (/^(?:error(?:\[[A-Z0-9]+\])?:|panicked at|test .* FAILED$)|^\s*-->\s+/.test(lines[i])) {
      for (let j = Math.max(0, i - 1); j <= Math.min(lines.length - 1, i + 3); j++) {
        include[j] = true;
      }
    }
  }
  for (let i = 0; i < lines.length; i++) {
    if (include[i]) kept.push(lines[i]);
  }
  if (kept.length === 0) {
    return { text: lines.slice(-25).join("\n"), summary: `cargo failed (exit=${ctx.exit_code})` };
  }
  return { text: kept.slice(0, 60).join("\n"), summary: `cargo failed (exit=${ctx.exit_code})` };
}
