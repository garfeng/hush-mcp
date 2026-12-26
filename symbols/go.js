const extensions = ["go"];
const aliases = {
  fn: ["func"],
  function: ["func"],
  method: ["func"],
  def: ["func"],
  type: ["struct", "interface", "type"],
};
const defaults = {
  ref: { before: 2, after: 2 },
  def: { before: 2, maxLines: 80, fallbackAfter: 35 },
  package: { before: 0, maxLines: 5, fallbackAfter: 1 },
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
        if (strCh !== "`" && esc) { esc = false; continue; }
        if (strCh !== "`" && c === "\\") { esc = true; continue; }
        if (c === strCh) { inStr = false; }
        continue;
      }
      if (c === "/" && next === "/") break;
      if (c === "/" && next === "*") { inBlockComment = true; j++; continue; }
      if (c === '"' || c === "`" || c === "'") { inStr = true; strCh = c; continue; }
      if (c === "{") {
        depth++;
        opened = true;
      } else if (c === "}") {
        if (depth > 0) depth--;
        if (opened && depth === 0) return i + 1;
      }
    }
    if (!opened && i === startIdx && !line.trim().endsWith("(")) {
      return i + 1;
    }
  }
  return undefined;
}

function extract(ctx) {
  const lines = ctx.lines || [];
  const out = [];
  const rePkg = /^package\s+\w+/;
  const reFunc = /^func\s+(?:\([^)]*\)\s*)?\w+\s*(?:\[[^\]]+\])?\s*\(/;
  const reTypeStruct = /^type\s+\w+(?:\[[^\]]+\])?\s+struct\b/;
  const reTypeIface = /^type\s+\w+(?:\[[^\]]+\])?\s+interface\b/;
  const reTypeOther = /^type\s+\w+(?:\[[^\]]+\])?\s+(?:func|\[|\*|\w)/;

  for (let i = 0; i < lines.length; i++) {
    const raw = lines[i];
    let kind = null;
    if (rePkg.test(raw)) {
      out.push({ kind: "package", level: 1, line: i + 1, endLine: i + 1, signature: trimSig(raw) });
      continue;
    } else if (reFunc.test(raw)) {
      kind = "func";
    } else if (reTypeStruct.test(raw)) {
      kind = "struct";
    } else if (reTypeIface.test(raw)) {
      kind = "interface";
    } else if (reTypeOther.test(raw)) {
      kind = "type";
    }
    if (!kind) continue;
    const endLine = findBraceEnd(lines, i);
    const entry = { kind, level: 1, line: i + 1, signature: trimSig(raw) };
    if (endLine !== undefined) entry.endLine = endLine;
    out.push(entry);
  }
  return out;
}
