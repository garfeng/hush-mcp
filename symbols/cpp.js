const extensions = ["c", "h", "cc", "cpp", "cxx", "hpp", "hh"];
const aliases = {
  fn: ["fn"],
  func: ["fn"],
  function: ["fn"],
  method: ["fn"],
  def: ["fn"],
  type: ["class", "struct", "enum"],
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
  const reType = /^(\s*)(?:template\s*<[^>]*>\s*)?(class|struct|enum|namespace)\s+\w+/;
  const reFn = /^(\s*)(?:(?:static|inline|virtual|extern|constexpr|consteval|explicit|friend)\s+)*[A-Za-z_][\w:*&<>\s]*?\s+(\w+(?:::\w+)?)\s*\([^;]*\)\s*(?:const\s*)?(?:noexcept\s*)?(?:override\s*)?(?:final\s*)?(?:\{|$)/;
  const ctrl = /^(if|for|while|switch|catch|return|else|sizeof|decltype)\b/;

  for (let i = 0; i < lines.length; i++) {
    const raw = lines[i];
    const trimmed = raw.trim();
    if (!trimmed || trimmed.startsWith("//") || trimmed.startsWith("*") || trimmed.startsWith("/*") || trimmed.startsWith("#")) continue;
    let kind = null;
    let indent = 0;
    let m;
    if ((m = reType.exec(raw))) {
      kind = m[2];
      indent = m[1].length;
    } else if ((m = reFn.exec(raw))) {
      if (ctrl.test(m[2])) continue;
      kind = "fn";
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
