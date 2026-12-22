"""Exercise the public grep MCP tool on a disposable tree.

Run: python -I -S -B qa/grep.py ABS_SERVER
"""
import argparse
import importlib.util
import json
from pathlib import Path
import tempfile

spec = importlib.util.spec_from_file_location("composition", Path(__file__).with_name("composition.py"))
composition = importlib.util.module_from_spec(spec)
spec.loader.exec_module(composition)


class Client(composition.Client):
    def start(self):
        result = self.request("initialize", {
            "protocolVersion": "2025-11-25", "capabilities": {},
            "clientInfo": {"name": "grep-qa", "version": "1"},
        })
        assert "serverInfo" in result["result"], result


def fixture(root):
    files = {
        "tree/a/one.txt": "before\nHIT first\nHIT second\nafter\n",
        "tree/a/sub/two.txt": "HIT third\nother\nHIT fourth\n",
        "tree/b/three.txt": "HIT fifth\n",
        "tree/b/other.md": "HIT markdown\n",
        "tree/a/skip.txt": "HIT ignored\n",
        "tree/b/.hidden.txt": "HIT hidden\n",
        "tree/.ignore": "a/skip.txt\n",
        "tree/b/binary.dat": b"\x00HIT\x00",
    }
    for name, content in files.items():
        p = root / name
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_bytes(content.encode() if isinstance(content, str) else content)


def exercise(binary, root):
    fixture(root)
    c = Client(binary, root)
    try:
        c.start()

        def grep(**args):
            return c.call("grep", args)

        def locations(result):
            return [(i["path"].replace("\\", "/"), i["line"]) for i in result["items"]]

        base = dict(pattern="HIT", glob="*.txt", out="data")
        single = grep(path="tree/a", **base)
        assert locations(single) == [("tree/a/one.txt", 2), ("tree/a/one.txt", 3),
                                     ("tree/a/sub/two.txt", 1), ("tree/a/sub/two.txt", 3)], single
        both = grep(paths=["tree/a", "tree/b"], **base)
        expected = locations(single) + [("tree/b/three.txt", 1)]
        assert locations(both) == expected, both
        overlap = grep(paths=["tree/a", "tree/a/sub", "tree/b/three.txt"], **base)
        assert locations(overlap) == expected, overlap
        explicit = grep(paths=["tree/a/one.txt", "tree/b/three.txt"], **base)
        assert locations(explicit) == expected[:2] + expected[-1:], explicit
        uncapped = grep(paths=["tree/a", "tree/b"], no_ignore=True, hidden=True, **base)
        assert len(locations(uncapped)) == 7, uncapped
        capped = grep(paths=["tree/a", "tree/b"], max_per_file=1, **base)
        assert locations(capped) == [expected[0], expected[2], expected[4]], capped
        page = grep(paths=["tree/a", "tree/b"], max_per_file=1, offset=1, limit=1, **base)
        assert locations(page) == [expected[2]], page
        counts = grep(paths=["tree/a", "tree/b"], pattern="HIT", glob="*.txt",
                      mode="count", max_per_file=1, out="data")
        assert len(counts["items"]) == 3, counts
        for item in counts["items"]:
            assert item["count"] == 1 and item["at_limit"] is True, item
        rendered = c.call("grep", dict(paths=["tree/a", "tree/b"], pattern="HIT", glob="*.txt",
                        mode="count", max_per_file=1), structured=False)
        assert ">=1" in rendered, rendered
        context = grep(path="tree/a/one.txt", pattern="HIT", context=1, out="data")
        assert locations(context) == [("tree/a/one.txt", n) for n in (1, 2, 3, 4)], context
        assert [i["line"] for i in context["items"] if i.get("context")] == [1, 4], context
        context_cap = grep(path="tree/a/one.txt", pattern="HIT", context=1,
                           max_per_file=1, out="data")
        assert locations(context_cap) == [("tree/a/one.txt", n) for n in (1, 2, 3)], context_cap
        assert context_cap["items"][-1].get("context"), context_cap
        short_count = grep(path="tree/a/one.txt", pattern="HIT", mode="count",
                           max_per_file=3, out="data")
        assert short_count["items"][0]["count"] == 2, short_count
        assert not short_count["items"][0].get("at_limit"), short_count
        first_page = grep(paths=["tree/a", "tree/b"], limit=2, **base)
        assert locations(first_page) == expected[:2] and first_page["next"] == 2, first_page
        rest = grep(paths=["tree/a", "tree/b"], offset=first_page["next"], **base)
        assert locations(rest) == expected[2:], rest
        combined = grep(paths=["tree/a/one.txt"], pattern="HIT", then_read=1)
        assert "HIT first" in combined["read"] and combined["result"]["items"], combined
        ref = grep(paths=["tree/a"], pattern="HIT", out="ref")
        assert ref["ref"] and ref["bytes"] > 0, ref
        missing = grep(paths=["tree/a"], pattern="NOT_PRESENT", then_read=1)
        assert missing["read_skipped"] and not missing.get("read"), missing
        source = root / "symbols.txt"
        source.write_text(
            '# def Target():\n'
            '"fn Target()"\n'
            'call(Target)\n'
            'pub async fn Target() {}\n'
            'def TargetExtra(): pass\n'
            'class Café: pass\n'
            'export const $value = 1;\n'
            'func (r *Receiver) Target() {}\n'
            'let x = "Target";\n'
            'a.b [x] a+b\n',
            encoding="utf-8",
        )
        union = grep(path="symbols.txt", pattern=["a.b", "[x]", "a+b"], out="data")
        assert [(i["line"], i["column"]) for i in union["items"]] == [(10, 1)], union
        long_names = ["a" * 5000 + "b", "c" * 5000 + "d"]
        (root / "long-names.txt").write_text("\n".join(long_names), encoding="utf-8")
        long_union = grep(path="long-names.txt", pattern=long_names, out="data")
        assert [i["line"] for i in long_union["items"]] == [1, 2], long_union
        defs = grep(path="symbols.txt", pattern=["Target", "café", "$value"],
                    definitions=True, ignore_case=True, out="data")
        assert [(i["line"], i["column"]) for i in defs["items"]] == [
            (4, 14), (6, 7), (7, 14), (8, 20)
        ], defs
        assert not grep(path="symbols.txt", pattern="Absent", definitions=True, out="data")["items"]
        ctx = grep(path="symbols.txt", pattern="Target", definitions=True,
                   context=[0, 2], max_per_file=1, out="data")
        assert [i["line"] for i in ctx["items"]] == [4, 5, 6], ctx
        assert [i["line"] for i in ctx["items"] if i.get("context")] == [5, 6], ctx
        ctx = grep(path="symbols.txt", pattern="Target", definitions=True,
                   context=[2, 0], offset=1, limit=2, out="data")
        assert [i["line"] for i in ctx["items"]] == [3, 4] and ctx["next"] is not None, ctx
        (root / "mutable.txt").write_text(
            "let mut prior = 1;\n"
            "static mut COUNT: usize = 0;\n"
            "pub static mut SHARED: usize = 0;\n"
            "let mut café = 2;\n"
            "let mut = 3;\n"
            "let ordinary = mut;\n"
            "pub const fn calculate() {}\n"
            "export const value = 4;\n"
            "fn r#type() {}\n"
            "let mut priority = 0;\n",
            encoding="utf-8",
        )
        mutable = grep(path="mutable.txt", pattern=["prior", "COUNT", "SHARED", "café"],
                       definitions=True, out="data")
        assert [(i["line"], i["column"]) for i in mutable["items"]] == [
            (1, 9), (2, 12), (3, 16), (4, 9)
        ], mutable
        mut_name = grep(path="mutable.txt", pattern="mut", definitions=True, out="data")
        assert [(i["line"], i["column"]) for i in mut_name["items"]] == [(5, 5)], mut_name
        names = grep(path="mutable.txt", pattern=["calculate", "value", "type", "prior"],
                     definitions=True, out="data")
        assert [(i["line"], i["column"]) for i in names["items"]] == [
            (1, 9), (7, 14), (8, 14), (9, 6)
        ], names
        keywords = grep(path="mutable.txt", pattern=["fn", "const", "prior"],
                        definitions=True, out="data", ignore_case=True)
        assert [(i["line"], i["column"]) for i in keywords["items"]] == [(1, 9)], keywords
        for bad in [
            dict(pattern=[]), dict(pattern=[""]), dict(pattern=["ok", 1]),
            dict(pattern=["ok"], literal=False), dict(pattern="Target", definitions=True, literal=False),
            dict(pattern="a.b", definitions=True), dict(pattern="Target", context=[1]),
            dict(pattern="Target", context=[-1, 2]),
        ]:
            c.call("grep", dict(path="symbols.txt", **bad), error=True)
        for name, content in {
            "pages/a/01.txt": "no\n",
            "pages/a/02.txt": "findme\n" * 170,
            "pages/b/dir/03.txt": "findme\n",
            "pages/b/.gitignore": "{oops\n",
        }.items():
            p = root / name
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_text(content, encoding="utf-8")
        paged = dict(paths=["pages/a", "pages/b/dir"], pattern="findme", out="data")
        first = c.call("grep", paged)
        assert len(first["items"]) == 80 and first["next"] == 80, first
        followup = c.call("grep", dict(paths=paged["paths"], pattern="findme", limit=1, then_read=1))
        assert followup["result"]["next"] == 1 and "findme" in followup["read"], followup
        failure = c.call("grep", dict(paged, offset=160), error=True)
        assert "incomplete" in failure and "unclosed alternate group" in failure, failure
        for args in [
            dict(paths=[], pattern="HIT"),
            dict(paths=["tree/a"], path="tree/b", pattern="HIT"),
            dict(paths=["tree/a"], pattern="HIT", max_per_file=0),
            dict(paths=["tree/a"], pattern="HIT", max_per_file=-1),
            dict(paths=["tree/a"], pattern="HIT", max_per_file=1.5),
            dict(paths=["tree/a"], pattern="HIT", max_per_file=None),
            dict(paths=["tree/a"], pattern="HIT", limit=0),
            dict(paths=["missing"], pattern="HIT"),
            dict(paths=["tree/a"], pattern="["),
        ]:
            c.call("grep", args, error=True)
    finally:
        c.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("server", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="grep-qa-", dir=Path.cwd()) as tmp:
        exercise(str(args.server.resolve(strict=True)), Path(tmp))
    print("grep QA passed")


if __name__ == "__main__":
    main()
