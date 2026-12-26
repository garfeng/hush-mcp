const extensions = ["md", "markdown"];
const aliases = {
  header: ["h1", "h2", "h3"],
  heading: ["h1", "h2", "h3"],
  section: ["h1", "h2", "h3"],
};
const defaults = {
  ref: { before: 2, after: 2 },
  def: { before: 0, maxLines: 120, fallbackAfter: 60 },
  h1: { before: 0, maxLines: 120, fallbackAfter: 60 },
  h2: { before: 0, maxLines: 100, fallbackAfter: 50 },
  h3: { before: 0, maxLines: 80, fallbackAfter: 40 },
};

function trimSig(s) {
  const t = s.trim();
  return t.length > 120 ? t.slice(0, 117) + "..." : t;
}

function extract(ctx) {
  const lines = ctx.lines || [];
  const rawSyms = [];
  let inFence = false;
  let fenceCh = "";

  for (let i = 0; i < lines.length; i++) {
    const raw = lines[i];
    const trimmed = raw.trim();
    if (trimmed.startsWith("```") || trimmed.startsWith("~~~")) {
      const ch = trimmed[0];
      if (!inFence) {
        inFence = true;
        fenceCh = ch;
      } else if (ch === fenceCh) {
        inFence = false;
        fenceCh = "";
      }
      continue;
    }
    if (inFence) continue;

    const m = /^(#{1,3})\s+(.+?)\s*#*\s*$/.exec(raw);
    if (!m) continue;
    const level = m[1].length;
    const kind = "h" + level;
    rawSyms.push({ kind, level, line: i + 1, signature: trimSig(raw) });
  }

  for (let i = 0; i < rawSyms.length; i++) {
    const cur = rawSyms[i];
    let end = lines.length;
    for (let j = i + 1; j < rawSyms.length; j++) {
      if (rawSyms[j].level <= cur.level) {
        end = rawSyms[j].line - 1;
        break;
      }
    }
    while (end > cur.line && lines[end - 1].trim() === "") {
      end--;
    }
    cur.endLine = end;
  }

  return rawSyms;
}
