# Codex Files

**让编程助手一次拿到几份文件里真正要看的内容。**

[下载 Windows x64 版](https://github.com/pieable/codex-file-tools/releases/latest/download/codex-files-windows-x64.zip) · [安装](#安装) · [使用手册](docs/guide.zh-CN.md) · [复现实测](benchmarks/README.md) · [English](README.en.md)

接手一个仓库时，你可能只想知道「这个选项在哪里实现，哪条测试覆盖它，最近有哪些提交」。通常得先搜索，再把路径和行号抄给读取工具，最后另开终端查 Git。Files 可以在一次搜索中带回命中后的代码，再用一次 Git 查询拿到分支、改动行数和最近的提交标题。

Files 是为 Windows 上的 Codex 开发的本地 [MCP](https://modelcontextprotocol.io/) 服务。它用 Rust 编写，通过标准输入输出通信。读取、搜索和统计都在同一个程序里完成，无需启动 PowerShell、Python 或 Node.js。按需访问磁盘，无需预先建立索引。查 Git 时会调用本机 Git。

## 先看一个例子

打开这个仓库，问助手「`max_per_file` 在源码和测试里怎么用？每个文件给我一处，带上后面的代码。」

一次 `grep` 就可以搜两个目录。每个文件取一处，从命中行起读四行。

```json
{"paths":["src","qa"],"pattern":"max_per_file","literal":true,"max_per_file":1,"then_read":4}
```

下一步想知道哪些文件动过，用一次 `git` 看分支、短状态、工作区与暂存区的增删行数和最近三次提交。

```json
{"status":true,"diff":"both","log":3}
```

| 你想做的事 | 可以放进一次请求的内容 |
| --- | --- |
| [读项目资料](docs/guide.zh-CN.md#六个工具) | `read` 合读整篇文档、同一文件不连续的几段、其他文件的指定行。也能批查文件大小或 SHA256。 |
| [看构建产物](docs/guide.zh-CN.md#列目录和批量查询) | `find` 按子目录各取最近几份文件，同时列出所有视频，按扩展名统计占用。 |
| [排查日志](docs/guide.zh-CN.md#查配置和统计日志) | `read.query` 对 JSON 或 JSONL 分组计数、筛选字段。可同时查几组条件，只带回少量样本。 |
| [核对写入](docs/guide.zh-CN.md#怎样看编辑结果) | `edit` 校验原文和匹配次数，`write` 新建或按版本覆盖。跨文件逐份保存，失败时能看到哪些已完成。 |

长结果按页返回。看到 `next` 可以继续取，看到 `>=` 只知道下限。需要深入检查时，按[续读说明](docs/guide.zh-CN.md#怎样控制返回量)拿下一段。

## 同一组任务，三种 MCP

从三份文件取四段代码，三方都只调了一次。Files 用了 **1.97 ms**，回传 **1,254 B**。FastCtx 用了 4.01 ms，回传 1,977 B。官方 Filesystem 合读后由客户端切片，用了 2.99 ms，回传 12,277 B。

![在同一台 Windows x64 电脑上比较 Codex Files、FastCtx 和 MCP Filesystem 完成五种任务的耗时与回传正文大小。详细数据见下方链接。](docs/workflows.svg)

在另两项里，官方 Filesystem 有优势。合读三份短文档时它回传的文字最少。搜索只有三份已知文件的小目录时，它整读再筛也比 Files 直接搜目录更快。

[每项数据、冷启动和测试脚本](benchmarks/README.md) · [逐轮记录](benchmarks/results-1.10.2.json)

图中是同一台 Windows x64 电脑上 45 轮的中位数，时间从脚本准备参数算到得到并核对答案。三个服务都已启动。字节数统计工具交给客户端的文本，包含文件头和行号。客户端还可以继续筛选，模型实际读到的 token、审批时间和费用需要另测。

## 什么时候用哪个工具

| 常做的事 | 可优先试用 |
| --- | --- |
| 在 Windows 上反复查几份文件、按目录取样、统计日志，再核对 Git | **Codex Files**。适合把这些相邻的操作交给同一个本地服务。 |
| 限定允许访问的目录，移动文件或读媒体 | [MCP Filesystem](https://github.com/modelcontextprotocol/servers/tree/v2.9.0/src/filesystem) 提供允许目录、媒体读取和文件管理接口。 |
| 经常读文本、PDF 和图片，或需要跨文件替换 | [FastCtx](https://github.com/yc-duan/fastctx/blob/v0.2.6/README.zh-CN.md) 可合读文本，支持 PDF、图片和替换预演。 |
| 长时间在大型代码库里做模糊文件名检索 | [FFF](https://github.com/dmtrKovalenko/fff/tree/v0.12.1) 使用索引，按使用频率和新近程度排序，并展示 Git 状态。 |
| 已经在终端里，需要精细控制搜索方式 | [ripgrep](https://github.com/BurntSushi/ripgrep) 的命令行选项更丰富。 |

在 Codex 里，日常改代码可以继续用原生 `apply_patch`。构建、跑测试、查看完整补丁和提交用原生命令工具。Files 没有通用命令执行入口。

## 安装

1. 从 [Releases](https://github.com/pieable/codex-file-tools/releases/latest) 下载 `codex-files-windows-x64.zip`，核对同页的 SHA256，解压到固定位置。例如 `D:\Tools\codex-files\`。
2. 运行 `D:\Tools\codex-files\codex-files.exe --version`，应显示 `codex-files 1.10.2`。打开 [Codex 的配置文件](https://learn.chatgpt.com/docs/extend/mcp?surface=cli) `~/.codex/config.toml`，按实际位置填写。已有同名配置就修改原条目。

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
