const extensions = ["py", "pyi"];
const aliases = {
  fn: ["def"],
  func: ["def"],
  function: ["def"],
  method: ["def"],
  type: ["class"],
};
const defaults = {
  ref: { before: 2, after: 2 },
  def: { before: 2, maxLines: 80, fallbackAfter: 35 },
  class: { before: 2, maxLines: 80, fallbackAfter: 40 },
};

function trimSig(s) {
  const t = s.trim();
  return t.length > 120 ? t.slice(0, 117) + "..." : t;
}

function indentWidth(line) {
  let w = 0;
  for (let i = 0; i < line.length; i++) {
    if (line[i] === " ") w += 1;
    else if (line[i] === "\t") w += 4;
    else break;
  }
  return w;
}

function findPythonBlockEnd(lines, startIdx, baseIndent) {
  // Handle multi-line def/class signature ending with ':'
  let i = startIdx;
  let parenDepth = 0;
  for (; i < Math.min(lines.length, startIdx + 20); i++) {
    const l = lines[i];
    for (let j = 0; j < l.length; j++) {
      const c = l[j];
      if (c === "#") break;
      if (c === "(" || c === "[" || c === "{") parenDepth++;
      else if (c === ")" || c === "]" || c === "}") parenDepth = Math.max(0, parenDepth - 1);
    }
    if (parenDepth === 0 && l.replace(/#.*$/, "").trim().endsWith(":")) {
      i++;
      break;
    }
  }
  let lastNonEmpty = startIdx + 1;
  const maxScan = Math.min(lines.length, startIdx + 500);
  for (; i < maxScan; i++) {
    const l = lines[i];
    const t = l.trim();
    if (t === "" || t.startsWith("#")) continue;
    if (indentWidth(l) <= baseIndent) {
      return lastNonEmpty;
    }
    lastNonEmpty = i + 1;
  }
  return lastNonEmpty;
}

function extract(ctx) {
  const lines = ctx.lines || [];
  const out = [];
  const reDef = /^(\s*)(?:async\s+)?def\s+\w+\s*\(/;
  const reClass = /^(\s*)class\s+\w+/;

  for (let i = 0; i < lines.length; i++) {
    const raw = lines[i];
    let kind = null;
    if (reDef.test(raw)) kind = "def";
    else if (reClass.test(raw)) kind = "class";
    if (!kind) continue;
    const indent = indentWidth(raw);
    const level = indent === 0 ? 1 : (indent <= 4 ? 2 : 3);
    const endLine = findPythonBlockEnd(lines, i, indent);
    out.push({ kind, level, line: i + 1, endLine, signature: trimSig(raw) });
  }
  return out;
}
