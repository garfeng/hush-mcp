const extensions = ["cs", "java", "kt"];
const aliases = {
  fn: ["method"],
  func: ["method"],
  function: ["method"],
  def: ["method"],
  type: ["class", "interface", "struct", "record", "enum"],
};
const defaults = {
  ref: { before: 2, after: 2 },
  def: { before: 2, maxLines: 80, fallbackAfter: 35 },
  class: { before: 2, maxLines: 80, fallbackAfter: 40 },
  interface: { before: 2, maxLines: 80, fallbackAfter: 40 },
  method: { before: 2, maxLines: 80, fallbackAfter: 35 },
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
      if (c === '"' || c === "'") { inStr = true; strCh = c; continue; }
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
  const reNs = /^(\s*)namespace\s+[\w.]+/;
  const reType = /^(\s*)(?:(?:public|private|protected|internal|static|sealed|abstract|partial|final|readonly|data|open|enum)\s+)*(class|struct|interface|record|enum)\s+\w+/;
  const reMethod = /^(\s*)(?:(?:public|private|protected|internal|static|sealed|abstract|override|virtual|async|extern|unsafe|new|partial|readonly|synchronized|final|suspend|inline)\s+)+(?:[\w<>\[\]?.,\s]+?)\s+(\w+)\s*(?:<[^>]+>)?\s*\(/;
  const reKtFun = /^(\s*)(?:(?:public|private|protected|internal|override|open|abstract|suspend|inline|infix|operator|tailrec)\s+)*fun\s+(?:<[^>]+>\s*)?(?:[\w.<>?]+\.)?\w+\s*\(/;
  const ctrl = /^(if|for|foreach|while|switch|catch|using|lock|fixed|return|throw|new|else)\b/;

  for (let i = 0; i < lines.length; i++) {
    const raw = lines[i];
    const trimmed = raw.trim();
    if (!trimmed || trimmed.startsWith("//") || trimmed.startsWith("*") || trimmed.startsWith("/*")) continue;
    let kind = null;
    let indent = 0;
    let m;
    if ((m = reNs.exec(raw))) {
      kind = "namespace";
      indent = m[1].length;
    } else if ((m = reType.exec(raw))) {
      kind = m[2];
      indent = m[1].length;
    } else if ((m = reKtFun.exec(raw))) {
      kind = "method";
      indent = m[1].length;
    } else if ((m = reMethod.exec(raw))) {
      if (ctrl.test(m[2])) continue;
      kind = "method";
      indent = m[1].length;
    }
    if (!kind) continue;
    const level = kind === "namespace" ? 1 : (indent === 0 ? 1 : (indent <= 4 ? 2 : 3));
    const endLine = findBraceEnd(lines, i);
    const entry = { kind, level, line: i + 1, signature: trimSig(raw) };
    if (endLine !== undefined) entry.endLine = endLine;
    out.push(entry);
  }
  return out;
}
