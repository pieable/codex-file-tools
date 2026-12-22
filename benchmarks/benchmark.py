"""Compare read-only MCP servers on identical synthetic tasks (Python 3.11+)."""
import argparse
import contextlib
import json
import os
from pathlib import Path
import platform
import queue
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
import threading
import time
import traceback


class BenchmarkFailure(Exception):
    """A diagnostic safe to print without revealing paths or file contents."""


class Client:
    def __init__(self, command, timeout, cwd=None):
        self.timeout = timeout
        self.messages = queue.Queue()
        self.proc = subprocess.Popen(
            command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, cwd=cwd,
            stderr=subprocess.DEVNULL,
            creationflags=subprocess.CREATE_NO_WINDOW if os.name == "nt" else 0,
        )
        self.serial = 0
        threading.Thread(target=self._reader, daemon=True).start()
        try:
            self.request("initialize", {
                "protocolVersion": "2024-11-05", "capabilities": {},
                "clientInfo": {"name": "synthetic-files-benchmark", "version": "1"},
            })
            self.send({"jsonrpc": "2.0", "method": "notifications/initialized"})
        except BaseException:
            self.close()
            raise

    def _reader(self):
        try:
            for line in self.proc.stdout:
                self.messages.put(line)
        finally:
            self.messages.put(None)

    def send(self, obj):
        data = (json.dumps(obj, separators=(",", ":"), ensure_ascii=False) + "\n").encode()
        self.proc.stdin.write(data)
        self.proc.stdin.flush()
        return len(data)

    def request(self, method, params):
        self.serial += 1
        ident = self.serial
        sent = self.send({"jsonrpc": "2.0", "id": ident, "method": method, "params": params})
        deadline = time.monotonic() + self.timeout
        received = 0
        while True:
            try:
                line = self.messages.get(timeout=max(0, deadline - time.monotonic()))
            except queue.Empty:
                raise BenchmarkFailure("MCP response timeout") from None
            if line is None:
                raise BenchmarkFailure("MCP server closed")
            received += len(line)
            obj = json.loads(line)
            if obj.get("id") == ident:
                if "error" in obj:
                    raise BenchmarkFailure("MCP protocol error")
                return obj["result"], sent, received
            if "id" in obj and "method" in obj:
                self.send({"jsonrpc": "2.0", "id": obj["id"],
                           "error": {"code": -32601, "message": "Unsupported request"}})

    def call(self, name, args):
        result, sent, received = self.request("tools/call", {"name": name, "arguments": args})
        if result.get("isError"):
            raise BenchmarkFailure("MCP tool error")
        parts = [x["text"] for x in result.get("content", []) if x.get("type") == "text"]
        if not parts:
            raise BenchmarkFailure("Missing text response")
        return "\n".join(parts), sent, received, sum(len(p.encode()) for p in parts)

    def close(self):
        if self.proc.stdin:
            try:
                self.proc.stdin.close()
            except OSError:
                pass
        try:
            self.proc.wait(timeout=3)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait(timeout=5)
        if self.proc.stdout:
            self.proc.stdout.close()


def open_client(name, command, timeout, root):
    try:
        return Client(command, timeout, cwd=root)
    except BenchmarkFailure as exc:
        raise BenchmarkFailure(f"{name}/startup: {exc}") from exc
    except Exception as exc:
        raise BenchmarkFailure(f"{name}/startup: unexpected {type(exc).__name__}") from exc


ROW = re.compile(r"ROW_[A-Z0-9]+_\d{4} \| [^\r\n]*? \|END")


def located_rows(output, kind, root, spans):
    """Verify file, line number, content and request order for numbered reads."""
    current = None
    observed = []
    for line in output.splitlines():
        if kind == "codex":
            header = re.match(r'^"([^"]+)" rev=', line)
        else:
            header = re.match(r"^=== (.*?) \(lines \d+-\d+ of \d+\) ===$", line)
        if header:
            current = Path(os.path.normpath(root / header.group(1)))
            continue
        numbered = re.match(r"^(\d+)\t(.*)$", line)
        if numbered and current is not None:
            match = ROW.search(numbered.group(2))
            if match:
                observed.append((current, int(numbered.group(1)), match.group()))
    expected = [(p, i) for p, a, b in spans for i in range(a, b+1)]
    if [(p, i) for p, i, _ in observed] != expected:
        raise BenchmarkFailure("Incorrect file or line location")
    return [text for _, _, text in observed]


def search_rows(output, kind, root, code, rows):
    current = None
    observed = []
    for line in output.splitlines():
        if kind == "fastctx":
            if line.endswith(".rs"):
                current = Path(os.path.normpath(root / line.replace("\\", "/")))
                continue
            match = re.match(r"^(\d+):(.*)$", line)
            if match and current:
                text = ROW.search(match.group(2))
                if text:
                    observed.append((current, int(match.group(1)), text.group()))
        else:
            match = re.match(r"^(.+):(\d+):\s*(.*)$", line)
            if match:
                text = ROW.search(match.group(3))
                if text:
                    observed.append((Path(os.path.normpath(root / match.group(1).replace("\\", "/"))),
                                     int(match.group(2)), text.group()))
    expected = [(p, i, text) for p in code for i, text in enumerate(rows[p.name], 1)
                if "NEEDLE" in text]
    if sorted(observed) != sorted(expected):
        raise BenchmarkFailure("Incorrect search location or content")
    return [text for _, _, text in observed]


def official_rows(output, paths, rows):
    """Read the official batch response by its path headers, then check every file."""
    grouped = {}
    current = None
    root = paths[0].parent
    if root.name == "src":
        root = root.parent
    headers = {key + ":": p.name for p in paths
               for key in (p.as_posix(), p.relative_to(root).as_posix())}
    for line in output.splitlines():
        header = line.replace("\\", "/")
        if header in headers:
            current = headers[header]
            if current in grouped:
                raise BenchmarkFailure("Duplicate file header")
            grouped[current] = []
        elif current is not None:
            grouped[current].extend(ROW.findall(line))
    if any(grouped.get(p.name) != rows[p.name] for p in paths):
        raise BenchmarkFailure("Incomplete official batch response")
    return grouped


def fixtures(root):
    """All lines have unique IDs; only synthetic data enters the servers."""
    all_rows = {}
    def write(name, tag, count, code=False):
        lines = []
        for i in range(1, count + 1):
            word = "NEEDLE" if code and i in (9, 41, 73) else "ordinary"
            line = f"ROW_{tag}_{i:04d} | {word} item {i:04d} 中文样例 |END"
            lines.append(line)
        path = root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(("\n".join(lines) + "\n").encode())
        all_rows[path.name] = lines
        return path
    docs = [write(f"doc{i}.md", f"D{i}", 5) for i in range(1, 4)]
    code = [write(f"src/code{i}.rs", f"C{i}", 80, True) for i in range(1, 4)]
    records = [{"id": i, "team": ("A", "B", "C")[i % 3],
                "active": i % 5 != 0, "priority": ("high", "normal")[i % 2],
                "note": "合成记录 " + str(i)} for i in range(1, 37)]
    (root / "records.jsonl").write_text(
        "".join(json.dumps(r, ensure_ascii=False) + "\n" for r in records), encoding="utf-8")
    (root / "index.jsonl").write_text(
        "".join(json.dumps(r) + "\n" for r in INDEX), encoding="utf-8")
    return docs, code, all_rows


FILTERS = [{"active": True, "priority": "high"}, {"active": True, "priority": "normal"}]
INDEX = [{"path": "src/code2.rs", "start": 12, "end": 15},
         {"path": "src/code1.rs", "start": 44, "end": 47}]
SAMPLE_FIELDS = ("total_ms", "calls", "request_wire_bytes", "response_wire_bytes",
                 "text_content_utf8_bytes", "result_line_utf8_bytes")


def platform_label():
    machine = platform.machine().lower()
    arch = {"amd64": "x64", "x86_64": "x64", "aarch64": "arm64",
            "arm64": "arm64", "i386": "x86", "i686": "x86", "x86": "x86"}.get(machine, "unknown")
    system = platform.system()
    if system not in ("Windows", "Linux", "Darwin", "FreeBSD", "OpenBSD", "NetBSD"):
        system = "Other"
    return f"{system} {arch}"


def project(records):
    cases = []
    for condition in FILTERS:
        selected = [r for r in records if all(r.get(k) == v for k, v in condition.items())]
        counts = {}
        for r in selected:
            counts[r["team"]] = counts.get(r["team"], 0) + 1
        cases.append({"matched": len(selected),
                      "rows": [{"id": r["id"], "team": r["team"]} for r in selected],
                      "groups": [{"value": k, "count": v} for k, v in sorted(counts.items())]})
    return cases


def normalize_cases(cases):
    return [{**case, "groups": sorted(case["groups"], key=lambda g: g["value"])}
            for case in cases]


def run_task(client, kind, task, docs, code, rows):
    try:
        return _run_task(client, kind, task, docs, code, rows)
    except BenchmarkFailure as exc:
        raise BenchmarkFailure(f"{kind}/{task}: {exc}") from exc
    except Exception as exc:
        raise BenchmarkFailure(f"{kind}/{task}: unexpected {type(exc).__name__}") from exc


def _run_task(client, kind, task, docs, code, rows):
    calls = []
    waits = []
    def call(name, args):
        start = time.perf_counter()
        try:
            value = client.call(name, args)
        except BenchmarkFailure as exc:
            raise BenchmarkFailure(f"{name}: {exc}") from exc
        waits.append((time.perf_counter() - start) * 1000)
        calls.append(value[1:])
        return value[0]

    root = docs[0].parent
    def location(path):
        return str(path) if kind == "fastctx" else path.relative_to(root).as_posix()

    spans = [(code[0], 7, 11), (code[0], 39, 43),
             (code[1], 70, 75), (code[2], 15, 18)]
    if task == "projection":
        path = root / "records.jsonl"
        if kind == "codex":
            output = call("read", {"files": [location(path)],
                "query": {"where": FILTERS, "select": ["id", "team"],
                          "group": "team", "limit": 100}})
            actual = normalize_cases(json.loads(output)["cases"])
        else:
            if kind == "fastctx":
                output = call("inspect_local_file", {"file_path": location(path), "offset": 1, "limit": 36})
                lines = re.findall(r"^\d+\t(\{.*\})$", output, flags=re.MULTILINE)
            else:
                output = call("read_text_file", {"path": location(path)})
                lines = output.splitlines()
            records = [json.loads(line) for line in lines]
            if len(records) != 36 or [r["id"] for r in records] != list(range(1, 37)):
                raise BenchmarkFailure("Incomplete JSONL response")
            actual = project(records)
        expected = project([{"id": i, "team": ("A", "B", "C")[i % 3],
                             "active": i % 5 != 0, "priority": ("high", "normal")[i % 2]}
                            for i in range(1, 37)])
        if actual != expected:
            raise BenchmarkFailure("Incorrect JSONL query result")
        payload = json.dumps(actual, ensure_ascii=False, separators=(",", ":")).encode()
        return {"calls": len(calls), "request_wire_bytes": sum(c[0] for c in calls),
                "response_wire_bytes": sum(c[1] for c in calls),
                "text_content_utf8_bytes": sum(c[2] for c in calls),
                "result_line_utf8_bytes": len(payload), "stage_wait_ms": waits}
    if task == "follow_index":
        index_path = root / "index.jsonl"
        if kind == "codex":
            first = call("read", {"files": [location(index_path)]})
        elif kind == "fastctx":
            first = call("inspect_local_file", {"file_path": location(index_path), "offset": 1, "limit": 2})
        else:
            first = call("read_text_file", {"path": location(index_path)})
        entries = [json.loads(s) for s in re.findall(r"\{[^\r\n]*\}", first)]
        if entries != INDEX:
            raise BenchmarkFailure("Incorrect or incomplete index")
        spans = []
        for entry in entries:
            path = (root / entry["path"]).resolve()
            if not path.is_relative_to(root) or path not in code:
                raise BenchmarkFailure("Invalid index path")
            a, b = entry["start"], entry["end"]
            if not 1 <= a <= b <= len(rows[path.name]):
                raise BenchmarkFailure("Invalid index range")
            spans.append((path, a, b))
        expected = [line for p, a, b in spans for line in rows[p.name][a-1:b]]
        if kind == "codex":
            output = call("read", {"files": [{"path": location(p), "start": a, "end": b}
                          for p, a, b in spans], "numbers": True})
            actual = located_rows(output, kind, root, spans)
        elif kind == "fastctx":
            output = call("inspect_local_file", {"files": [
                {"path": location(p), "offset": a, "limit": b-a+1} for p, a, b in spans]})
            actual = located_rows(output, kind, root, spans)
        else:
            paths = list(dict.fromkeys(p for p, _, _ in spans))
            output = call("read_multiple_files", {"paths": [location(p) for p in paths]})
            groups = official_rows(output, paths, rows)
            actual = [line for p, a, b in spans for line in groups[p.name][a-1:b]]
    elif task == "documents":
        expected = [line for p in docs for line in rows[p.name]]
        if kind == "codex":
            output = call("read", {"files": [location(p) for p in docs], "numbers": True, "budget": 10000})
        elif kind == "fastctx":
            output = call("inspect_local_file", {"files": [{"path": location(p)} for p in docs]})
        else:
            output = call("read_multiple_files", {"paths": [location(p) for p in docs]})
        if kind == "filesystem":
            grouped = official_rows(output, docs, rows)
            actual = [line for p in docs for line in grouped[p.name]]
        else:
            actual = located_rows(output, kind, root, [(p, 1, len(rows[p.name])) for p in docs])
    elif task == "ranges":
        expected = [line for p, a, b in spans for line in rows[p.name][a-1:b]]
        if kind == "codex":
            output = call("read", {"files": [{"path": location(p), "start": a, "end": b}
                            for p, a, b in spans], "numbers": True, "budget": 10000})
            actual = located_rows(output, kind, root, spans)
        elif kind == "fastctx":
            output = call("inspect_local_file", {"files": [
                {"path": location(p), "offset": a, "limit": b-a+1} for p, a, b in spans]})
            actual = located_rows(output, kind, root, spans)
        else:
            # The official server has no arbitrary offset read. Read once and slice locally.
            output = call("read_multiple_files", {"paths": [location(p) for p in code]})
            groups = official_rows(output, code, rows)
            actual = [line for p, a, b in spans
                      for line in groups[p.name][a-1:b]]
    else:
        expected = [line for p in code for line in rows[p.name] if "NEEDLE" in line]
        if kind == "codex":
            output = call("grep", {"path": location(code[0].parent), "pattern": "NEEDLE",
                                   "literal": True, "mode": "lines", "limit": 1000})
        elif kind == "fastctx":
            output = call("grep", {"path": str(code[0].parent), "pattern": "NEEDLE",
                                   "glob": ["*.rs"], "output_mode": "content",
                                   "line_numbers": True, "head_limit": 0})
        else:
            output = call("read_multiple_files", {"paths": [location(p) for p in code]})
        if kind == "filesystem":
            groups = official_rows(output, code, rows)
            actual = [line for p in code for line in groups[p.name] if "NEEDLE" in line]
        else:
            actual = search_rows(output, kind, root, code, rows)
    # Compare whole lines and multiplicities; a truncated or duplicate line fails the run.
    if (sorted(actual) != sorted(expected) if task == "search" else actual != expected):
        raise BenchmarkFailure("Incomplete or incorrect task result")
    return {
        "calls": len(calls), "request_wire_bytes": sum(c[0] for c in calls),
        "response_wire_bytes": sum(c[1] for c in calls),
        "text_content_utf8_bytes": sum(c[2] for c in calls),
        "result_line_utf8_bytes": sum(len(s.encode()) for s in actual),
        "stage_wait_ms": waits,
    }


def run_rg(exe, timeout, code, rows):
    # A fresh process is intentionally included in each search measurement.
    start = time.perf_counter()
    try:
        proc = subprocess.run([exe, "--no-config", "--no-ignore", "--line-number", "--no-heading",
                               "--color", "never", "--glob", "*.rs", "--fixed-strings", "NEEDLE", "--", "src"],
                              cwd=code[0].parent.parent,
                              stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=timeout)
    except subprocess.TimeoutExpired as exc:
        raise BenchmarkFailure("rg/search: process timeout") from exc
    except OSError as exc:
        raise BenchmarkFailure("rg/search: process could not start") from exc
    wait_ms = (time.perf_counter() - start) * 1000
    if proc.returncode != 0:
        raise BenchmarkFailure("rg/search: process failed")
    output = proc.stdout.decode("utf-8")
    actual = search_rows(output, "rg", code[0].parent.parent, code, rows)
    expected = [line for p in code for line in rows[p.name] if "NEEDLE" in line]
    if sorted(actual) != sorted(expected):
        raise BenchmarkFailure("rg/search: incomplete result")
    return {"calls": 1, "request_wire_bytes": 0, "response_wire_bytes": len(proc.stdout),
            "text_content_utf8_bytes": len(proc.stdout),
            "result_line_utf8_bytes": sum(len(s.encode()) for s in actual),
            "stage_wait_ms": [wait_ms]}


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--codex", required=True, help="codex-files executable")
    ap.add_argument("--fastctx", required=True, help="fastctx executable")
    ap.add_argument("--filesystem-js", required=True, help="official filesystem dist/index.js")
    ap.add_argument("--node", default="node", help="Node.js 24+ executable")
    ap.add_argument("--rg", help="Optional ripgrep executable; one fresh process per search")
    ap.add_argument("--rounds", type=int, default=9)
    ap.add_argument("--cold-rounds", type=int, default=5,
                    help="Fresh process to first usable documents result; 0 disables")
    ap.add_argument("--temp-parent", help="Existing directory for the synthetic temporary root")
    ap.add_argument("--timeout", type=float, default=20)
    ap.add_argument("--debug", action="store_true",
                    help="Print local traceback on failure; may contain paths")
    args = ap.parse_args()
    if args.rounds < 1 or args.cold_rounds < 0 or args.timeout <= 0:
        ap.error("rounds and timeout must be positive; cold rounds cannot be negative")
    def resolve_executable(value):
        found = shutil.which(value) or value
        return str(Path(found).resolve(strict=True))
    args.codex = resolve_executable(args.codex)
    args.fastctx = resolve_executable(args.fastctx)
    args.node = resolve_executable(args.node)
    args.filesystem_js = str(Path(args.filesystem_js).resolve(strict=True))
    if args.rg:
        args.rg = resolve_executable(args.rg)
    clients = {}
    try:
        with tempfile.TemporaryDirectory(prefix="files-benchmark-", dir=args.temp_parent) as temp, contextlib.ExitStack() as stack:
            root = Path(temp).resolve()
            docs, code, rows = fixtures(root)
            commands = {
                "codex": [args.codex, "--read-only", "--root", str(root)],
                "fastctx": [args.fastctx, "serve"],
                "filesystem": [args.node, args.filesystem_js, str(root)],
            }
            cold_samples = {name: [] for name in commands}
            names = list(commands)
            for n in range(args.cold_rounds):
                order = names[n % len(names):] + names[:n % len(names)]
                for name in order:
                    start = time.perf_counter()
                    client = open_client(name, commands[name], args.timeout, root)
                    try:
                        run_task(client, name, "documents", docs, code, rows)
                        cold_samples[name].append(round((time.perf_counter() - start) * 1000, 3))
                    finally:
                        client.close()
            startup = {}
            for name, command in commands.items():
                start = time.perf_counter()
                clients[name] = open_client(name, command, args.timeout, root)
                stack.callback(lambda n=name: clients.pop(n).close())
                startup[name] = (time.perf_counter() - start) * 1000
            tasks = ("documents", "ranges", "search", "projection", "follow_index")
            # One untimed warm-up per tool/task; rotate tool order on every measured round.
            for task in tasks:
                for name in commands:
                    run_task(clients[name], name, task, docs, code, rows)
            if args.rg:
                run_rg(args.rg, args.timeout, code, rows)
            samples = {(task, name): [] for task in tasks for name in commands}
            if args.rg:
                samples["search", "rg"] = []
            for round_no in range(args.rounds):
                order = names[round_no % len(names):] + names[:round_no % len(names)]
                for task in tasks:
                    for name in order:
                        start = time.perf_counter()
                        metrics = run_task(clients[name], name, task, docs, code, rows)
                        metrics["total_ms"] = (time.perf_counter() - start) * 1000
                        samples[task, name].append(metrics)
                    if task == "search" and args.rg:
                        start = time.perf_counter()
                        metrics = run_rg(args.rg, args.timeout, code, rows)
                        metrics["total_ms"] = (time.perf_counter() - start) * 1000
                        samples[task, "rg"].append(metrics)
            results = {}
            for task in tasks:
                results[task] = {}
                for name in [*commands, *(["rg"] if args.rg and task == "search" else [])]:
                    items = samples[task, name]
                    results[task][name] = {key: round(statistics.median(x[key] for x in items), 3)
                                           for key in SAMPLE_FIELDS}
                    results[task][name]["samples"] = [
                        [round(x[k], 3) for k in SAMPLE_FIELDS] for x in items]
                    results[task][name]["stage_samples_ms"] = [
                        [round(v, 3) for v in x["stage_wait_ms"]] for x in items]
            versions = {}
            version_commands = [("codex", args.codex), ("fastctx", args.fastctx), ("node", args.node)]
            if args.rg:
                version_commands.append(("rg", args.rg))
            for name, exe in version_commands:
                probe_start = time.perf_counter()
                raw = subprocess.check_output([exe, "--version"], timeout=args.timeout,
                                              stderr=subprocess.DEVNULL).decode(errors="replace")
                if name == "rg":
                    startup["rg_version_probe"] = (time.perf_counter() - probe_start) * 1000
                match = re.search(r"\d+\.\d+\.\d+(?:[-+][A-Za-z0-9.-]+)?", raw)
                versions[name] = match.group() if match else "unknown"
            manifest = Path(args.filesystem_js).resolve().parent.parent / "package.json"
            if manifest.is_file():
                version = json.loads(manifest.read_text(encoding="utf-8")).get("version", "")
                versions["filesystem"] = version if re.fullmatch(r"\d+\.\d+\.\d+", version) else "unknown"
            else:
                versions["filesystem"] = "unknown"
            versions["python"] = platform.python_version()
            report = {"schema": 1, "rounds": args.rounds, "versions": versions,
                      "platform": platform_label(),
                      "cold_rounds": args.cold_rounds,
                      "synthetic_root_utf8_bytes": len(str(root).encode("utf-8")),
                      "cold_first_result_ms": {
                          name: {"samples": values, "median": round(statistics.median(values), 3)}
                          for name, values in cold_samples.items() if values},
                      "startup_ms": {k: round(v, 3) for k, v in startup.items()},
                      "metric_notes": {
                          "total_ms": "Median task wall time, including client extraction and validation",
                          "text_content_utf8_bytes": "MCP text blocks, including tool formatting",
                          "response_wire_bytes": "Received JSON-RPC bytes including framing and structured content",
                          "request_wire_bytes": "Sent JSON-RPC bytes including framing",
                          "result_line_utf8_bytes": "Validated lines without newlines; canonical JSON for projection",
                          "rg": "Search only; fresh process per call, including startup; stdout bytes replace MCP wire bytes",
                          "rg_version_probe": "Separate fresh rg --version process, including output capture",
                          "sample_fields": list(SAMPLE_FIELDS),
                          "stage_samples_ms": "Per-round call waits in task order, including MCP decoding",
                          "paths": "Common synthetic cwd; relative paths where supported. FastCtx requires absolute paths.",
                          "startup": "Single MCP initialization observation; excludes first tool result",
                          "cold_first_result_ms": "Fresh process through handshake and validated documents result; OS caches are not cleared",
                      }, "results": results}
            print(json.dumps(report, indent=2))
    finally:
        for client in clients.values():
            client.close()


if __name__ == "__main__":
    try:
        main()
    except Exception as exc:
        if "--debug" in sys.argv:
            traceback.print_exc()
        elif isinstance(exc, BenchmarkFailure):
            print(f"Benchmark failed: {exc}", file=sys.stderr)
        else:
            print(f"Benchmark failed: unexpected {type(exc).__name__}; use --debug locally",
                  file=sys.stderr)
        sys.exit(1)
