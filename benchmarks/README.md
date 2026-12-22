# 在同一台 Windows 电脑上复测

[回到首页](../README.md) · [English overview](../README.en.md) · [逐轮数据](results-1.10.2.json) · [测量程序](benchmark.py) · [绘图程序](plot.py)

先核对三种工具能否交付相同内容，再比较每一步需要等多久、向客户端传多少文本。测量使用一套临时生成的中英混合文件。程序不会把用户项目当成样本。

![五种工作流的耗时与工具回传文本量](../docs/workflows.svg)

## 怎样读这张图

- 每个服务预热一次，复用同一条连接做 **45 轮**。每轮轮换三个服务的先后顺序。计时从脚本组装任务参数开始，到它收到、解析并核对答案为止。每种实现都包含客户端处理与校验成本。计时器使用 Python `perf_counter`。
- “回传”是工具返回的 MCP 文本块的 UTF-8 字节数之和，包含文件头、路径和行号。传输层的 JSON、重复的结构化结果另计，见原始数据的 `response_wire_bytes`。最后一列是提取后的行正文总字节数，不计换行，JSONL 使用统一格式序列化。**三方最后交给模型的内容可以一样短。**
- P95 取 45 个耗时由小到大排好后的第 43 个值。调用数按 MCP `tools/call` 计算。工具发现、模型思考和书写参数、客户端审批、阅读回复、重试和任务间停顿均不在计时内。表中的时间无法换算成用户等待时间或计费额度。

| 任务 | 工具 | 调用 | 中位数 ms | P95 ms | 回传 B | 目标内容 B |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| 三份短文档 | Codex Files | 1 | 1.614 | 2.150 | 917 | 750 |
| 三份短文档 | FastCtx | 1 | 3.047 | 3.739 | 1,139 | 750 |
| 三份短文档 | MCP Filesystem | 1 | 2.223 | 2.736 | 805 | 750 |
| 三文件四个行段 | Codex Files | 1 | 1.966 | 2.595 | 1,254 | 994 |
| 三文件四个行段 | FastCtx | 1 | 4.005 | 5.098 | 1,977 | 994 |
| 三文件四个行段 | MCP Filesystem | 1 | 2.987 | 3.919 | 12,277 | 994 |
| 查找九处命中 | Codex Files | 1 | 4.014 | 4.583 | 590 | 432 |
| 查找九处命中 | FastCtx | 1 | 8.829 | 12.458 | 758 | 432 |
| 查找九处命中 | MCP Filesystem | 1 | 3.045 | 4.134 | 12,277 | 432 |
| 按条件统计 JSONL | Codex Files | 1 | 0.951 | 1.220 | 826 | 816 |
| 按条件统计 JSONL | FastCtx | 1 | 1.659 | 2.004 | 3,316 | 816 |
| 按条件统计 JSONL | MCP Filesystem | 1 | 1.861 | 2.312 | 3,193 | 816 |
| 读清单后取两段正文 | Codex Files | 2 | 2.538 | 3.210 | 665 | 400 |
| 读清单后取两段正文 | FastCtx | 2 | 3.862 | 5.046 | 1,074 | 400 |
| 读清单后取两段正文 | MCP Filesystem | 2 | 4.366 | 5.393 | 8,283 | 400 |

另测 [ripgrep 15.2.0](https://github.com/BurntSushi/ripgrep) 搜同一个目录。每次独立启动一个进程，含启动的中位时间 **22.091 ms**，P95 为 25.828 ms，标准输出 582 B。它和上表中复用进程的调用处在不同的起点。测试目录只有三个小文件，进程启动成本很显眼，无法据此判断大型代码库里的搜索速度。

## 从进程启动到第一份结果

每轮创建新进程，完成 MCP 初始化，合读并校验三份文档。每家轮换测 9 次，不清空操作系统文件缓存。这里不包含下载、安装、`tools/list` 或退出。报告中另有一次初始化观察值 `startup_ms`，不要把它当作首份结果的时间。

| 新建进程 | 第一次有效合读的中位时间 |
| --- | ---: |
| Codex Files | 41.051 ms |
| FastCtx | 96.726 ms |
| MCP Filesystem | 329.465 ms |

## 五个任务怎么做

1. **合读**。三个各五行的 Markdown 文件，三方都用一次批读。Files 请求了行号，FastCtx 自带行号，Filesystem 返回每份文件的路径和正文。这一项 Filesystem 回传最少。
2. **读指定行段**。三份各 80 行的文件，总共取 20 行。第一份取两段，另外两份各取一段。Files 传起止行，FastCtx 传每段的偏移和行数。[官方 Filesystem 的接口](https://github.com/modelcontextprotocol/servers/blob/v2.9.0/src/filesystem/README.md#tools)可取单文件头尾或批读整篇。本次选用一次批读后切片，以减少请求次数。逐文件取首尾也可减少回传量，耗时未测。
3. **搜索**。已知 `src` 只有三份指定的 Rust 文件，每份各有三行命中。Files 和 FastCtx 搜目录，ripgrep 在相同目录寻找相同文本。Filesystem 的 `search_files` 匹配路径。这里让它一次合读三份已知文件，由客户端筛正文。这个小样中，整读再筛反而比 Files 的目录搜索快，代价是传回更多正文。
4. **统计**。36 条 JSONL 记录，筛两组条件，按团队计数，只取编号和团队。Files 用一次 `read.query`，另两家各用一次读取，由客户端处理。三方最后都交出 816 B 的同一份结果。
5. **两轮连查**。第一轮读取一份索引，第二轮按索引实际返回的路径和范围合读两段。程序先用合成时定义的独立真值核对索引，再请求正文。路径、顺序或范围被改掉时，本轮失败。第二轮两份文件共取八行，最终校验 400 B。

脚本检查每个任务的完整结果。带位置的输出还核对路径与行号，检索不要求不同文件的命中顺序相同。发生错误时进程返回非零退出码，不发布残缺的统计。原始 JSON 在每项的 `samples` 中按 `metric_notes.sample_fields` 的顺序保存各次数据，`stage_samples_ms` 给出每轮内部每次请求的等待时间。

## 自己跑一次

本次环境为 Windows x64，系统版本 10.0.26300.10251，Python 3.12.14，Node.js 24.22.3。三个服务的工作目录相同。Files 和官方 Filesystem 使用相对文件名。[FastCtx 0.2.6 批读要求绝对路径](https://github.com/yc-duan/fastctx/blob/v0.2.6/src/read_tool/batch.rs#L199-L207)，搜索子目录也传绝对路径。合成根目录路径长 66 个 UTF-8 字节，换目录可能改变回传量。完整工具版本和路径长度见逐轮数据。

在 Windows 上打开 CMD，从源码仓库根目录执行。准备好 Python 3.11+、Node.js 24+、npm、[FastCtx v0.2.6](https://github.com/yc-duan/fastctx/releases/tag/v0.2.6) 和可选的 ripgrep。替换下方 FastCtx 的实际路径。若直接使用发行版，把 `--codex` 改成已解压程序的路径并跳过构建。官方包的版本是 [2.5.0](https://github.com/modelcontextprotocol/servers/blob/v2.9.0/src/filesystem/package.json)，这里用本地 Node 直接启动它。

```cmd
cargo build --release --locked
npm install --prefix target\comparison --ignore-scripts --no-audit --no-fund --no-save @modelcontextprotocol/server-filesystem@2.5.0
python -I -S -B -X utf8 benchmarks\benchmark.py ^
  --codex target\release\codex-files.exe ^
  --fastctx "D:\Tools\fastctx\fastctx.exe" ^
  --filesystem-js target\comparison\node_modules\@modelcontextprotocol\server-filesystem\dist\index.js ^
  --rg rg.exe --rounds 45 --cold-rounds 9 --temp-parent . > target\local-results.json
python -I -S -B -X utf8 benchmarks\plot.py target\local-results.json target\local-workflows.svg
```

未装 ripgrep 时删去 `--rg rg.exe`。复跑前保留自己需要的旧结果，重定向会覆盖 `target\local-results.json`。检查错误时使用 `--debug`，本地回溯可能带有文件路径。测试结束后会关闭本次启动的进程，移除合成样本。依赖和复测结果保留在 `target` 中。
