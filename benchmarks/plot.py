"""Render a benchmark results JSON as a self-contained SVG.

Usage: python plot.py RESULTS_JSON OUTPUT.svg
"""

import argparse
import json
import math
from pathlib import Path
from xml.etree import ElementTree as ET


SERIES = (("codex", "Codex Files", "#008779"),
          ("fastctx", "FastCtx", "#4c51b8"),
          ("filesystem", "MCP Filesystem", "#d46a24"))
TASKS = (("documents", "Read 3 docs"), ("ranges", "Read 4 ranges"),
         ("search", "Find matches"), ("projection", "Query JSONL"),
         ("follow_index", "Follow a manifest"))
INK = "#18283b"
MUTED = "#526579"


def element(parent, tag, **attrs):
    return ET.SubElement(parent, tag, {k.replace("_", "-"): str(v) for k, v in attrs.items()})


def label(parent, x, y, value, size=14, color=INK, **attrs):
    node = element(parent, "text", x=x, y=y, font_size=size, fill=color, **attrs)
    node.text = str(value)


def render(data):
    rounds = data["rounds"]
    if not isinstance(rounds, int) or rounds < 1:
        raise ValueError("rounds must be a positive integer")
    results = data["results"]
    missing = [key for key, _ in TASKS if key not in results]
    if missing:
        raise ValueError(f"Missing tasks: {', '.join(missing)}")
    rows = TASKS
    platform = data.get("platform")
    if platform is not None and not isinstance(platform, str):
        raise ValueError("platform must be a string")
    run_label = f"{rounds} warm runs"
    if platform:
        run_label = f"{platform}  /  {run_label}"
    values = {}
    for task, _ in rows:
        for key, _, _ in SERIES:
            record = results[task][key]
            pair = (record["total_ms"], record["text_content_utf8_bytes"])
            if any(isinstance(v, bool) or not isinstance(v, (float, int))
                   or not math.isfinite(v) or v < 0 for v in pair):
                raise ValueError(f"Invalid metrics for {task}/{key}")
            if not isinstance(pair[1], int):
                raise ValueError(f"Byte count must be an integer for {task}/{key}")
            values[task, key] = pair
    maxima = [max(pair[i] for pair in values.values()) for i in range(2)]
    height = 152 + len(rows) * 88 + 48
    root = ET.Element("svg", {"xmlns": "http://www.w3.org/2000/svg", "width": "940",
                              "height": str(height), "viewBox": f"0 0 940 {height}",
                              "role": "img", "aria-labelledby": "title desc"})
    element(root, "title", id="title").text = "Local file workflows"
    element(root, "desc", id="desc").text = (
        "Median task time and returned text size for Codex Files, FastCtx, and MCP Filesystem. "
        "Each metric uses a common linear scale across tasks.")
    element(root, "rect", width=940, height=height, fill="#ffffff")
    group = element(root, "g", font_family="Arial, Helvetica, sans-serif")
    label(group, 32, 42, "Local file workflows", 27, font_weight=700)
    label(group, 908, 39, run_label, 14, MUTED,
          text_anchor="end")
    for x, (_, name, color) in zip((32, 205, 338), SERIES):
        element(group, "rect", x=x, y=65, width=13, height=13, rx=2, fill=color)
        label(group, x+21, 77, name, 15, font_weight=600)
    for x, title in ((32, "Task"), (205, "Median time · ms"),
                     (558, "Returned text · bytes")):
        label(group, x, 130, title, 15, MUTED, font_weight=700)
    element(group, "line", x1=32, x2=908, y1=141, y2=141, stroke="#ccd6df")
    for row, (task, title) in enumerate(rows):
        top = 152 + row * 88
        label(group, 32, top+39, title, 16, font_weight=600)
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
        element(group, "line", x1=32, x2=908, y1=top+76, y2=top+76,
                stroke="#e0e6ec")
    label(group, 32, height-20,
          "Lower is better   ·   Same validated results   ·   Includes client processing", 14, MUTED)
    return ET.tostring(root, encoding="unicode")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("results", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    data = json.loads(args.results.read_text(encoding="utf-8"))
    args.output.write_text(render(data) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
