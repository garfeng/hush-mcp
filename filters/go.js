function match(ctx) {
  if (ctx.builtin) return false;
  return /(?:^|[\s/\\])go(?:\.exe)?\s+(build|test|vet|run)(?:\s|$)/i.test(ctx.cmd);
}

function filter(ctx) {
  const lines = ctx.lines
    .map(l => lsh.relpath(l))
    .filter(l => !/^go: downloading /.test(l));

  if (ctx.exit_code === 0) {
    const kept = lines.filter(l => /^(ok\s+\S+|PASS$|\?\s+\S+\s+\[no test files\])/.test(l.trim()));
    if (kept.length === 0) {
      const nonEmpty = lines.filter(l => l.trim() !== "");
      if (nonEmpty.length === 0) return { text: "OK", summary: "go OK" };
      return { text: nonEmpty.slice(-6).join("\n"), summary: `go OK (${nonEmpty.length}L)` };
    }
    return { text: kept.join("\n"), summary: `${kept.length} pkg(s) OK` };
  }

  // Exit != 0: keep compiler errors, --- FAIL blocks, and panics
  const kept = [];
  let inFail = false;
  for (let i = 0; i < lines.length; i++) {
    const l = lines[i];
    if (/^---\s+FAIL:|^#\s+\S+|^FAIL\s+\S+|^panic:/.test(l)) {
      inFail = true;
      kept.push(l);
      continue;
    }
    if (/^===\s+(RUN|PAUSE|CONT)|^---\s+PASS:|^ok\s+\S+/.test(l)) {
      inFail = false;
      continue;
    }
    if (inFail || /^.+?:\d+:(?:\d+:)?\s+/.test(l) || /\bfail\b|\berror\b/i.test(l)) {
      kept.push(l);
    }
  }
  if (kept.length === 0) {
    return { text: lines.slice(-25).join("\n"), summary: `go failed (exit=${ctx.exit_code})` };
  }
  return { text: kept.slice(0, 60).join("\n"), summary: `go failed (exit=${ctx.exit_code})` };
}
