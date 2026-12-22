# 从 Codex 答完一道题，到本地查询一次文件

[项目首页](../README.md) · [English](../README.en.md) · [复测命令](#自己跑一次)

下面四个问题分别测量。一次查询快了几毫秒，不能直接推算整轮对话能省几秒。所有实验都用程序生成的样本，未把用户项目或会话当作公开数据。

| 想知道什么 | 实验 | 逐次数据 |
| --- | --- | --- |
| 加上 Files 后，Codex 能早多少答完？ | 3 类题，各 2 对，共 12 次真实模型运行 | [agent](agent-1.10.2.json) |
| 一个服务进程占多少内存，何时退出？ | 独立启动 21 次，每次完成 5 种查询 | [footprint](footprint-1.10.2.json) |
| 相同的 20 行，需要读几次、回传多少？ | 4 个文件服务，逐行核对 | [ranges](ranges-1.10.2.json) |
| 只看本地处理，首次和后续查询要等多久？ | 两个 MCP 服务，各 10 次新进程、46 轮复用连接，另测 ripgrep | [results](results-1.10.2.json) |

实测环境为 Windows x64 10.0.26300.10251、CPython 3.12.14、Node.js 24.22.3。Files 使用 [1.10.2 发行版](https://github.com/pieable/codex-file-tools/releases/tag/v1.10.2)，均以只读模式启动。时间使用 Python 的 `perf_counter` 记录。

## 真实 Codex 任务

![六对 Codex 任务从启动到答完的时间与各自实际使用的工具](../docs/agent.svg)

**12 次答案全部正确。** 启用 Files 的一组在 6 对中有 5 对先答完。图中每行的工具按原生组、启用组的顺序列出。两组都有 8 次命令或 MCP 调用。启用组的 6 次任务里，4 次选用了 Files，另 2 次仍全程用 Shell。

[实验程序](agent.py)每次用新的临时目录和临时会话。每对题的提示、文件内容和预期答案相同。第一对先跑原生组，第二对先跑启用组。同类题用不同的随机数种子，基础种子为 `20261219`。

- **合读三份文档**　按文件顺序输出第三行的随机标识。
- **按清单读行**　先读清单，再从两份各 35 行的文件中分别取出指定的 5 行，按顺序交付 10 个标识。
- **统计日志**　从 330 条打乱的 JSONL 记录里筛出活跃且优先级高的项，按 A、B、C 三组输出数量。

两组均使用 Codex CLI 0.179.0、GPT-6 Luna、低推理强度、自动审批，禁用子 Agent，忽略个人配置，并设置 `project_doc_max_bytes=0`。原生组不另加文件服务，另一组只增加只读 Files。问题不指定工具，核对时只去掉答案首尾空白。正式实验前，单独试跑的只读沙箱配置遇到非交互审批问题。正式两组统一用 `--approve-for-me`，试跑不计入数据。

| 每组 6 次的中位数 | 原生 Codex | 加上 Files |
| --- | ---: | ---: |
| 启动 CLI 至收到本轮完成事件 | **13.431 秒** | **10.224 秒** |
| 本轮开始至首次出现工具事件 | 4.254 秒 | 3.339 秒 |
| 本轮开始至本轮完成 | 11.790 秒 | 8.356 秒 |
| 启动 CLI 至进程退出 | 17.017 秒 | 13.607 秒 |
| 输入 token，含缓存命中 | 31,791 | 49,196.5 |
| 其中命中缓存的 token | 20,272 | 36,902.5 |
| 输出 token | 145 | 127.5 |

“答完”指从发起进程到收到 `turn.completed`。这段时间包括启动、网络、模型生成、选择工具、审批与执行。首次工具事件可能只是发现工具。过程中生成调用参数的时间无法单独拆出。各行计时相互重叠，不能相加。偶数个样本取中间两项的平均数，所以 token 中位数可能带小数。

原始记录里的 `calls` 只数实际命令和 MCP 调用，不重复计入包装它们的外层事件。`tool_wait_s` 是这些内层事件起止区间的并集，排除了区间外的工具发现等开销，不能当作整轮等待时间。输出字节数来自 CLI 可见的工具结果。

这组小样本测的是**把 Files 加入可选工具后发生了什么**。同一模型也会选不同路径，网络、审批和缓存会波动。两道日志题分别少等 6.030 秒和 5.086 秒，第一对清单题却多等了 1.435 秒。输入 token 的中位数上升，不能承诺节省费用。

## 一个进程占多少资源

[测量程序](footprint.py)每轮新开一个 Files 进程，完成初始化，再用同一连接执行下方五种查询，共六次调用。仅测该进程。Windows 的工作集包含共享页面，专用提交内存记录该进程私有的已提交内存，两项不能相加。

| 21 次启动的中位数 | 刚初始化 | 完成五种查询 |
| --- | ---: | ---: |
| 工作集 `WorkingSetSize` | 6.12 MiB | 7.11 MiB |
| 专用提交内存 `PrivateUsage` | 0.98 MiB | 1.11 MiB |

可执行文件为 3,546,112 字节，约 **3.38 MiB**。关闭标准输入后，21 次进程均自行正常退出，耗时中位数 **7.07 ms**。客户端在多轮间保留连接时，服务可以继续运行。两次采样只反映当时占用，无法据此预测峰值、大仓库或几百个并发任务的用量。原始数据另列了累计 CPU 时间，读数受系统计时精度影响。

## 四款工具怎样取同一组行段

[核对程序](ranges.py)取三份各 80 行的文件。第一份取第 7–11、39–43 行，第二份取第 70–75 行，第三份取第 15–18 行。四组结果都核对到了 20 行，按顺序去掉换行后的正文共 994 字节。

| 服务和版本 | 本次读法 | 读取调用 | 读取回传 B |
| --- | --- | ---: | ---: |
| [Codex Files 1.10.2](../docs/guide.zh-CN.md) | 一次 `read` 指定四段，带行号 | 1 | 1,254 |
| [MCP File Tools 0.0.11](https://github.com/Dirard/mcp-file-tools/releases/tag/v0.0.11) | 新连接先调用 `set_cwd`，之后一次 `read` 指定四段 | 1 | 1,257 |
| [Agentic Filesystem MCP 1.0.3](https://github.com/KubaZ2/agentic-filesystem-mcp/releases/tag/1.0.3) | 每段传一次 `offset` 和 `limit` | 4 | 1,274 |
| [MCP Filesystem 2.5.0](https://github.com/modelcontextprotocol/servers/blob/v2.9.0/src/filesystem/README.md#tools) | `read_multiple_files` 读整篇，客户端切片 | 1 | 12,277 |

这里比的是选定读法的调用数和 MCP 文本块大小。未对四家做耗时排名。MCP File Tools 另有一次目录登记，返回 9 字节文本。Agentic 可以合并同一文件的两个范围，多读中间的行以减少一次调用。Filesystem 也可逐文件取开头或末尾。两种替代读法均未另测。

版本以发行包和可执行文件为准。Agentic 的命令行报 1.0.3，握手报 `rmcp 3.12.0`。[原始记录](ranges-1.10.2.json)分别保留了来源及校验值。Node 版本的 Filesystem 记录入口文件和包清单的校验值。

[Fastctx 1.x 预览版](https://github.com/yc-duan/fastctx/blob/v1.0.1-beta.35/README.zh-CN.md)的常规入口以 `run` 为主，另有[旧文件会话兼容路径](https://github.com/yc-duan/fastctx/blob/v1.0.1-beta.35/crates/fastctx-serve/src/file_session.rs)。首页按当前公开功能介绍它，未用旧版成绩代表新版。

## 复用连接的五种查询

![五种工作流在同一台 Windows 电脑上的耗时与回传文本量](../docs/workflows.svg)

[本地基准](benchmark.py)让两个服务各自保持同一条连接。每种任务先各预热一次，再做 46 轮，双方各有 23 轮先测。计时从开始组装任务参数到客户端收齐、解析、核对结果。P95 取排序后的第 44 项。中位数按公开的逐轮数据计算，毫秒保留三位小数。

| 任务 | 工具 | 调用 | 中位数 ms | P95 ms | 回传 B | 目标内容 B |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| 三份短文档 | Codex Files | 1 | 2.308 | 3.078 | 917 | 750 |
| 三份短文档 | MCP Filesystem | 1 | 2.721 | 4.068 | 805 | 750 |
| 三文件四个行段 | Codex Files | 1 | 2.640 | 3.887 | 1,254 | 994 |
| 三文件四个行段 | MCP Filesystem | 1 | 4.059 | 4.998 | 12,277 | 994 |
| 查找九处命中 | Codex Files | 1 | 5.197 | 6.280 | 590 | 432 |
| 查找九处命中 | MCP Filesystem | 1 | 3.943 | 5.336 | 12,277 | 432 |
| 按条件统计 JSONL | Codex Files | 1 | 1.373 | 1.793 | 826 | 816 |
| 按条件统计 JSONL | MCP Filesystem | 1 | 2.750 | 3.450 | 3,193 | 816 |
| 读清单后取两段正文 | Codex Files | 2 | 3.905 | 4.540 | 665 | 400 |
| 读清单后取两段正文 | MCP Filesystem | 2 | 5.962 | 8.249 | 8,283 | 400 |

“回传”是 MCP 文本块的 UTF-8 字节数，含路径、行号等排版。“目标内容”只算所需正文，去掉换行，统计结果使用统一 JSON 格式。客户端可以继续过滤。表中没有模型调用、工具发现、审批或重试，字节数也不能换算为模型计费量。[逐轮数据](results-1.10.2.json)里，`metric_notes.sample_fields` 对应每行样本的字段，含传输层请求与响应大小。`stage_samples_ms` 记录各次调用的等待时间。

1. **合读**。三份 Markdown 各五行。Files 请求行号，Filesystem 返回路径与正文，后者回传更少。
2. **读指定行段**。与上面的四款工具使用同一组范围和读法。
3. **搜索**。事先知道目录里只有这三份文件，每份有三处命中。Files 搜目录。Filesystem 的 `search_files` 按路径匹配，本次合读三份文件后由客户端筛正文。在这个小目录里，整读再筛更快，传回的文字也更多。
4. **统计**。36 条 JSONL 记录，限定 `active=true`，分别筛选优先级 `high` 和 `normal`，按团队计数，只取编号和团队。Files 一次 `read.query` 完成，Filesystem 整读后在客户端处理。
5. **按清单连查**。第一轮读取并核对 `index.jsonl`，第二轮按实际返回的路径和范围合读两份文件的第 12–15、44–47 行。路径、顺序或范围错误则校验失败。

另用 [ripgrep 16.0.0](https://github.com/BurntSushi/ripgrep/releases/tag/16.0.0) 查同一目录的九处命中。每次新开进程，含启动的中位数为 **27.136 ms**，P95 为 31.650 ms，标准输出 582 字节。三份小文件里，启动成本很显眼。复用服务和新开命令的起点不同，这项不能用来判断大型代码库的搜索性能。

## 新进程第一次给出结果

每轮启动新进程，完成 MCP 初始化，合读并校验三份文档。双方交替先后各测 10 次。Codex Files 中位数 **49.923 ms**，MCP Filesystem **398.453 ms**。系统文件缓存未清空。这里不包含安装、`tools/list` 或退出。另列的 `startup_ms` 只是一次初始化耗时，不含第一份结果。

## 自己跑一次

在 Windows x64 上用 CMD 进入源码仓库根目录，准备 64 位 CPython 3.11 或更新版本。替换示例中的程序路径。各组脚本独立，按需选择。重定向会覆盖同名结果。脚本将合成文件放在临时目录中，结束时移除。公开数据留在 `benchmarks`，自己的结果放在 `target`。

```cmd
set "FILES=D:\Tools\codex-files\codex-files.exe"
if not exist target mkdir target
"%FILES%" --version
```

### 只测本地进程占用

```cmd
python -S -B -X utf8 benchmarks\footprint.py "%FILES%" --rounds 21 > target\footprint.json
```

### 测文件查询和启动时间

准备 Node.js 24+、npm 和可选的 ripgrep。这里的 [MCP Filesystem](https://github.com/modelcontextprotocol/servers/blob/v2.9.0/src/filesystem/package.json) 是 MCP 项目的开源参考服务器，通过 Node 直接启动。两个服务都使用同一工作目录和相对路径。本次合成目录的路径长 61 个 UTF-8 字节。没有 ripgrep 时去掉 `--rg` 和它的路径。

```cmd
npm install --prefix target\comparison --ignore-scripts --no-audit --no-fund --no-save @modelcontextprotocol/server-filesystem@2.5.0
set "FSJS=target\comparison\node_modules\@modelcontextprotocol\server-filesystem\dist\index.js"
python -I -S -B -X utf8 benchmarks\benchmark.py --codex "%FILES%" --filesystem-js "%FSJS%" ^
  --rg "D:\Tools\ripgrep-16.0.0\rg.exe" --rounds 46 --cold-rounds 10 --temp-parent . > target\local-results.json
python -I -S -B -X utf8 benchmarks\plot.py target\local-results.json target\workflows.svg
```

### 核对四款工具的行段读取

沿用上面的 `FSJS`。从四款工具表格里的发行链接下载并核对对应的 Windows x64 文件，再指定实际位置。脚本直接启动这些程序，不会把它们注册到 Codex。

```cmd
python -S -B -X utf8 benchmarks\ranges.py --codex "%FILES%" --filesystem-js "%FSJS%" ^
  --dirard "D:\Tools\mcp-file-tools_windows_amd64.exe" ^
  --kuba "D:\Tools\agentic-filesystem-mcp.exe" > target\ranges.json
```

### 可选的真实模型对照

**这一步消耗模型额度。** 需要已登录的 Codex CLI 和可用模型。示例使用自动审批，模型可以自行选择和执行命令。临时目录和题目中的访问要求不提供系统隔离。只想查看已发布的结果时，可直接执行第二条命令，把输入文件改为 `benchmarks\agent-1.10.2.json`。

```cmd
python -I -S -B -X utf8 benchmarks\agent.py --files "%FILES%" ^
  --model gpt-6-luna --pairs 2 --temp-parent . --run > target\agent.json
python -I -S -B -X utf8 benchmarks\plot.py target\agent.json target\agent.svg
```

如有失败，先看每次的 `flags` 和 `correct`。图表要求每对结果完整且正确，保留失败记录以便排查。检查本地耗时实验可给 `benchmark.py` 加 `--debug`，回溯可能带本机路径。
