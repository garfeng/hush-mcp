function match(ctx) {
  if (ctx.builtin) return false;
  if (Array.isArray(ctx.commands)) {
    return ctx.commands.some((c) => {
      if (c.program !== "go") return false;
      const sub = (c.args || []).find((a) => !a.startsWith("-"));
      return /^(?:build|test|vet|run)$/i.test(sub || "");
    });
  }
  return /(?:^|[\s/\\])go(?:\.exe)?\s+(build|test|vet|run)(?:\s|$)/i.test(ctx.cmd);
}

function filter(ctx) {
  const total = ctx.lines.length;
  const entries = ctx.lines
    .map((l, i) => [i + 1, hush.relpath(l)])
    .filter(([, l]) => !/^go: downloading /.test(l));

  if (ctx.exit_code === 0) {
    const kept = entries.filter(([, l]) => /^(ok\s+\S+|PASS$|\?\s+\S+\s+\[no test files\])/.test(l.trim()));
    if (kept.length === 0) {
      const nonEmpty = entries.filter(([, l]) => l.trim() !== "");
      if (nonEmpty.length === 0) return { text: "OK", summary: "go OK" };
      const r = hush.formatChunks(nonEmpty.slice(-6), total, ctx.max_chars || 0);
      return { text: r.text, summary: `go OK (${nonEmpty.length}L)`, truncated: Boolean(r.truncated) };
    }
    const r = hush.formatChunks(kept, total, ctx.max_chars || 0);
    return { text: r.text, summary: `${kept.length} pkg(s) OK`, truncated: Boolean(r.truncated) };
  }

  // Exit != 0: keep compiler errors, --- FAIL blocks, and panics
  const kept = [];
  let inFail = false;
  for (let i = 0; i < entries.length; i++) {
    const [, l] = entries[i];
    if (/^---\s+FAIL:|^#\s+\S+|^FAIL\s+\S+|^panic:/.test(l)) {
      inFail = true;
      kept.push(entries[i]);
      continue;
    }
    if (/^===\s+(RUN|PAUSE|CONT)|^---\s+PASS:|^ok\s+\S+/.test(l)) {
      inFail = false;
      continue;
    }
    if (inFail || /^.+?:\d+:(?:\d+:)?\s+/.test(l) || /\bfail\b|\berror\b/i.test(l)) {
      kept.push(entries[i]);
    }
  }
  const finalEntries = kept.length === 0 ? entries.slice(-25) : kept.slice(0, 60);
  const r = hush.formatChunks(finalEntries, total, ctx.max_chars || 0);
  return { text: r.text, summary: `go failed (exit=${ctx.exit_code})`, truncated: Boolean(r.truncated) };
}
