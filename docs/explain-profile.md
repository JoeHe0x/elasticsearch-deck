# Explain 与 Profile 设计

日期:2026-12-03。状态:**设计已定(§10 的决定均已确认)。Profile 已按 §10 第 10 条的入口实现(2026-12-15);Explain 的打分解释已按 §10 第 11 条实现(2026-12-15);Explain 的重写(`_validate`,PRD X1)已取消(§10 第 12 条),粘贴 profile 未实现**。范围已由产品确认纳入(2026-12-03),PRD 5.10 已同步。
依据:Elasticsearch 官方文档(链接见 §3)、Kibana Search Profiler 文档、本仓库 `console.rs` / `es-client` / `safety.rs` 的现有代码,GPUI Kit 按 `=0.12.0` 源码核对。凡标【未验证】的条目没有对照真实集群或源码确认,实现前先核实。

## 1. 目标与非目标

目标:
- **Explain**:不执行查询,看到它被重写成什么;并能看到每个命中为什么是这个分数。
- **Profile**:对光标下的 `_search` 做一次带 `profile: true` 的真实执行,按分片、按查询树看耗时,找出热点。
- 两者都从编辑器里光标所在的请求出发,**不改编辑器文本**;结果出现在现有的响应区。

非目标(本期不做):
- 聚合结果的高级分析面板(PRD V5 的范围不变)、跨请求的耗时对比、慢日志、`_cat`/`_nodes/hot_threads` 类诊断。
- ES|QL、SQL 的 explain(`_sql/translate`、ES|QL profile)。
- 在 profile 结果上自动给优化建议。只展示数据,不下结论。

## 2. 现状(读代码得出,未运行)

- `console.rs` `send()`:解析光标下的 `Request`(`es_client::Request::at`)→ 只读拦截(`es_dsl_core::is_write`)→ 危险确认(`es_dsl_core::danger`)→ `dispatch()`。`dispatch()` 追加 `?pretty`,在后台线程解析 `parse_hits` 等,再回到 UI 线程更新响应编辑器和命中表(响应区的 Tree 视图已于 2026-12-15 移除)。
- 响应视图 `View::{Table, Json, Tree}`(`console.rs:308`),`render_response` 里按"有没有命中表/树"决定页签,新增视图有现成落点。
- 命中表的行详情面板展示每个命中的完整 JSON(`Hits.docs`),`Hits` 目前不带 `_explanation`。
- `safety.rs` 的 `READS` 已包含 `_search`、`_validate`、`_explain`,所以三类请求在只读模式下都能放行,无需改动。
- 历史记录 `history::Entry` 只有 `connection / method / path / body / at`,没有"请求类型"字段。
- 根 `Cargo.toml` 里 `serde_json` 开了 `preserve_order`,改写请求体时不会打乱用户的键序。

## 3. 调研结论(CLAUDE.md "调研优先")

按 仓库已有 → GPUI Kit → 官方/标准 → 第三方 crate → 手写 的顺序:

| 需要 | 结论 |
|---|---|
| 请求/响应的传输、取消、超时 | 仓库已有(`es-client` `Client::send`),直接复用 |
| 只读/危险判断 | 仓库已有(`safety.rs`),派生请求原样走一遍 |
| 树形展示 | 仓库已有:Console 的 `Tree` 视图用 GPUI Kit 的 `TreeState`,Explain 和 Profile 的树沿用 |
| 耗时热力 | 同类客户端(§3.3)把热力画成**行的背景填充**,不是单独的进度条:一层 `div` 叠在行下面,不需要现成组件。GPUI Kit 0.12.0 有 `progress::Progress`(`value`、`color`、`accessibility_label`),放进表格行需要额外布局,不作首选【均未在本项目渲染过】 |
| 响应的 schema | `elasticsearch-specification` 有 `search` 响应里 `profile` 的类型,但 `breakdown`/`debug` 是开放的键值。**不手写 breakdown 键表**,从响应里按出现顺序显示 |
| 解析 profile / explain JSON | 没有合适的第三方 crate(`elasticsearch-rs` 对这部分只返回 `Value`),用 `serde_json::Value` 加一层最小结构手写;这是唯一手写的部分,原因:前几级都没有现成的、容忍字段缺失的解析 |
| 参考实现 | Kibana Search Profiler(只读了文档,**没读源码**,§3.2);blanco、BarSQL 两个 GPUI SQL 客户端的 Explain 视图(§3.3)。**许可证**:本仓库是 `MIT OR Apache-2.0`;BarSQL 是 GPL-3.0-only,**只参考设计,不复制代码、常量和文案**;blanco 是 Apache-2.0,但它的解析器是 SQL 专用,没有可复用的部分,我们从零写 |

### 3.1 Elasticsearch 侧(官方文档)

| 能力 | 接口 | 执行? | 结果 |
|---|---|---|---|
| 查询重写 | `_validate/query?explain=true&rewrite=true&all_shards=true`,body 为 `query` | 否 | 校验结果和重写后的 Lucene 查询;分片之间可能不同,所以用 `all_shards` |
| 打分解释 | `_search` body 里 `"explain": true`(每个命中带 `_explanation`);或 `/{index}/_explain/{id}`(单个索引、单个文档) | 前者是真实搜索;后者对一个文档 | `explanation{value, description, details[]}` 递归树;`_explain` 另有 `matched`、`get` |
| Profile | `_search` body 里 `"profile": true`,**没有 URL 开关** | 是,且开销大 | `profile.shards[]`,每个分片有 `searches[].query[]`(`type`、`description`、`time_in_nanos`、`breakdown`、`children`)、`rewrite_time`、`collector[]`,以及 `aggregations[]`、`fetch`,按请求还可能有 `dfs`、`rescore` |

Profile 的语义(官方 `search-profile` 页):
- 查询、聚合、collector 的 `time_in_nanos` **包含子节点**;collector 的时间与查询的时间相互独立。
- `rewrite_time` 是多轮重写累计的总纳秒数,只有总数,没有中间的树。
- 不统计网络、排队、协调节点合并、聚合 reduce、suggest。
- 文档写明这是调试工具,开销显著;开启后 Lucene 的部分优化可能被关闭,**不要和未开 profile 的耗时直接比**。
- 输出"大体不稳定",尤其是 `debug`。该页没有说明 fetch、dfs 等部分是哪个版本引入的,【未验证】需要用 7.x 与 8.x 真实集群取样。
- 该页没有提到 scroll、async search、`_msearch` 下的行为,【未验证】,所以这些请求不开放 Profile 按钮(§4.5)。

### 3.2 Kibana Search Profiler(文档,非源码)

- 在 Dev Tools 里,有 Index 输入框;按索引和分片列出,可看到"累计时间"(分片时间之和,不是墙钟时间)。
- Query Profile 与 Aggregation Profile 两个页签;表格有 Self time(自身)与 Total time(含子节点)两列;"View details"看低层方法的耗时分解。
- 可以粘贴已有的 profile JSON,不查集群,只渲染。
- Elastic 博客称早期的树形图在真实大查询上不可用,改成带百分比条的层级列表。
- **没有读到**源码、自身耗时的具体算法和高亮阈值。本设计里自身耗时和占比的定义是我们自己的(§5.2),不假装与 Kibana 一致。

### 3.3 同类客户端:blanco、BarSQL(2026-12-03)

两个都是 Rust + GPUI + gpui-kit 的 SQL 客户端。你给的第一张截图是 blanco,第二张按功能(MEASURED 徽标、Time/Cost/Rows 切换)判断是 BarSQL,【未逐一核对】。下面的内容来自对它们仓库文件的读取:blanco 读了 `explain_plan.rs` 与文档,**没读到它的 Explain 界面代码**;BarSQL 读了 `plan.rs`、`explain.rs`、`plan_tree.rs`、`plan_view.rs` 与 `guide/editor.md`。读取由子代理完成,公式和阈值是它转述的,我没有亲自打开这些文件。

| | blanco(Apache-2.0) | BarSQL(GPL-3.0-only) |
|---|---|---|
| 入口 | `Explain` 按钮(不执行)+ 菜单里 `Explain Analyze`(执行,会改数据时先确认);`Ctrl+E` / `Ctrl+Shift+E` | `Explain` 按钮(不执行)+ 下拉 `Explain analyze`(执行,写操作回滚,出自其文档,未读代码);`Ctrl/⌘+Shift+E` / `Ctrl/⌘+Shift+A`;手写 `EXPLAIN` 也进查看器 |
| 模型 | `PlanNode { label, details: Vec<(String,String)>, estimated_rows, actual_rows, actual_time_ms, total_cost, children }`、`PlanTree { roots, planning_time_ms, execution_time_ms }`;`self_time_ms() = max(inclusive − Σchildren, 0)`;`max_time_ms()` 用来缩放时间条,`has_timings()` | `PlanNode` 带 `time_ms`、`self_time_ms`、`never_run`、`fields`;`QueryPlan` 带 `analyzed`、`notes`、`raw` |
| 热力 | 只读到 `max_time_ms` 用于缩放;视图代码没读到 | 只用**自身值**除以全树最大自身值;画成行背景(危险色,不透明度 `heat × 0.28`),最热行左侧 2px 条;折叠不改变颜色 |
| 告警 | 没读到 | 估计误差 ≥10× 或 ≤1/10 显示徽标;全表扫描且行数 ≥1000 显示徽标。都是二值标记,没有分级 |
| 界面 | 没读到 | 顶栏:`Analyzed`/`Estimated` 徽标 + 规划/执行/总成本;Time/Cost/Rows 切换;展开全部、原始输出、复制;右侧详情面板,全 0 / false 的字段折叠;提示条;键盘 ↑↓←→ Home End;窄时先只留所选指标列,再隐藏详情面板 |

**采纳**:
1. 命名语义:`Explain`(不执行)与 `Profile`(执行)对应 SQL 的 Explain / Explain analyze。
2. 自身耗时 = max(总耗时 − Σ子节点,0),两个产品都这样算,与 §5.2 一致。
3. 热力只用自身耗时,分母取整份数据里的最大值,折叠不改变颜色;自身耗时与总耗时并列显示(总耗时灰色在后)。
4. 详情面板默认隐藏取值为 0 的项(ES 的 breakdown 里有大量零值计数器)。
5. 顶栏徽标与统计、提示条、展开/收起全部、复制、键盘导航;树项用路径键(`0.1.2`)保持折叠状态。
6. 窄窗口的退化顺序:先隐藏详情面板,再收成单栏。

**不采纳**:
- Time/Cost/Rows 切换:ES profile 没有成本和行数,只有耗时;`breakdown` 里的 `*_count` 是调用次数,放进详情。
- "估计误差"和"全表扫描"徽标:SQL 优化器有估计值,ES profile 没有,**不凭空造阈值**;也符合"不给优化建议"的非目标。
- 回滚写操作:Profile 只对 `_search`,是读请求。
- 按循环次数折算:BarSQL 要乘 loops 是因为 PostgreSQL 报的是单次平均;ES 官方文档说 breakdown 是总墙钟纳秒,不需要折算。

## 4. 行为

### 4.1 入口

- 工具栏的 Send 变成**拆分按钮**:主体仍是 Send(`Ctrl+Enter` 不变),下拉里放 `Explain` 与 `Profile`。
- `Explain` 不执行查询,`Profile` 真实执行并计时,与 SQL 客户端的 Explain / Explain analyze 同义。blanco 对会改数据的 analyze 先确认;我们的 Profile 只对 `_search`,不需要。
- 同样的两个命令进入菜单栏(与 `Format body` 同处)和右键菜单;命令面板落地后同步加入。
- **v1 不绑快捷键**(§10 第 5 条)。两个参考产品都绑了键(见 §3.3),我们现有绑定只有 Send(`Ctrl+Enter`)和 Format(`Ctrl/Cmd+Shift+F`);新组合键与编辑器内置键是否冲突【未核对】,有需求时先核对再绑。
- 只读判断、危险确认、取消按钮、状态栏耗时,全部沿用 Send 的流程。

### 4.2 Explain:重写

对 `_search`、`_count` 请求,Explain 发出派生请求:

```
{index}/_validate/query?explain=true&rewrite=true&all_shards=true
{ "query": <原请求体里的 query> }
```

- 原路径中的索引段保留;没有索引段就发到集群级 `_validate/query`。
- 原路径上的其他 URL 参数**不整体转发**:哪些参数是 Validate API 认的,从 `elasticsearch-specification` 的 `indices.validate_query` 端点读,不手写【未验证】。
- 原请求体里除 `query` 以外的键(`size`、`aggs`、`sort`…)丢弃,并在响应区顶部注明"Explain only looks at `query`"。
- 原请求没有 body 或没有 `query`:退化为 `match_all`,同样注明。
- 结果视图 `Explain`:每个分片一条 `valid` + 重写后的查询文本;**内容相同的分片合并成一行**("5 shards"),不同的才分开列出,因为文档说重写在分片间可能不同。`valid: false` 时显示服务端给出的错误原因。响应形状以实测为准【未验证】。
- 光标下已经是 `_validate/query` 或 `_explain/{id}`:Explain 不再派生,直接执行,并用同一个视图渲染结果。

### 4.3 Explain:命中打分解释

- Explain 下拉里的第二项 `Explain scores`:对光标下的 `_search` 在 body 里加 `"explain": true` 后发送(真实执行,不是 Validate)。
- 命中表不变;**行详情面板**里新增一个 `Explanation` 区,展示该命中的 `_explanation` 树(`description` 左、`value` 右,默认展开两层)。命中没有 `_explanation` 时这个区不出现。
- `Hits` 增加每行的 `_explanation` 原始 JSON(可选字段,不影响现有调用方)。

### 4.4 Profile

- 派生请求:原请求体里设置 `"profile": true`(已有则覆盖为 `true`),其余不动。没有 body 时用 `{"profile": true}`。
- 视图 `Profile` **只看响应里有没有 `profile`**,不看是不是点了按钮:用户自己在 body 里写 `profile: true` 再 Send,也会出现这个页签。
- 通过 Profile 命令发出的请求,返回后默认切到 `Profile` 视图;命中表、Tree、JSON 仍可切换。

布局(参考 BarSQL 的 Plan 视图,§3.3):
- **顶栏**:`Profiled` 徽标、响应的 `took`、累计查询时间(各分片之和,非墙钟)、分片数、`rewrite_time`;右侧是"展开全部 / 收起全部"和复制(原始 JSON 已有 `JSON` 页签,不重复做)。窄时按优先级丢弃统计项。
- **提示条**:常驻一行,注明"开销显著,不可与未开 profile 的耗时直接比较;网络、排队、协调节点合并、聚合 reduce 不计入"。`time_in_nanos` 缺失的节点数也在这里报告。
- **左**:分片列表,按该分片根查询耗时降序,每行显示 `[node][index][shard]` 的 id 和耗时,带背景热力。
- **右**:所选分片的页签 `Query`、`Aggregations`(只有响应里有 `aggregations` 时出现)、`Fetch`、`Collectors`;`Query` 页是一棵可折叠的树,列为:节点(`type` + 截断的 `description`,悬停看全文)、**自身耗时**,其后灰色的 `/ 总耗时`(两者相等时只显示一个)。
- **热力**:行背景填充,强度 = 该节点自身耗时 ÷ 整份报告里同类树的最大自身耗时,最热的一行加左侧细条。只用自身耗时,父节点不会因为子节点慢而变热;分母取整份报告而不是当前可见的行,所以折叠不改变颜色,跨分片也可比。具体不透明度要看渲染再定。
- **详情面板**:选中节点后列出 `breakdown`,按响应里的顺序,把 `xxx` 与 `xxx_count` 配成一行(耗时 + 次数),不认识的键原样显示,`debug` 同样原样列出;默认隐藏取值为 0 的项,`Show N more (zeros)` 展开。面板里另有该节点占同一棵树根的百分比。
- `rewrite_time` 同时显示在 `Query` 页顶部。
- 树项用路径键(`0.1.2`)作 id,切换分片或重发后折叠状态得以保留。键盘:↑↓ 移动,← 收起或回到父节点,→ 展开或进入子节点,Home / End;GPUI Kit 的 `TreeState` 已提供哪些键【未核对】。
- 窄窗口:先隐藏详情面板(只留树),再收成单栏;不上下堆叠。阈值看渲染再定。
- 耗时显示单位自动换算(ns / µs / ms),悬停显示原始纳秒数。

### 4.5 可用性守卫

| 命令 | 可用 | 其他情况 |
|---|---|---|
| Explain(重写) | 方法为 GET/POST,最后一段路径是 `_search` 或 `_count`;或已经是 `_validate/query`、`_explain/{id}` | 按钮置灰,tooltip 说明原因 |
| Explain scores | 最后一段是 `_search`(含 URL 里的 `?q=` 形式不支持,body 必须是 JSON 对象) | 同上 |
| Profile | 最后一段是 `_search` | `_search/template`、`_msearch`、`_async_search`、scroll 请求、NDJSON 都不开放(文档没写这些场景的行为)【未验证】 |

- 请求体不是合法 JSON 对象(用户还在输入)时,三个命令都不发请求,提示"Request body is not valid JSON",并指出 `es-dsl-core` 已有诊断的位置。
- 守卫是纯函数(§7),表驱动测试;UI 只读它的结果。

### 4.6 派生请求的规则

- 派生发生在 `send()` 里、`Request::at` 之后,编辑器文本一个字节不动。
- 改写 body 用 `serde_json`(已开 `preserve_order`)解析再序列化,保持用户的键序;只改一个键。
- 派生后的请求仍走 `is_write` 与 `danger`:`_search`、`_validate` 都是读,不触发确认。
- `dispatch()` 照旧追加 `?pretty`。
- 状态栏的"上次请求"显示的是派生请求的方法与路径,让用户看得出发出去的是什么。

### 4.7 历史

- 派生请求按**实际发送的内容**记入历史(是一个普通的、可重放的请求)。
- **不带标记**(§10 第 2 条):`history::Entry` 没有类型字段,加字段会改 `saved.json` 一类的存储格式,所以 v1 不加;重放就是再发一次同样的请求。如果以后要在历史里区分,字段用 `#[serde(default)]` 以兼容旧文件,单独提交。

### 4.8 粘贴 profile JSON

- 命令 `Open profile from clipboard`:把剪贴板里的 JSON 当作响应渲染到 `Profile` 视图,不发请求,不需要连接。
- 按推荐纳入,但**排在最后一步**(§8 第 4 步),不阻塞主线。
- 剪贴板内容不是含 `profile` 的 JSON 时,提示原因,不渲染。

## 5. 解析与数据模型(`es-client`,无 UI 依赖)

### 5.1 类型

输入是 `&str` 响应体,输出是纯数据,解析容忍缺字段、多字段、字段类型不对:

- `ProfileReport { shards: Vec<ShardProfile>, took_ms: Option<u64> }`
- `ShardProfile { id, node_id, index, shard_id, cluster, searches, aggregations, fetch, dfs, rescore }`(没出现的部分为空)
- `ProfileNode { kind, description, total_ns, self_ns, breakdown: Vec<(String, u64)>, debug: Vec<(String, String)>, children }`,`kind` 对应 `type`(collector 对应 `name`)
- `ExplainReport`(Validate 结果:`valid`、每分片的 `explanation` 或 `error`)与 `ScoreExplanation { value, description, details }`

### 5.2 计算

- **自身耗时** = `total_ns` − 直接子节点 `total_ns` 之和,不小于 0(`saturating_sub`)。理由:官方语义是总耗时包含子节点;但 breakdown 与子节点的统计口径是否严格可加,文档没保证,所以取下限 0 而不是显示负数。
- **热力**(行背景强度):节点自身耗时 ÷ 整份报告里**同类树**的最大自身耗时。查询树、聚合树、collector 树各算各的,不合并(文档说 collector 与查询相互独立);分片行用该分片根查询耗时 ÷ 最大分片。`max_self_ns` 在解析时算好随报告保存,UI 不重算。
- **百分比**(只在详情面板里显示):节点总耗时 ÷ 同一棵树根的总耗时。
- `ProfileReport` 提供 `has_timings()`:所有节点都没有 `time_in_nanos` 时为假,视图改为只显示结构并在提示条说明(参考 blanco 的同名判断)。
- 分片累计时间 = 各分片根查询耗时之和。显示时标注"cumulative, not wall-clock"。
- `time_in_nanos` 缺失的节点按 0 处理并在详情里标注"no timing reported",不丢节点。
- 6.x 以前的 `time`(毫秒)字段不处理。支持范围是 7.x、8.x(PRD G5),9.x 有样本再说。

### 5.3 不阻塞 UI

- 解析放进现有 `dispatch()` 里的 `cx.background_spawn`(与 `parse_hits` 同一处),完成后一并回到 UI 线程。
- 大 profile(几十个分片、深树)按需展开:树节点只在展开时才创建 UI 项。

## 6. 界面落点(`es-deck`)

- `View` 增加 `Explain`、`Profile` 两个值;`render_response` 里按"响应是否解析出对应报告"决定页签是否出现,图标走现有 `ExtraIcons` 的登记方式(图标是否在默认包里,实现时核对)。
- 新模块 `profile_view.rs`(Profile 的分片列表、树、详情)与 `explain_view.rs`(重写结果、`ScoreExplanation` 树),按能力分模块,不建全局 `views/`。命中详情里的 `Explanation` 区复用 `explain_view` 的树。
- `Console` 状态增加:`profile: Option<ProfileReport>`、`explain: Option<ExplainReport>`、当前所选分片与节点。每次 `dispatch` 完成时整体替换,和 `parsed`/`tree` 一致。
- 工具栏拆分按钮用 GPUI Kit 现有的按钮与菜单组件,调用经 `ui_adapter`(如果当前代码里还没有这一层,沿用 `Console` 现有写法,并在汇报里写明)。
- 配色:热力填充用主题里的 token,不写死色值;最热的行用强调色,不用红绿语义,避免被读成"错误"。
- 无障碍:树节点带文本名称(如"TermQuery user:alice, self 3.2 ms, total 5.1 ms, 41%"),热力只是视觉辅助,信息不能只靠颜色传达;键盘可展开收起。

## 7. 架构落点

约束:`es-client` / `es-dsl-core` 不依赖 UI;GPUI 类型只在 `es-deck`;补全逻辑不动。

- **`es-client`**(新增,纯函数,可表驱动单测):
  - `inspect.rs`:`derive_explain(&Request) -> Result<Request, Refusal>`、`derive_explain_scores`、`derive_profile`、守卫 `can_explain / can_profile`;`Refusal` 用 `thiserror`。
  - `profile.rs`:`parse_profile(&str) -> Option<ProfileReport>` 与自身耗时/占比计算。
  - `explain.rs`:`parse_validate(&str)`、`parse_explanation(&Value)`。
  - `hits.rs`:`Hits` 增加可选的每行 `_explanation`。
- **`es-deck`**:`profile_view.rs`、`explain_view.rs`、`console.rs` 里的命令、拆分按钮、`View` 与状态字段。
- **不改**:`es-dsl-core`(守卫和派生都依赖 `Request`,放在 `es-client`)、`safety.rs`、LSP、补全。

## 8. 提交顺序(一个提交只做一件事)

1. `es-client`:`inspect.rs` 的派生与守卫 + 测试(不接 UI)。
2. `es-client`:`profile.rs`、`explain.rs` 的解析与计算 + 测试,fixture 来自官方文档的响应示例。
3. `es-deck`:Explain(重写)命令、`Explain` 视图。
4. `es-deck`:Profile 命令、`Profile` 视图。
5. `es-deck`:`Explain scores` 与行详情的 `Explanation` 区。
6. `es-deck`:粘贴 profile JSON。
7. 文档:把 §12 核对出的实测结论回填。

## 9. 测试

- **单测(表驱动)**:`输入请求文本 → 期望派生请求`(含:无 body、body 已有 `profile`、非法 JSON、`_msearch`、带索引与不带索引、保留键序);`响应文本 → 期望的树、自身耗时、占比`。
- **fixture**:官方文档里的 profile 与 explain 示例响应原样入库,不手编。真实集群的样本在步骤 2 之前用 Docker(7.x、8.x 各一)抓取后补入。
- **属性测试**:对任意 JSON 值和任意被截断的 JSON 调用 `parse_profile` / `parse_validate`,不得 panic,也不得把缺字段当成错误吐出。
- **UI(无头)**:点 Profile 后页签出现且默认选中;在 body 里手写 `profile: true` 后 Send 同样出现;非 `_search` 请求下按钮置灰;切分片时树更新;快速连点只采用最后一次结果。
- **集群集成测试**(feature `it-cluster`,默认不跑):7.x 与 8.x 各跑 `_validate` 重写、`explain: true`、`profile: true`,断言能解析且树非空。

## 10. 决定记录(2026-12-03,均按推荐方案确认)

1. **范围**:纳入;PRD 5.10 已同步。
2. **历史**:派生请求按实际发送的内容记录,不带标记(§4.7)。
3. **Explain 的含义**:重写(`_validate`)+ 命中打分解释(`explain: true`);`_explain/{id}` 只在用户自己写了这个请求时渲染,不单独做按钮。
4. **入口形态**:Send 拆分按钮,下拉放 `Explain` / `Profile`,同时进菜单和右键菜单。
5. **快捷键**:v1 不绑。
6. **热力的分母**:整份报告里同类树的最大自身耗时(§5.2);详情面板另显示节点占树根的百分比。
7. **多索引或通配路径的 Explain**:`_validate` 每个分片各出一条,文本相同的合并成一行并显示分片数(§4.2)。
8. **粘贴 profile JSON**:做,排在最后一步(§8 第 6 步)。
9. **版本范围**:7.x、8.x;9.x 有样本再说。
10. **Profile 的入口改为请求工具条上的开关**(2026-12-15,产品提出,取代第 4 条中 Profile 的部分):Run、Format 旁有一个常驻的开关按钮 `Profile`,按下表示此后的 Run 对 `_search` 请求加 `profile: true` 发送;同一命令也在 Request 菜单里,带勾选标记。开关只影响发出去的副本,不改编辑器文本;不是 `_search` 的请求照常发送;请求体不是 JSON 对象时不发送并提示。开关打开时,带 profile 的响应默认进入 `Profile` 视图;开关关闭时,响应里只要有 `profile`(例如用户手写了 `profile: true`)仍会出现该页签,但不自动切换。开关按会话保存,启动时关闭,不进命令面板、不绑快捷键。热力条宽度 = 节点自身耗时 ÷ 同类树最大自身耗时(§4.4 原写"强度",实现为宽度,与参考截图一致)。第 4 条中 Explain 的部分不变。

后续变更若影响以上任何一条,先改这一节再改代码。

## 11. 未验证

- 没有读 Kibana Search Profiler 的源码;自身耗时、热力、百分比是本设计自己的定义。
- blanco 的 Explain 界面代码(`editor/render.rs`、`query_execution.rs`)没读;BarSQL 的热力、阈值和界面结构来自子代理转述,我没有亲自打开 `plan_tree.rs`、`plan_view.rs`;BarSQL 的"写操作回滚"只见于其文档。
- 第二张截图是 BarSQL 只是按功能描述推断的。
- Validate API 认哪些 URL 参数、`all_shards` 下 `explanations[]` 的确切形状、`_search` 的 `explain` 能否用 URL 参数:都没对照 spec 或集群。
- Profile 各部分(fetch、dfs、rescore)在 7.x / 8.x 的字段差异:官方页面没写版本,待实测。
- 热力用背景填充实现,没有渲染过(`Progress` 组件也只读了源码);拆分按钮、树、热力的实际观感、窄窗口下隐藏详情面板的阈值、三平台表现都未验证。
- Profile 对 `_msearch`、`_async_search`、scroll、跨集群请求的行为:文档没写,v1 不支持。

## 12. 实现前核对清单

写对应步骤(§8)之前先核对,结论回填到本节或 `docs/research-log.md`:

| 步骤 | 要核对的 | 方式 |
|---|---|---|
| 1 | Validate API 认哪些 URL 参数;`_validate/query` 的 body 是否只认 `query` | 读 `elasticsearch-specification` 的 `indices.validate_query` 端点,不手写参数表 |
| 1 | `_search` 的 `explain` 能否用 URL 参数(本设计只用 body 里的键) | 同上,读 `search` 端点 |
| 2 | 7.x 与 8.x 的 profile、validate、explain 真实响应样本 | Docker 起 7.x、8.x 各一个,抓样本入 `tests/` fixture(feature `it-cluster`) |
| 2 | fetch、dfs、rescore 在两个版本里是否出现 | 同上 |
| 3、4 | `TreeState` 的键盘操作;树行里能否放自定义内容与背景填充 | 读 `gpui-component` 0.12.0 源码 |
| 3、4 | 需要的图标是否在默认图标包里,否则登记到 `ExtraIcons` | 读 `default-icons.txt` 与 `assets.rs` |
| 4 | 热力不透明度、窄窗口阈值 | 无头渲染后看截图再定;不能渲染的在汇报里写"未验证" |

## 13. 实现状态

未开始。上面所有条目都是设计,没有代码、没有测试、没有渲染过。
11. **Explain 实现为开关,只做打分解释**(2026-12-15,产品提出):工具条上与 Profile 同形态的 `Explain` 开关(中文「评分解释」),按下后每次 Run 对 `_search` 加 `"explain": true` 发送;只改发出的副本,不是 `_search` 照常发送,body 不是 JSON 对象时不发送并提示;按会话保存,启动时关闭;同命令在 Request 菜单里带勾选。命中表多一列 `_explanation`(解释根值,带 `sort` 时 `_score` 为 null,这一列就是得分);响应区多一个 `Scores` 页签(左命中列表、右评分树),开关打开时自动选中;行详情面板里也有评分树。页签顺序:Table / Tree / JSON 在前,Scores、Profile 在后。**重写(`_validate/query`)不做**:本条原先的 `Validate` 按钮是未经产品要求加的,已移除;§4.2 的设计仍保留,有需求再做。
12. **取消 Explain 重写(`_validate/query`)**(2026-12-15,产品决定):PRD X1 不做。上文 §4.2、§5 的重写视图与按钮、`parse_validate` 和对应集成测试均作废,不再实现;Explain 只保留第 11 条的打分解释。
