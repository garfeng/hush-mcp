function match(ctx) {
  if (ctx.builtin) return false;
  if (Array.isArray(ctx.commands)) {
    return ctx.commands.some((c) => /^(?:pwsh|powershell)$/i.test(c.program || "") || /\.ps1$/i.test(c.raw || ""));
  }
  return /(?:^|[\s/\\])(?:pwsh|powershell)(?:\.exe)?(?:\s|$)|\.ps1(?:\s|$)/i.test(ctx.cmd);
}

function filter(ctx) {
  const raw = typeof ctx.combined === "string" ? ctx.combined : "";
  const maxChars = ctx.max_chars || 0;
  if (maxChars > 0 && raw.length > maxChars) {
    return {
      text: hush.truncate(raw, maxChars),
      summary: `pwsh (${ctx.lines.length}L, truncated)`,
      truncated: true,
    };
  }
  return {
    text: raw,
    summary: `pwsh (${ctx.lines.length}L)`,
    truncated: false,
  };
}
