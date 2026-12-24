function match(ctx) {
  if (ctx.builtin) return false;
  return /(?:^|[\s/\\])(?:pwsh|powershell)(?:\.exe)?(?:\s|$)|\.ps1(?:\s|$)/i.test(ctx.cmd);
}

function filter(ctx) {
  const lines = ctx.lines.map(l => lsh.relpath(l));

  if (ctx.exit_code === 0) {
    const pester = lines.filter(l => /Tests completed|Passed:\s*\d+|Failed:\s*0|\[\+\]/i.test(l));
    if (pester.length > 0) {
      return { text: pester.slice(-6).join("\n"), summary: pester[pester.length - 1].trim() };
    }
    const nonEmpty = lines.filter(l => l.trim() !== "");
    if (nonEmpty.length <= 12) return null;
    return { text: nonEmpty.slice(-6).join("\n"), summary: `pwsh OK (${nonEmpty.length}L -> 6L)` };
  }

  const kept = [];
  const include = new Array(lines.length).fill(false);
  for (let i = 0; i < lines.length; i++) {
    if (/^\s*Line\s*\||^\s*\[-\]|^(?:Exception|ParserError|RuntimeException|InvalidOperation):|\bthrow\b|\berror\b/i.test(lines[i])) {
      for (let j = Math.max(0, i - 1); j <= Math.min(lines.length - 1, i + 3); j++) {
        include[j] = true;
      }
    }
  }
  for (let i = 0; i < lines.length; i++) {
    if (include[i]) kept.push(lines[i]);
  }
  if (kept.length === 0) return null;
  return { text: kept.slice(0, 50).join("\n"), summary: `pwsh failed (exit=${ctx.exit_code})` };
}
