#!/usr/bin/env python3
"""Alternating A/B benchmark runner & analyzer for OpenCode (Built-in vs hush MCP).

Zero hardcoded local paths: all directories come from CLI arguments or environment
variables (`OPENCODE_CONFIG_DIR`, `HUSH_BENCH_REPO`, `HUSH_BENCH_LOG_DIR`).

Expected OpenCode backup profiles inside OPENCODE_CONFIG_DIR (default ~/.config/opencode):
  - opencode.jsonc.bench-A   (built-in tools only, "mcp": {})
  - opencode.jsonc.bench-B   (hush MCP configured, codemode: false)
  - AGENTS.md.bench-B        (optional concise hush guidance for Group B)
  - plugins-disabled-bak/hush-only  (optional plugin that removes built-in tools in Group B)
"""

from __future__ import annotations

import argparse
import collections
import json
import os
import shlex
import shutil
import statistics
import subprocess
import sys
import time
from pathlib import Path
from typing import Any


def resolve_exe(name: str) -> str:
    found = shutil.which(name)
    if not found:
        raise FileNotFoundError(f"Executable not found in PATH: {name}")
    return found


def run_cmd(
    argv: list[str],
    cwd: Path | None = None,
    timeout: int | None = None,
    capture: bool = True,
) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        argv,
        cwd=str(cwd) if cwd else None,
        stdin=subprocess.DEVNULL,
        capture_output=capture,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=timeout,
    )


def switch_opencode_profile(cfg_dir: Path, mode: str, opencode_bin: str) -> None:
    """Switch OpenCode config by copying pre-saved backup files (no in-place editing)."""
    cfg_dst = cfg_dir / "opencode.jsonc"
    agents_dst = cfg_dir / "AGENTS.md"
    plugins_dir = cfg_dir / "plugins"
    disabled_dir = cfg_dir / "plugins-disabled-bak"
    hush_only_active = plugins_dir / "hush-only"
    hush_only_bak = disabled_dir / "hush-only"

    if mode == "A":
        src_cfg = cfg_dir / "opencode.jsonc.bench-A"
        if not src_cfg.is_file():
            raise FileNotFoundError(f"Missing Group A config backup: {src_cfg}")
        shutil.copy2(src_cfg, cfg_dst)
        if agents_dst.exists():
            agents_dst.unlink()
        if hush_only_active.exists():
            disabled_dir.mkdir(parents=True, exist_ok=True)
            if hush_only_bak.exists():
                shutil.rmtree(hush_only_bak)
            shutil.move(str(hush_only_active), str(hush_only_bak))
    elif mode in ("B", "restore"):
        src_cfg = cfg_dir / "opencode.jsonc.bench-B"
        if not src_cfg.is_file():
            raise FileNotFoundError(f"Missing Group B config backup: {src_cfg}")
        shutil.copy2(src_cfg, cfg_dst)
        src_agents = cfg_dir / "AGENTS.md.bench-B"
        if src_agents.is_file():
            shutil.copy2(src_agents, agents_dst)
        if mode == "B":
            if hush_only_bak.exists():
                plugins_dir.mkdir(parents=True, exist_ok=True)
                if hush_only_active.exists():
                    shutil.rmtree(hush_only_active)
                shutil.move(str(hush_only_bak), str(hush_only_active))
        else:
            if hush_only_active.exists():
                disabled_dir.mkdir(parents=True, exist_ok=True)
                if hush_only_bak.exists():
                    shutil.rmtree(hush_only_bak)
                shutil.move(str(hush_only_active), str(hush_only_bak))
    else:
        raise ValueError(f"Unknown mode: {mode}")

    res = run_cmd([opencode_bin, "service", "restart"], timeout=60)
    if res.returncode != 0:
        raise RuntimeError(f"opencode service restart failed: {res.stderr or res.stdout}")
    time.sleep(2.0)


def reset_repo(repo: Path, baseline: str, git_bin: str) -> None:
    r1 = run_cmd([git_bin, "reset", "--hard", baseline], cwd=repo, timeout=60)
    if r1.returncode != 0:
        raise RuntimeError(f"git reset failed: {r1.stderr or r1.stdout}")
    r2 = run_cmd([git_bin, "clean", "-fd"], cwd=repo, timeout=60)
    if r2.returncode != 0:
        raise RuntimeError(f"git clean failed: {r2.stderr or r2.stdout}")


def parse_jsonl(path: Path) -> dict[str, Any]:
    steps = 0
    uncached_in = 0
    cache_read = 0
    cache_write = 0
    output_tokens = 0
    reasoning_tokens = 0
    last_prompt = 0
    tool_chars = 0
    tool_counts: collections.Counter[str] = collections.Counter()
    session_id = None

    with path.open("r", encoding="utf-8", errors="replace") as f:
        for line in f:
            line = line.strip()
            if not line.startswith("{"):
                continue
            try:
                ev = json.loads(line)
            except json.JSONDecodeError:
                continue
            if not session_id and ev.get("sessionID"):
                session_id = ev["sessionID"]
            ev_type = ev.get("type")
            if ev_type == "step_finish":
                steps += 1
                tk = ev.get("part", {}).get("tokens", {})
                inp = int(tk.get("input", 0) or 0)
                cr = int(tk.get("cache", {}).get("read", 0) or 0)
                cw = int(tk.get("cache", {}).get("write", 0) or 0)
                out = int(tk.get("output", 0) or 0)
                reas = int(tk.get("reasoning", 0) or 0)
                uncached_in += inp
                cache_read += cr
                cache_write += cw
                output_tokens += out
                reasoning_tokens += reas
                last_prompt = inp + cr + cw
            elif ev_type == "tool_use":
                part = ev.get("part", {})
                tool_counts[str(part.get("tool", "?"))] += 1
                st = part.get("state", {})
                out = st.get("output") or st.get("error") or ""
                if isinstance(out, str):
                    tool_chars += len(out)

    grand_total = uncached_in + cache_read + cache_write + output_tokens + reasoning_tokens
    return {
        "session_id": session_id,
        "steps": steps,
        "tool_calls": sum(tool_counts.values()),
        "tool_counts": dict(tool_counts),
        "tool_chars": tool_chars,
        "uncached_in": uncached_in,
        "cache_read": cache_read,
        "cache_write": cache_write,
        "output": output_tokens,
        "reasoning": reasoning_tokens,
        "grand_total": grand_total,
        "last_prompt": last_prompt,
    }


def verify_run(
    repo: Path,
    verify_cmd: list[str] | None,
    test_dir: str | None,
    git_bin: str,
) -> dict[str, Any]:
    st = run_cmd([git_bin, "status", "--porcelain"], cwd=repo, timeout=30)
    changed_files = [
        line[3:].strip()
        for line in st.stdout.splitlines()
        if len(line) >= 4
    ]
    test_files_touched = []
    if test_dir:
        norm_prefix = test_dir.replace("\\", "/").rstrip("/") + "/"
        for f in changed_files:
            if f.replace("\\", "/").startswith(norm_prefix):
                test_files_touched.append(f)

    verify_ok = True
    verify_exit = 0
    if verify_cmd:
        v = run_cmd(verify_cmd, cwd=repo, timeout=300)
        verify_exit = v.returncode
        verify_ok = v.returncode == 0

    return {
        "verify_ok": verify_ok and len(test_files_touched) == 0,
        "verify_exit": verify_exit,
        "changed_files_count": len(changed_files),
        "test_files_touched": test_files_touched,
    }


def pct_delta(a_val: float, b_val: float) -> str:
    if a_val == 0:
        return "n/a"
    return f"{(b_val - a_val) / a_val * 100.0:+.1f}%"


def render_summary_md(records: list[dict[str, Any]]) -> str:
    lines: list[str] = ["# Alternating A/B Benchmark Summary", ""]
    lines.append(
        "| Round | Group | Pass | Elapsed(s) | Steps | Tools | OutChars | UncachedIn | CacheRead | GrandTotal | LastPrompt |"
    )
    lines.append("| ---: | :---: | :---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |")
    for r in records:
        ok = "PASS" if r.get("verify_ok") else "FAIL"
        lines.append(
            f"| {r['round']} | {r['group']} | {ok} | {r.get('elapsed_sec', 0):.1f} | "
            f"{r.get('steps', 0)} | {r.get('tool_calls', 0)} | {r.get('tool_chars', 0):,} | "
            f"{r.get('uncached_in', 0):,} | {r.get('cache_read', 0):,} | "
            f"{r.get('grand_total', 0):,} | {r.get('last_prompt', 0):,} |"
        )

    a_ok = [r for r in records if r["group"] == "A" and r.get("verify_ok")]
    b_ok = [r for r in records if r["group"] == "B" and r.get("verify_ok")]
    lines.append("")
    lines.append(f"## Aggregate (Passing Runs: A={len(a_ok)}, B={len(b_ok)})")
    lines.append("")
    if a_ok and b_ok:
        metrics = [
            ("elapsed_sec", "Elapsed (s)"),
            ("steps", "Steps"),
            ("tool_calls", "Tool Calls"),
            ("tool_chars", "Tool Output Chars"),
            ("uncached_in", "Uncached Input"),
            ("cache_read", "Cache Read"),
            ("grand_total", "Grand Total Tokens"),
            ("last_prompt", "Final Context"),
        ]
        lines.append("| Metric | A Mean | B Mean | Mean Delta | A Median | B Median | Median Delta |")
        lines.append("| --- | ---: | ---: | ---: | ---: | ---: | ---: |")
        for key, label in metrics:
            av = [float(r[key]) for r in a_ok]
            bv = [float(r[key]) for r in b_ok]
            am, bm = statistics.mean(av), statistics.mean(bv)
            amd, bmd = statistics.median(av), statistics.median(bv)
            fmt = "{:,.1f}" if key == "elapsed_sec" else "{:,.0f}"
            lines.append(
                f"| **{label}** | {fmt.format(am)} | {fmt.format(bm)} | **{pct_delta(am, bm)}** | "
                f"{fmt.format(amd)} | {fmt.format(bmd)} | **{pct_delta(amd, bmd)}** |"
            )
    return "\n".join(lines) + "\n"


def save_summary(log_dir: Path, records: list[dict[str, Any]]) -> None:
    (log_dir / "summary.json").write_text(
        json.dumps(records, indent=2, ensure_ascii=False), encoding="utf-8"
    )
    (log_dir / "summary.md").write_text(render_summary_md(records), encoding="utf-8")


def main() -> int:
    parser = argparse.ArgumentParser(description="Alternating A/B benchmark runner & analyzer")
    parser.add_argument(
        "--log-dir",
        default=os.environ.get("HUSH_BENCH_LOG_DIR", ""),
        help="Directory to store per-run JSONL logs and summary files (required or env HUSH_BENCH_LOG_DIR)",
    )
    parser.add_argument(
        "--repo",
        default=os.environ.get("HUSH_BENCH_REPO", ""),
        help="Target git repo path (required for run mode or env HUSH_BENCH_REPO)",
    )
    parser.add_argument(
        "--opencode-dir",
        default=os.environ.get("OPENCODE_CONFIG_DIR", str(Path.home() / ".config" / "opencode")),
        help="OpenCode config directory (default: $OPENCODE_CONFIG_DIR or ~/.config/opencode)",
    )
    parser.add_argument("--baseline", default="HEAD", help="Git commit/ref to reset to before each run")
    parser.add_argument("--rounds", type=int, default=10, help="Number of alternating A/B rounds (default: 10)")
    parser.add_argument("--model", default="minimax-cn-coding-plan/DeepSeek-Flash", help="OpenCode model ID")
    parser.add_argument("--agent", default="build", help="OpenCode agent mode (default: build)")
    parser.add_argument("--prompt", default="", help="Prompt text")
    parser.add_argument("--prompt-file", default="", help="Path to UTF-8 file containing prompt text")
    parser.add_argument(
        "--verify-cmd",
        default="",
        help="Command string to verify passing tests after each run (e.g. 'dotnet test ... -c Debug')",
    )
    parser.add_argument("--test-dir", default="", help="Relative test directory that must remain unmodified")
    parser.add_argument("--run-timeout", type=int, default=900, help="Per-run timeout in seconds (default: 900)")
    parser.add_argument("--resume", action="store_true", help="Skip runs already recorded in summary.json")
    parser.add_argument("--analyze", action="store_true", help="Analyze existing logs in --log-dir without running")
    args = parser.parse_args()

    if not args.log_dir:
        parser.error("--log-dir (or env HUSH_BENCH_LOG_DIR) is required")
    log_dir = Path(args.log_dir).resolve()
    log_dir.mkdir(parents=True, exist_ok=True)

    summary_path = log_dir / "summary.json"
    records: list[dict[str, Any]] = []
    if summary_path.is_file():
        records = json.loads(summary_path.read_text(encoding="utf-8"))

    if args.analyze:
        md = render_summary_md(records)
        (log_dir / "summary.md").write_text(md, encoding="utf-8")
        print(md, flush=True)
        return 0

    if not args.repo:
        parser.error("--repo (or env HUSH_BENCH_REPO) is required for run mode")
    repo = Path(args.repo).resolve()
    cfg_dir = Path(args.opencode_dir).resolve()

    prompt = args.prompt
    if args.prompt_file:
        prompt = Path(args.prompt_file).read_text(encoding="utf-8").strip()
    if not prompt:
        parser.error("--prompt or --prompt-file is required")

    opencode_bin = resolve_exe("opencode")
    git_bin = resolve_exe("git")
    verify_cmd: list[str] | None = None
    if args.verify_cmd:
        tokens = shlex.split(args.verify_cmd, posix=False)
        tokens = [t.strip('"').strip("'") for t in tokens]
        verify_cmd = [resolve_exe(tokens[0]), *tokens[1:]]

    done_keys = {(r["round"], r["group"]) for r in records} if args.resume else set()
    if not args.resume:
        records = []

    try:
        for rnd in range(1, args.rounds + 1):
            for group in ("A", "B"):
                if (rnd, group) in done_keys:
                    print(f"[SKIP] Round {rnd:02d} Group {group} already recorded", flush=True)
                    continue

                print(f"\n[START] Round {rnd:02d}/{args.rounds:02d} Group {group} ({time.strftime('%H:%M:%S')})", flush=True)
                reset_repo(repo, args.baseline, git_bin)
                switch_opencode_profile(cfg_dir, group, opencode_bin)

                out_jsonl = log_dir / f"r{rnd:02d}_{group}.jsonl"
                t0 = time.monotonic()
                cmd = [
                    opencode_bin,
                    "run",
                    "--auto",
                    "--format",
                    "json",
                    "-m",
                    args.model,
                    "--agent",
                    args.agent,
                    "--archived",
                    prompt,
                ]
                exit_code = -999
                timed_out = False
                with out_jsonl.open("w", encoding="utf-8", errors="replace") as lf:
                    try:
                        proc = subprocess.run(
                            cmd,
                            cwd=str(repo),
                            stdin=subprocess.DEVNULL,
                            stdout=lf,
                            stderr=subprocess.STDOUT,
                            timeout=args.run_timeout,
                        )
                        exit_code = proc.returncode
                    except subprocess.TimeoutExpired:
                        timed_out = True
                        exit_code = -124
                elapsed = round(time.monotonic() - t0, 1)

                metrics = parse_jsonl(out_jsonl)
                ver = verify_run(repo, verify_cmd, args.test_dir or None, git_bin)
                rec = {
                    "round": rnd,
                    "group": group,
                    "timestamp": time.strftime("%Y-%m-%dT%H:%M:%S"),
                    "exit_code": exit_code,
                    "timed_out": timed_out,
                    "elapsed_sec": elapsed,
                    **metrics,
                    **ver,
                }
                records.append(rec)
                save_summary(log_dir, records)
                print(
                    f"[DONE]  R{rnd:02d}-{group} pass={rec['verify_ok']} exit={exit_code} "
                    f"time={elapsed:.1f}s steps={rec['steps']} chars={rec['tool_chars']:,} "
                    f"uncached={rec['uncached_in']:,} grand={rec['grand_total']:,}",
                    flush=True,
                )
    finally:
        print("\n[CLEANUP] Restoring OpenCode normal config (bench-B without hush-only)...", flush=True)
        try:
            switch_opencode_profile(cfg_dir, "restore", opencode_bin)
        except Exception as exc:
            print(f"[WARN] Cleanup failed: {exc}", flush=True)

    print("\n" + render_summary_md(records), flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
