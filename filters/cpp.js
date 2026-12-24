function match(ctx) {
  if (ctx.builtin) return false;
  return /(?:^|[\s/\\])(?:cmake|ninja|make|g\+\+|clang\+\+|gcc|clang)(?:\.exe)?(?:\s|$)/i.test(ctx.cmd);
}

function filter(ctx) {
  const lines = ctx.lines
    .map(l => lsh.relpath(l))
    .filter(l => !/^\[\d+\/\d+\]\s+Building\s+|^--\s+(?:Check for|Detecting|Found)\s+/.test(l));

  if (ctx.exit_code === 0) {
    const summary = lines.filter(l => /Built target|Configuring done|Generating done|Nothing to be done/i.test(l));
    if (summary.length > 0) {
      return { text: summary.slice(-6).join("\n"), summary: summary[summary.length - 1].trim() };
    }
    return { text: lines.filter(l => l.trim() !== "").slice(-6).join("\n"), summary: "c/c++ build OK" };
  }

  const kept = [];
  const include = new Array(lines.length).fill(false);
  for (let i = 0; i < lines.length; i++) {
    if (/^.+?:\d+:(?:\d+:)?\s*(?:fatal )?error:|undefined reference|ld returned \d+ exit|CMake Error/i.test(lines[i])) {
      for (let j = Math.max(0, i - 1); j <= Math.min(lines.length - 1, i + 2); j++) {
        include[j] = true;
      }
    }
  }
  for (let i = 0; i < lines.length; i++) {
    if (include[i]) kept.push(lines[i]);
  }
  if (kept.length === 0) {
    return { text: lines.slice(-25).join("\n"), summary: `c/c++ build failed (exit=${ctx.exit_code})` };
  }
  return { text: kept.slice(0, 60).join("\n"), summary: `c/c++ build failed (exit=${ctx.exit_code})` };
}
