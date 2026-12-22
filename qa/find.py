"""Public MCP find acceptance using only a synthetic temporary tree."""
import importlib.util
import json
from pathlib import Path
import os
import sys
import tempfile

spec = importlib.util.spec_from_file_location("composition", Path(__file__).with_name("composition.py"))
composition = importlib.util.module_from_spec(spec)
spec.loader.exec_module(composition)


def normalized(path):
    return path.replace("\\", "/").removeprefix("./").rstrip("/")


def exercise(binary, root):
    tree = root / "tree"
    for name in ("alpha", "beta", "empty", "ignored"):
        (tree / name).mkdir(parents=True)
    (tree / ".git").mkdir()
    (tree / ".gitignore").write_text("ignored/\n*.tmp\n", encoding="utf-8")
    files = {
        "alpha/a.txt": (b"a", 100_000),
        "alpha/b.MP4": (b"video", 200_000),
        "alpha/c.txt": (b"ccc", 200_000),
        "beta/d.mp4": (b"video2", 300_000),
        "beta/x.tmp": (b"ignored", 400_000),
        "ignored/no.mp4": (b"hidden", 500_000),
        "alpha/.secret.mp4": (b"secret", 600_000),
    }
    for name, (data, ns) in files.items():
        p = tree / name
        p.write_bytes(data)
        stamp = 1_700_000_000_000_000_000 + ns
        os.utime(p, ns=(stamp, stamp))

    with composition.server(binary, root) as c:
        def find(**args):
            return c.call("find", args)

        def batch(queries, **args):
            return find(path="tree", hidden=True, no_ignore=True, queries=queries, **args)

        # One request answers both questions, including an empty directory.
        result = batch([
            dict(type="file", min_depth=2, depth=2, sort="modified",
                 group_by="parent", limit_per_group=2),
            dict(pattern="*.mp4", out="stat"),
        ])
        groups = result["results"][0]["groups"]
        keys = [normalized(g["key"]) for g in groups]
        assert keys == sorted(keys) and set(keys) == {
            "tree/alpha", "tree/beta", "tree/empty", "tree/ignored"
        }, groups
        groups = dict(zip(keys, groups))
        a = groups["tree/alpha"]
        # .secret is newest, b and c tie at the original timestamp.
        assert (a["count"], a["bytes"], a["items"]) == (4, 15, [".secret.mp4", "b.MP4"]), a
        assert groups["tree/empty"]["count"] == 0 and groups["tree/empty"]["items"] == []
        stats = result["results"][1]["items"]
        assert {normalized(i["path"]) for i in stats} == {
            "tree/alpha/b.MP4", "tree/alpha/.secret.mp4", "tree/beta/d.mp4", "tree/ignored/no.mp4"
        }, stats
        for item in stats:
            p = root / normalized(item["path"])
            assert item["kind"] == "file" and item["bytes"] == p.stat().st_size
            assert item["mtime_ms"] == p.stat().st_mtime_ns // 1_000_000

        # Sorting must use more precision than the displayed milliseconds.
        sorted_files = find(path="tree/alpha", hidden=True, type="file", sort="modified", out="data")
        assert [normalized(i["path"]) for i in sorted_files["items"]] == [
            "tree/alpha/.secret.mp4", "tree/alpha/b.MP4", "tree/alpha/c.txt", "tree/alpha/a.txt"
        ], sorted_files
        # Direct children, recursive glob, ignored trees and explicit exclusions.
        direct = find(path="tree", type="dir", out="data")
        assert {normalized(i["path"]) for i in direct["items"]} >= {"tree/alpha", "tree/beta"}
        default = find(path="tree", pattern="*.mp4", out="data")
        assert {normalized(i["path"]) for i in default["items"]} == {"tree/alpha/b.MP4", "tree/beta/d.mp4"}, default
        excluded = find(path="tree", hidden=True, no_ignore=True, pattern="*.mp4",
                        exclude="ignored", out="data")
        assert {normalized(i["path"]) for i in excluded["items"]} == {
            "tree/alpha/b.MP4", "tree/alpha/.secret.mp4", "tree/beta/d.mp4"
        }, excluded
        summary = find(path="tree", hidden=True, no_ignore=True, type="file",
                       depth=2, min_depth=2, group_by="extension", out="summary")
        assert summary["count"] == 7 and summary["bytes"] == sum(len(v[0]) for v in files.values()), summary
        ext = {g["key"]: g for g in summary["groups"]}
        assert ext["mp4"]["count"] == 4 and ext["txt"]["count"] == 2 and ext["tmp"]["count"] == 1
        sizes = find(path="tree/alpha", hidden=True, type="file", sort="size",
                     order="asc", out="stat")["items"]
        assert [i["bytes"] for i in sizes] == [1, 3, 5, 6], sizes
        dirs = find(path="tree", type="dir", depth=2, min_depth=1, out="data")["items"]
        assert {normalized(i["path"]) for i in dirs} == {"tree/alpha", "tree/beta", "tree/empty"}, dirs
        # A batch can override its root without changing subsequent queries.
        override = batch([dict(path="tree/beta", pattern="*.mp4", out="data"),
                          dict(pattern="*.mp4", out="summary")])["results"]
        assert [normalized(i["path"]) for i in override[0]["items"]] == ["tree/beta/d.mp4"]
        assert override[1]["count"] == 4, override

        # Resume a grouped query without losing or duplicating entries.
        base = dict(path="tree", hidden=True, no_ignore=True, type="file", depth=2,
                    min_depth=2, group_by="parent", sort="name", out="stat")
        whole = find(**base, limit_per_group=2)
        expected = [(g["key"], i) for g in whole["groups"] for i in g["items"]]
        actual, seen_keys, offset = [], set(), 0
        for _ in range(20):
            page = find(**base, limit_per_group=2, limit=2, offset=offset)
            seen_keys.update(g["key"] for g in page["groups"])
            actual.extend((g["key"], i) for g in page["groups"] for i in g["items"])
            if "next" not in page:
                break
            assert page["next"] > offset, page
            offset = page["next"]
        else:
            raise AssertionError("group pagination did not finish")
        assert actual == expected, (actual, expected)
        assert seen_keys == {g["key"] for g in whole["groups"]}, seen_keys

        # Oversized batches resume at the first undisplayed query.
        queries = [dict(pattern="*.mp4", out="stat") for _ in range(60)]
        offset, results, pages = 0, [], 0
        while True:
            page = batch(queries[offset:])
            pages += 1
            results.extend(page["results"])
            if "next_query" not in page:
                break
            assert page["next_query"] == len(page["results"]) > 0, page
            offset += page["next_query"]
            assert offset < len(queries)
        assert pages > 1 and len(results) == len(queries)
        assert all(r == result["results"][1] for r in results)

        # Shallow listings include ignored children, while recursive searches
        # honor ignore rules, even when both share a root and one request.
        mixed = find(path="tree", queries=[
            dict(type="dir", out="data", sort="path"),
            dict(pattern="*.mp4", out="data", sort="path"),
        ])["results"]
        singles = [
            find(path="tree", type="dir", out="data", sort="path"),
            find(path="tree", pattern="*.mp4", out="data", sort="path"),
        ]
        assert mixed == singles, (mixed, singles)
        assert "tree/ignored" in {normalized(i["path"]) for i in mixed[0]["items"]}
        assert "tree/ignored/no.mp4" not in {normalized(i["path"]) for i in mixed[1]["items"]}

        # Filter on basename, size and millisecond timestamps at their boundaries.
        filters = root / "筛选"
        (filters / "课程").mkdir(parents=True)
        for name, size, millis in (
            ("课程/无关.txt", 2, 1000), ("课程/课件A.MP4", 3, 1001),
            ("课件B.mp4", 5, 1002), ("课件C.mp4", 6, 1003), ("无后缀", 4, 1002)
        ):
            p = filters / name
            p.write_bytes(b"x" * size)
            stamp = 1_700_000_000_000_000_000 + millis * 1_000_000
            os.utime(p, ns=(stamp, stamp))
        def names(**args):
            return find(path="筛选", out="names", **args)["items"]
        assert set(names(type="any")) == {"课程/", "课件B.mp4", "课件C.mp4", "无后缀"}
        assert set(names(pattern="*.mp4", name_regex="^课件[ab]\\.mp4$")) == {
            "课程/课件A.MP4", "课件B.mp4"
        }
        assert names(name_regex="^课件") and "课程/课件A.MP4" not in names(name_regex="^课件")
        assert set(names(depth=2, min_bytes=3, max_bytes=5)) == {
            "课程/课件A.MP4", "课件B.mp4", "无后缀"
        }
        assert set(names(depth=2, since_ms=1_700_000_001_001,
                         until_ms=1_700_000_001_003)) == {
            "课程/课件A.MP4", "课件B.mp4", "无后缀"
        }
        extensions = find(path="筛选", depth=2, group_by="extension", out="summary")
        assert {g["key"]: g["count"] for g in extensions["groups"]} == {
            "txt": 1, "mp4": 3, "": 1
        }, extensions
        # Sorted flat pages have the same continuation in single and batch calls.
        query = dict(path="筛选", depth=2, type="file", sort="size", out="names", limit=2)
        full = find(**dict(query, limit=20))["items"]
        names_seen, offset = [], 0
        for _ in range(10):
            single = find(**dict(query, offset=offset))
            batched = find(queries=[dict(query, offset=offset)])["results"][0]
            assert single == batched, (single, batched)
            names_seen.extend(single["items"])
            if "next" not in single:
                break
            assert single["next"] > offset
            offset = single["next"]
        else:
            raise AssertionError("flat pagination did not finish")
        assert names_seen == full and len(full) == 5, names_seen
        pages, offset = [], 0
        for _ in range(10):
            part = find(path="筛选", depth=2, group_by="extension",
                        out="summary", limit=1, offset=offset)
            assert (part["count"], part["bytes"]) == (extensions["count"], extensions["bytes"])
            pages.extend(part["groups"])
            if "next" not in part:
                break
            assert part["next"] > offset
            offset = part["next"]
        else:
            raise AssertionError("summary pagination did not finish")
        assert pages == extensions["groups"]

        # Explicit fuzzy searches recurse by default and compose with filters,
        # sorting, batches and pagination.
        ranked = root / "ranked"
        (ranked / "nested").mkdir(parents=True)
        for name in ("report", "report-final.txt", "re_port.txt",
                     "r-e-p-o-r-t.txt", "nested/report.txt", "unrelated.txt"):
            (ranked / name).write_text("x", encoding="utf-8")
        fuzzy = dict(path="ranked", fuzzy="REPORT", type="file", out="names")
        items = find(**fuzzy)["items"]
        assert items[0] == "report" and items.index("report-final.txt") < items.index("r-e-p-o-r-t.txt"), items
        assert "nested/report.txt" in items and "unrelated.txt" not in items, items
        assert find(**dict(fuzzy, pattern="*.txt", sort="path"))["items"] == sorted(
            i for i in items if i.endswith(".txt")
        )
        assert find(**dict(fuzzy, depth=1))["items"] == [
            i for i in items if "/" not in i
        ]
        assert find(path="ranked", fuzzy="nested\\report", type="file",
                    out="names")["items"] == ["nested/report.txt"]
        pages, offset = [], 0
        while True:
            q = dict(fuzzy, offset=offset, limit=2)
            page = find(**q)
            assert page == find(queries=[q])["results"][0]
            pages.extend(page["items"])
            if "next" not in page:
                break
            assert page["next"] > offset
            offset = page["next"]
        assert pages == items, pages
        assert find(path="ranked", fuzzy="report", type="file",
                    out="summary")["count"] == len(items)
        c.call("find", dict(path="ranked", fuzzy="---"), error=True)
        (ranked / "report").unlink()
        (ranked / "report").mkdir()
        (ranked / "report" / "notes.txt").write_text("x", encoding="utf-8")
        directory_hits = find(path="ranked", fuzzy="report", type="file", out="names")["items"]
        assert "report/notes.txt" in directory_hits, directory_hits
        assert directory_hits.index("nested/report.txt") < directory_hits.index("report/notes.txt")
        assert find(path="ranked", fuzzy="字" * 4096, type="file", out="names")["items"] == []
        # Default fuzzy enumeration and summary include both files and directories.
        shallow = find(path="ranked", fuzzy="report", depth=1, out="stat")["items"]
        totals = find(path="ranked", fuzzy="report", depth=1, out="summary")
        assert any(i["kind"] == "dir" for i in shallow), shallow
        assert totals == {"count": len(shallow), "bytes": sum(
            i["bytes"] for i in shallow if i["kind"] == "file"
        )}, (shallow, totals)
        asc = find(path="ranked", fuzzy="report-final.txt", order="asc", limit=1,
                   out="names")["items"]
        assert asc == ["report-final.txt"], asc
        reversed_order = find(path="ranked", fuzzy="report", order="desc",
                              out="names")["items"]
        forward_order = find(path="ranked", fuzzy="report", order="asc",
                             out="names")["items"]
        assert set(reversed_order) == set(forward_order)
        assert reversed_order[0] != forward_order[0]
        grouped = find(path="ranked", fuzzy="no-match", group_by="parent", out="data")
        assert all(g["count"] == 0 for g in grouped["groups"]), grouped

        # Advanced find still composes with reading and snapshot recall.
        flow = root / "flow"
        (flow / "folder").mkdir(parents=True)
        (flow / "a.txt").write_text("FIRST_BODY", encoding="utf-8")
        (flow / "b.txt").write_text("SECOND_BODY", encoding="utf-8")
        args = dict(path="flow", type="any", sort="name")
        combined = find(**args, then_read=1)
        assert len(combined["result"]["items"]) == 3
        assert "FIRST_BODY" in combined["read"] and "SECOND_BODY" in combined["read"]
        snapshot = find(**args, out="ref")
        original = c.call("find", args, structured=False)
        (flow / "later.txt").write_text("LATER_BODY", encoding="utf-8")
        chunks, offset = [], 0
        for _ in range(100):
            part = c.call("read", dict(ref=snapshot["ref"], offset=offset, budget=7))
            chunks.append(part["text"])
            if "next" not in part:
                break
            assert part["next"] > offset
            offset = part["next"]
        else:
            raise AssertionError("snapshot pagination did not finish")
        assert "".join(chunks) == original, (chunks, original)
        c.call("find", dict(**args, out="ref", then_read=1), error=True)

        # A missing root must not hide results from other queries.
        result = batch([dict(path="missing", out="data"), dict(pattern="*.mp4", out="summary")])
        assert result["results"][0].get("error") and result["results"][1]["count"] == 4, result
        c.call("find", dict(path="tree", depth=0, out="data"), error=True)
        c.call("find", dict(path="tree", queries=[dict(queries=[{}])]), error=True)
        c.call("find", dict(path="tree", group_by="parent", then_read=1), error=True)
        c.call("find", dict(path="tree", queries=[dict(hidden=True)]), error=True)
        # Cancellation may race completion. The server must still answer the next request.
        c.sequence += 1
        request_id = c.sequence
        messages = [
            dict(jsonrpc="2.0", id=request_id, method="tools/call",
                 params=dict(name="find", arguments=dict(path="tree", queries=queries))),
            dict(jsonrpc="2.0", method="notifications/cancelled", params={"requestId": request_id}),
            dict(jsonrpc="2.0", id="ping", method="ping"),
        ]
        for message in messages:
            c.proc.stdin.write(json.dumps(message).encode() + b"\n")
        c.proc.stdin.flush()
        for _ in range(3):
            reply = json.loads(c.proc.stdout.readline())
            if reply["id"] == "ping":
                assert "result" in reply
                break
            assert reply["id"] == request_id, reply
        else:
            raise AssertionError("server did not acknowledge ping after cancellation")
        assert find(path="tree/alpha", hidden=True, out="summary")["count"] == 4


if __name__ == "__main__":
    binary = Path(sys.argv[1]).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="files-find-qa-") as tmp:
        exercise(binary, Path(tmp))
    print("PASS: public find MCP")
