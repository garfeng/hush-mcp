function match(ctx) {
  if (ctx.builtin) return false;
  return /(?:^|[\s/\\])(?:pytest(?:\.exe)?|python(?:\d+(?:\.\d+)?)?(?:\.exe)?\s+-m\s+(?:pytest|unittest))(?:\s|$)/i.test(ctx.cmd);
}

function filter(ctx) {
  const lines = ctx.lines
    .map(l => lsh.relpath(l))
    .filter(l => !/^(platform |cachedir:|rootdir:|plugins:|collecting \.\.\.)/i.test(l));

  if (ctx.exit_code === 0) {
    const summary = lines.filter(l => /={3,}\s+.*(passed|skipped|xfailed).*={3,}|^Ran \d+ test|^OK$/i.test(l.trim()));
    if (summary.length > 0) {
      return { text: summary.join("\n"), summary: summary[summary.length - 1].replace(/=+/g, "").trim() };
    }
    return { text: lines.filter(l => l.trim() !== "").slice(-5).join("\n"), summary: "python tests OK" };
  }

  const kept = [];
  for (let i = 0; i < lines.length; i++) {
    const l = lines[i];
    if (/^(_{3,}|={3,}\s*(FAILURES|ERRORS)|E\s{2,}|FAILED\s+|ERROR\s+|Traceback|File\s+"|\w*Error:|\w*Exception:)/.test(l)) {
      kept.push(l);
    }
  }
  if (kept.length === 0) {
    return { text: lines.slice(-25).join("\n"), summary: `python failed (exit=${ctx.exit_code})` };
  }
  return { text: kept.slice(0, 60).join("\n"), summary: `python tests failed (exit=${ctx.exit_code})` };
}
