// Embedded default filter for hush built-in commands (cat, ls, grep, find, tree, ctx, map, etc.).
// Very low priority so any workspace/user/language filter runs before it.
const priority = -999999;

function match(ctx) {
  return !!ctx.builtin;
}

function filter(ctx) {
  let text = ctx.combined || "";
  let truncated = false;
  if (ctx.max_chars > 0 && text.length > ctx.max_chars) {
    text = hush.truncate(text, ctx.max_chars);
    truncated = true;
  }
  return {
    text,
    summary: "",
    truncated,
  };
}
