# Codex Files

**Give a coding agent the parts of the files it needs in one request.**

[Windows x64 download](https://github.com/pieable/codex-file-tools/releases/latest/download/codex-files-windows-x64.zip) · [简体中文](README.md) · [Benchmark data](benchmarks/results-1.10.2.json) · [MIT](LICENSE)

Codex Files is a local [MCP](https://modelcontextprotocol.io/) server for Windows, written in Rust. A single stdio process handles file reads, directory listings, text search and structured queries. It needs no runtime installation, shell or background index for those operations. Git summaries use your local Git executable.

## Try it in this repository

Ask your agent which files implement and test `max_per_file`. A single `grep` call searches both directories and reads four lines starting at the first hit in each file.

```json
{"paths":["src","qa"],"pattern":"max_per_file","literal":true,"max_per_file":1,"then_read":4}
```

To see the branch, short status, staged and unstaged line counts and three recent commit subjects, use `git` once.

```json
{"status":true,"diff":"both","log":3}
```

| Tool | What it can return in one call |
| --- | --- |
| `read` | Whole documents and disjoint 1-based inclusive ranges. Also supports metadata, SHA256 and queries over JSON or JSONL. |
| `find` | Multiple directory listings, counts by extension or the newest files in each folder. |
| `grep` | Regex or literal matches across files and folders, with per-file limits and optional follow-up reads. |
| `git` | Status, diff statistics and recent commit subjects. Inspect full patches and submodule contents with native Git. |
| `edit` | Exact replacements with match counts and optional revision checks. Multi-file saves commit one path at a time. Check the receipt before retrying. |
| `write` | Create a new file, or replace an existing one with its current `rev`. |

For example, filter a JSONL file, count all errors by service and return just the first three matching sequence numbers with `read`.

```json
{"files":["events.jsonl"],"query":{"where":{"/event/kind":"error"},"group":"service","select":["seq"],"limit":3}}
```

Look for `next` when a response spans pages. A count marked `>=` is a lower bound. See the [full reference in Chinese](docs/guide.zh-CN.md) for paging, partial saves and an optional Codex hook for simple PowerShell reads.

## Measurements

![Median latency and returned text for five Windows workloads](docs/workflows.svg)

All three servers handled four ranges across three files in one call. Codex Files returned 1,254 bytes in 1.966 ms, FastCtx returned 1,977 in 4.005 ms, and MCP Filesystem returned 12,277 in 2.987 ms using full reads and client-side slicing. MCP Filesystem sent the least text for three short documents. Reading the three known files and filtering on the client also beat directory search on this tiny fixture.

The chart shows medians over 45 warm runs on one Windows x64 system. Timings include client-side parsing and validation. Text sizes count UTF-8 bytes returned to the client, including tool formatting. Model inference, approval and billing are outside the measurement. For the last row, the client must fetch a manifest and use its contents to make the next request. [Method, startup samples and reproduction commands](benchmarks/README.md) · [Python harness](benchmarks/benchmark.py)

## Choosing a tool

Use Files for repeated local queries across code, logs and Git. [MCP Filesystem](https://github.com/modelcontextprotocol/servers/tree/v2.9.0/src/filesystem) provides allowed directories, media reads and file management. [FastCtx](https://github.com/yc-duan/fastctx/tree/v0.2.6) also reads PDFs and images. For indexed fuzzy search, try [FFF](https://github.com/dmtrKovalenko/fff/tree/v0.12.1). For fine-grained command-line search, see [ripgrep](https://github.com/BurntSushi/ripgrep).

You can keep using Codex's native `apply_patch` for everyday changes. Build, test and commit through the host's command tools. Files has no general-purpose shell tool.

## Install

Download the [Windows x64 zip](https://github.com/pieable/codex-file-tools/releases/latest) and verify the SHA256 listed on the release. Extract the files to a permanent folder. Run `codex-files.exe --version` to confirm version 1.10.2. In [Codex's configuration](https://learn.chatgpt.com/docs/extend/mcp?surface=cli), add or update this entry in `~/.codex/config.toml` with the actual path.

```toml
[mcp_servers.files]
command = "D:/Tools/codex-files/codex-files.exe"
args = ["--read-only"]
```

Restart Codex and ask it to list the project directory and read two files together. Read-only mode exposes the first four tools in the table. Remove the `args` line to enable `edit` and `write`.

**Access scope.** Use a trusted client. The server runs with the file permissions of its OS account. It accepts absolute paths and parent directories. `--root` sets the base for relative paths and does not confine access. Read-only mode disables writes while still allowing cross-project reads. The host's shell sandbox does not automatically cover MCP operations.

## Build and verify

Use stable Rust with a compatible Windows linker, Git and Python 3.11+ for the integration checks. Run from the repository root in CMD.

```cmd
cargo test --locked
cargo build --release --locked
qa\check.cmd -Built
target\release\codex-files.exe --version
```

Point the MCP configuration at the resulting executable. The distributed binary targets `x86_64-pc-windows-gnu`. [Third-party notices](THIRD_PARTY_NOTICES.txt) · Independently maintained community project.
