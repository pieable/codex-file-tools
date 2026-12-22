# Codex Files 使用手册

[回到首页](../README.md) · [下载 Windows x64 版](https://github.com/pieable/codex-file-tools/releases/latest) · [对比数据与复测](../benchmarks/README.md)

[选工具](#六个工具) · [搜多个目录](#搜多个目录) · [合查 Git](#合查-git) · [列目录](#列目录和批量查询) · [查 JSON 和日志](#查配置和统计日志) · [查到就读](#查到就读改完就看) · [工具之间传值](#在-code-mode-里传递路径和版本)

## 第一次使用

先按[首页](../README.md#安装)接入服务。在 Codex 里打开这份源码，用 `grep` 执行下面的查询。一次应列出 `src` 和 `qa` 下的命中文件。`>=2` 表示这个文件至少命中两行，搜索到第二行就停了。

```json
{"paths":["src","qa"],"glob":"*.{rs,py}","pattern":"max_per_file","mode":"count","max_per_file":2}
```

工具清单里还应有 `git`。若没有，或 `grep` 不接受 `paths`，核对程序路径和连接版本。升级磁盘上的程序后，已打开的连接可能继续用旧版。

下面是 [Codex 的 MCP 配置](https://learn.chatgpt.com/docs/extend/mcp?surface=cli)示例。将 `command` 改成解压后的实际位置。在多个项目中使用时，通常让客户端传入每次的工作目录。`args` 里的 `--read-only` 只启用四个查询工具。若需要 `edit` 和 `write`，删去这一行，再重连。

```toml
[mcp_servers.files]
command = "D:/Tools/codex-files/codex-files.exe"
args = ["--read-only"]
```

`--root` 指定相对路径的起点。文件读写支持普通本地绝对路径和 `../` 跨项目路径。例如，从项目 A 读 `../B/说明.md`，可以沿用返回的路径编辑项目 B。查询另一个 Git 仓库时，用 `git.path` 指定工作目录。

只在可信客户端里启用写入。服务按启动它的系统账户权限访问本地文件。客户端可以审批工具调用，命令执行器的沙箱规则不会自动套到服务内部。需只读时加 `--read-only`。单独的只读目录可用 `args = ["--read-root", "skills=D:/MySkills"]` 注册，目录必须存在。这样既能读 `@skills/名称/SKILL.md`，也能阻止通过普通路径写入这个目录。可注册多个别名。同名项目目录用 `./@skills/` 区分。

## 选哪种写法

日常改代码可用 Codex 的 `apply_patch`，再用 `read` 合读相关文件，检查写入结果。需要核对匹配次数、比对版本或逐份确认哪些修改保存成功时，再启用 `edit` 和 `write`。跨文件写入会逐份保存，中途失败请先看回执。

## 让子任务优先用 Files

可选的 Codex [前置钩子](https://learn.chatgpt.com/docs/hooks#mcp-tool-hooks)在 Shell 启动前检查命令。例如，子任务先读两份说明，再用 Python 检查素材。若它发出 `Get-Content -Raw 'README.md'; Get-Content -Raw 'docs/guide.zh-CN.md'`，钩子会告诉模型命令尚未执行，并给出填好原路径的 `tools.mcp__files__read({"files":["README.md","docs/guide.zh-CN.md"]})`。模型仍需发起这次读取。若同一行还要运行 Python，整条命令按原流程处理。

仅在当前工作目录和 Files 的起点一致时检查下列简单操作。路径须为普通字面量。绝对路径须位于起点内或已登记的只读目录中。这个范围只决定是否提示改用 Files，直接使用 Files 仍能跨项目查询。

| 整条命令只做这一类操作 | 建议的调用 |
|---|---|
| `Get-Content` 读常见文本、文档或源码，可读多份，也可用 `-TotalCount` 取前几行 | `read` 合读文件或行段。`-Raw` 会提示返回带文件头的分段正文，精确换行与 PowerShell 对象语义请用原命令。 |
| `Get-FileHash` 取默认或显式的 SHA256 | `read` 加 `out:"sha256"`，多份一起校验 |
| `Get-ChildItem` 列一个目录的直接子项，取名称或名称与长度 | `find` 返回 `names` 或 `stat`。`names` 中目录名用斜杠结尾。`stat` 中名称取 `path` 末段，文件长度看 `bytes`。多份清单可以放进 `queries`。 |

钩子先辨认整条命令，再查目标的文件系统元数据。遇到目标缺失、目录里有 `.git` 的清单、变量、重定向、额外错误处理、其他哈希算法、要求完整绝对路径的 `FullName`、不能确定含义的管道或混合操作，仍交给 Shell。需要核对命令本身的语义时，可在末尾加注释说明用途。

1. 在 `[mcp_servers.files]` 的 `args` 数组末尾加 `"--read-hook"`。没有该项时写 `args = ["--read-hook"]`。若使用工具白名单，请同时保留 `read`、`find` 和供宿主调用的 `read_hook`。
2. 把下面这一项追加到 `~/.codex/hooks.json` 的 `hooks.PreToolUse` 数组。保留其他钩子和顺序。
3. 重新启动宿主，在 Codex CLI 的 `/hooks` 中核对并信任这条定义。用上面的合读命令检查是否收到拒绝原因，再用 `Get-Content -Raw 'README.md' | Select-String 'Files'` 核对管道命令仍走原处理流程。

```json
{
  "matcher": "^Bash$",
  "hooks": [
    {
      "type": "mcp_tool",
      "server": "files",
      "tool": "read_hook",
      "input": {
        "command": "${tool_input.command}",
        "cwd": "${cwd}"
      },
      "timeout": 1
    }
  ]
}
```

每条匹配 `Bash` 的命令都会经过检查。钩子复用 Files 连接，只检查命令和文件系统元数据。模型收到建议后仍要自己调用工具。是否信任、超时和失败时如何处理，由客户端决定。停用时先在 `/hooks` 禁用这条钩子，再移除对应的定义和 `--read-hook`，重新启动宿主。

## 六个工具

| 工具 | 最短用法 | 怎么看结果 |
|---|---|---|
| `read` | `{"files":["a.md",{"path":"b.md","start":4,"end":8}]}` | 起止行从 1 算，含第 8 行。按文件检查 `complete`、`next`、`EOF` 或 `ERROR`。 |
| `find` | `{"pattern":"**/*.rs"}` | 列目录，按通配符或路径片段找候选。用 `sort` 排序、`queries` 合并多项查询。[查看示例](#列目录和批量查询)。 |
| `grep` | `{"pattern":"取消","literal":true,"glob":"*.md"}` | 默认按文件归并路径。`mode` 设为 `lines` 每行显示路径，`files` 只列文件，`count` 按文件统计命中行。 |
| `git` | `{"status":true,"diff":"both","log":3}` | 一次查看分支及短状态、工作区和暂存区的增删行数、最近三次提交。 |
| `write` | `{"path":"a.md","text":"提前 24 小时取消"}` | 新建 UTF-8 文件时自动补齐缺少的目录。整份覆盖已有文件需要当前 `rev`。 |
| `edit` | `{"path":"a.md","old":"24 小时","new":"6 小时"}` | 精确替换，默认只匹配一处。已有 `rev` 就带上。可传 `dry_run:true` 预演。 |

## 搜多个目录

搜索时，`grep` 默认使用 `grouped`。每页里，同一文件第一次出现时带路径，后续行缩进两格。行号后的冒号表示命中，短横线表示上下文。程序按行拆文本时，显式传 `mode:"lines"`。只想把位置传给另一个工具时，传 `out:"data"`。

`path` 指定一个文件或目录，`paths` 按给定顺序搜多个位置，两者择一。起点重叠时，同一路径只返回一次。`glob` 以各自的起点匹配。启用 `context` 后，前后文也占用本页空间。

如果要查整个父目录，直接给 `path`。只想查其中几个子目录，就用 `paths`。Files 在一次请求内复用多个互不重叠目录的忽略规则。目录交叠或指定文件时分别查找。遇到遍历错误会按起点重新核查，确保先前能读到的页面仍能返回，在读到出错位置时报告错误。

```json
{"paths":["src","qa"],"pattern":"max_per_file","max_per_file":2,"limit":12,"out":"data"}
```

`max_per_file` 对每份文件分别限制命中行数，`limit` 限整页。`count` 模式中，文本的 `>=2` 或结构化结果的 `"count":2,"at_limit":true` 都表示计数下限。要精确计数就去掉 `max_per_file`。遇到 `incomplete`、`isError` 或 `skipped_binary`，先核对未检查的范围。结构化回执把 `next` 的值填进 `offset` 续查，其他条件不变。

### 只读下一步要用的几行

想找 `grep` 和 `grep_hits` 在哪里定义、调用了什么，可以先让 `grep` 查这两个名字，顺带取出声明后面两行。

```json
{"path":"src","pattern":["grep","grep_hits"],"definitions":true,"context":[0,2]}
```

在本仓库里，两处都在 `src/search.rs`。去掉 `definitions` 就能看普通文本命中。数组里的词都按字面查，只要出现任意一个就算命中，同一行只返回一次。单个字符串默认是正则，按原文查时加 `literal:true`。数组和声明查询都不能传 `literal:false`。

- **要分别找到每个词**　数组共用一页。第一个词的命中很多时，第二个可能还没出现。跟着 `next` 续查，或把需要独立限额的词分开查。
- **要确认声明是否存在**　`definitions:true` 接受标识符，筛选常见的单行声明，例如 Rust 的 `fn`、Python 的 `def` 和 JavaScript 的 `function`。多行声明可能漏掉，注释块里的示例也可能入选。同名函数要核对所在模块。没找到时，去掉该参数再查名字和引用。
- **只看命中附近**　`context:2` 取前后各两行，`context:[0,2]` 只取后两行。相邻命中的上下文会合并。前后文和命中共用 `limit`，一页可能在命中前就用完。想读完整长行、拿到文件版本或准备编辑时，用 [`then_read` 或 `read`](#查到就读改完就看)。

## 合查 Git

```json
{"path":".","status":true,"diff":"both","log":3,"paths":["src","qa"]}
```

- `{}` 只取分支和短状态。指定 `diff` 或 `log` 后，仍想看状态就加 `status:true`。`paths` 是相对于 `path` 的字面路径列表，也可以传仓库内的绝对路径。返回的文件名以仓库根目录为起点。
- `worktree` 和 `staged` 是 Git 的 `--numstat`，每行列出新增行数、删除行数和文件名。`diff` 选 `worktree`、`staged` 或 `both`。`log` 是最近几条提交的简写 ID 和标题。空仓库尚无提交时返回空列表。
- 一页放不下时，把 `next` 传回 `offset`。各节按 `status`、`worktree`、`staged`、`log` 的顺序翻页，后面的节可能在下一页才出现。查询和续页都读取当前仓库，若期间有新操作就从头核对。
- `submodules:"commits_only"` 表示只检查子模块记录的提交变化。确认子模块内的未提交文件、合并或变基进度、完整补丁时，请用原生 Git。需要外部过滤器才能判断的内容会报错。工具不接受自定义命令，也不做暂存、提交或同步。

## 列目录和批量查询

只记得文件名里的几个字母时，可以先用 `find` 缩小范围。在本仓库试下面的请求，第一项应是 `src/find_engine.rs`。

```json
{"path":"src","fuzzy":"fndeng","pattern":"*.rs","limit":3}
```

`fuzzy` 按顺序匹配字母和数字，忽略大小写和分隔符。完整文件名通常排在路径片段前面。它不会猜测拼错或颠倒的字母。排名靠前只代表名字相近，改文件前先核对正文。已知完整路径时直接用 `read`。

在 `logs` 里找最新的三份日志，直接读每份开头两行。`depth:1` 让通配符只匹配当前层。要读所有子目录里的日志，去掉这个参数。

```json
{"path":"logs","pattern":"*.log","depth":1,"sort":"modified","limit":3,"then_read":2}
```

如果还要按子目录列出最近的文件、递归找视频、统计每种文件共占多少空间，可以把几项条件一起给 `find`。

```json
{
  "path": "exports", "hidden": true, "no_ignore": true,
  "queries": [
    {"type":"file","min_depth":2,"depth":2,"sort":"modified","group_by":"parent","limit_per_group":9},
    {"pattern":"*.mp4","out":"stat"},
    {"pattern":"*","group_by":"extension","out":"summary"}
  ]
}
```

结果按输入顺序放在 `results`。第一项给出每个直接子目录里的文件名，空目录也有一组。第二项保留每个视频的路径、字节数和修改时间，便于区分同名文件。第三项统计整棵树，`count` 和 `bytes` 给出全部匹配项的总数和文件总字节数，`groups` 里再按扩展名列出小计。

| 要查什么 | 在 `find` 里怎么写 |
|---|---|
| 只列文件夹 | `{"type":"dir","out":"names"}`。`type` 也可选 `file` 或 `any`。 |
| 某些文件类型，跳过依赖目录 | `{"pattern":"*.{ts,tsx}","exclude":"{node_modules,dist}"}`。`exclude` 匹配目录时排除整棵子树。 |
| 文件名中含有编号 | `{"pattern":"*","name_regex":"^run-[0-9]+"}`。正则只看名称，在 Windows 默认忽略大小写。单用正则不触发递归。 |
| 最大的五份文件 | `{"pattern":"*","sort":"size","limit":5,"out":"stat"}`。`min_bytes` 和 `max_bytes` 包含边界。 |
| 特定时段改过的文件 | `type:"file"` 加 `since_ms` 或 `until_ms`。用 Unix 毫秒，含起点，不含终点。 |
| 两个目录各查一次 | `{"queries":[{"path":"src","out":"names"},{"path":"tests","out":"summary"}]}`。子项的 `path` 替代外层路径，仍相对服务起点。 |

**范围和顺序**　直接子项为第 1 层。`min_depth` 和 `depth` 指定最浅和最深层。普通清单只列第 1 层，单给 `min_depth` 则只看指定层。加 `pattern` 或 `fuzzy` 后默认递归。通配符、按大小排序和按字节筛选默认只看文件。单用 `fuzzy` 时，清单和汇总都包含目录，字节数只算文件。其他汇总默认只计文件。可用 `type` 明确指定 `file`、`dir` 或 `any`，大小排序和字节筛选只适用于文件。

`fuzzy` 默认按相关性排序，`order:"asc"` 最相关的在前，`desc` 反过来。显式传 `sort` 会取代相关性排序。时间和大小默认降序，名称和路径默认升序，相同值按路径升序。按时间排序使用文件系统原始精度。`stat` 展示的 `mtime_ms` 只到毫秒。

**选返回格式**　只想看名称时用 `out:"names"`，其中的路径相对于本次 `path`，目录以 `/` 结尾。要直接交给下一次读取，使用 `out:"data"` 或 `out:"stat"` 的 `path`。`group_by` 可选 `parent` 或 `extension`，按组名升序。前者默认给组内名称，后者给路径，扩展名转小写、不含点，无扩展名时组名为空。`limit_per_group` 只限制每组列出的条数，组内 `count` 和 `bytes` 仍是截取前的小计。只要总数和大小时用 `out:"summary"`，不用排序或指定每组条数。

**看全结果**　先检查调用是否报错，再逐项看 `error` 和 `next`。`next` 是这个查询下次的 `offset`。分组清单按展示的条目续读，空组也占一个位置。跨页时同一个组名可能再次出现，不要重复加小计。分组汇总按组续读，每页的总量都覆盖整个查询。若外层有 `next_query`，从这个下标开始重发余下条件。目录仍在变化时，重查后再下结论。

批量外层只放 `path`、`hidden`、`no_ignore` 和 `queries`。分组、汇总和批量结果直接返回 JSON。需要 `then_read` 或 `out:"ref"` 时使用普通单项列表。Windows 下，`hidden:"windows"` 按系统隐藏属性排除文件和目录，普通点开头的名称仍可见。`hidden:true` 包含隐藏项。两者都跳过 `.git`。

## 查配置和统计日志

下面都是给 `read` 的参数。先在本仓库的工具定义中找出 `git`，只取工具名和嵌套的只读标志。运行后应看到 `matched` 为 1，`/annotations/readOnlyHint` 为 `true`。

```json
{"files":["src/tools.json"],"query":{"where":{"name":"git"},"select":["name","/annotations/readOnlyHint"]}}
```

如果 JSON 的 `layers` 是以图层名为键的对象，想知道哪些图层启用了显示、各有多大，可用 `entries:true`。每个键值对成为一行，`key` 是原键名，`value` 是对应的值。按键名的字典序遍历。只列键用 `select:["key"]`。数组继续用普通查询。

```json
{"files":["scene.json"],"query":{"from":"layers","entries":true,"where":{"/value/active":true},"select":["key","/value/size"]}}
```

假设 `orders.json` 的 `items` 是订单数组。要看两地各有多少未发货订单，每地只取前三个编号，一次提交两组条件即可。

```json
{
  "files":["orders.json"],
  "query":{
    "from":"items",
    "where":[{"地区":"华东","状态":"待发货"},{"地区":"华南","状态":"待发货"}],
    "select":["编号"],
    "limit":3
  }
}
```

`cases` 按条件顺序返回。每组的 `matched` 是全部匹配数，`rows` 保留原顺序。两组条件可以重叠。若只查一组，直接给 `where` 一个对象，结果就在最外层。多个文件按请求顺序放在 `items` 里，各自带有 `path`，互不合并。

要统计各服务的错误次数，同时取最早三条错误的编号，可以把 `group` 和 `select` 放在同一次查询里。这里假设日志按时间顺序追加。只看 `/event/kind`，消息里提到“error”不会误计。

```json
{"files":["events.jsonl"],"query":{"where":{"/event/kind":"error"},"group":"service","select":["seq"],"limit":3}}
```

- `where` 中的字段都要匹配。字符串、数字、布尔值和 `null` 保留类型。字段缺失不会匹配 `null`。分组时，缺失项有 `missing:true`，空值项有 `value:null`。`groups` 统计全部匹配记录，`limit` 只限制本页返回的记录数，不按服务分别取样。
- `select` 只返回指定字段，键沿用请求里的名称。缺失字段省略。用 `[""]` 取完整记录。省略 `select` 就只计数或分组。以 `/` 开头的路径按 JSON Pointer 解释，键里的 `/` 写作 `~1`，`~` 写作 `~0`。
- 取记录时，每组默认最多返回 20 条。要取 300 个编号，可以传 `select:["id"], limit:300`。各文件和各组条件共用一页，空间不足时每组的 `next` 可能不同。只续查所需的文件和条件，把那一组的 `next` 填到 `query.offset`。翻页会重读文件，数据有变化时从头查。
- `matched` 和 `groups` 始终统计全部匹配项。若全部统计、必要的续读位置或每组第一条记录合起来也放不下，工具会报错。可只取所需字段、分开查不同文件或条件，或缩小分组范围。只减小 `limit` 不会减少统计项。
- 查询按 UTF-8 读取，支持 BOM。`.jsonl` 和 `.ndjson` 逐行处理，跳过空白行，遇到坏行会报告行号。其他文件按 JSON 文档处理。可用 `format` 指定 `json` 或 `jsonl`。单份 JSON 文档或 JSONL 中的单行上限为 16 MiB。`from` 仅用于 JSON，默认把选中的对象当作一条记录。`entries:true` 仅接受 JSON 对象。
- 很长的数字编号宜存为字符串。Code Mode 里的 JavaScript 可能在发送参数或解析结果时把大整数舍入。要核对原数字，直接看 `content[0].text`，避免再用普通 `JSON.parse` 转换。解析器保留了对象键 `$serde_json::private::Number`，输入含该键时会报错。普通字符串里出现这段文字不受影响。

## 一次改多处

课程的名额和时长分散在同一文件里时，调用一次 `edit`。

```json
{"path":"course.js","edits":[["maxSeats: 20","maxSeats: 24"],["durationMinutes: 90","durationMinutes: 75"]]}
```

每项按 `[原文, 新文]` 填写。同一原文有两处且两处都要改，可以写 `["旧名","新名",2]`。一次可传 1 至 64 项，和顶层 `old`、`new`、`count` 二选一。所有位置都在原稿上找。把 `A B` 中的 `A` 改为 `B`，同时把 `B` 改为 `C`，结果就是 `B C`。位置重叠或任何一项的数量不符，整组都不写入。错误里的 `edit 2` 指第 2 项。

在一段唯一原文前后插入内容，把行尾的计数换成 `"before"` 或 `"after"`。例如在函数前加一行说明。

```json
{"path":"course.js","edits":[["function cancel() {","// 按开课时间计算。\n","before"]],"then_read":2}
```

工具保留定位原文。需要换行就把 `\n` 写进新增文字，写入时沿用原文的换行格式。顶层 `count` 仍只接受正整数。

## 跨文件修改

想把提前取消的期限从 24 小时改到 6 小时，先用 `grep` 定位。若命中行已足够判断，直接调用一次 `edit`。

```json
{
  "files": [
    ["src/cancellation.js", "cancelHours: 24", "cancelHours: 6"],
    ["tests/cancellation.test.js", "settings.cancelHours, 24", "settings.cancelHours, 6"],
    ["docs/cancellation.md", "24 hours before class", "6 hours before class"]
  ],
  "then_read": 1
}
```

每行在原来的编辑参数前加文件路径。一次传 1 至 64 行，同一文件各行用相同的路径写法，按第一次出现的顺序逐文件提交。需要指定版本或编码时改用单文件 `path`。新建文件用 `write`，移动、删除或需要原生差异预览时用 `apply_patch`。

`then_read:1` 从每个文件的第一处改动回读一行。整批 64 行修改也能请求回读，所有文件共用一页。还需检查其他位置时，按范围补读。只要状态时不传 `then_read`。需要逐文件的版本和位置时，传 `out:"data"`，结果里的 `indices` 是该文件对应的请求行号，从 1 开始。

如果回读标题只显示编号，且有 `read_rows`，按这个表找原来的请求行。例如 `read_rows:[1,3]` 中的 `#2` 对应请求的第 3 行。

**遇错停止，之前保存的文件保留。** 比如第二份文件的空格已变，回执里 `completed rows [1]` 表示第一项已处理，`failed group rows [2]` 指出当前文件，`not attempted [3]` 表示第三项还没做。如果请求了 `then_read`，普通匹配失败时，回执末尾会附上已完成文件的真实回读。预演、取消、写入警告或诊断内容太长时跳过。用提示中的实际原文核对第二项，确认后再提交第二、三项。同一文件里的多项要一起重试。若提示 `batch completed` 后回读失败，先查磁盘，别重做已保存的改动。

## 怎样看编辑结果

单文件 `edit` 返回 `saved rev=bd73edf0d2bf655e count=1`，说明已保存，匹配了 1 处。批量修改时，`count` 是各项实际匹配数之和。`rev` 是这份文件的新内容版本，来自原始字节的 SHA-256 前 16 位十六进制字符。下一次改这份文件时，用这个值检测期间是否有别人保存过。它和 Git 的提交号各有用途。

| 看到的内容 | 结果与下一步 |
|---|---|
| `dry run` | 只做了预演，磁盘未变。 |
| `unchanged` | 目标内容和原来相同，没有重写。 |
| `revision conflict` | 现有版本与预期不同，这次没有覆盖。重新读取后再决定怎么改。 |
| `expected … matches` | 匹配数量和要求不符，未替换。检查原文或缩小匹配范围。 |
| `write committed` 或 `write succeeded` 后带警告 | 写入已经发生。先核对磁盘和提示中的恢复文件，不要直接重复修改。 |

需要后续逻辑判断单文件是否写入时，可给 `edit` 或 `write` 传 `out:"data"`，检查 `changed`、`dry_run` 和可能出现的 `warning`。要看改完的正文，改传 `then_read`。

## 批量检查文件和校验副本

想知道编译产物有没有生成、说明书什么时候改过，可以一次把几条路径交给 `read`。

```json
{"files":["bin","bin/codex-files.exe",{"path":"README.md"}],"out":"stat"}
```

结果按输入顺序放在 `items` 中。文件有字节数 `bytes`。文件与目录都带有修改时间 `mtime_ms`，单位为从 Unix 纪元起经过的毫秒。父目录还没建时，文件显示为 `missing`。若父路径其实是个文件，或遇到权限和链接问题，工具会报错，不能按缺失处理。

还不知道文件名时，用 `find` 同时查找和取信息。例如传 `{"path":"bin","pattern":"**/*.exe","out":"stat"}`。若收到 `next`，下次传给 `offset`，保留其他条件不变。

想确认两个程序的内容是否一样，给 `read` 传原件和副本的路径。

```json
{"files":["target/release/codex-files.exe","bin/codex-files.exe"],"out":"sha256"}
```

服务会分块读取两个文件，包括二进制文件。比较两项中完整的 64 位十六进制 `sha256`。目录和缺失路径无法计算校验值。

这两种 `read` 用法只传路径，不要传行范围。结果中若有 `next`，保留原来的 `files` 和 `out`，将该值填入顶层 `offset`。例如 `next:68` 表示下页从原列表的第 69 项开始。`sha256` 只计算本页文件的校验值。需要原文或版本时使用普通 `read`，校验值不能代替 `rev`。

## 查到就读，改完就看

例如要查课程规则，直接给 `grep` 传下面的参数。每处命中从命中行读起，最多两行。看 `result.items` 找位置，看 `read` 核对文件原文。

```json
{"pattern":"取消期限","literal":true,"glob":"*.txt","then_read":2}
```

`then_read` 取正整数，不能和 `out` 同用。`find` 和 `write` 从文件开头读，`edit` 从第一处修改所在行读。写入后按回执里的新 `rev` 重读磁盘，版本冲突会报错。看到写入成功但回读失败的提示，先检查文件，别重复提交。

同一文件里，`grep` 命中后要读的行段如果重叠或相接，能完整显示时只发一份正文。各处命中的行号和列号仍在 `result.items`。正文需要续读或只能显示编号时，按各个命中分别返回。普通 `read` 按传入顺序逐段返回，已知重叠范围时直接传合并后的起止行。

目录和搜索上下文行不会触发读取。没有可读目标、预演或写入带警告时，结果标明 `read_skipped:true`。搜索命中和正文共用一页，放不下时会减少本页的命中数。单行很长时，正文可能从匹配列开始。用 `result.next` 作为原搜索的 `offset` 取下一页，单段正文没读完则按 `read` 里的提示续读。搜索与回读之间文件仍可能变化，修改前需核对正文和版本。

## 在 Code Mode 里传递路径和版本

`read`、`find`、`grep`、`edit` 和 `write` 接受 `"out":"data"`。`git` 直接返回结构化数据。先检查 `isError`，成功后直接用 `structuredContent`。只支持文本的客户端可解析 `content[0].text` 中的同一份 JSON。

- 普通 `find` 列表和 `grep` 的 `out:"data"` 给出 `items` 和可选的 `next`。可把命中的 `path` 和 `line` 传给 `read` 的 `path` 和 `start`。`grep` 返回 `skipped_binary` 时，其中的 `count` 表示按二进制跳过的文件数。若知道那些文件是文本，用正确的 `encoding` 重查。
- 普通 `read` 加 `out:"data"` 时只给路径、版本、续读位置等信息。需要正文就去掉 `out`。使用 `query` 时直接返回结构化的查询结果。
- `write`、`edit` 给出写入回执。预演的 `proposed` 不能当作磁盘版本。

在 Files 和命令共用的**空测试目录**里运行下面这段 Code Mode。它会留下一个演示文件。如果文件已存在，第一步就会失败。验证命令固定为读取这个文件。

```js
function data(reply) {
  if (reply.isError || !reply.structuredContent)
    throw Error(reply.content?.[0]?.text ?? "缺少结构化结果")
  return reply.structuredContent
}
function committed(r) {
  if (r.warning || r.dry_run !== false || r.changed !== true || !r.rev)
    throw Error(r.warning || "没有确认写入，停止后续操作")
}
const path = "files-demo-12.txt"
const created = data(await tools.mcp__files__write({path, text:"hours=24", out:"data"}))
committed(created)
const edited = data(await tools.mcp__files__edit({
  path, rev:created.rev, old:"hours=24", new:"hours=6", then_read:1
}))
committed(edited.result)
if (!edited.read?.includes("hours=6")) throw Error("请核对回读内容")
text(edited.read)
let check = await tools.exec_command({cmd:"type files-demo-12.txt", shell:"cmd.exe", login:false})
let output = check.output
while (check.exit_code === undefined && check.session_id !== undefined) {
  check = await tools.write_stdin({session_id:check.session_id, chars:"", yield_time_ms:10000})
  output += check.output
}
if (check.exit_code !== 0 || output.trim() !== "hours=6")
  throw Error("验证未通过，退出码 " + check.exit_code + " " + output)
text("验证通过")
```

`exec_command` 仍由宿主按原规则决定是否送审。只有 `session_id` 时还没有最终结果。审批被拒、命令报错或返回非零退出码，都不会自动撤回已完成的编辑。可选的读取钩子只处理上文列出的纯查询。

### 复用检查参数

在 Code Mode 里反复跑同一项检查，可以把命令参数留给下一次调用。例如在 Git 仓库根目录先查工作区的空白错误，通过后再查暂存区。首次保存参数并执行。

```js
const args = {shell:"cmd.exe", cmd:"git diff --check && git diff --cached --check"}
store("whitespace", args)
text(await tools.exec_command(args))
```

改过代码后，如果工作目录和检查内容相同，可以在同一会话中重新执行。

```js
text(await tools.exec_command(load("whitespace")))
```

保存的是参数。每次仍由原生命令工具执行，按新回执判断。工作区检查失败时，暂存区尚未检查。如果两项都要拿到结果，就分开执行并保留各自的退出码。只想看分支、增删行数或最近提交时，直接用 [git 合查](#合查-git)。

## 留下长日志，只取错误附近的文字

以下 Code Mode 示例可以单独运行。实际使用时把 `log` 换成已收集的命令输出。原命令或宿主先前截掉的部分无法恢复。

```js
async function readData(args) {
  const r = await tools.mcp__files__read(args)
  if (r.isError || !r.structuredContent) throw Error(r.content?.[0]?.text ?? "读取失败")
  return r.structuredContent
}
const log = "INFO 开始\nERROR 缺少课程编号\n详情见第 3 行"
const {ref, bytes} = await readData({stash:log})
const page = await readData({ref, seek:"ERROR", budget:256})
text({ref, bytes, page})
```

- `read` 的 `stash` 单独使用，原样保存最多 1 MiB 的文本，超限报错。更长的日志可先分段，分别保存引用。
- 也可给 `read`、`find` 或 `grep` 传 `"out":"ref"`，例如给 `read` 传 `{"files":["a.md"],"out":"ref"}`。它冻结的是当时的一页格式化文字，最多 256 KiB，可能含标题、行号、缩短的命中行和原请求的续读提示。之后改文件不会改变这一页。
- 两种方式都返回 `ref` 和 UTF-8 字节数 `bytes`。取回时，`seek` 从 `offset` 起查找首个区分大小写的字面匹配。命中时正文从匹配处开始。`matched:false` 只代表这份快照从该位置起没有匹配。不传 `seek` 就从指定位置直接读。
- `offset` 默认为 0，必须落在 UTF-8 字符边界上。`budget` 是目标字节数，至少读出一个可用字符。用 `{ref, offset:page.next}` 续读这一页，直到没有 `next`。页内文字若另有续读提示，要回到原工具读取当下的文件或搜索结果。
- 建立引用和每次取回时都要看 `source`。`partial_files` 表示还有多少段没读完，`next_offset` 是原搜索的下一页。`skipped_binary`、`omitted_rows`、`truncated_rows` 分别统计跳过的二进制文件、未放入快照的整行、只保留了一部分的行。要判断原文里有没有某段话，按提示补读或直接查原文件。

每条连接在内存中最多保留 64 项、合计 2 MiB 的文字和来源提示。超过任一限额会先逐出最久没用的项。连接断开后引用失效。连接和对话线程并非一一对应，**共用连接的任何人拿到引用都能取回文字**。不要用它在不同线程之间隔离秘密。

## 怎样控制返回量

每次调用的 `content[0].text` 最多 11.5 KiB（11,776 字节），按 UTF-8 计算。路径、行号、错误和续读位置也占用这份额度。这个上限不包括另附的 `structuredContent`、宿主封装和其他调用，不能换算为固定的 token 数。

在 Code Mode 里直接返回文本，如 `text(result.content[0].text)`。结构化回执往往包含两份相同的信息。要让程序接着处理就读 `structuredContent`，只想看文字就取 `content[0].text`。将整个结果数组转成 JSON 会产生额外的转义字符。若宿主提示已截断，先缩小范围重取缺失部分，避免按原游标跳过一段。

- `read` 可合读多段，支持 `numbers:true`。每项都要有回执。路径过长时会用 `#1`、`#2` 等序号指向原请求。连必要的回执和每段开头都放不下时，按提示拆批。
- 普通 `read` 和凭 `ref` 取回文字时，默认单行最多返回 4 KiB。要多读一点，可显式传正整数 `budget`。它在普通读取中表示目标字符数，在取回引用时表示目标字节数。总字节上限仍然生效。预算很小时仍会为非空片段保留一个完整字符和所需的行号。
- 看到 `next={"path":"a.md","start":7,"column":42}` 时，只要还需要后文，就把该对象放回下一次请求的 `files`。行、列均从 1 起算，列按 Unicode 标量计数。若标题是 `#2`，把返回的起始行和列合并到原请求的第 2 项，保留路径、编码和结束行。续读时核对 `rev`，版本变了就重读相关范围。
- `find` 直接列第一层时不套用 Git 忽略规则。使用通配符、查更深层或用 `grep` 搜索时，默认遵循忽略规则。看隐藏项传 `hidden:true`，包含被忽略项传 `no_ignore:true`。递归仍跳过 `.git`。出现 `[next offset=N]` 时，沿用原条件并传 `offset:N`。文件集有变化就重新查。过长的搜索结果会缩短，超长路径只给名称提示，可从下级目录缩小范围再查。`grep` 每次匹配一行，字面量中不能含换行。

## 文件格式与写入

- 未指定的可选参数请直接省略。把 `rev`、`encoding` 或行段的 `end` 写成 `null` 会报错。
- 超过 16 MiB 的 UTF-8 文件可分段读取和检索，`read` 返回 `readonly`，不生成整文件版本号。整文件编辑、写入和其他编码的读取仍限 16 MiB。默认按 UTF-8 和字节顺序标记解码，也可传 `gbk`、`gb18030`、`utf-16le` 或 `utf-16be`。正文显示统一换行，版本取自原始字节。
- 支持普通本地文件。网络路径、设备路径、备用数据流和重解析点不在支持范围内。拒绝向 `.git`、只读目录、只读文件和多重硬链接文件写入。
- `edit` 已知唯一原文时可直接改。单文件带上 `rev` 会额外检查整个文件是否仍是读到的版本。省略它时，即使同一文件的其他位置已经改过，只要原文精确匹配也能提交。发生冲突后重读相关范围。每次提交一份文件，跨文件修改没有整体撤销。其他程序恰好同时保存时，看到 `write committed` 要先核对磁盘，看到 `recovery file retained` 要保留并比较提示中的 `previous`。不要盲目重试。
- 新建和修改都先写同目录的临时文件，提交前再核对目标。保存成功后可以立即读到结果。程序不再为每次保存强制同步磁盘缓存，突然断电可能丢失最近的写入。

## 进程何时退出

工具通过 [MCP 标准输入输出](https://modelcontextprotocol.io/specification/2025-11-25/basic/transports)连接。多个会话是否共用一份进程由客户端决定。连接关闭后服务取消排队请求并退出，已完成的写入仍生效。模型完成一条回复时，客户端可能继续保留连接。程序不轮询桌面进程，不终止浏览器或其他应用。

## 复验与维护

要检验安装好的服务，在含有 `bin/codex-files.exe` 的项目根目录运行这一条命令。可以直接从 CMD 启动。测试数据放在临时目录，结束后清理。

```cmd
qa\check.cmd
```

脚本先找 Codex 附带的 Python，找不到再从 PATH 选择 Python 3.11 以上版本。需有本地 Git。基础操作、工具组合、文件信息、数据查询、目录清单、正文搜索、Git 查询七组测试全部通过后输出 `PASS`。失败时显示这一组的详情并保留退出码。找不到程序或可用的 Python 时返回 2。

从源码编译时，在已配好 Windows GNU 或 MSVC 目标的 Rust 环境中执行下列命令。`-Built` 让同一套测试检查刚生成的程序，保留 `bin` 中正在使用的版本。

```powershell
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
cargo build --release --locked
.\qa\check.cmd -Built
```

原有的 `qa/check.ps1` 也能使用，调用同一套检查。看到 `PASS` 后还要核对进程的退出码是 0。

复测其他工具时，按[基准说明](../benchmarks/README.md)准备依赖和合成数据。更新依赖后，用 `python tools/generate_notices.py --manifest Cargo.toml` 从本地 Cargo 缓存重新生成[第三方声明](../THIRD_PARTY_NOTICES.txt)，核对许可证和目标平台后再发行。
