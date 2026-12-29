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
      /^(Build succeeded|Passed!|Total tests:|Tests run:|Test Run Successful|Time Elapsed|Total time:|Passed:|Failed:|Skipped:|生成成功|已通过!|测试运行成功|已用时间|测试总数:|通过数:|失败数:|跳过数:|总时间:|总计:|通过:|失败:)/i.test(l.trim())
    );
    const firstSummary = summaryLines.length > 0 ? summaryLines[0][1].trim() : `dotnet OK (${warnCounts.size} warn codes)`;
    for (const [code, cnt] of warnCounts.entries()) {
      summaryLines.push([0, `warning ${code} x ${cnt} (first: ${warnFirst.get(code)})`]);
    }
    const finalEntries = summaryLines.length === 0 ? out.filter(([, l]) => l.trim() !== "").slice(-5) : summaryLines;
    const r = hush.formatChunks(finalEntries, total, ctx.max_chars || 0);
    return { text: r.text, summary: firstSummary, truncated: Boolean(r.truncated) };
  }

  // Exit != 0: keep MSBuild errors, test failures, crashes, custom markers, and summary (English & Chinese)
  const crashRe = /Fatal error|测试主机进程崩溃|测试运行已中止|The active test run was aborted|Test Run Aborted|Test host process crashed|AccessViolationException|StackOverflowException|Segmentation fault|Process is terminating/i;
  const concreteErrRe = /(?:\berror|错误)\s+[A-Z]{2,}\d+\b|MSB\d{4}:|Unhandled exception|未经处理的异常|^\s*(?:Failed|FAIL|失败)[:\s]|\[DEFECT\]|\[REGRESSION\??\]|\[PROBE\]|Fatal error|测试主机进程崩溃|测试运行已中止|The active test run was aborted|Test Run Aborted|Test host process crashed|AccessViolationException|StackOverflowException|Segmentation fault|Process is terminating/i;
  const g = hush.grep(
    out,
    /(?:\berror|错误)\s+[A-Z]{2,}\d+\b|MSB\d{4}:|Unhandled exception|未经处理的异常|^\s*(?:Failed|FAIL|失败)[:\s]|^\s*Total:\s*\d+|Build FAILED|生成失败|Failed!|失败!|已通过!|总计:|测试总数:|通过数:|失败数:|跳过数:|\[DEFECT\]|\[REGRESSION\??\]|\[PROBE\]|Fatal error|测试主机进程崩溃|测试运行已中止|The active test run was aborted|Test Run Aborted|Test host process crashed|AccessViolationException|StackOverflowException|Segmentation fault|Process is terminating/i,
    { before: 0, after: 4 }
  );
  const nonEmptyOut = out.filter(([, l]) => l.trim() !== "");
  const hasCrash = out.some(([, l]) => crashRe.test(l));
  const hasConcreteErr = g.matches.some((m) => concreteErrRe.test(Array.isArray(m) ? m[1] : (m.text || "")));

  let finalEntries;
  if (g.count === 0 || !hasConcreteErr) {
    // Circuit breaker: never return an empty shell like "生成失败。0 个警告 0 个错误" on exit != 0
    finalEntries = nonEmptyOut.slice(-25);
  } else if (hasCrash) {
    // Merge matched error lines with the last 25 non-empty lines so crash stack traces are preserved
    const byLine = new Map();
    for (const m of g.matches) {
      const ln = Array.isArray(m) ? m[0] : m.line;
      const txt = Array.isArray(m) ? m[1] : m.text;
      byLine.set(ln, txt);
    }
    for (const entry of nonEmptyOut.slice(-25)) byLine.set(entry[0], entry[1]);
    finalEntries = Array.from(byLine.entries()).sort((a, b) => a[0] - b[0]);
  } else {
    finalEntries = g.matches;
  }
  for (const [code, cnt] of warnCounts.entries()) {
    finalEntries.push([0, `warning ${code} x ${cnt} (first: ${warnFirst.get(code)})`]);
  }
  const r = hush.formatChunks(finalEntries, total, ctx.max_chars || 0);
  return { text: r.text, summary: `dotnet failed (exit=${ctx.exit_code})`, truncated: Boolean(r.truncated) };
}
