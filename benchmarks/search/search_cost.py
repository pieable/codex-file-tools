"""Windows synthetic literal-search benchmark. No user repositories are opened."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
sys.dont_write_bytecode = True
from search_lab import binary_identity, init_repo, isolated_environment, load_benchmark

sys.dont_write_bytecode = True


def git(args, cwd, env):
    return subprocess.check_output(["git", *args], cwd=cwd, env=env,
                                   stderr=subprocess.PIPE, text=True).strip()


def fixture(root, n, env):
    init_repo(root)
    assert Path(git(["rev-parse", "--show-toplevel"], root, env)).resolve() == root.resolve()
    expected = {}
    for i in range(n):
        rel = f"src/module{i // 25:04d}/file{i:05d}.rs"
        path = root / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        lines = [f"pub const ITEM_{j:03d}: &str = \"ordinary value {i:05d} {j:03d}\";"
                 for j in range(1, 81)]
        if i % 97 == 0:
            lines[19] = f"pub const RARE_NEEDLE_XYZ: &str = \"value {i:05d}\";"
        path.write_text("\n".join(lines) + "\n", encoding="utf-8", newline="\n")
        if i % 97 == 0:
            expected[(rel, 20)] = lines[19]
    return expected


def close_with_status(client):
    proc = client.proc
    if not proc.stdin.closed:
        proc.stdin.close()
    forced = False
    try:
        code = proc.wait(timeout=10)
    except subprocess.TimeoutExpired:
        forced = True
        proc.kill()
        code = proc.wait(timeout=5)
    proc.stdout.close()
    if forced or code:
        raise RuntimeError(f"Server exit failed: code={code}, forced={forced}")
    return {"exit_code": code, "forced": forced}


def parse_search_output(output, kind, query):
    """Accept only complete, exact responses in the observed server formats."""
    import re
    if not query or not output:
        raise RuntimeError("Empty query or response")
    if output == ("0 matches." if kind.startswith("fff") else "[no results]"):
        return {}
    observed = {}
    current = None
    header_used = False
    for line in output.splitlines():
        if kind.startswith("fff"):
            if re.fullmatch(r"src/[A-Za-z0-9_/.-]+\.rs", line):
                if current is not None and not header_used:
                    raise RuntimeError("Empty FFF file section")
                current, header_used = line, False
                continue
            match = re.fullmatch(r" (\d+): (.+)", line)
            if not match or current is None:
                raise RuntimeError(f"Unexpected FFF output: {line!r}")
            key, content = (current, int(match.group(1))), match.group(2)
            header_used = True
        else:
            match = re.fullmatch(r"(src/[A-Za-z0-9_/.-]+\.rs):(\d+): (.+)", line)
            if not match:
                raise RuntimeError(f"Unexpected Files output: {line!r}")
            key, content = (match.group(1), int(match.group(2))), match.group(3)
        if query not in content or key in observed:
            raise RuntimeError("Nonmatching or duplicate search result")
        observed[key] = content
    if not observed or (kind.startswith("fff") and not header_used):
        raise RuntimeError("Incomplete search output")
    return observed


def search(client, kind, case, truth):
    if case not in ("rare", "absent", "small"):
        raise ValueError("Unknown search case")
    query = "ABSENT_NEEDLE_QQQ" if case == "absent" else "RARE_NEEDLE_XYZ"
    scope = "src/module0000" if case == "small" else "src"
    if kind.startswith("fff"):
        args = {"query": query, "path": scope, "mode": "literal", "case": "sensitive",
                "context": 0, "maxResults": 10000}
    else:
        args = {"path": scope, "pattern": query, "literal": True, "ignore_case": False,
                "mode": "lines", "limit": 10000}
    result, sent, received = client.request("tools/call", {"name": "grep", "arguments": args})
    if result.get("isError"):
        raise RuntimeError(f"tool error: {result}")
    parts = result.get("content", [])
    if len(parts) != 1 or parts[0].get("type") != "text":
        raise RuntimeError("Unexpected search content blocks")
    output = parts[0]["text"]
    expected = {k: v for k, v in truth.items()
                if case != "absent" and (case != "small" or k[0].startswith(scope + "/"))}
    observed = parse_search_output(output, kind, query)
    if observed != expected:
        raise RuntimeError(f"{kind}/{case} mismatch expected={list(expected.items())[:3]} "
                           f"observed={list(observed.items())[:3]} output={output[:1800]!r}")
    return {"request_bytes": sent, "response_bytes": received,
            "text_bytes": len(output.encode()), "matches": len(observed)}


def rg_search(exe, root, env, case, truth):
    import re
    if case not in ("rare", "absent", "small"):
        raise ValueError("Unknown search case")
    query = "ABSENT_NEEDLE_QQQ" if case == "absent" else "RARE_NEEDLE_XYZ"
    scope = "src/module0000" if case == "small" else "src"
    proc = subprocess.run([str(exe), "--no-config", "--no-ignore", "--line-number",
                           "--no-heading", "--color", "never", "--case-sensitive",
                           "--fixed-strings", query, "--", scope], cwd=root, env=env,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=60)
    expected = {k: v for k, v in truth.items()
                if case != "absent" and (case != "small" or k[0].startswith(scope + "/"))}
    if proc.stderr or proc.returncode != (0 if expected else 1):
        raise RuntimeError(f"rg unexpected exit {proc.returncode}: {proc.stderr!r}")
    observed = {}
    for line in proc.stdout.decode("utf-8").splitlines():
        match = re.fullmatch(r"(.+?):(\d+):(.*)", line.replace("\\", "/"))
        if not match:
            raise RuntimeError(f"rg malformed line {line!r}")
        key = (match.group(1).removeprefix("./"), int(match.group(2)))
        if key in observed:
            raise RuntimeError("rg duplicate")
        observed[key] = match.group(3)
    if observed != expected:
        raise RuntimeError("rg truth mismatch")
    return {"response_bytes": len(proc.stdout), "text_bytes": len(proc.stdout),
            "matches": len(observed), "exit_code": proc.returncode}


def main():
    ap = argparse.ArgumentParser()
    for name in ("files", "fff", "bench-dir", "work"):
        ap.add_argument("--" + name, type=Path, required=True)
    ap.add_argument("--rounds", type=int, default=11)
    ap.add_argument("--cold-rounds", type=int, default=7)
    ap.add_argument("--sizes", type=int, nargs="+", default=[100, 2500])
    ap.add_argument("--output", type=Path, required=True)
    ap.add_argument("--ablation", action="store_true")
    ap.add_argument("--rg", type=Path)
    args = ap.parse_args()
    if os.name != "nt" or min(args.rounds, args.cold_rounds, *args.sizes) < 1:
        ap.error("Windows and positive counts required")
    args.work.mkdir(parents=True, exist_ok=True)
    benchmark = load_benchmark(args.bench_dir)
    from footprint import snapshot
    files, fff = args.files.resolve(strict=True), args.fff.resolve(strict=True)
    rg = args.rg.resolve(strict=True) if args.rg else None
    report = {"schema": 1, "rounds": args.rounds, "cold_rounds": args.cold_rounds,
              "binaries": {"files": binary_identity(files), "fff": binary_identity(fff),
                           **({"rg": binary_identity(rg)} if rg else {})},
              "notes": "Fresh process, OS file cache not cleared. Timings include validation. "
                       "Memory and CPU are Windows process counters, snapshots only.",
              "sizes": {}}
    with tempfile.TemporaryDirectory(prefix="search-cost-", dir=args.work) as tmp, isolated_environment(Path(tmp) / "state") as env:
        base = Path(tmp).resolve()
        for n in args.sizes:
            root = base / f"repo-{n}"
            truth = fixture(root, n, env)
            assert Path(git(["rev-parse", "--show-toplevel"], root, env)).resolve() == root
            kinds = ["files", "fff"] + (["fff-no-content"] if args.ablation else [])
            def command(kind):
                if kind == "files":
                    return [str(files), "--read-only", "--root", str(root)]
                return [str(fff), "--no-update-check", "--log-file",
                        str(base / "state/logs/fff.log")] + (["--no-content-indexing"]
                        if kind == "fff-no-content" else [])
            def launch(kind):
                return benchmark.Client(command(kind), 60, cwd=root)
            result = {"cold": {k: [] for k in kinds}, "warm": {}, "resources": {}}
            report["sizes"][str(n)] = result
            cases = ["rare", "absent", "small"]
            # Untimed process warm-up for each implementation.
            for kind in kinds:
                c = launch(kind)
                try:
                    for case in cases:
                        search(c, kind, case, truth)
                finally:
                    close_with_status(c)
            for r in range(args.cold_rounds):
                for kind in kinds[r % len(kinds):] + kinds[:r % len(kinds)]:
                    start = time.perf_counter()
                    c = launch(kind)
                    try:
                        metrics = search(c, kind, "rare", truth)
                        metrics["ms"] = (time.perf_counter() - start) * 1000
                        metrics["after"] = snapshot(c.proc)
                    finally:
                        close_start = time.perf_counter()
                        end = close_with_status(c)
                        end["close_ms"] = (time.perf_counter() - close_start) * 1000
                    metrics["exit"] = end
                    result["cold"][kind].append(metrics)
            clients = {}
            try:
                for kind in kinds:
                    clients[kind] = launch(kind)
                    result["resources"][kind] = {"initialized": snapshot(clients[kind].proc)}
                    result["warm"][kind] = {case: [] for case in cases}
                for case in cases:
                    for kind in kinds:
                        search(clients[kind], kind, case, truth)
                    if rg:
                        rg_search(rg, root, env, case, truth)
                if rg:
                    result["warm"]["rg_fresh_process"] = {case: [] for case in cases}
                for r in range(args.rounds):
                    for case in cases:
                        for kind in kinds[r % len(kinds):] + kinds[:r % len(kinds)]:
                            start = time.perf_counter()
                            metrics = search(clients[kind], kind, case, truth)
                            metrics["ms"] = (time.perf_counter() - start) * 1000
                            result["warm"][kind][case].append(metrics)
                        if rg:
                            start = time.perf_counter()
                            metrics = rg_search(rg, root, env, case, truth)
                            metrics["ms"] = (time.perf_counter() - start) * 1000
                            result["warm"]["rg_fresh_process"][case].append(metrics)
                for kind, c in clients.items():
                    result["resources"][kind]["after"] = snapshot(c.proc)
            finally:
                for kind, c in clients.items():
                    start = time.perf_counter()
                    end = close_with_status(c)
                    end["close_ms"] = (time.perf_counter() - start) * 1000
                    result["resources"][kind]["exit"] = end
    with args.output.open("x", encoding="utf-8") as destination:
        json.dump(report, destination, indent=2)
        destination.write("\n")


if __name__ == "__main__":
    main()
