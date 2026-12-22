# 从 Codex 答完一道题，到本地查询一次文件

[项目首页](../README.md) · [English](../README.en.md) · [复测命令](#自己跑一次)

先看[两版搜索实测](#两版搜索实测)和[仓库大小与写入时机](#仓库大小和写入时机)，再看加入 Files 前后同一批任务的差异。一次查询快了几毫秒，不能直接推算整轮对话能省几秒。所有公开实验都用程序生成的文件。

| 想知道什么 | 实验 | 逐次数据 |
| --- | --- | --- |
| 两版 Files，哪一版更早答对？ | 6 对搜索任务，包含没用 Files 的运行 | [搜索记录](agent-search-1.11.0.json) |
| 索引和按需读取分别在哪些场景合适？ | 两种规模、已有文件和写入后查询 | [本地实验](search/) |
| 加上 Files 后，Codex 能早多少答完？ | 3 类题，各 2 对，共 12 次真实模型运行 | [agent](agent-1.10.2.json) |
| 一个服务进程占多少内存，何时退出？ | 独立启动 21 次，每次完成 5 种查询 | [1.11.0](footprint-1.11.0.json) · [1.10.2](footprint-1.10.2.json) |
| 相同的 20 行，需要读几次、回传多少？ | 4 个文件服务，逐行核对 | [ranges](ranges-1.10.2.json) |
| 只看本地处理，首次和后续查询要等多久？ | 两个 MCP 服务，各 10 次新进程、46 轮复用连接，另测 ripgrep | [results](results-1.10.2.json) |

实测环境为 Windows x64 10.0.26300.10251、CPython 3.12.14、Node.js 24.22.3。Files 均以只读模式启动。时间使用 Python 的 `perf_counter` 记录。

## 两版搜索实测

**新版减少了几次查询，但没让整组任务更快。** 其中一题让模型在 32 份记录里找一笔结算。它查了九次、用了 45.38 秒，最后的回答仍然没通过核对。

![六对搜索任务从启动到回答的用时，含只用命令行的两次和答案不匹配的一次](../docs/search.svg)

| 六道题，每个版本各做一遍 | Files 1.10.2 | Files 1.11.0 |
| --- | ---: | ---: |
| 答案完全匹配 | **6/6** | **5/6** |
| 至少用一次 Files | 5/6 | 5/6 |
| Files 查询数 / Shell 命令数 | 17 / 8 | 14 / 10 |
| 启动至本轮完成，中位数 | 16.92 秒 | 15.86 秒 |
| 六题总时间，包含答错的题 | 103.34 秒 | 127.96 秒 |
| 输入 token 中位数，含缓存 | 93,483 | 74,572 |
| 输出 token 中位数 | 218 | 200 |

[逐次结果](agent-search-1.11.0.json)保留两次全程只用 Shell 的运行。旧版有一条命令失败，最后答对。两组都用 Codex CLI 0.179.0、GPT-6 Luna、低推理强度和自动审批，单独启动只读 Files，禁用子 Agent，忽略用户配置，关闭项目指令注入。每对同题同文件，按题交替先测哪个版本。题目不提示工具。每类只有两对，模型选择、网络和审批都可能改变结果。

- **找声明**。在注释、导入和调用中找到真正的函数声明，返回它的字符串。
- **找记录**。文件名要含 `settlement_`，正文还要有 `status=settled`。16 份归档也写着相同状态，但文件名不符合要求。
- **查缺项**。两个函数都被调用，只有一个有声明。按顺序返回字符串和 `MISSING`。

### 九次调用花在哪里

第二道找记录的新版运行，按[事件时间](agent-search-1.11.0.json)拆开看，启动到本轮开始用 1.36 秒，首个实际调用前用 8.79 秒，工具执行区间合并后占 17.78 秒，调用之间的空档占 16.34 秒，末次返回到答完又用 1.12 秒。工具区间里，四条命令合计约 17.73 秒，五次 Files 查询合计约 **45 毫秒**。空档可能包括模型生成、网络和调度。外层事件与内部调用会重叠，未重复累加。

四次找记录都没有用 `grep`。复现同一组文件，下面一次查询就能返回正确记录和下一行的值。旧版用 `context:1` 也能找到。

```json
{"path":".","glob":"settlement_*.txt","pattern":"^status=settled$","context":[0,1]}
```

复现证明这个查法可用。原始试验只核对去掉首尾空白后的答案，没有保存回答正文，无法判断是取错值还是多写了文字。后续复测的 [agent.py](agent.py) 会另记预期值首次出现在可见回执的时点，并区分答案完全匹配、附带多余文字、内容不同和无回答。这些诊断只在运行基准时生成，历史结果没有补填。

### 一次查询能做完哪些事

[12 轮交替测试](search/upgrade-1.11.0.json)使用同一组小文件，逐项核对结果。耗时包含客户端拼接和核对，不含模型。

| 本地任务 | 调用数 | 中位数 ms | 回传文本 B |
| --- | ---: | ---: | ---: |
| 1.11 分别搜四个词，合并位置 | 4 | 3.01 | 372 |
| 1.10.2 把四个词写成一条正则 | 1 | 0.83 | 257 |
| 1.11 直接传四个字面词 | 1 | 0.83 | 257 |
| 1.11 在九处引用后找声明，每页 3 条 | 4 | 3.24 | 512 |
| 1.10.2 用针对样本的声明正则 | 1 | 0.99 | 56 |
| 1.11 用 `definitions:true` 查候选 | 1 | 0.89 | 56 |

熟悉正则的调用者原本就能一次做完前两类查询。新版可以直接写出要找的名字。只要命中后面三行时，单向上下文把 110 字节降到了 68 字节。路径模糊匹配也会猜错，寻找旧实现的样本排在第二位，仍需读文件确认。

## 仓库大小和写入时机

**经常搜整个仓库，FFF 的索引很有用。** 在这批 2,500 个文件里反复找一个少见的词，FFF 的中位数为 1.80 毫秒，Files 为 293.57 毫秒。若已知要查哪个模块，Files 只扫其中 25 个文件，降到 11.06 毫秒。两种范围返回的记录数不同。实际使用时，先判断哪些目录可能包含答案。

| 文件数与工具 | 新进程首次命中 ms | 复用连接命中 ms | 复用连接无匹配 ms | 查一个模块 ms | 专用提交 / 工作集 MiB |
| --- | ---: | ---: | ---: | ---: | ---: |
| 100 · Files 1.11.0 | 48.98 | 14.29 | 13.53 | 7.66 | 2.00 / 7.49 |
| 100 · FFF 0.12.1 | 144.06 | 0.98 | 4.26 | 0.97 | 140.95 / 42.42 |
| 2,500 · Files 1.11.0 | 314.64 | 293.57 | 304.13 | 11.06 | 2.07 / 7.56 |
| 2,500 · FFF 0.12.1 | 148.71 | 1.80 | 39.11 | 1.29 | 164.46 / 50.16 |
| 2,500 · FFF 关闭正文索引 | 179.20 | 37.73 | 166.54 | 3.99 | 185.40 / 54.30 |

[计时和资源记录](search/cost-1.11.0.json)使用合成 Git 仓库，每文件 80 行。先核对每个实现，再轮换顺序。新进程各测 7 次，计至收齐并核对全部命中，复用连接各测 11 轮。内存是复用测试结束时各进程的一次快照，不能据此把内存差额归给索引。FFF 关闭正文索引时仍维护路径。另测 [ripgrep 16.0.0](https://github.com/BurntSushi/ripgrep/releases/tag/16.0.0)，每次新建进程，2,500 个文件里三项中位数分别为 61.50、67.26 和 23.04 毫秒。

### 刚新建的文件，能搜到吗？

重新为每次连接建仓库，共测 96 次。32 次只查一次就退出，其余 64 次各查五次再写入一个文件。两边共 352 次原有文件查询全部正确，64 个新文件退出后逐一读回均正确，96 个进程均正常退出。下面只统计实际发生写入的会话。

| 五次查询后何时写入 | 服务 | 写完首查正确 | 约 3 秒内查到，含首查 |
| --- | --- | ---: | ---: |
| [立即写](search/session-start-1.11.0.json) | Files | 16/16 | 16/16 |
| 立即写 | FFF | 0/16 | 4/16 |
| [等 1 秒再写](search/session-pause-1.11.0.json) | Files | 16/16 | 16/16 |
| 等 1 秒再写 | FFF | 0/16 | 12/16 |

每行包括 100 和 2,500 文件两种规模，整库和指定模块两种范围，每格 4 次。写入后立即查，未命中就从上一次返回起等 20 毫秒再查。观察窗约束发起查询的时间，末次响应可能稍晚。未查到时收到的是明确的无匹配回复。等待一秒的那批还有 4 次没找到，都在 2,500 文件的指定模块组。这里没有把超时当成成功耗时。

换成[持续复用的小仓库](search/fresh-1.11.0.json)，先查锚点，涉及旧值时也先查到旧值。原地改写、替换、新建、改名、删除各测 10 次。Files 首次核对通过 50/50，FFF 通过 20/50，继续查后两者都通过 50/50。这个差别提醒我们要把启动阶段和持续工作分开看。[FFF 0.12.1 源码](https://github.com/dmtrKovalenko/fff/blob/v0.12.1/crates/fff-core/src/scan.rs#L307-L344)把首次扫描后的处理和安装监听器分成不同步骤。两批运行的系统负载也不同，以上结果无法单独确定漏查的内部原因。

所有本地比较都在 Windows 上进行，未清系统缓存。这里的 2,500 个小文件不代表大型生产仓库。模型实验、同一仓库的重复查询、每次重新建仓库这三个起点也不同。

## 真实 Codex 任务

以下是 [1.10.2](https://github.com/pieable/codex-file-tools/releases/tag/v1.10.2) 与原生 Codex 的对照，使用[当时的试验程序](https://github.com/pieable/codex-file-tools/blob/03fe17041f8ae2723879269f9aaff39c59e1eb99/benchmarks/agent.py)。题目与上面的搜索实验不同。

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

[1.11.0 的 21 次启动](footprint-1.11.0.json)中，刚初始化的工作集和专用提交内存中位数分别为 6.12 和 0.97 MiB，查询后为 7.12 和 1.11 MiB。可执行文件 3,571,200 字节。21 次均正常退出，退出中位数 6.91 毫秒。下面保留同样方法测出的 **1.10.2** 数据。

[测量程序](footprint.py)每轮新开一个 Files 进程，完成初始化，再用同一连接执行下方五种查询，共六次调用。仅测该进程。Windows 的工作集包含共享页面，专用提交内存记录该进程私有的已提交内存，两项不能相加。

| 21 次启动的中位数 | 刚初始化 | 完成五种查询 |
| --- | ---: | ---: |
| 工作集 `WorkingSetSize` | 6.12 MiB | 7.11 MiB |
| 专用提交内存 `PrivateUsage` | 0.98 MiB | 1.11 MiB |

可执行文件为 3,546,112 字节，约 **3.38 MiB**。关闭标准输入后，21 次进程均自行正常退出，耗时中位数 **7.07 ms**。客户端在多轮间保留连接时，服务可以继续运行。两次采样只反映当时占用，无法据此预测峰值、大仓库或几百个并发任务的用量。原始数据另列了累计 CPU 时间，读数受系统计时精度影响。

## 四款工具怎样取同一组行段

本节及后两节的 Files 版本均为 1.10.2。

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

### 测查询方式、仓库大小和写入时机

准备本机 Git、[Files 1.10.2](https://github.com/pieable/codex-file-tools/releases/tag/v1.10.2)、[FFF 0.12.1](https://github.com/dmtrKovalenko/fff/releases/tag/v0.12.1) 和 ripgrep 16.0.0。以下命令不调用模型。每份报告使用新文件名。会话测试遇到漏查会先写完整报告再以非零状态退出，保留这些样本。去掉 `--rg` 和路径即可跳过 ripgrep。

```cmd
set "OLD=D:\Tools\files-1.10.2\codex-files.exe"
set "FFF=D:\Tools\fff-mcp-x86_64-pc-windows-msvc.exe"
set "RG=D:\Tools\ripgrep-16.0.0\rg.exe"
set "LAB=--bench-dir benchmarks --work target"
python -B -S -X utf8 benchmarks\search\search_upgrade.py %LAB% --old "%OLD%" --new "%FILES%" --rounds 12 --result target\upgrade.json
python -B -S -X utf8 benchmarks\search\search_cost.py %LAB% --files "%FILES%" --fff "%FFF%" --ablation --rg "%RG%" --output target\cost.json
python -B -S -X utf8 benchmarks\search\search_freshness.py %LAB% --files "%FILES%" --fff "%FFF%" --samples 10 --interval 0.02 --report target\fresh.json
python -B -S -X utf8 benchmarks\search\search_session.py %LAB% --files "%FILES%" --fff "%FFF%" --repeats 4 --interval 0.02 --before-change-ms 0 --report target\session-start.json
python -B -S -X utf8 benchmarks\search\search_session.py %LAB% --files "%FILES%" --fff "%FFF%" --repeats 4 --interval 0.02 --before-change-ms 1000 --report target\session-pause.json
```

### 可选的真实模型对照

**这一步消耗模型额度。** 需要已登录的 Codex CLI 和可用模型。示例使用自动审批，模型可以自行选择和执行命令。临时目录和题目中的访问要求不提供系统隔离。只想查看已发布的结果时，可直接执行第二条命令，把输入文件改为 `benchmarks\agent-1.10.2.json`。

```cmd
python -I -S -B -X utf8 benchmarks\agent.py --files "%FILES%" ^
  --model gpt-6-luna --pairs 2 --temp-parent . --run > target\agent.json
python -I -S -B -X utf8 benchmarks\plot.py target\agent.json target\agent.svg
```

下面改做六对搜索题，沿用前面的 `OLD` 路径，同样会消耗模型额度。只生成图时，直接对 `benchmarks\agent-search-1.11.0.json` 运行第二条命令。

```cmd
python -I -S -B -X utf8 benchmarks\agent.py --suite search --baseline-files "%OLD%" --files "%FILES%" ^
  --model gpt-6-luna --pairs 2 --temp-parent . --run > target\agent-search.json
python -I -S -B -X utf8 benchmarks\plot.py target\agent-search.json target\search.svg
```

如有失败，先看每次的 `flags` 和 `correct`。原生对照图要求每对结果完整且正确。搜索图保留答错的运行。检查本地耗时实验可给 `benchmark.py` 加 `--debug`，回溯可能带本机路径。
