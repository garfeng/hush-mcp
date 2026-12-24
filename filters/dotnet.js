function match(ctx) {
  if (ctx.builtin) return false;
  return /(?:^|[\s/\\])(dotnet(?:\.exe)?\s+(build|test|publish|restore)|msbuild(?:\.exe)?)(?:\s|$)/i.test(ctx.cmd);
}

function filter(ctx) {
  const lines = ctx.lines.filter(l =>
    !/Determining projects to restore|All projects are up-to-date for restore|You are using a preview version of \.NET|^\s*Restore complete/i.test(l)
  );

  // Aggregate repeated MSBuild warnings by code
  const warnCounts = new Map();
  const warnFirst = new Map();
  const out = [];

  for (const raw of lines) {
    const line = lsh.relpath(raw);
    const wm = line.match(/^(.+?)\((\d+)(?:,\d+)?\):\s*warning\s+([A-Z]+\d+):/i);
    if (wm) {
      const code = wm[3].toUpperCase();
      warnCounts.set(code, (warnCounts.get(code) || 0) + 1);
      if (!warnFirst.has(code)) warnFirst.set(code, `${wm[1]}:${wm[2]}`);
      continue;
    }
    out.push(line);
  }

  if (ctx.exit_code === 0) {
    const summaryLines = out.filter(l =>
      /^(Build succeeded|Passed!|Total tests:|Tests run:|Time Elapsed)/i.test(l.trim())
    );
    for (const [code, cnt] of warnCounts.entries()) {
      summaryLines.push(`warning ${code} x ${cnt} (first: ${warnFirst.get(code)})`);
    }
    if (summaryLines.length === 0) {
      const tail = out.filter(l => l.trim() !== "").slice(-5);
      return { text: tail.join("\n"), summary: `dotnet OK (${warnCounts.size} warn codes)` };
    }
    return { text: summaryLines.join("\n"), summary: summaryLines[0].trim() };
  }

  // Exit != 0: keep MSBuild errors, test failures, and exception context
  const kept = [];
  const include = new Array(out.length).fill(false);
  for (let i = 0; i < out.length; i++) {
    if (/\berror\s+[A-Z]{2,}\d+\b|Unhandled exception|^\s*Failed\s+|Build FAILED|Failed!/i.test(out[i])) {
      for (let j = Math.max(0, i - 1); j <= Math.min(out.length - 1, i + 2); j++) {
        include[j] = true;
      }
    }
  }
  let omitted = 0;
  for (let i = 0; i < out.length; i++) {
    if (include[i]) {
      if (omitted > 0 && kept.length > 0) kept.push(`... [${omitted} lines omitted] ...`);
      omitted = 0;
      kept.push(out[i]);
    } else {
      omitted++;
    }
  }
  if (kept.length === 0) {
    return { text: out.slice(-20).join("\n"), summary: `dotnet failed (exit=${ctx.exit_code})` };
  }
  for (const [code, cnt] of warnCounts.entries()) {
    kept.push(`warning ${code} x ${cnt} (first: ${warnFirst.get(code)})`);
  }
  return { text: kept.slice(0, 50).join("\n"), summary: `dotnet failed (exit=${ctx.exit_code})` };
}
