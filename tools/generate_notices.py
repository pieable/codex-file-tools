"""Generate third-party notices from locked Cargo metadata and cached crates."""
import argparse
import json
from pathlib import Path
import subprocess


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--manifest", required=True, type=Path)
    parser.add_argument("--target", default="x86_64-pc-windows-gnu")
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    if args.output is None:
        args.output = args.manifest.with_name("THIRD_PARTY_NOTICES.txt")
    data = json.loads(subprocess.check_output([
        "cargo", "metadata", "--manifest-path", str(args.manifest),
        "--locked", "--offline", "--format-version", "1", "--filter-platform", args.target,
    ]))
    nodes = {n["id"]: n for n in data["resolve"]["nodes"]}
    packages = {p["id"]: p for p in data["packages"]}
    pending = [data["resolve"]["root"]]
    seen = set()
    while pending:
        ident = pending.pop()
        if ident in seen:
            continue
        seen.add(ident)
        pending.extend(d["pkg"] for d in nodes[ident]["deps"]
                       if any(k["kind"] != "dev" for k in d["dep_kinds"]))
    bodies = {}
    entries = []
    for p in sorted((packages[i] for i in seen if packages[i]["source"]),
                    key=lambda p: (p["name"], p["version"])):
        license_expr = p["license"] or ""
        root = Path(p["manifest_path"]).parent
        files = {f.name.lower(): f for f in root.iterdir() if f.is_file()}
        if "MIT" not in license_expr:
            raise ValueError(f"Review license manually: {p['name']} {license_expr}")
        mit = files.get("license-mit") or files.get("license")
        if not mit:
            raise ValueError(f"Missing MIT text: {p['name']}")
        selected = [mit]
        for name in ("copyright", "notice", "notice.txt", "license-whatwg", "license-unicode"):
            if name in files:
                selected.append(files[name])
        if "BSD" in license_expr and "license-whatwg" not in files:
            raise ValueError(f"Review additional BSD terms: {p['name']}")
        if "Unicode" in license_expr and "license-unicode" not in files:
            raise ValueError(f"Missing Unicode terms: {p['name']}")
        refs = []
        for f in selected:
            raw = f.read_bytes()
            body = raw.decode("utf-8")
            if body not in bodies:
                bodies[body] = len(bodies) + 1
            refs.append(f"{f.name}: [{bodies[body]}]")
        entries.append(f"{p['name']} {p['version']}\n"
                       f"  Declared: {license_expr}\n"
                       f"  Source: https://crates.io/crates/{p['name']}/{p['version']}\n"
                       f"  Texts: {', '.join(refs)}")
    header = (f"THIRD-PARTY NOTICES\nTarget: {args.target}\n"
              "Scope: locked Cargo normal and build dependencies, excluding dev-only dependencies.\n"
              "For licenses offering MIT or Apache-2.0 / Unlicense, MIT is selected.\n"
              "Additional applicable notices and license texts follow.\n\n")
    output = header + "\n\n".join(entries) + "\n\nLICENSE AND COPYRIGHT TEXTS\n"
    for body, number in bodies.items():
        output += f"\n===== [{number}] =====\n{body}"
        if not body.endswith("\n"):
            output += "\n"
    args.output.write_bytes(output.encode("utf-8"))


if __name__ == "__main__":
    main()
