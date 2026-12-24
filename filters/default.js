// Embedded catch-all fallback filter for commands without a dedicated JS plugin.
// Lowest priority (-1000000) so it always runs last in the single filter chain.
const priority = -1000000;

function match(ctx) {
  return true;
}

function dedupLines(lines) {
  const out = [];
  let prev = null;
  let repeatCount = 0;
  let blankRun = 0;

  function flushRepeat() {
    if (repeatCount > 0) {
      out.push(`  ... (repeated ${repeatCount} more times)`);
      repeatCount = 0;
    }
  }

  for (let i = 0; i < lines.length; i++) {
    const line = lines[i];
    if (line.trim() === "") {
      flushRepeat();
      blankRun++;
      if (blankRun <= 1) out.push("");
      prev = "";
      continue;
    }
    blankRun = 0;
    if (prev === line) {
      repeatCount++;
      continue;
    }
    flushRepeat();
    out.push(line);
    prev = line;
  }
  flushRepeat();
  return out;
}

function extractDiagnostics(lines) {
  const diagRe = /(?:^.+?:\d+(?::\d+)?:\s*(?:error|fatal|warning)|^(?:error|fatal|panic|traceback|exception|fail(?:ed)?)\b|\b(?:CS\d{4}|MSB\d{4}|E\d{4}|TS\d{4})\b)/i;
  const include = new Array(lines.length).fill(false);
  let hits = 0;
  for (let i = 0; i < lines.length; i++) {
    if (diagRe.test(lines[i])) {
      hits++;
      const lo = Math.max(0, i - 1);
      const hi = Math.min(lines.length, i + 3);
      for (let j = lo; j < hi; j++) include[j] = true;
    }
  }
  if (hits === 0) return null;
  const kept = [];
  for (let i = 0; i < lines.length; i++) {
    if (include[i]) kept.push(lines[i]);
  }
  return kept;
}

function aggregateWarnings(lines) {
  const warnRe = /\bwarning(?:\s+[A-Z0-9]+)?\s*:/i;
  const counts = {};
  const nonWarn = [];
  let totalWarns = 0;
  for (let i = 0; i < lines.length; i++) {
    const l = lines[i];
    if (warnRe.test(l)) {
      totalWarns++;
      const idx = l.lastIndexOf(":");
      const key = (idx >= 0 ? l.slice(idx + 1) : l).trim().slice(0, 80);
      counts[key] = (counts[key] || 0) + 1;
    } else {
      nonWarn.push(l);
    }
  }
  if (totalWarns <= 6) return lines;
  nonWarn.push(`[aggregated ${totalWarns} warnings across ${Object.keys(counts).length} distinct types]`);
  return nonWarn;
}

function formatDur(ms) {
  return ms >= 1000 ? `${(ms / 1000).toFixed(2)}s` : `${ms}ms`;
}

function filter(ctx) {
  const rawLines = Array.isArray(ctx.lines) ? ctx.lines : [];
  let lines = rawLines.map(l => lsh.relpath(l));
  lines = dedupLines(lines);

  if (ctx.exit_code !== 0) {
    const diag = extractDiagnostics(lines);
    if (diag) lines = diag;
  } else {
    lines = aggregateWarnings(lines);
  }

  let text = lines.join("\n");
  let truncated = false;
  if (ctx.max_chars > 0 && text.length > ctx.max_chars) {
    text = lsh.truncate(text, ctx.max_chars);
    truncated = true;
  }

  const summary =
    ctx.exit_code === 0
      ? `OK (${lines.length}L, ${formatDur(ctx.duration_ms || 0)})`
      : `exit=${ctx.exit_code} (${lines.length}L, ${formatDur(ctx.duration_ms || 0)})`;

  return {
    text,
    summary,
    truncated,
  };
}
