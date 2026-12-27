function match(ctx) {
  if (ctx.builtin) return false;
  if (Array.isArray(ctx.commands)) {
    return ctx.commands.some((c) => {
      if (c.program === "msbuild") return true;
      if (c.program !== "dotnet") return false;
      const sub = (c.args || []).find((a) => !a.startsWith("-"));
      return /^(?:build|test|publish|restore|run)$/i.test(sub || "");
    });
  }
  return /(?:^|[\s/\\])(dotnet(?:\.exe)?\s+(build|test|publish|restore|run)|msbuild(?:\.exe)?)(?:\s|$)/i.test(ctx.cmd);
}

function isDotnetRun(ctx) {
  if (Array.isArray(ctx.commands)) {
    return ctx.commands.some((c) => {
      if (c.program !== "dotnet") return false;
      const sub = (c.args || []).find((a) => !a.startsWith("-"));
      return /^run$/i.test(sub || "");
    });
  }
  return /(?:^|[\s/\\])dotnet(?:\.exe)?\s+run(?:\s|$)/i.test(ctx.cmd || "");
}

function filter(ctx) {
  const total = ctx.lines.length;
  const rawEntries = ctx.lines
    .map((l, i) => [i + 1, hush.relpath(l)])
    .filter(([, l]) =>
      !/Determining projects to restore|All projects are up-to-date for restore|You are using a preview version of \.NET|^\s*Restore complete|正在确定要还原的项目|所有项目均是最新的，无法还原|还原完成/i.test(l)
    );

  // Aggregate repeated MSBuild warnings by code (English `warning CODE:` & Chinese `警告 CODE:`)
  const warnCounts = new Map();
  const warnFirst = new Map();
  const out = [];

  for (const [n, line] of rawEntries) {
    const wm =
      line.match(/^(.+?)\((\d+)(?:,\d+)?\):\s*(?:warning|警告)\s+([A-Z]+\d+)\s*:/i) ||
      line.match(/^(.+?)\s*:\s*(?:warning|警告)\s+([A-Z]+\d+)\s*:/i);
    if (wm) {
      const hasLine = wm.length === 4;
      const code = (hasLine ? wm[3] : wm[2]).toUpperCase();
      const loc = hasLine ? `${wm[1]}:${wm[2]}` : wm[1].trim();
      warnCounts.set(code, (warnCounts.get(code) || 0) + 1);
      if (!warnFirst.has(code)) warnFirst.set(code, loc);
      continue;
    }
    out.push([n, line]);
  }

  // `dotnet run` executes user code: keep all program output on both exit=0 and exit!=0,
  // only stripping restore noise and folding repeated compiler warnings.
  if (isDotnetRun(ctx)) {
    const finalEntries = out.slice();
    for (const [code, cnt] of warnCounts.entries()) {
      finalEntries.push([0, `warning ${code} x ${cnt} (first: ${warnFirst.get(code)})`]);
    }
    const r = hush.formatChunks(finalEntries, total, ctx.max_chars || 0);
    const summary =
      ctx.exit_code === 0
        ? `dotnet run OK (${warnCounts.size} warn codes)`
        : `dotnet run failed (exit=${ctx.exit_code})`;
    return { text: r.text, summary, truncated: Boolean(r.truncated) };
  }

  if (ctx.exit_code === 0) {
    const summaryLines = out.filter(([, l]) =>
      /^(Build succeeded|Passed!|Total tests:|Tests run:|Test Run Successful|Time Elapsed|生成成功|已通过!|测试运行成功|已用时间|总计:|通过:|失败:)/i.test(l.trim())
    );
    const firstSummary = summaryLines.length > 0 ? summaryLines[0][1].trim() : `dotnet OK (${warnCounts.size} warn codes)`;
    for (const [code, cnt] of warnCounts.entries()) {
      summaryLines.push([0, `warning ${code} x ${cnt} (first: ${warnFirst.get(code)})`]);
    }
    const finalEntries = summaryLines.length === 0 ? out.filter(([, l]) => l.trim() !== "").slice(-5) : summaryLines;
    const r = hush.formatChunks(finalEntries, total, ctx.max_chars || 0);
    return { text: r.text, summary: firstSummary, truncated: Boolean(r.truncated) };
  }

  // Exit != 0: keep MSBuild errors, test failures, summary, and exception context (English & Chinese)
  const g = hush.grep(out, /(?:\berror|错误)\s+[A-Z]{2,}\d+\b|Unhandled exception|未经处理的异常|^\s*(?:Failed|FAIL|失败)[:\s]|^\s*Total:\s*\d+|Build FAILED|生成失败|Failed!|失败!|已通过!|总计:/i, { before: 1, after: 2 });
  const finalEntries = g.count === 0 ? out.slice(-20) : g.matches.slice(0, 50);
  for (const [code, cnt] of warnCounts.entries()) {
    finalEntries.push([0, `warning ${code} x ${cnt} (first: ${warnFirst.get(code)})`]);
  }
  const r = hush.formatChunks(finalEntries, total, ctx.max_chars || 0);
  return { text: r.text, summary: `dotnet failed (exit=${ctx.exit_code})`, truncated: Boolean(r.truncated) };
}
