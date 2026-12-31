#!/usr/bin/env python3
"""Offline analyzer for hush --debug per-session JSONL logs (~/.hush/debug/).

Extracts three actionable views with zero LLM token cost:
  1. Errors & non-zero exits (grouped by code/exit)
  2. Filter & truncation audit:
     - [HIGH]   Follow-up recovery (history cat/grep/full or full=true right after)
     - [MEDIUM] Dropped lines matching diagnostic keywords (raw->filtered, filtered->final)
  3. grep -> cat -> edit friction chains on the same file
"""

from __future__ import annotations

import argparse
import json
import os
import re
import sys
from collections import Counter
from pathlib import Path
from typing import Any

DIAG_RE = re.compile(
    r"(?i)\b(error|err:|fail|failed|failure|exception|panic|traceback|stack\s*trace|"
    r"expected|but\s+was|assert(?:ion)?|fatal|denied|not\s+found|cannot|undefined|"
    r"unresolved|cs\d{4}|ts\d{4}|e\d{4})\b|错误|失败|异常|未找到|报错"
)

GREP_HEADER_RE = re.compile(r"^@@\s+([^\s:]+?)(?::\d+-\d+)?(?:\s+\(|\s+/|\s+@@|$)")
ANSI_RE = re.compile(r"\x1b\[[0-9;?]*[ -/]*[@-~]")


def strip_ansi(s: str) -> str:
    return ANSI_RE.sub("", s)


def default_debug_dir() -> Path:
    env_dir = os.environ.get("HUSH_DEBUG_DIR", "").strip()
    if env_dir:
        return Path(env_dir)
    return Path.home() / ".hush" / "debug"


def norm_path(p: str) -> str:
    p = p.strip().strip('"').strip("'").replace("\\", "/")
    if ":" in p and re.search(r":\d+(?:-\d+)?$", p):
        p = re.sub(r":\d+(?:-\d+)?$", "", p)
    while p.startswith("./"):
        p = p[2:]
    return p.lower()


def event_cmd_summary(ev: dict[str, Any]) -> str:
    argv = ev.get("argv") or []
    if argv:
        return " ".join(str(x) for x in argv)
    cmd = ev.get("cmd") or ""
    if cmd:
        return str(cmd)
    path = ev.get("path") or ""
    if path:
        return f"{ev.get('tool', '')} {path}".strip()
    return str(ev.get("tool", ""))


def first_token(ev: dict[str, Any]) -> str:
    argv = ev.get("argv") or []
    if argv:
        return str(argv[0]).strip().lower()
    cmd = (ev.get("cmd") or "").strip()
    if cmd:
        return cmd.split()[0].lower()
    return ""


def extract_cat_targets(ev: dict[str, Any]) -> list[tuple[str, str]]:
    """Return list of (normalized_path, raw_arg) from cat/head/tail exec calls."""
    if ev.get("tool") != "exec":
        return []
    argv = ev.get("argv") or []
    if not argv and ev.get("cmd"):
        argv = str(ev["cmd"]).split()
    if not argv:
        return []
    cmd_name = str(argv[0]).lower()
    if cmd_name not in ("cat", "head", "tail"):
        return []
    out: list[tuple[str, str]] = []
    skip_next = False
    for tok in argv[1:]:
        s = str(tok)
        if skip_next:
            skip_next = False
            continue
        if cmd_name in ("head", "tail") and s in ("-n", "-c", "--lines"):
            skip_next = True
            continue
        if cmd_name == "cat" and s in ("-s", "-e"):
            skip_next = True
            continue
        if s.startswith("-"):
            continue
        if s in ("|", "&&", "||", ";", ">", ">>"):
            break
        out.append((norm_path(s), s))
    return out


def extract_grep_files(ev: dict[str, Any]) -> list[str]:
    """Extract matched file paths from grep final_text @@ headers."""
    text = ev.get("final_text") or ""
    files: list[str] = []
    seen: set[str] = set()
    for line in text.splitlines():
        if not line.startswith("@@ "):
            continue
        if line.startswith("@@ $") or line.startswith("@@ [") or line.startswith("@@ matched") or line.startswith("@@ lines"):
            continue
        m = GREP_HEADER_RE.match(line)
        if m:
            raw = m.group(1).strip()
            np = norm_path(raw)
            if np and np not in seen:
                seen.add(np)
                files.append(np)
    return files


AGG_WARN_RE = re.compile(r"^warning\s+([A-Z]+\d+)\s+x\s+\d+\b", re.IGNORECASE)
MSBUILD_WARN_RE = re.compile(r":\s*(?:warning|警告)\s+([A-Z]+\d+)\s*:", re.IGNORECASE)
MSBUILD_DIAG_TAIL_RE = re.compile(r"([^/\\:\s]+\(\d+(?:,\d+)?\):\s*(?:error|warning|错误|警告)\s+[A-Z]+\d+:[^\[\r\n]+)", re.IGNORECASE)


def dropped_diag_lines(before: str, after: str, limit: int) -> list[str]:
    if not before or before == after:
        return []
    before_clean = strip_ansi(before)
    after_clean = strip_ansi(after)
    if before_clean == after_clean:
        return []
    after_lines = [ln.strip() for ln in after_clean.splitlines() if ln.strip()]
    after_set = set(after_lines)
    agg_warn_codes = {
        m.group(1).upper()
        for ln in after_lines
        if (m := AGG_WARN_RE.match(ln))
    }
    hits: list[str] = []
    seen: set[str] = set()
    for ln in before_clean.splitlines():
        s = ln.strip()
        if not s or s in after_set or s in seen:
            continue
        if DIAG_RE.search(s):
            wm = MSBUILD_WARN_RE.search(s)
            if wm and wm.group(1).upper() in agg_warn_codes:
                continue
            tm = MSBUILD_DIAG_TAIL_RE.search(s)
            if tm and tm.group(1).strip() in after_clean:
                continue
            seen.add(s)
            hits.append(s[:180])
            if len(hits) >= limit:
                break
    return hits


def analyze_session(path: Path, max_dropped: int) -> dict[str, Any]:
    events: list[dict[str, Any]] = []
    with path.open("r", encoding="utf-8", errors="replace") as f:
        for line in f:
            line = line.strip()
            if not line:
                continue
            try:
                events.append(json.loads(line))
            except json.JSONDecodeError:
                continue

    errors: list[dict[str, Any]] = []
    error_counts: Counter[str] = Counter()
    filter_findings: list[dict[str, Any]] = []
    chains: list[dict[str, Any]] = []

    for i, ev in enumerate(events):
        seq = ev.get("seq", i + 1)
        tool = ev.get("tool", "")
        summary = event_cmd_summary(ev)
        err = ev.get("error")
        exit_code = ev.get("exit_code")

        # 1. Errors & non-zero exits
        if err or (exit_code is not None and exit_code != 0):
            key = err.split(":", 1)[0] if err else f"exit={exit_code}"
            error_counts[key] += 1
            preview = " | ".join(
                ln.strip() for ln in (ev.get("final_text") or "").splitlines() if ln.strip()
            )[:180]
            errors.append({
                "seq": seq,
                "tool": tool,
                "cmd": summary[:120],
                "key": key,
                "error": err or f"exit_code={exit_code}",
                "preview": preview,
            })

        # 2. Filter & truncation audit
        raw_text = ev.get("raw_text") or ""
        flt_text = ev.get("filtered_text") or ""
        fin_text = ev.get("final_text") or ""
        raw_c = int(ev.get("raw_chars") or len(raw_text))
        flt_c = int(ev.get("filtered_chars") or len(flt_text))
        fin_c = int(ev.get("final_chars") or len(fin_text))
        filter_name = ev.get("filter_name") or ""
        hid = ev.get("history_id") or ""
        truncated = bool(ev.get("truncated"))

        dropped_by_filter = max(0, raw_c - flt_c)
        was_filtered = bool(filter_name) and (dropped_by_filter >= 200 or (raw_c > 0 and dropped_by_filter / raw_c >= 0.15))
        was_truncated = truncated or (flt_c > fin_c and flt_c - fin_c >= 50)

        if was_filtered or was_truncated:
            recovery_steps: list[str] = []
            for j in range(i + 1, min(i + 4, len(events))):
                nxt = events[j]
                nsum = event_cmd_summary(nxt)
                ntok = first_token(nxt)
                if ntok == "history" and (not hid or hid in nsum):
                    recovery_steps.append(f"seq={nxt.get('seq', j+1)} {nsum[:100]}")
                elif ntok == first_token(ev) and ntok and (nxt.get("final_chars", 0) > fin_c):
                    recovery_steps.append(f"seq={nxt.get('seq', j+1)} expanded rerun: {nsum[:90]}")

            if filter_name.startswith("builtin.js") and truncated:
                flt_drops = []
                tr_drops = dropped_diag_lines(raw_text, fin_text or flt_text, max_dropped)
            else:
                flt_drops = dropped_diag_lines(raw_text, flt_text, max_dropped) if was_filtered else []
                tr_drops = dropped_diag_lines(flt_text, fin_text, max_dropped) if was_truncated else []

            if recovery_steps or flt_drops or tr_drops:
                severity = "HIGH" if recovery_steps else "MEDIUM"
                filter_findings.append({
                    "severity": severity,
                    "seq": seq,
                    "cmd": summary[:120],
                    "filter_name": filter_name,
                    "history_id": hid,
                    "truncated": was_truncated,
                    "chars": f"{raw_c} -> {flt_c} -> {fin_c}",
                    "recovery": recovery_steps,
                    "filter_dropped_diag": flt_drops,
                    "trunc_dropped_diag": tr_drops,
                })

        # 3. grep -> cat -> edit chains
        if tool == "exec" and first_token(ev) == "grep":
            matched_files = extract_grep_files(ev)
            if not matched_files:
                continue
            matched_set = set(matched_files)
            cat_hits: list[dict[str, Any]] = []
            edit_hits: list[dict[str, Any]] = []
            for j in range(i + 1, min(i + 6, len(events))):
                nxt = events[j]
                nseq = nxt.get("seq", j + 1)
                ntool = nxt.get("tool", "")
                if ntool == "exec":
                    for np, raw_arg in extract_cat_targets(nxt):
                        if any(np == mf or mf.endswith("/" + np) or np.endswith("/" + mf) for mf in matched_set):
                            cat_hits.append({"seq": nseq, "cmd": event_cmd_summary(nxt)[:100], "file": raw_arg})
                elif ntool in ("edit", "write"):
                    ep = norm_path(str(nxt.get("path") or ""))
                    if ep and any(ep == mf or mf.endswith("/" + ep) or ep.endswith("/" + mf) for mf in matched_set):
                        edit_hits.append({
                            "seq": nseq,
                            "tool": ntool,
                            "path": nxt.get("path", ""),
                            "ok": not bool(nxt.get("error")),
                        })
            if cat_hits:
                chains.append({
                    "grep_seq": seq,
                    "grep_cmd": summary[:100],
                    "cats": cat_hits,
                    "edits": edit_hits,
                })

    return {
        "file": str(path.name),
        "total_events": len(events),
        "error_counts": dict(error_counts),
        "errors": errors,
        "filter_findings": filter_findings,
        "chains": chains,
    }


def print_report(rep: dict[str, Any], only: str | None) -> None:
    print(f"=== Session: {rep['file']} ({rep['total_events']} calls) ===")
    if only in (None, "errors"):
        errs = rep["errors"]
        print(f"\n[1] Errors & Non-Zero Exits ({len(errs)})")
        if rep["error_counts"]:
            summary = ", ".join(f"{k}={v}" for k, v in sorted(rep["error_counts"].items(), key=lambda x: -x[1]))
            print(f"    Summary: {summary}")
        for e in errs:
            print(f"    - seq={e['seq']:>3} [{e['tool']}] {e['cmd']}")
            print(f"      err: {e['error']}")
            if e["preview"]:
                print(f"      out: {e['preview']}")

    if only in (None, "filters"):
        ff = rep["filter_findings"]
        print(f"\n[2] Filter & Truncation Audit ({len(ff)} flagged)")
        for f in ff:
            tag = f["filter_name"] or "no-filter"
            tr = "+TRUNC" if f["truncated"] else ""
            hid = f" hid={f['history_id']}" if f["history_id"] else ""
            print(f"    - [{f['severity']}] seq={f['seq']:>3} ({tag}{tr}{hid}) chars={f['chars']} | {f['cmd']}")
            for r in f["recovery"]:
                print(f"      recovery: {r}")
            for ln in f["filter_dropped_diag"]:
                print(f"      filter-drop: {ln}")
            for ln in f["trunc_dropped_diag"]:
                print(f"      trunc-drop:  {ln}")

    if only in (None, "chains"):
        ch = rep["chains"]
        print(f"\n[3] grep -> cat -> edit Chains ({len(ch)})")
        for c in ch:
            cat_str = "; ".join(f"seq={x['seq']} {x['cmd']}" for x in c["cats"])
            ed_str = "; ".join(
                f"seq={x['seq']} {x['tool']}({x['path']}) {'OK' if x['ok'] else 'ERR'}" for x in c["edits"]
            )
            print(f"    - grep seq={c['grep_seq']:>3}: {c['grep_cmd']}")
            print(f"      cat:  {cat_str}")
            if ed_str:
                print(f"      edit: {ed_str}")
    print()


def main() -> int:
    ap = argparse.ArgumentParser(description="Analyze hush --debug per-session JSONL logs.")
    ap.add_argument("--dir", type=Path, default=None, help="Debug log directory (default: $HUSH_DEBUG_DIR or ~/.hush/debug)")
    ap.add_argument("--file", type=Path, default=None, help="Analyze a single .jsonl session file")
    ap.add_argument("--latest", type=int, default=0, help="Only analyze the latest N session files")
    ap.add_argument("--only", choices=["errors", "filters", "chains"], default=None, help="Show only one section")
    ap.add_argument("--max-dropped", type=int, default=6, help="Max dropped diagnostic lines per event (default: 6)")
    ap.add_argument("--json", action="store_true", dest="as_json", help="Emit structured JSON report")
    args = ap.parse_args()

    if args.file:
        files = [args.file]
    else:
        log_dir = args.dir or default_debug_dir()
        if not log_dir.exists():
            print(f"No debug log directory found at {log_dir}", file=sys.stderr)
            return 1
        files = sorted(log_dir.glob("*.jsonl"), key=lambda p: p.stat().st_mtime)
        if args.latest > 0:
            files = files[-args.latest :]

    if not files:
        print("No .jsonl debug session files found.", file=sys.stderr)
        return 0

    reports = [analyze_session(p, args.max_dropped) for p in files]
    if args.as_json:
        print(json.dumps(reports, ensure_ascii=False, indent=2))
    else:
        for r in reports:
            print_report(r, args.only)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
