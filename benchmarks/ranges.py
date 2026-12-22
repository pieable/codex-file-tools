"""Verify four ranges in three synthetic files through read-only MCP servers.

Kuba uses one read per range. Alternatively, read each of the three whole
files and slice locally. Filesystem uses a batch whole-file read and slices.
Text bytes include MCP formatting. Result line bytes exclude newlines.
"""
import argparse
import hashlib
import json
from pathlib import Path
import re
import shutil
import subprocess
import tempfile

import benchmark as b


class Client(b.Client):
    def request(self, method, params):
        result = super().request(method, params)
        if method == "initialize":
            self.info = result[0].get("serverInfo", {})
        return result


def community(client, kind, root, code, rows):
    spans = b.range_spans(code)
    start_serial = client.serial
    expected = [(p, i, rows[p.name][i-1]) for p, a, z in spans for i in range(a, z+1)]
    actual = []
    payload = 0
    registration = {"request_bytes": 0, "response_bytes": 0, "text_utf8_bytes": 0}
    if kind == "dirard":
        result, sent, received = client.request("tools/call", {"name": "set_cwd", "arguments": {"directory": str(root)}})
        if result.get("isError"):
            raise b.BenchmarkFailure("Directory registration failed")
        registration = {"request_bytes": sent, "response_bytes": received,
                        "text_utf8_bytes": sum(len(x["text"].encode()) for x in result.get("content", []) if x.get("type") == "text")}
        ident = result["structuredContent"]["cwd_id"]
    read_serial = client.serial
    if kind == "dirard":
        output, _, _, payload = client.call("read", {"cwd_id": ident, "files": [
            {"path": p.relative_to(root).as_posix(), "start": a, "end": z} for p, a, z in spans]})
        lines = output.splitlines()
        if not lines or lines[0] != f"@@read\tsource\tcomplete\titems={len(spans)}":
            raise b.BenchmarkFailure("Incomplete batch")
        current = None
        headers = 0
        for line in lines[1:]:
            if line.startswith("@\t"):
                match = re.fullmatch(r'@\t(".*")\titem=(\d+)\t(\d+):(\d+)\tcomplete', line)
                if not match or int(match[2]) != headers or headers >= len(spans):
                    raise b.BenchmarkFailure("Invalid range header")
                p, a, z = spans[headers]
                if (json.loads(match[1]), int(match[3]), int(match[4])) != (p.relative_to(root).as_posix(), a, z):
                    raise b.BenchmarkFailure("Incorrect range header")
                current = p
                headers += 1
            else:
                match = re.fullmatch(r'(\d+)\|(.*)', line)
                if not match or current is None:
                    raise b.BenchmarkFailure("Invalid source line")
                actual.append((current, int(match[1]), match[2]))
        if headers != len(spans):
            raise b.BenchmarkFailure("Missing range header")
    else:
        for p, a, z in spans:
            output, _, _, size = client.call("read", {"path": p.relative_to(root).as_posix(),
                "type": "text", "offset": a-1, "limit": z-a+1})
            payload += size
            lines = output.splitlines()
            if not lines or lines[0] != f"Showing lines {a} to {z} (out of {len(rows[p.name])} lines in total):":
                raise b.BenchmarkFailure("Incorrect range header")
            for line in lines[1:]:
                match = re.fullmatch(r'(\d+):(.*)', line)
                if not match:
                    raise b.BenchmarkFailure("Invalid source line")
                actual.append((p, int(match[1]), match[2]))
    if actual != expected:
        raise b.BenchmarkFailure("Incorrect range contents")
    return {"read_calls": client.serial - read_serial,
            "registration_calls": read_serial - start_serial, "registration": registration,
            "verified_lines": len(actual),
            "text_content_utf8_bytes": payload,
            "result_line_utf8_bytes": sum(len(t.encode()) for _, _, t in actual)}


def fingerprint(path):
    with Path(path).open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def cli_version(executable, root, timeout, flag="--version"):
    result = subprocess.run([executable, flag], cwd=root, input=b"", capture_output=True, timeout=timeout)
    match = b.VERSION.search(result.stdout.decode("utf-8", errors="replace")) if result.returncode == 0 else None
    return {"exit_code": result.returncode, "version": match.group() if match else None}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--codex", required=True)
    parser.add_argument("--filesystem-js", required=True)
    parser.add_argument("--node", default="node")
    parser.add_argument("--dirard", required=True)
    parser.add_argument("--kuba", required=True)
    parser.add_argument("--timeout", type=float, default=20)
    args = parser.parse_args()
    for name in ("codex", "filesystem_js", "dirard", "kuba"):
        setattr(args, name, str(Path(getattr(args, name)).resolve(strict=True)))
    node = shutil.which(args.node)
    if not node:
        raise b.BenchmarkFailure("Node executable not found")
    args.node = str(Path(node).resolve(strict=True))
    manifest, package_version = b.filesystem_package(args.filesystem_js)
    report = {}
    with tempfile.TemporaryDirectory(prefix="range-check-") as tmp:
        root = Path(tmp).resolve()
        docs, code, rows = b.fixtures(root)
        commands = {"codex": [args.codex, "--read-only", "--root", str(root)],
                    "filesystem": [args.node, args.filesystem_js, str(root)],
                    "dirard": [args.dirard], "kuba": [args.kuba, "--root", "."]}
        for kind, command in commands.items():
            artifact = command[1] if kind == "filesystem" else command[0]
            version = ({"package_version": package_version, "manifest_sha256": fingerprint(manifest)}
                       if kind == "filesystem" else {"cli": cli_version(artifact, root, args.timeout,
                                                                       "-version" if kind == "dirard" else "--version")})
            client = Client(command, args.timeout, cwd=root)
            try:
                if kind in ("dirard", "kuba"):
                    metrics = community(client, kind, root, code, rows)
                else:
                    metrics = b.run_task(client, kind, "ranges", docs, code, rows)
                    metrics = {"read_calls": metrics["calls"], "registration_calls": 0,
                               "verified_lines": sum(z-a+1 for _, a, z in b.range_spans(code)),
                               "text_content_utf8_bytes": metrics["text_content_utf8_bytes"],
                               "result_line_utf8_bytes": metrics["result_line_utf8_bytes"]}
                server_version = client.info.get("version", "")
                server_name = client.info.get("name", "")
                report[kind] = {"artifact_sha256": fingerprint(artifact), "version_sources": {
                    **version, "mcp_server_name": server_name if re.fullmatch(r"[A-Za-z0-9_@./-]+", server_name) else None,
                    "mcp_server_version": server_version if b.VERSION.fullmatch(server_version) else None}, **metrics}
            finally:
                client.close()
    print(json.dumps(report, indent=2))


if __name__ == "__main__":
    try:
        main()
    except Exception as exc:
        message = str(exc) if isinstance(exc, b.BenchmarkFailure) else type(exc).__name__
        raise SystemExit("Range check failed: " + message) from None
