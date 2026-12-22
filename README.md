# Codex Files

**让 Windows 上的 Codex 少写几条临时命令。一次读几份文件的不同段落，搜到代码就带回上下文，查日志只取要用的统计。**

[下载 Windows x64 版](https://github.com/pieable/codex-file-tools/releases/latest/download/codex-files-windows-x64.zip) · [安装](#安装) · [使用手册](docs/guide.zh-CN.md) · [复现实测](benchmarks/README.md) · [English](README.en.md)

排查一次构建失败，Codex 可能要找出每个目录的最新产物，按服务统计日志里的错误，再对照相关源码和最近的 Git 改动。每一步都能写命令解决，麻烦在于反复启动 Shell、拼路径、筛输出。

Codex Files 把这些查询放进一个轻量的本地 [MCP](https://modelcontextprotocol.io/) 进程。它按需读磁盘，无需先建索引。阅读、搜索和统计直接在 Rust 程序中完成，查 Git 才调用本机 Git。日常改代码用 Codex 原生的 `apply_patch`，构建和测试继续用终端。

| Windows x64 版 1.11.0 | 本机实测 |
| --- | ---: |
| 单个可执行文件，无需另装 Rust、Python 或 Node.js | **3.41 MiB** |
| 完成五种查询后的工作集，含共享页面 | **7.12 MiB** |
| 同一时刻的专用提交内存 | **1.11 MiB** |
| 客户端关闭输入后，到进程正常退出 | **6.91 ms** |

内存和退出时间取自 [21 次独立启动](benchmarks/footprint-1.11.0.json)的中位数。两种内存口径不能相加。客户端可以继续复用连接，所以助手答完一条消息时，进程可能仍在运行。

## 原生 Codex 加上 Files，能省多少时间？

我们让同一个 GPT-6 Luna 做了六对任务。每对都用相同的问题和文件，先后顺序交替。原生组不加载个人工具配置，另一组只加只读的 Files 1.10.2。两组都开自动审批，题目不指定工具。

**12 次全部答对。** 从启动 Codex CLI 到答完，原生组中位数 **13.43 秒**，启用 Files 后 **10.22 秒**。两组各用了 8 次文件查询或命令。启用 Files 后，Shell 命令从 8 次降到 3 次。

![六对真实 Codex 任务从启动到答完的秒数。启用 Files 的一组有两次仍选择了 Shell，其中一次比原生慢。](docs/agent.svg)

差异最大的是两道日志题。对 330 条记录按条件分组计数，启用 Files 后分别少等了 **6.03 秒和 5.09 秒**。第一次按清单读文件时，两边都选了 Shell，启用 Files 的一边反而多用了 1.44 秒。

这是单机小样本，包含模型生成、工具选择、审批和执行。启用 Files 的六次里，四次实际使用了它。该组输入 token 中位数更高，缓存命中也更多，无法据此推算费用。[逐次记录与复测方法](benchmarks/README.md#真实-codex-任务)

<details>
<summary>展开看看，330 条日志怎样变成三个数字</summary>

第一道日志题要统计每组里处于活跃状态、优先级为高的记录。用同一份[合成样本](benchmarks/agent.py)，一次 `read` 就能查完。

```json
{"files":["events.jsonl"],"query":{"where":{"active":true,"priority":"high"},"group":"group"}}
```

本地程序读完 330 条记录，找到 48 条。返回的 100 字节文本里已经有了三个计数。模型按照题目要求答 `15,20,13` 即可。

```json
{"groups":[{"count":15,"value":"A"},{"count":20,"value":"B"},{"count":13,"value":"C"}],"matched":48}
```

</details>

**1.11 搜索实测。** 换成六对找代码和找文件的题，1.10.2 答对 6 题，1.11.0 答对 5 题。新版的中位数略低，六题合计却多用 24.62 秒。最慢的那题有四次命令和五次 Files 查询。[逐题时间图](docs/search.svg) · [回看错题与复测方法](benchmarks/README.md#两版搜索实测)

## 在这个仓库试一次

> `grep` 和 `grep_hits` 在哪里声明？各自调用了什么？再看一下当前改动和最近三次提交。

先用 `grep` 一次查两个名字，把声明后面两行也带回来。

```json
{"path":"src","pattern":["grep","grep_hits"],"definitions":true,"context":[0,2]}
```

本仓库里的两处声明都在 [src/search.rs](src/search.rs)。`definitions` 按常见单行写法找候选，查不到时去掉它再搜一遍。多个词共用一页，想确认某个词有没有出现，先看是否还有 `next`。

只记得路径里的几个字母时，试试 `find` 传 `{"path":"src","fuzzy":"fndeng","pattern":"*.rs","limit":3}`。排第一的应该是 [src/find_engine.rs](src/find_engine.rs)。先读正文确认，再动手改。

最后用 `git` 合查分支、短状态、工作区与暂存区的增删行数和最近三次提交。查完整补丁或提交代码，仍用原生 Git。

```json
{"status":true,"diff":"both","log":3}
```

| 你想做的事 | 可以放进一次请求的内容 |
| --- | --- |
| [读项目资料](docs/guide.zh-CN.md#六个工具) | `read` 合读整篇文档、同一文件不连续的几段、其他文件的指定行。也能批查文件大小或 SHA256。 |
| [看构建产物](docs/guide.zh-CN.md#列目录和批量查询) | `find` 按子目录各取最近几份文件，同时列出所有视频，按扩展名统计占用。 |
| [排查日志](docs/guide.zh-CN.md#查配置和统计日志) | `read.query` 对 JSON 或 JSONL 分组计数、筛选字段。可同时查几组条件，只带回少量样本。 |
| [核对写入](docs/guide.zh-CN.md#怎样看编辑结果) | `edit` 校验原文和匹配次数，`write` 新建或按版本覆盖。跨文件逐份保存，失败时能看到哪些已完成。 |

结果太长时，`next` 给出[续读位置](docs/guide.zh-CN.md#怎样控制返回量)，`>=` 表示目前只知道计数下限。也可以把[长日志留在连接里](docs/guide.zh-CN.md#留下长日志只取错误附近的文字)，先看错误附近的几行。

## 同样读四段代码

从三份文件取出指定的 20 行，四款工具都交付了同样的正文。下表统计这次读法的调用次数和返回给客户端的 UTF-8 文本，含文件头、行号等格式。

| 文件服务 | 这次怎样读 | 读取调用 | 回传文本 |
| --- | --- | ---: | ---: |
| Codex Files 1.10.2 | 一次提交四段 | 1 | 1,254 B |
| MCP File Tools 0.0.11 | 登记目录后一次提交四段 | 1 | 1,257 B |
| Agentic Filesystem MCP 1.0.3 | 每段读一次 | 4 | 1,274 B |
| MCP Filesystem 2.5.0 | 一次合读三个文件，客户端切片 | 1 | 12,277 B |

前两款的回传量几乎相同。MCP File Tools 在新连接上另有一次目录登记。另一次整读三篇短文档的两方对照中，MCP Filesystem 回传 805 字节，少于 Codex Files 的 917 字节。客户端还可以继续筛选，表中的字节数不等于模型收到的 token 数。

[四款工具的读取方式](benchmarks/README.md#四款工具怎样取同一组行段) · [五种工作流的逐项耗时与回传量](docs/workflows.svg) · [启动成本](benchmarks/README.md#新进程第一次给出结果)

## 什么时候选别的工具

批读和搜索在社区里已有多种实现。Files 适合在 Windows 上反复穿插**读代码、查产物、统计日志和看 Git 变动**的人。下面按各项目公开的功能说明列出选型建议。

| 你的主要需求 | 值得先试的工具 |
| --- | --- |
| 偶尔查一下文件，随后就要构建或跑测试 | Codex 原生命令工具。已有项目脚本可以直接复用，免装服务。 |
| 只读探索，按符号搜索或先看函数大纲 | [MCP File Tools](https://github.com/Dirard/mcp-file-tools/blob/v0.0.11/TOOLS.md) 提供大纲、按段批读和游标续取。 |
| 配置允许目录，读媒体或管理文件 | [MCP Filesystem](https://github.com/modelcontextprotocol/servers/tree/v2.9.0/src/filesystem) 是 MCP 项目维护的文件系统参考实现。 |
| 把几个目录分别挂载到工具中 | [Agentic Filesystem MCP](https://github.com/KubaZ2/agentic-filesystem-mcp/tree/1.0.3) 可选单个根目录或多个挂载点，两种配置互斥。 |
| 用常见的读写、搜索和替换工具 | [Code Tools MCP](https://github.com/BumpyClock/code-tools-mcp) 提供 `read_many_files`、`glob` 和 `replace`。 |
| 批读时控制并发，搜索时控制超时和分页 | [K Filesystem MCP](https://github.com/3mzKK/k-filesystem-mcp) 提供多范围读取和文本搜索选项。 |
| 在大仓库反复做模糊检索或查找定义 | [FFF](https://github.com/dmtrKovalenko/fff) 用常驻索引和文件监听更新搜索结果。 |
| 让助手跨电脑跑命令、读文档、传文件 | [Fastctx 1.x 预览版](https://github.com/yc-duan/fastctx/blob/v1.0.1-beta.35/README.zh-CN.md) 把这些工作接入 `run`。 |
| 在终端精细控制文本搜索 | [ripgrep](https://github.com/BurntSushi/ripgrep) 提供丰富的搜索和过滤选项。 |

已知文件名特征和正文条件时，可以直接用 `grep` 的 `glob` 缩小范围。[实际例子](benchmarks/README.md#九次调用花在哪里)里，找出一笔结算只需一次查询。要反复搜遍整个仓库，值得试试索引。在我们生成的 2,500 个文件中，复用连接查一个少见的词，FFF 用了 1.80 毫秒，Files 用了 293.57 毫秒。刚写完文件就查，两者表现又有不同。[完整对照](benchmarks/README.md#仓库大小和写入时机)

## 安装

1. 从 [Releases](https://github.com/pieable/codex-file-tools/releases/latest) 下载 `codex-files-windows-x64.zip`，核对同页的 SHA256，解压到固定位置。例如 `D:\Tools\codex-files\`。
2. 运行 `D:\Tools\codex-files\codex-files.exe --version`，应显示 `codex-files 1.11.0`。打开 [Codex 的配置文件](https://learn.chatgpt.com/docs/extend/mcp?surface=cli) `~/.codex/config.toml`，按实际位置填写。已有同名配置就修改原条目。

```toml
[mcp_servers.files]
command = "D:/Tools/codex-files/codex-files.exe"
args = ["--read-only"]
```

3. 重新启动 Codex。让助手「用 Files 列出当前目录，合读 README 和一份配置文件，告诉我怎么运行这个项目」。只读模式下应能看到 `read`、`find`、`grep`、`git`。不需要修改全局指令或安装钩子。

**访问范围**　服务使用启动账户的文件权限。它支持绝对路径和 `../` 跨项目访问。`--root` 设置相对路径起点，无法隔离目录。只读模式仍能读取账户有权访问的其他本地文件。只在可信客户端中使用。需要写入时移除 `--read-only` 后重连，命令工具的沙箱不会自动限制 MCP 内部操作。

[可选的读取钩子](docs/guide.zh-CN.md#让子任务优先用-files)能在简单的 PowerShell 查询启动前提示助手改用 Files。复杂管道和混合命令仍交给原来的命令工具。

## 从源码构建

在 Windows x64 上安装 Rust 稳定版、对应的链接工具和 Git。测试另外需要 Python 3.11 或更新版本。在项目根目录依次运行以下命令。

```cmd
cargo test --locked
cargo build --release --locked
qa\check.cmd -Built
target\release\codex-files.exe --version
```

配置里的 `command` 可直接指向生成的 `target/release/codex-files.exe`。[完整检查说明](docs/guide.zh-CN.md#复验与维护)包含格式、Clippy 和依赖声明的复验方法。

[MIT](LICENSE) · [第三方声明](THIRD_PARTY_NOTICES.txt) · 本项目由社区独立维护。
