const extensions = ["ts", "tsx", "js", "jsx", "mjs", "cjs"];
const aliases = {
  fn: ["function", "method"],
  func: ["function", "method"],
  def: ["function", "method"],
  type: ["class", "interface", "type", "enum"],
};
const defaults = {
  ref: { before: 2, after: 2 },
  def: { before: 2, maxLines: 80, fallbackAfter: 35 },
};

function trimSig(s) {
  const t = s.trim().replace(/\{\s*$/, "").trim();
  return t.length > 120 ? t.slice(0, 117) + "..." : t;
}

function findBraceEnd(lines, startIdx) {
  let depth = 0;
  let opened = false;
  let inBlockComment = false;
  const maxScan = Math.min(lines.length, startIdx + 500);
  for (let i = startIdx; i < maxScan; i++) {
    const line = lines[i];
    let inStr = false;
    let strCh = "";
    let esc = false;
    for (let j = 0; j < line.length; j++) {
      const c = line[j];
      const next = j + 1 < line.length ? line[j + 1] : "";
      if (inBlockComment) {
        if (c === "*" && next === "/") { inBlockComment = false; j++; }
        continue;
      }
      if (inStr) {
        if (esc) { esc = false; continue; }
        if (c === "\\") { esc = true; continue; }
        if (c === strCh) { inStr = false; }
        continue;
      }
      if (c === "/" && next === "/") break;
      if (c === "/" && next === "*") { inBlockComment = true; j++; continue; }
      if (c === '"' || c === "'" || c === "`") { inStr = true; strCh = c; continue; }
      if (c === "{") {
        depth++;
        opened = true;
      } else if (c === "}") {
        if (depth > 0) depth--;
        if (opened && depth === 0) return i + 1;
      } else if (c === ";" && !opened) {
        return i + 1;
      }
    }
  }
  return undefined;
}

function extract(ctx) {
  const lines = ctx.lines || [];
  const out = [];
  const reFn = /^(\s*)(?:export\s+)?(?:default\s+)?(?:async\s+)?function\*?\s+\w+/;
  const reType = /^(\s*)(?:export\s+)?(?:default\s+)?(?:declare\s+)?(?:abstract\s+)?(class|interface|type|enum)\s+\w+/;
  const reArrow = /^(\s*)(?:export\s+)?(?:const|let|var)\s+\w+(?:\s*:\s*[^=]+)?\s*=\s*(?:async\s+)?(?:\([^)]*\)|\w+)\s*=>/;
  const reMethod = /^(\s+)(?:(?:public|private|protected|static|readonly|override|async|get|set)\s+)*(\w+)\s*(?:<[^>]+>)?\s*\([^)]*\)\s*(?::\s*[^{;]+)?\s*\{/;
  const ctrl = /^(if|for|while|switch|catch|return|function|class)\b/;

  for (let i = 0; i < lines.length; i++) {
    const raw = lines[i];
    const trimmed = raw.trim();
    if (!trimmed || trimmed.startsWith("//") || trimmed.startsWith("*") || trimmed.startsWith("/*")) continue;
    let kind = null;
    let indent = 0;
    let m;
    if ((m = reFn.exec(raw))) {
      kind = "function";
      indent = m[1].length;
    } else if ((m = reType.exec(raw))) {
      kind = m[2];
      indent = m[1].length;
    } else if ((m = reArrow.exec(raw))) {
      kind = "function";
      indent = m[1].length;
    } else if ((m = reMethod.exec(raw))) {
      if (ctrl.test(m[2])) continue;
      kind = "method";
      indent = m[1].length;
    }
    if (!kind) continue;
    const level = indent === 0 ? 1 : 2;
    const endLine = findBraceEnd(lines, i);
    const entry = { kind, level, line: i + 1, signature: trimSig(raw) };
    if (endLine !== undefined) entry.endLine = endLine;
    out.push(entry);
  }
  return out;
}
