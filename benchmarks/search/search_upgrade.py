"""Compare synthetic search workflows on two Files executables."""
import argparse
from contextlib import ExitStack
import json
from pathlib import Path
import re
import tempfile
import time

import search_lab


def fixture(root):
    (root / "src").mkdir()
    (root / "terms.txt").write_text(
        "alpha beta\nbeta\ngamma delta\nalpha\ndelta\ngamma\nunrelated\n", encoding="utf-8")
    (root / "src/calls.py").write_text(
        "".join(f"Target({i})\n" for i in range(9)) +
        "def Target():\n    return 1\nGhost()\nGhost()\n", encoding="utf-8")
    (root / "context.txt").write_text(
        "before 1\nbefore 2\nbefore 3\nbefore 4\nTARGET_CONTEXT\n"
        "after 1\nafter 2\nafter 3\nafter 4\n", encoding="utf-8")
    for name, marker in (("find_engine.py", "CURRENT_ENGINE"),
                         ("find_engine_old.py", "LEGACY_ENGINE"),
                         ("find_engine_extra.py", "EXTRA_ENGINE")):
        (root / "src" / name).write_text(marker + "\n", encoding="utf-8")


class Trace:
    def __init__(self, client):
        self.client = client
        self.calls = []
        self.started = time.perf_counter()

    def call(self, name, args):
        start = time.perf_counter()
        text, sent, received, content = self.client.call(name, args)
        self.calls.append({"tool": name, "ms": round((time.perf_counter()-start)*1000, 3),
                           "request_bytes": sent, "response_bytes": received,
                           "text_bytes": content})
        return text

    def data(self, name, args):
        return json.loads(self.call(name, dict(args, out="data")))

    def grep(self, **args):
        data = self.data("grep", args)
        items = [(i["path"], i["line"]) for i in data["items"]]
        require(len(items) == len(set(items)), "duplicate grep result")
        if "limit" not in args:
            require(data.get("next") is None, "unexpected grep pagination")
        return data

    def snapshot(self):
        return {"calls": len(self.calls),
                "tool_ms": round(sum(c["ms"] for c in self.calls), 3),
                "workflow_ms": round((time.perf_counter()-self.started)*1000, 3),
                **{k: sum(c[k] for c in self.calls)
                   for k in ("request_bytes", "response_bytes", "text_bytes")},
                "steps": list(self.calls)}


def locations(data):
    return {(i["path"].replace("\\", "/"), i["line"]) for i in data["items"]
            if not i.get("context")}


def require(value, message):
    if not value:
        raise ValueError(message)


def workflows(client, candidate):
    results = {}
    terms = ["alpha", "beta", "gamma", "delta"]
    per_term = {"alpha": {1, 4}, "beta": {1, 2}, "gamma": {3, 6}, "delta": {3, 5}}
    expected = {("terms.txt", i) for lines in per_term.values() for i in lines}
    for method in (["literal4", "regex", "array"] if candidate else ["literal4", "regex"]):
        trace = Trace(client)
        if method == "literal4":
            found = set()
            for term in terms:
                hits = locations(trace.grep(path="terms.txt", pattern=term, literal=True))
                require(hits == {("terms.txt", i) for i in per_term[term]},
                        f"{term}: incorrect individual matches")
                found |= hits
        elif method == "regex":
            found = locations(trace.grep(path="terms.txt", pattern="|".join(terms)))
        else:
            found = locations(trace.grep(path="terms.txt", pattern=terms))
        require(found == expected, f"{method}: incomplete union")
        results["terms_" + method] = dict(trace.snapshot(), locations=sorted(found))

    # A normal search may return pages of calls before the declaration.
    for target, expected_line in (("Target", 10), ("Ghost", None)):
        trace = Trace(client)
        offset, first, found, seen = 0, None, False, []
        while True:
            page = trace.grep(path="src/calls.py", pattern=target, literal=True,
                              limit=3, offset=offset)
            lines = [i["line"] for i in page["items"]]
            require(not set(seen).intersection(lines), "duplicate paginated grep result")
            seen.extend(lines)
            if first is None:
                first = {"lines": lines, "found_definition": expected_line in lines,
                         "measurement": trace.snapshot()}
            if expected_line is not None and expected_line in lines:
                found = True
                break
            nxt = page.get("next")
            total = 10 if target == "Target" else 2
            expected_next = offset + len(lines) if offset + len(lines) < total else None
            require(nxt == expected_next, "unexpected grep pagination")
            if nxt is None:
                break
            require(nxt > offset, "grep pagination stalled")
            offset = nxt
        require(found == (expected_line is not None), "ordinary grep conclusion")
        if expected_line is None:
            require(seen == [12, 13], "missing Ghost occurrences")
        results["ordinary_" + target] = dict(trace.snapshot(), first=first,
                                               found_definition=found, lines=seen)

        for method in (["manual", "definitions"] if candidate else ["manual"]):
            trace = Trace(client)
            args = {"path": "src/calls.py"}
            if method == "manual":
                args["pattern"] = r"^\s*def\s+" + target + r"\s*\("
            else:
                args.update(pattern=target, definitions=True)
            data = trace.grep(**args)
            lines = [i["line"] for i in data["items"]]
            require(lines == ([expected_line] if expected_line else []),
                    f"{method}: incorrect declaration for {target}")
            results[method + "_" + target] = dict(trace.snapshot(), lines=lines,
                                                   found_definition=bool(lines))

    trace = Trace(client)
    context = [0, 3] if candidate else 3
    rendered = trace.call("grep", {"path": "context.txt", "pattern": "TARGET_CONTEXT",
                                   "context": context})
    require("[next offset=" not in rendered, "unexpected context pagination")
    lines = [int(m.group(1)) for line in rendered.splitlines()
             if (m := re.match(r"(?:context\.txt:|\s*)(\d+)[:-]", line))]
    require(lines == (list(range(5, 9)) if candidate else list(range(2, 9))),
            "context lines differ")
    expected_context = ("TARGET_CONTEXT", "after 1", "after 2", "after 3")
    require(all(s in rendered for s in expected_context), "context content missing")
    results["context"] = dict(trace.snapshot(), lines=lines, context=context)

    trace = Trace(client)
    hit = trace.grep(path="context.txt", pattern="TARGET_CONTEXT", limit=1)["items"][0]
    require(hit["line"] == 5, "wrong hit")
    text = trace.call("read", {"files": [{"path": hit["path"], "start": hit["line"],
                                         "end": hit["line"] + 3}]})
    require(all(s in text for s in expected_context), "separate read missed target lines")
    results["grep_then_read_separate"] = trace.snapshot()

    trace = Trace(client)
    raw = trace.call("grep", {"path": "context.txt", "pattern": "TARGET_CONTEXT",
                              "limit": 1, "then_read": 4})
    envelope = json.loads(raw)
    require(envelope["result"].get("next") is None and len(envelope["result"]["items"]) == 1 and
            envelope["result"]["items"][0]["line"] == 5 and
            all(s in envelope["read"] for s in expected_context), "then_read missed target lines")
    results["grep_then_read_combined"] = dict(trace.snapshot(), envelope_keys=sorted(envelope))

    # A fuzzy hit is a candidate. Verify file contents before accepting it.
    for query, marker in (("fndeng", "CURRENT_ENGINE"), ("fndeng", "LEGACY_ENGINE"),
                          ("zzqqvv", None)):
        trace = Trace(client)
        args = {"path": "src", "type": "file"}
        if candidate:
            args["fuzzy"] = query
        else:
            args["pattern"] = "*" + "*".join(query) + "*"
        page = trace.data("find", args)
        paths = [i["path"] for i in page["items"]]
        require(len(paths) == len(set(paths)), "duplicate find result")
        require(page.get("next") is None, "unexpected find truncation")
        first_path = paths[0] if paths else None
        accepted = None
        inspected = []
        for path in paths:
            text = trace.call("read", {"files": [path]})
            inspected.append(path)
            if marker and marker in text:
                accepted = path
                break
        expected_path = {"CURRENT_ENGINE": "src/find_engine.py",
                         "LEGACY_ENGINE": "src/find_engine_old.py", None: None}[marker]
        require(accepted == expected_path, "incorrect fuzzy candidate verification")
        if marker is None:
            require(not paths, "unrelated fuzzy match")
        results["find_" + (marker or "no_match")] = dict(
            trace.snapshot(), candidates=paths, first_path=first_path,
            first_accepted=bool(inspected and accepted == inspected[0]),
            inspected=inspected, accepted=accepted)
    return results


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--old", required=True, type=Path)
    parser.add_argument("--new", required=True, type=Path)
    parser.add_argument("--bench-dir", required=True, type=Path)
    parser.add_argument("--work", required=True, type=Path)
    parser.add_argument("--rounds", type=int, default=12)
    parser.add_argument("--result", type=Path)
    args = parser.parse_args()
    if args.rounds < 1:
        parser.error("rounds must be positive")
    benchmark = search_lab.load_benchmark(args.bench_dir)
    args.work.mkdir(parents=True, exist_ok=True)
    if args.result and args.result.exists():
        parser.error("result already exists")
    result = {"rounds": args.rounds, "order": [], "versions": {},
              "timing": {"tool_ms": "Sum of client.call durations, including MCP transport and decoding",
                         "workflow_ms": "Elapsed from Trace creation through assembly and verification",
                         "bytes": "UTF-8 MCP wire bytes include framing newline; text_bytes is content only"}}
    with tempfile.TemporaryDirectory(prefix="search-upgrade-", dir=args.work) as tmp:
        base = Path(tmp)
        root = base / "fixture"
        with search_lab.isolated_environment(base / "env"):
            search_lab.init_repo(root)
            fixture(root)
            with ExitStack() as stack:
                clients = {}
                for label, binary in (("old", args.old), ("new", args.new)):
                    result["versions"][label] = dict(search_lab.binary_identity(binary), samples=[])
                    client = benchmark.Client([str(binary.resolve()), "--read-only"], 120, cwd=root)
                    stack.callback(search_lab.close_checked, client)
                    clients[label] = client
                for turn in range(args.rounds):
                    order = ("old", "new") if turn % 2 == 0 else ("new", "old")
                    result["order"].append(order)
                    for label in order:
                        result["versions"][label]["samples"].append(workflows(clients[label], label == "new"))
    output = json.dumps(result, ensure_ascii=False, indent=2) + "\n"
    if args.result:
        with args.result.open("x", encoding="utf-8") as stream:
            stream.write(output)
    else:
        print(output, end="")


if __name__ == "__main__":
    main()
