"""Render a benchmark results JSON as a self-contained SVG.

Usage: python plot.py RESULTS_JSON OUTPUT.svg
"""

import argparse
import json
import math
import re
from pathlib import Path
from xml.etree import ElementTree as ET


SERIES = (("codex", "Codex Files", "#008779"),
          ("filesystem", "MCP Filesystem", "#d46a24"))
TASKS = (("documents", "Read 3 docs"), ("ranges", "Read 4 ranges"),
         ("search", "Find matches"), ("projection", "Query JSONL"),
         ("follow_index", "Follow a manifest"))
INK = "#18283b"
MUTED = "#526579"
VERSION = re.compile(
    r"\d+\.\d+\.\d+(?:-[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?"
    r"(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?"
)
AGENT_TASKS = (("documents", "Read 3 files"), ("manifest", "Follow a manifest"),
               ("logs", "Group log events"))
AGENT_SERIES = (("native", "Native", "#6551b8"), ("files", "Files enabled", "#008779"))


def element(parent, tag, **attrs):
    return ET.SubElement(parent, tag, {k.replace("_", "-"): str(v) for k, v in attrs.items()})


def label(parent, x, y, value, size=14, color=INK, **attrs):
    node = element(parent, "text", x=x, y=y, font_size=size, fill=color, **attrs)
    node.text = str(value)


def checked_version(versions, key):
    version = versions.get(key)
    if not isinstance(version, str) or not VERSION.fullmatch(version):
        raise ValueError(f"Missing or invalid version for {key}")
    return version


def render_mcp(data):
    rounds = data["rounds"]
    if isinstance(rounds, bool) or not isinstance(rounds, int) or rounds < 1:
        raise ValueError("rounds must be a positive integer")
    results = data["results"]
    missing = [key for key, _ in TASKS if key not in results]
    if missing:
        raise ValueError(f"Missing tasks: {', '.join(missing)}")
    for task, _ in TASKS:
        if not isinstance(results[task], dict):
            raise ValueError(f"Invalid results for {task}")
        allowed = {key for key, _, _ in SERIES}
        if task == "search":
            allowed.add("rg")
        unexpected = set(results[task]) - allowed
        if unexpected:
            raise ValueError(f"Unexpected series for {task}: {', '.join(sorted(unexpected))}")
    versions = data.get("versions")
    if not isinstance(versions, dict):
        raise ValueError("versions must be an object")
    for key, _, _ in SERIES:
        checked_version(versions, key)
    rows = TASKS
    platform = data.get("platform")
    if not isinstance(platform, str) or not platform.strip():
        raise ValueError("platform must be a nonempty string")
    run_label = f"{platform}  /  {rounds} warm runs"
    values = {}
    for task, _ in rows:
        for key, _, _ in SERIES:
            if not isinstance(results[task], dict) or not isinstance(results[task].get(key), dict):
                raise ValueError(f"Missing result for {task}/{key}")
            record = results[task][key]
            if "total_ms" not in record or "text_content_utf8_bytes" not in record:
                raise ValueError(f"Missing metrics for {task}/{key}")
            pair = (record["total_ms"], record["text_content_utf8_bytes"])
            if any(isinstance(v, bool) or not isinstance(v, (float, int))
                   or not math.isfinite(v) or v < 0 for v in pair):
                raise ValueError(f"Invalid metrics for {task}/{key}")
            if not float(pair[1]).is_integer():
                raise ValueError(f"Byte count must be an integer for {task}/{key}")
            values[task, key] = (pair[0], int(pair[1]))
    maxima = [max(pair[i] for pair in values.values()) for i in range(2)]
    height = 152 + len(rows) * 72 + 48
    root = ET.Element("svg", {"xmlns": "http://www.w3.org/2000/svg", "width": "940",
                              "height": str(height), "viewBox": f"0 0 940 {height}",
                              "role": "img", "aria-labelledby": "title desc"})
    element(root, "title", id="title").text = "Local file workflows"
    element(root, "desc", id="desc").text = (
        "Median task time and returned text size for Codex Files and MCP Filesystem. "
        "Each metric uses a common linear scale across tasks.")
    element(root, "rect", width=940, height=height, fill="#ffffff")
    group = element(root, "g", font_family="Arial, Helvetica, sans-serif")
    label(group, 32, 42, "Local file workflows", 27, font_weight=700)
    label(group, 908, 39, run_label, 14, MUTED,
          text_anchor="end")
    for x, (key, name, color) in zip((32, 260), SERIES):
        element(group, "rect", x=x, y=65, width=13, height=13, rx=2, fill=color)
        label(group, x+21, 77, f"{name} {versions[key]}", 15, font_weight=600)
    for x, title in ((32, "Task"), (205, "Median time · ms"),
                     (558, "Returned text · bytes")):
        label(group, x, 130, title, 15, MUTED, font_weight=700)
    element(group, "line", x1=32, x2=908, y1=141, y2=141, stroke="#ccd6df")
    for row, (task, title) in enumerate(rows):
        top = 152 + row * 72
        label(group, 32, top+28, title, 16, font_weight=600)
        for j, (key, _, color) in enumerate(SERIES):
            y = top + j * 23
            for metric, (start, length, right) in enumerate(((205, 246, 535), (558, 246, 908))):
                value = values[task, key][metric]
                width = length * value / maxima[metric] if maxima[metric] else 0
                element(group, "rect", x=start, y=y+4, width=f"{width:.4f}",
                        height=13, fill=color)
                formatted = f"{value:,.3f}" if metric == 0 else f"{value:,}"
                label(group, right, y+16, formatted, 14, INK, text_anchor="end",
                      font_variant_numeric="tabular-nums")
        element(group, "line", x1=32, x2=908, y1=top+60, y2=top+60,
                stroke="#e0e6ec")
    label(group, 32, height-20,
          "Lower is better   ·   Same validated results   ·   Includes client processing", 14, MUTED)
    return ET.tostring(root, encoding="unicode")


def render_agent(data):
    versions = data.get("versions")
    if not isinstance(versions, dict):
        raise ValueError("versions must be an object")
    cli = checked_version(versions, "codex")
    files = checked_version(versions, "files")
    model = data.get("model")
    if not isinstance(model, str) or not model.strip():
        raise ValueError("model must be a nonempty string")
    results = data["results"]
    if not isinstance(results, list):
        raise ValueError("agent results must be a list")
    records = {}
    tasks = dict(AGENT_TASKS)
    for record in results:
        if not isinstance(record, dict):
            raise ValueError("Invalid agent result")
        task, pair, mode = record.get("task"), record.get("pair"), record.get("mode")
        if task not in tasks or type(pair) is not int or pair < 1 or mode not in ("native", "files"):
            raise ValueError("Unexpected task, pair or mode")
        key = task, pair, mode
        if key in records:
            raise ValueError(f"Duplicate result: {key}")
        seed = record.get("seed")
        seconds = record.get("start_to_completed_s")
        path = record.get("path")
        calls = record.get("calls")
        if (type(seed) is not int or record.get("correct") is not True
                or record.get("flags") != [] or path not in ("shell", "files", "shell+files")
                or (mode == "native" and path != "shell")
                or isinstance(seconds, bool) or not isinstance(seconds, (int, float))
                or not math.isfinite(seconds) or seconds <= 0):
            raise ValueError(f"Invalid or incomplete result: {key}")
        if (not isinstance(calls, dict)
                or any(type(calls.get(tool)) is not int or calls[tool] < 0
                       for tool in ("shell", "files", "other_mcp"))
                or calls["other_mcp"]):
            raise ValueError(f"Inconsistent tool calls: {key}")
        used = "+".join(tool for tool in ("shell", "files") if calls[tool])
        if path != used:
            raise ValueError(f"Inconsistent tool path: {key}")
        records[key] = seed, seconds, used
    pairs = []
    for task, title in AGENT_TASKS:
        numbers = sorted({pair for key_task, pair, _ in records if key_task == task})
        if not numbers or numbers != list(range(1, len(numbers) + 1)):
            raise ValueError(f"Missing or nonconsecutive pairs for {task}")
        for pair in numbers:
            try:
                native = records[task, pair, "native"]
                enabled = records[task, pair, "files"]
            except KeyError:
                raise ValueError(f"Missing result for {task} #{pair}") from None
            if native[0] != enabled[0]:
                raise ValueError(f"Seed mismatch for {task} #{pair}")
            pairs.append((title, pair, native, enabled))
    maximum = max(record[1] for _, _, native, enabled in pairs for record in (native, enabled))
    height = 152 + len(pairs) * 60 + 48
    root = ET.Element("svg", {"xmlns": "http://www.w3.org/2000/svg", "width": "940",
                              "height": str(height), "viewBox": f"0 0 940 {height}",
                              "role": "img", "aria-labelledby": "title desc"})
    element(root, "title", id="title").text = "Codex task time"
    element(root, "desc", id="desc").text = (
        "Paired CLI completion times and tools used, on a common linear seconds scale.")
    element(root, "rect", width=940, height=height, fill="#ffffff")
    group = element(root, "g", font_family="Arial, Helvetica, sans-serif")
    label(group, 32, 42, "Codex task time", 27, font_weight=700)
    label(group, 32, 65, f"Codex CLI {cli}  ·  {model}", 15, MUTED)
    for x, (key, name, color) in zip((32, 210), AGENT_SERIES):
        element(group, "rect", x=x, y=84, width=13, height=13, rx=2, fill=color)
        label(group, x+21, 96, name if key == "native" else f"{name} {files}", 15, font_weight=600)
    for x, title in ((32, "Task"), (235, "Completion · s"), (765, "Tools used")):
        label(group, x, 130, title, 15, MUTED, font_weight=700)
    element(group, "line", x1=32, x2=908, y1=141, y2=141, stroke="#ccd6df")
    for row, (title, pair, native, enabled) in enumerate(pairs):
        top = 152 + row * 60
        label(group, 32, top+26, f"{title}  #{pair}", 16, font_weight=600)
        for j, (record, (_, _, color)) in enumerate(zip((native, enabled), AGENT_SERIES)):
            y = top + j * 20
            seconds = record[1]
            element(group, "rect", x=235, y=y+3, width=f"{400 * seconds / maximum:.4f}",
                    height=12, fill=color)
            label(group, 710, y+15, f"{seconds:.3f}", 14, INK, text_anchor="end",
                  font_variant_numeric="tabular-nums")
        names = {"shell": "Shell", "files": "Files", "shell+files": "Shell + Files"}
        tools = " / ".join(names[record[2]] for record in (native, enabled))
        label(group, 765, top+26, tools, 14, MUTED)
        element(group, "line", x1=32, x2=908, y1=top+50, y2=top+50, stroke="#e0e6ec")
    label(group, 32, height-20, "CLI start to turn completion · Same prompt and files in each pair", 14, MUTED)
    return ET.tostring(root, encoding="unicode")


def render(data):
    return render_agent(data) if isinstance(data.get("results"), list) else render_mcp(data)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("results", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    data = json.loads(args.results.read_text(encoding="utf-8"))
    args.output.write_text(render(data) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
