function match(ctx) {
  if (ctx.builtin) return false;
  return /(?:^|[\s/\\])(dotnet(?:\.exe)?\s+(build|test|publish|restore)|msbuild(?:\.exe)?)(?:\s|$)/i.test(ctx.cmd);
}

function filter(ctx) {
  const total = ctx.lines.length;
  const rawEntries = ctx.lines
    .map((l, i) => [i + 1, lsh.relpath(l)])
    .filter(([, l]) =>
      !/Determining projects to restore|All projects are up-to-date for restore|You are using a preview version of \.NET|^\s*Restore complete/i.test(l)
    );

  // Aggregate repeated MSBuild warnings by code
  const warnCounts = new Map();
  const warnFirst = new Map();
  const out = [];

  for (const [n, line] of rawEntries) {
    const wm = line.match(/^(.+?)\((\d+)(?:,\d+)?\):\s*warning\s+([A-Z]+\d+):/i);
    if (wm) {
      const code = wm[3].toUpperCase();
      warnCounts.set(code, (warnCounts.get(code) || 0) + 1);
      if (!warnFirst.has(code)) warnFirst.set(code, `${wm[1]}:${wm[2]}`);
      continue;
    }
    out.push([n, line]);
  }

  if (ctx.exit_code === 0) {
    const summaryLines = out.filter(([, l]) =>
      /^(Build succeeded|Passed!|Total tests:|Tests run:|Time Elapsed)/i.test(l.trim())
    );
    const firstSummary = summaryLines.length > 0 ? summaryLines[0][1].trim() : `dotnet OK (${warnCounts.size} warn codes)`;
    for (const [code, cnt] of warnCounts.entries()) {
      summaryLines.push([0, `warning ${code} x ${cnt} (first: ${warnFirst.get(code)})`]);
    }
    const finalEntries = summaryLines.length === 0 ? out.filter(([, l]) => l.trim() !== "").slice(-5) : summaryLines;
    const r = lsh.formatChunks(finalEntries, total, ctx.max_chars || 0);
    return { text: r.text, summary: firstSummary, truncated: Boolean(r.truncated) };
  }

  // Exit != 0: keep MSBuild errors, test failures, and exception context
  const kept = [];
  const include = new Array(out.length).fill(false);
  for (let i = 0; i < out.length; i++) {
    if (/\berror\s+[A-Z]{2,}\d+\b|Unhandled exception|^\s*Failed\s+|Build FAILED|Failed!/i.test(out[i][1])) {
      for (let j = Math.max(0, i - 1); j <= Math.min(out.length - 1, i + 2); j++) {
        include[j] = true;
      }
    }
  }
  for (let i = 0; i < out.length; i++) {
    if (include[i]) kept.push(out[i]);
  }
  const finalEntries = kept.length === 0 ? out.slice(-20) : kept.slice(0, 50);
  for (const [code, cnt] of warnCounts.entries()) {
    finalEntries.push([0, `warning ${code} x ${cnt} (first: ${warnFirst.get(code)})`]);
  }
  const r = lsh.formatChunks(finalEntries, total, ctx.max_chars || 0);
  return { text: r.text, summary: `dotnet failed (exit=${ctx.exit_code})`, truncated: Boolean(r.truncated) };
}
