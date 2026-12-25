// Embedded catch-all fallback filter for commands without a dedicated JS plugin.
// Lowest priority (-1000000) so it always runs last in the single filter chain.
const priority = -1000000;

function match(ctx) {
  return true;
}

function dedupEntries(entries) {
  const out = [];
  let prev = null;
  let repeatCount = 0;
  let blankRun = 0;

  function flushRepeat() {
    if (repeatCount > 0) {
      out.push([0, `  ... (repeated ${repeatCount} more times)`]);
      repeatCount = 0;
    }
  }

  for (let i = 0; i < entries.length; i++) {
    const [n, line] = entries[i];
    if (line.trim() === "") {
      flushRepeat();
      blankRun++;
      if (blankRun <= 1) out.push([n, ""]);
      prev = "";
      continue;
    }
    blankRun = 0;
    if (prev === line) {
      repeatCount++;
      continue;
    }
    flushRepeat();
    out.push([n, line]);
    prev = line;
  }
  flushRepeat();
  return out;
}

function extractDiagnostics(entries) {
  const diagRe = /(?:^.+?:\d+(?::\d+)?:\s*(?:error|fatal|warning)|^(?:error|fatal|panic|traceback|exception|fail(?:ed)?)\b|\b(?:CS\d{4}|MSB\d{4}|E\d{4}|TS\d{4})\b)/i;
  const include = new Array(entries.length).fill(false);
  let hits = 0;
  for (let i = 0; i < entries.length; i++) {
    if (diagRe.test(entries[i][1])) {
      hits++;
      const lo = Math.max(0, i - 1);
      const hi = Math.min(entries.length, i + 3);
      for (let j = lo; j < hi; j++) include[j] = true;
    }
  }
  if (hits === 0) return null;
  const kept = [];
  for (let i = 0; i < entries.length; i++) {
    if (include[i]) kept.push(entries[i]);
  }
  return kept;
}

function aggregateWarnings(entries) {
  const warnRe = /\bwarning(?:\s+[A-Z0-9]+)?\s*:/i;
  const counts = {};
  const nonWarn = [];
  let totalWarns = 0;
  for (let i = 0; i < entries.length; i++) {
    const [n, l] = entries[i];
    if (warnRe.test(l)) {
      totalWarns++;
      const idx = l.lastIndexOf(":");
      const key = (idx >= 0 ? l.slice(idx + 1) : l).trim().slice(0, 80);
      counts[key] = (counts[key] || 0) + 1;
    } else {
      nonWarn.push([n, l]);
    }
  }
  if (totalWarns <= 6) return entries;
  nonWarn.push([0, `[aggregated ${totalWarns} warnings across ${Object.keys(counts).length} distinct types]`]);
  return nonWarn;
}

function formatDur(ms) {
  return ms >= 1000 ? `${(ms / 1000).toFixed(2)}s` : `${ms}ms`;
}

function filter(ctx) {
  const rawLines = Array.isArray(ctx.lines) ? ctx.lines : [];
  let entries = rawLines.map((l, i) => [i + 1, lsh.relpath(l)]);
  entries = dedupEntries(entries);

  if (ctx.exit_code !== 0) {
    const diag = extractDiagnostics(entries);
    if (diag) entries = diag;
  } else {
    entries = aggregateWarnings(entries);
  }

  const res = lsh.formatChunks(entries, rawLines.length, ctx.max_chars || 0);
  const summary =
    ctx.exit_code === 0
      ? `OK (${entries.length}L, ${formatDur(ctx.duration_ms || 0)})`
      : `exit=${ctx.exit_code} (${entries.length}L, ${formatDur(ctx.duration_ms || 0)})`;

  return {
    text: res.text,
    summary,
    truncated: Boolean(res.truncated),
  };
}
