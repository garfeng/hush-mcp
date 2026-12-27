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
      out.push([n, line]);
      prev = null;
      continue;
    }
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
  const g = hush.grep(entries, diagRe, { before: 1, after: 2 });
  return g.count > 0 ? g.matches : null;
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
  let entries = rawLines.map((l, i) => [i + 1, hush.relpath(l)]);
  entries = dedupEntries(entries);

  if (ctx.exit_code !== 0 && entries.length > 80) {
    const diag = extractDiagnostics(entries);
    if (diag) entries = diag;
  } else if (ctx.exit_code === 0) {
    entries = aggregateWarnings(entries);
  }

  const unchanged =
    entries.length === rawLines.length &&
    entries.every((e, i) => e[1] === rawLines[i]);
  const maxChars = ctx.max_chars || 0;
  const combined = typeof ctx.combined === "string" ? ctx.combined : "";
  const summary =
    ctx.exit_code === 0
      ? `OK (${entries.length}L, ${formatDur(ctx.duration_ms || 0)})`
      : `exit=${ctx.exit_code} (${entries.length}L, ${formatDur(ctx.duration_ms || 0)})`;

  if (unchanged && (maxChars === 0 || combined.length <= maxChars)) {
    return { text: combined, summary, truncated: false };
  }

  const res = hush.formatChunks(entries, rawLines.length, maxChars);
  return {
    text: res.text,
    summary,
    truncated: Boolean(res.truncated),
  };
}
