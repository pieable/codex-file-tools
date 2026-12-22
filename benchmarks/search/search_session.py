"""Compare isolated search sessions on synthetic Git repositories."""
import argparse
import json
import math
from pathlib import Path
import sys
import tempfile
import time

sys.dont_write_bytecode = True
from search_lab import binary_identity, isolated_environment, load_benchmark
from search_cost import fixture, parse_search_output


def milliseconds(start):
    return round((time.perf_counter() - start) * 1000, 3)


def query(client, kind, scope, term, expected):
    start = time.perf_counter()
    flags = {"empty": False, "no_matches": False, "tool_error": False, "scope_suggestion": False,
             "definition_fallback": False, "approximate": False, "format_error": False}
    try:
        args = ({"path": scope, "pattern": term, "literal": True, "ignore_case": False,
                 "mode": "lines", "limit": 10000} if kind == "files" else
                {"path": scope, "query": term, "mode": "literal", "case": "sensitive",
                 "context": 0, "maxResults": 10000})
        response, sent, received = client.request("tools/call", {"name": "grep", "arguments": args})
        parts = response.get("content", [])
        flags["tool_error"] = bool(response.get("isError"))
        flags["empty"] = not parts or all(not p.get("text", "").strip() for p in parts)
        output = "\n".join(p.get("text", "") for p in parts)
        flags["no_matches"] = output.strip() in ("[no results]", "0 matches.")
        flags["scope_suggestion"] = "No matches in the requested scope" in output
        flags["definition_fallback"] = "No matching definitions found" in output
        flags["approximate"] = "No exact matches found" in output or "0 exact matches" in output
        observed = {}
        if not any(flags.values()):
            if len(parts) != 1 or parts[0].get("type") != "text":
                flags["format_error"] = True
            else:
                try:
                    observed = parse_search_output(output, kind, term)
                except RuntimeError:
                    flags["format_error"] = True
        return {"ms": milliseconds(start), "correct": not any(flags.values()) and observed == {(p, n): s for p, n, s in expected},
                "observed_count": len(observed), "expected_count": len(expected),
                "request_bytes": sent, "response_bytes": received, "flags": flags, "error": None}
    except Exception as exc:
        return {"ms": milliseconds(start), "correct": False, "flags": flags,
                "error": type(exc).__name__}


def session(bench, kind, root, files, fff, n, mode, window, interval, before_change_ms):
    command = ([str(files), "--read-only", "--root", str(root)] if kind == "files" else
               [str(fff), "--no-update-check", "--log-file", str(root.parent / "fff.log")])
    result = {"mode": mode, "steps": [], "change": None, "exit": None, "error": None}
    client = None
    changed_path = None
    changed_content = None
    total = time.perf_counter()
    try:
        start = time.perf_counter()
        client = bench.Client(command, 30, cwd=root)
        result["startup_ms"] = milliseconds(start)
        # Each identifier occurs on one line in the generated fixture.
        count = min(5, n)
        targets = ([0] if mode == "single" else
                   [i * (n - 1) // max(1, count - 1) for i in range(count)])
        for i in targets:
            path = f"src/module{i // 25:04d}/file{i:05d}.rs"
            term = f"ordinary value {i:05d} 001"
            line = f'pub const ITEM_001: &str = "{term}";'
            scope = path.rsplit("/", 1)[0] if mode == "scoped" else "src"
            step = query(client, kind, scope, term, [(path, 1, line)])
            result["steps"].append({"scope": scope, "query": term, **step})
            if step["correct"]:
                result["last_correct_ms"] = milliseconds(total)
                if "first_correct_ms" not in result:
                    result["first_correct_ms"] = result["last_correct_ms"]
        if mode != "single":
            path = root / "src" / "module0000" / "new_file.rs"
            term = "SESSION_NEW_UNIQUE"
            content = f'pub const NEW_ITEM: &str = "{term}";'
            wait_start = time.perf_counter()
            if before_change_ms:
                time.sleep(before_change_ms / 1000)
            wait_ms = milliseconds(wait_start)
            start = time.perf_counter()
            path.write_text(content + "\n", encoding="utf-8")
            changed_path, changed_content = path, content + "\n"
            change = {"before_change_wait_ms": wait_ms, "write_ms": milliseconds(start),
                      "attempts": [], "recovered": False}
            result["change"] = change
            start = time.perf_counter()
            while True:
                elapsed = time.perf_counter() - start
                scope = "src/module0000" if mode == "scoped" else "src"
                attempt = query(client, kind, scope, term, [("src/module0000/new_file.rs", 1, content)])
                change["attempts"].append({"start_ms": round(elapsed * 1000, 3), **attempt})
                if attempt["correct"]:
                    change["recovered"] = True
                    result["last_correct_ms"] = milliseconds(total)
                    break
                if time.perf_counter() - start + interval > window:
                    break
                time.sleep(interval)
            change["rechecks"] = len(change["attempts"]) - 1
            change["elapsed_ms"] = milliseconds(start)
    except Exception as exc:
        result["error"] = type(exc).__name__
    finally:
        if client is not None:
            start = time.perf_counter()
            try:
                client.close()
                result["exit"] = {"ms": milliseconds(start), "code": client.proc.returncode,
                                  "success": client.proc.returncode == 0}
            except Exception as exc:
                result["exit"] = {"ms": milliseconds(start), "success": False,
                                  "error": type(exc).__name__}
        result["total_ms"] = milliseconds(total)
    if changed_path is not None:
        try:
            result["disk_check"] = {"correct": changed_path.read_text(encoding="utf-8") == changed_content,
                                    "error": None}
        except Exception as exc:
            result["disk_check"] = {"correct": False, "error": type(exc).__name__}
    else:
        result["disk_check"] = None
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("files", "fff", "bench-dir", "work", "report"):
        parser.add_argument("--" + name, type=Path, required=True)
    parser.add_argument("--sizes", type=int, nargs="+", default=[100, 2500])
    parser.add_argument("--repeats", type=int, default=2)
    parser.add_argument("--window", type=float, default=3)
    parser.add_argument("--interval", type=float, default=0.05)
    parser.add_argument("--before-change-ms", type=float, default=0,
                        help="Wait after the initial queries and before writing the new file")
    args = parser.parse_args()
    if min(*args.sizes, args.repeats, args.window, args.interval) <= 0:
        parser.error("Sizes, repeats, window and interval must be positive")
    if not math.isfinite(args.before_change_ms) or args.before_change_ms < 0:
        parser.error("Before-change delay must be finite and nonnegative")
    files, fff = args.files.resolve(strict=True), args.fff.resolve(strict=True)
    bench = load_benchmark(args.bench_dir)
    args.work.mkdir(parents=True, exist_ok=True)
    report = {"schema": 1, "sizes": args.sizes, "repeats": args.repeats,
              "window_seconds": args.window, "interval_seconds": args.interval,
              "before_change_ms": args.before_change_ms,
              "notes": "Total includes initialization, queries, validation, file change and exit. "
                       "Each session has a new synthetic Git root. OS cache is not cleared. "
                       "Single mode performs one query. Whole and scoped modes perform up to five "
                       "queries followed by a new-file search. Polling starts after the write.",
              "sessions": []}
    with tempfile.TemporaryDirectory(prefix="search-session-", dir=args.work) as temporary:
        base = Path(temporary).resolve()
        for n in args.sizes:
            for repeat in range(args.repeats):
                kinds = ("files", "fff") if repeat % 2 == 0 else ("fff", "files")
                for mode in ("single", "whole", "scoped"):
                    for kind in kinds:
                        with tempfile.TemporaryDirectory(prefix="session-", dir=base) as isolated:
                            parent = Path(isolated)
                            root = parent / "repo"
                            with isolated_environment(parent / "state") as env:
                                fixture(root, n, env)
                                row = session(bench, kind, root, files, fff, n, mode,
                                              args.window, args.interval, args.before_change_ms)
                            report["sessions"].append({"size": n, "repeat": repeat,
                                                       "server": kind, **row})
    # Hashing and version commands can warm the executable cache. Run them
    # after all measured sessions.
    try:
        with tempfile.TemporaryDirectory(prefix="identity-", dir=args.work) as temporary:
            with isolated_environment(Path(temporary) / "state"):
                report["binaries"] = {"files": binary_identity(files), "fff": binary_identity(fff)}
    except Exception as exc:
        report["identity_error"] = type(exc).__name__
        report["binaries"] = {}
    with args.report.open("x", encoding="utf-8") as destination:
        json.dump(report, destination, indent=2, ensure_ascii=False)
        destination.write("\n")
    failed = any(row["error"] or not row["exit"] or not row["exit"]["success"] or
                 any(not step["correct"] for step in row["steps"]) or
                 (row["disk_check"] and not row["disk_check"]["correct"]) or
                 (row["change"] and not row["change"]["recovered"])
                 for row in report["sessions"])
    return 1 if failed or "identity_error" in report else 0


if __name__ == "__main__":
    sys.exit(main())
