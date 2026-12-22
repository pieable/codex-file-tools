# Codex Files

**Fewer one-off shell commands for Codex on Windows. Read scattered lines, get the code around a match, or count errors by service in a single request.**

[Windows x64 download](https://github.com/pieable/codex-file-tools/releases/latest/download/codex-files-windows-x64.zip) · [Install](#install) · [简体中文](README.md) · [Benchmarks](benchmarks/README.md) · [MIT](LICENSE)

Tracking down a failed build can mean finding the newest artifact in each folder, grouping log entries, reading the relevant code and checking recent Git changes. Codex Files brings these queries together in one local [MCP](https://modelcontextprotocol.io/) server. The Rust executable reads files on demand, without a background index or a separate runtime. Git summaries use your local Git. Keep using Codex's native `apply_patch` for edits and the terminal for builds and tests.

| Windows x64 release 1.11.0 | Measured on one machine |
| --- | ---: |
| Executable | **3.41 MiB** |
| Working set after five workloads, including shared pages | **7.12 MiB** |
| Private committed memory at the same point | **1.11 MiB** |
| From the client closing stdin to a clean exit | **6.91 ms** |

Memory and exit times are medians across [21 fresh processes](benchmarks/footprint-1.11.0.json). The two memory measures overlap. These snapshots do not measure peaks. A client can keep the connection open between turns.

## What changed for Codex?

We ran six pairs of tasks with Codex CLI 0.179.0 and GPT-6 Luna. Both sides used automatic approval and ignored the user's configuration. One side added Files 1.10.2 in read-only mode. The prompt and synthetic files were identical within each pair. The agent chose its own tools.

**All 12 answers were correct.** Median time from CLI launch to turn completion was **13.43 s** with native tools and **10.22 s** with Files available. Both groups made eight calls in total. Shell calls fell from eight to three. The two log queries finished 6.03 s and 5.09 s sooner.

![Elapsed seconds in each of six paired Codex tasks, with the tools actually used](docs/agent.svg)

In two of the six runs with Files available, the agent still chose the shell. One took 1.44 s longer than its native counterpart. This small sample includes model, network and approval time. Median input tokens and cached input tokens were higher with Files available. It cannot establish cost savings. [Per-run data](benchmarks/agent-1.10.2.json) · [Trial script](benchmarks/agent.py)

**What about 1.11?** We compared 1.10.2 and 1.11.0 on six new pairs of search tasks. The older version scored 6/6 and the newer one 5/6. Total time rose from 103.34 s to 127.96 s even as the median fell. The [timeline](docs/search.svg) includes every run, including shell-only turns. [Results and limits](benchmarks/README.md#两版搜索实测)

## Try it in this repository

Ask where the two search entry points are declared and what each calls. A single `grep` looks for both names and brings back just the next two lines for each match.

```json
{"path":"src","pattern":["grep","grep_hits"],"definitions":true,"context":[0,2]}
```

In this repository, both are in `src/search.rs`. Declaration matching uses common single-line forms. Confirm candidates in context and check a miss with a broader text search. An array matches any literal term and shares a page across terms. Check `next` before concluding a term was absent.

For a partial filename, try `find` with `{"path":"src","fuzzy":"fndeng","pattern":"*.rs","limit":3}`. Inspect the leading candidate, `src/find_engine.rs`, before editing.

To see the branch, short status, staged and unstaged line counts and three recent commit subjects, use `git` once.

```json
{"status":true,"diff":"both","log":3}
```

| Tool | What it can return in one call |
| --- | --- |
| `read` | Whole documents and disjoint 1-based inclusive ranges. Also supports metadata, SHA256 and queries over JSON or JSONL. |
| `find` | Rank partial paths, batch directory listings or get each folder’s newest files. |
| `grep` | Search multiple roots, combine literal terms or locate likely declarations. Request the context you need on either side. |
| `git` | Status, diff statistics and recent commit subjects. Inspect full patches and submodule contents with native Git. |
| `edit` | Exact replacements with match counts and optional revision checks. Multi-file saves commit one path at a time. Check the receipt before retrying. |
| `write` | Create a new file, or replace an existing one with its current `rev`. |

For the first log task above, this single `read` request counts active, high-priority records by group.

```json
{"files":["events.jsonl"],"query":{"where":{"active":true,"priority":"high"},"group":"group"}}
```

On the first [synthetic log](benchmarks/agent.py), Files scanned 330 records locally. The 100-byte response contained the three counts `15,20,13` and the total of 48 matches.

Look for `next` when a response spans pages. A count marked `>=` is a lower bound. See the [full reference in Chinese](docs/guide.zh-CN.md) for paging, partial saves and an optional Codex hook for simple PowerShell reads.

## Reading the same four ranges

We checked all 20 requested lines across three files. Text sizes include formatting returned to the client, before any further filtering.

| Server | Strategy in this test | Read calls | UTF-8 bytes |
| --- | --- | ---: | ---: |
| Codex Files 1.10.2 | Batch four ranges | 1 | 1,254 |
| MCP File Tools 0.0.11 | Register the directory once, then batch four ranges | 1 | 1,257 |
| Agentic Filesystem MCP 1.0.3 | Read each range separately | 4 | 1,274 |
| MCP Filesystem 2.5.0 | Batch three whole files and slice locally | 1 | 12,277 |

The first two returned almost identical amounts of text. MCP File Tools took one extra setup call. In a separate two-server test, MCP Filesystem returned 805 bytes for three whole documents versus 917 for Codex Files. On three known source files, fetching them with MCP Filesystem and filtering locally was faster than searching the directory with Codex Files. Client bytes alone cannot predict model tokens.

[Four-server check](benchmarks/ranges-1.10.2.json) · [Five workflows, 46 warm runs](docs/workflows.svg) · [Startup and reproduction commands](benchmarks/README.md)

## Choosing a tool

Files fits repeated queries across code, artifacts, logs and Git on Windows. For an occasional lookup or an existing build script, the native shell may be all you need. Other projects cover different needs.

| If you need | Consider |
| --- | --- |
| Read-only code outlines and symbol search | [MCP File Tools](https://github.com/Dirard/mcp-file-tools/blob/v0.0.11/TOOLS.md) |
| Allowed directories, media reads and file management | [MCP Filesystem](https://github.com/modelcontextprotocol/servers/tree/v2.9.0/src/filesystem), the MCP project's reference implementation |
| Either a single root or multiple mounts | [Agentic Filesystem MCP](https://github.com/KubaZ2/agentic-filesystem-mcp/tree/1.0.3) |
| Familiar batch reads, globbing and text replacement | [Code Tools MCP](https://github.com/BumpyClock/code-tools-mcp) |
| Concurrency controls for reads and timeouts for searches | [K Filesystem MCP](https://github.com/3mzKK/k-filesystem-mcp) |
| Indexed fuzzy search across a large repository | [FFF](https://github.com/dmtrKovalenko/fff) |
| Commands and file transfers across machines | [Fastctx 1.x preview](https://github.com/yc-duan/fastctx/blob/v1.0.1-beta.35/README.md) |
| Detailed control over command-line search | [ripgrep](https://github.com/BurntSushi/ripgrep) |

When you know both the filename pattern and the text to look for, pass a `glob` to `grep`. The [settlement example](benchmarks/README.md#九次调用花在哪里) takes one query. For repeated full-tree searches, try an index. In a synthetic repository of 2,500 files, a warm search for a rare term took a median 1.80 ms with FFF and 293.57 ms with Files. A separate test checked when newly written files appeared in results. [Search comparisons](benchmarks/README.md#仓库大小和写入时机)

## Install

Download the [Windows x64 zip](https://github.com/pieable/codex-file-tools/releases/latest) and verify the SHA256 listed on the release. Extract the files to a permanent folder. Run `codex-files.exe --version` to confirm version 1.11.0. In [Codex's configuration](https://learn.chatgpt.com/docs/extend/mcp?surface=cli), add or update this entry in `~/.codex/config.toml` with the actual path.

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
