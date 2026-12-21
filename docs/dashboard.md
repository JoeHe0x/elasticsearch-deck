# Dashboard 与顶层导航设计

> 命名:界面与本文档使用 **Dashboard**;代码里的模块名、`Page::Monitoring`、`ShowMonitoring` action 与 PRD 5.11 的条目仍沿用 Monitoring(见 §4.1)。

日期:2026-12-03(真实窗口验证补充于 2026-12-04;Dashboard 扩充与 Argus 式指标带见 §15)。状态:**范围与优先级已按推荐方案确认;`es-client` 解析、rail/`Page`、Dashboard 页骨架、快 tick、曲线网格、节点表、索引表与慢 tick、7.x / 8.x 真实响应 fixture 与 `it-cluster` 测试已实现;真实窗口交互已验证(见 §14);指标带、延迟曲线与新增指标已实现并通过无头测试;详情页的头部排版与紧凑化改版已完成,并在 1280×801 真实窗口复核(§16.9、§16.10);本地历史已实现(§16.11),应用内告警已实现(§16.16);真实大集群仍未测试。**
依据:Elasticsearch 官方 `elasticsearch-specification`(逐文件核对,见 §3.1)、Elastic 官方 Stack Monitoring 文档(2026-12-03 读取)、Argus 仓库 README 与 `src-gpui/src/frontend/layout.rs` / `docs/design/charts.md`、本仓库 `es-client` / `es-deck` 现有代码、GPUI Kit `=0.12.0` 本地源码。凡标【未验证】的条目没有对照真实集群或实际渲染确认。

## 1. 目标与非目标

目标:

- 在应用里提供一个**只读的集群实时总览**:打开就能看到健康状态、节点压力、索引与搜索吞吐,以及节点/索引两张表。
- 入口是新的左侧 48px 图标栏(`Dashboard`),与 Console / History / Settings 并列;不改变现有 Tab 与左树的职责。
- 采样和解析全部离开 UI 线程;离开 Dashboard 页或暂停时停止采样,窗口在后台或最小化时继续。
- 失败可解释:某个接口 403、超时或 5xx 时,其他面板继续工作,并标出失败原因和数据的最后时间。

非目标(本期不做):

- 不做 Kibana Stack Monitoring 的等价物:不安装/读取 Metricbeat 或 Agent,不读取 `.monitoring-*` 索引,不做告警、日志、长期存储和跨重启历史。
- 不做集群运维:不关闭/删除索引,不重分配分片,不改副本,不执行任何写请求。
- 不做节点/索引下钻详情、分片恢复明细、自定义仪表盘、拖拽面板、ES|QL 查询。
- 不做多集群同屏;只监控当前连接。
- 不做遥测或数据上传。

## 2. 现状(读代码得出,未运行)

- `Console` 目前就是整个窗口的外壳:`render`(`console.rs:4381`)画标题栏、左侧资源树、顶部 Tab、编辑器/响应区和状态栏。左侧还没有独立图标栏。
- 连接切换在标题栏的 `render_connection_switcher`(`console.rs:3352`);History 与 Settings 目前都是 `open_dialog`(`show_history` `console.rs:2617`、`settings.rs`),不是独立页面。
- 已有后台轮询的现成模式:`self.refresh = Some(cx.spawn(...))`(`console.rs:2964`),循环里用 `cx.background_executor().timer(REFRESH_EVERY)`;没有活动窗口时跳过采样(`cx.active_window().is_none()`)。任务被替换或丢弃即停止。
- `es_client::Client::send` 返回 `Task<Response>`;`es-client/src/lib.rs` 顶部文档写明**丢弃 `Task` 或 `abort()` 会取消在途请求**。请求超时来自连接配置(`Config.timeout`,默认 30 秒)。
- `es-client` 已有 `ClusterMeta` 的 mapping/索引缓存和 `catalog` 的节点/任务解析,但没有集群健康、节点统计或索引统计的解析。
- `es-deck` 的表格有两种用法:`HitsTable` 基于 `TableState`(`hits_table.rs`),左树基于 `List`(`targets.rs`)。都还没有用于监控数据。
- 仓库目前**没有任何图表使用**;GPUI Kit 的 `chart` 模块尚未在本项目渲染过。

## 3. 调研结论(CLAUDE.md "调研优先")

按 仓库已有 → GPUI Kit → 官方/标准 → 第三方 crate → 手写 的顺序:

| 需要 | 选择 | 理由 |
|---|---|---|
| HTTP、认证、TLS、超时、取消 | 仓库已有 `es_client::Client::send` | 直接复用,不新增网络层 |
| 轮询节奏与停止 | 仓库已有 `cx.spawn` + `background_executor().timer` 模式 | 与 `ClusterMeta` 刷新循环一致 |
| 页面导航 | GPUI Kit `sidebar` 的图标折叠模式 | 0.12.0 自带,不手写导航组件(§3.4) |
| 曲线 | GPUI Kit `chart::{LineChart, AreaChart}` | 已有折线/面积图、坐标轴、网格、tooltip、`reference_line`、无障碍标签(§3.4)【未渲染】 |
| 表格 | GPUI Kit `TableState` / `DataTable` | 仓库已用;为节点/索引各写一个最小 delegate,不复用 `HitsTable`(模型不同) |
| 健康、节点、索引数据 | Elasticsearch 官方 REST API,字段以 `elasticsearch-specification` 为准 | 不手写指标表,不依赖 `_cat`(§3.1) |
| 解析 | `serde_json::Value` 手写最小结构 | 前几级没有现成的、容忍字段缺失的 ES 监控解析;这是唯一手写的部分 |
| 参考产品 | Kibana Stack Monitoring(文档)、Argus(GPUI Kit) | 借信息架构与外壳;不复制实现(§3.2、§3.3) |

不新增 Rust 依赖。

### 3.1 Elasticsearch 侧(官方 spec)

逐文件核对自 `elastic/elasticsearch-specification`(2026-12-03 通过 GitHub API 读取):

| 接口 | 用途 | 权限 | 说明 |
|---|---|---|---|
| `GET /_cluster/health` | 集群健康、节点数、分片计数、待处理任务 | 集群 `monitor` / `manage` | `@availability stack since=1.3.0 stability=stable`;`level` 枚举为 `cluster / indices / shards` |
| `GET /_nodes/stats/{metric}` | 每节点 CPU、JVM、磁盘、索引/搜索计数、线程池 | 集群 `monitor` / `manage` | 指标路径如 `os,jvm,fs,indices,thread_pool`;默认 `level=node`(不返回逐索引明细) |
| `GET /_stats/{metric}` | 索引级文档数、存储、索引/搜索计数 | 索引 `monitor` | 稳定;支持 `level=cluster / indices / shards`,默认索引级 |
| `GET /_cluster/health?level=indices` | 每个索引的健康状态 | 集群 `monitor` / `manage` | 与 `_stats` 按索引名合并成索引表 |

不使用 `GET /_cat/*`。`CatIndicesRequest.ts` 的文档原文:

> CAT APIs are only intended for human consumption using the command line or Kibana console. They are not intended for use by applications.

本设计需要的字段(均为可选,缺了就不显示;实现前按 spec 再核一遍):

- 健康:官方示例(`specification/cluster/health/examples/response/ClusterHealthResponseExample1.yaml`)包含 `status`、`number_of_nodes`、`number_of_data_nodes`、`active_primary_shards`、`active_shards`、`relocating_shards`、`initializing_shards`、`unassigned_shards`、`delayed_unassigned_shards`、`number_of_pending_tasks`、`active_shards_percent_as_number`。
- 节点:`nodes.<id>.name`、`.roles`、`.os.cpu.percent`、`.os.cpu.load_average`、`.jvm.mem.heap_used_percent`、`.jvm.mem.heap_used_in_bytes`、`.jvm.mem.heap_max_in_bytes`、`.fs.total.total_in_bytes`、`.fs.total.available_in_bytes`、`.indices.indexing.index_total`、`.indices.search.query_total`、`.thread_pool.<pool>.rejected`(`Cpu` / `JvmMemoryStats` / `FileSystemTotal` / `ShardStats` 类型)。
- 索引:`_stats` 的 `indices.<name>.total.docs.count`、`.total.store.size_in_bytes`、`.total.indexing.index_total`、`.total.search.query_total`,集群合计读 `_all.total.*`。

版本与可用性:

- spec 把 `cluster.health`、`cluster.stats`、`indices.stats` 标为 `stack stability=stable`;`nodes.stats` 也是 `stack stability=stable`。支持范围仍按 PRD G5:7.x / 8.x。
- 部分接口的 `@availability serverless ... visibility=private`;Elastic Cloud Serverless 与部分托管服务可能限制 `_nodes/stats` 或返回不同字段。【未验证】
- 7.x 与 8.x 的实际响应字段差异没有对照真实集群,见 §11、§12。

### 3.2 Kibana Stack Monitoring(文档,非源码)

Elastic 官方文档(2026-12-03 读取)描述的信息架构:

- **Cluster Overview**:当前集群统计、搜索与索引性能曲线、正在恢复的分片表;需要关注的问题用黄/红标出。
- **Nodes**:所有节点状态;点节点名进入该节点的高层统计,Advanced 视图再加内存与 GC。
- **Indices**:集群搜索结果与索引指标,加所有索引的表;点索引名进入索引详情,Advanced 视图再加内存统计。

它和本设计的根本差异:

| | Kibana Stack Monitoring | 本设计 |
|---|---|---|
| 数据来源 | Metricbeat / Elastic Agent,或旧式 internal collection,写入监控索引 | 直接调用当前集群的 `_cluster/health`、`_nodes/stats`、`_stats` |
| 历史 | 取决于监控索引的数据流与保留策略,可回看 App 启动前的数据 | 只保留本进程内一个短时间窗,App 启动前的数据无法补回 |
| 告警/日志 | 有 | 没有 |
| 依赖 | 需要先配置监控采集,通常还需要 Kibana | 只依赖当前连接,打开即用 |

**采纳**:总览的层次(健康 → 吞吐曲线 → 节点/索引表)和"有问题用黄/红"的表达。
**不采纳**:Agent/Metricbeat、监控索引、告警、日志、长期历史、节点/索引详细页——都超出本期范围。

### 3.3 Argus(GPUI Kit 参考,AGPL-3.0-or-later)

Argus(`Ray-lea/Argus`)是 Rust + GPUI Kit 的 Windows 任务管理器,界面与我们的技术栈一致。以下来自其 README、`src-gpui/src/frontend/layout.rs` 与 `docs/design/charts.md`(2026-12-03 读取),**没有运行其程序**。

**采纳**:

- 左侧导航的尺寸与行为:展开 184px,收起 48px;拖动范围 150–320px;`Ctrl+1..9` 切换页面。
- 窄窗口时页面栏分级折叠(标签名 → 只留图标 → 控件换行),而不是把内容挤坏。
- 页面 = 外壳导航 + 内容;选中项用元素自身的表面表示,加键盘焦点与无障碍名。
- 深色/浅色都跟随主题 token,不写死颜色。

**不采纳**:

- Argus 的曲线是自研栅格化管线:`docs/design/charts.md` 描述纹理缓存、60 Hz 重绘、局部刷新、显存额度等。ES 监控默认 5 秒采样一次,不需要这套系统;用 GPUI Kit 的图表组件即可。照搬会把一个小功能变成一个图形子系统。
- 它的 Mica、窗口材质、每页自定义 caption 等是 Windows 任务管理器的产品选择,不是本项目的必要项。

**许可证**:Argus 是 **AGPL-3.0-or-later**,本仓库是 `MIT OR Apache-2.0`。这里只参考布局比例、快捷键和信息架构,**不复制代码、常量、文案或资源**。

### 3.4 GPUI Kit 0.12.0 组件(读本地源码)

- `gpui_component::sidebar`:提供 `Sidebar`、`SidebarCollapsible::{Icon, Offcanvas, None}`、`SidebarMenu` / `SidebarMenuItem`(`icon`、`active`、`accessibility_label`、`on_click`)、`header` / `footer`。`SidebarCollapsible::Icon` 收起后是 48px,正好是目标形态。
- `gpui_component::chart`:`LineChart`、`AreaChart`、`BarChart`、`PieChart`、`RadarChart` 等。`LineChart` 有 `x` / `y`、`stroke`、`natural` / `linear` / `step_after`、`grid`、`y_axis`、`y_domain`、`reference_line`、`tooltip_title` / `tooltip_value`、`interactive`、`accessibility_label`。`AreaChart` / `BarChart` 同样有 tooltip、轴和网格。
- 图表组件在本仓库**从未使用或渲染过**;空数据、单点、300 点、窄窗口和高 DPI 下的表现需要在原型里确认。

## 4. 行为

### 4.1 入口与顶层导航

- 窗口最左侧加 48px 图标栏(固定在标题栏下方、横跨内容区高度),元素:

  | 位置 | 项 | 行为 |
  |---|---|---|
  | 上 | Console(图标 Database) | 切到现有编辑器/响应界面;选中态 |
  | 上 | Dashboard(图标 LayoutDashboard) | 切到本设计的页面;选中态 |
  | 下 | History | 打开现有 History 对话框 |
  | 下 | Settings | 打开现有 Settings 对话框 |

- 界面与本文档统一称 Dashboard;代码里的模块名、`Page::Monitoring`、`ShowMonitoring` 与 PRD 5.11 条目仍称 Monitoring。改名只影响展示文案,不改功能范围。

- History / Settings 首版仍是对话框,不改成页面;rail 只负责打开它们,不显示持久选中态。这样改动最小,也不需要把两个现有界面拆成页面。
- 快捷键:`Ctrl/Cmd+1` Console、`Ctrl/Cmd+2` Dashboard、`Ctrl/Cmd+3` History、`Ctrl/Cmd+4` Settings。键位常量沿用 `console.rs` 现有的 `cfg` 方式(macOS 用 `cmd-`,其他平台用 `ctrl-`)。
- 每个按钮必须有 tooltip 和 `accessibility_label`;只靠图标的按钮不能没有名字。选中态用元素自身表面(填充/更粗前景),不要只靠前缘竖条。
- **实现选择**:优先用 GPUI Kit 的 `Sidebar`(`collapsible(Icon)` + `collapsed(true)`)。如果它的内边距、背景或拖拽区与现有"岛屿"布局冲突,退回"48px 的 `v_flex` + 语义化 `Button`";不允许用可点击 `div` 拼。两种做法都先在原型里渲染对比。
- Tab 仍然是 Console 页内部的文档切换;Data Browser 仍然是 Tab。rail 改变的是页面,不改变 Tab。

### 4.2 页面布局

```
┌ rail ┬ 标题栏(连接 + 当前页眉) ─────────────────────────────┐
│      ├ Dashboard 页头: [采样间隔 ▾] [暂停] [刷新] 最后更新 ────┤
│      ├ 健康带: [GREEN] 节点 · 分片 · 活跃% · 未分配 · 文档 · 存储│
│      ├ 指标带: CPU | JVM 堆 | 磁盘 | 索引/秒 | 搜索/秒          │
│      ├ 延迟曲线: 索引延迟 | 搜索延迟(带坐标轴)                  │
│      ├ 节点表: 名称 | 角色 | CPU | Load | 堆 | 磁盘 | GC | 拒绝  │
│      │         | 索引/秒 | 搜索/秒                              │
│      └ 索引表: 名称 | 健康 | 文档 | 存储 | 搜索/秒 | 索引/秒 | 分片│
└────────────────────────────────────────────────────────────────┘
```

- 指标带是五张等宽卡片,圆点 + 名称 + 量程、大数字 + 单位、一行次要读数、无坐标轴的面积 sparkline;构成参考 Argus,细节见 §15。
- 延迟曲线保留坐标轴,与指标带共用右侧窗口选择(1 / 5 / 15 / 30 / 60 分钟)。

- 页头右端显示最后一次成功采样的相对时间(如"Updated 12s ago");超过两个采样间隔没有成功数据时改成"Stale · updated …",不用红色装饰整个页面。选择相对时间而不是 `HH:MM:SS`,是为了不引入时区/时间格式化依赖,并与 History 的年龄标签保持一致(见 §10-11)。
- 健康带的状态同时用颜色和文字;`green / yellow / red` 之外必须有 `unknown`,不能把解析失败当成 green。
- 曲线网格宽时两列、窄时一列;每张图标题写明指标与聚合方式(例如 "CPU (max node)"、"Indexing (sum)")。
- 节点表与索引表各自滚动;索引表带过滤框(按名称);列宽按内容,数字右对齐。
- 窄窗口先隐藏次要列(角色、主/副分片),再允许横向滚动;不隐藏健康状态和未分配分片。

### 4.3 采样与生命周期

- **启动条件**:已连接 + 当前页是 Dashboard,且未暂停。窗口焦点、可见性和最小化都不影响采样,所以后台运行和关闭到托盘期间仍会写入本地历史。Windows 上关闭窗口按钮隐藏到系统托盘(与 Argus 一致),不退出进程;点托盘图标恢复窗口,右键菜单的 Quit 或应用菜单的 Quit(macOS 也可 Cmd+Q)才真正退出。macOS/Linux 关闭时仍是最小化。
- **节奏**:
  - 快 tick,默认 5 秒:`GET /_cluster/health` 与 `GET /_nodes/stats/os,jvm,fs,indices,thread_pool`。两者可并行;一个失败不影响另一个。
  - 慢 tick,默认 30 秒:`GET /_stats/docs,store,indexing,search,merge,refresh,flush,segments` 与 `GET /_cluster/health?level=indices&filter_path=indices`,用于索引表和集群合计。
- 采样间隔可选 2 / 5 / 10 / 30 秒,默认 5;慢 tick = 6 个快 tick(2 秒时是 12 秒,索引表会更慢,可接受)。改动间隔或恢复采样后立即采一次。
- 同一接口不重叠:上一次还没返回时,下一次 tick 跳过该接口,不排队。慢请求不会拖出多个在途请求。
- 暂停或切页:停止计时,并丢弃在途任务(丢弃 `Task` 即取消,见 `es-client/src/lib.rs` 顶部文档)。窗口失焦或最小化不停止。回到页面时立刻采一次。
- 切换连接:清空全部样本与错误状态,重新开始;不同连接的数据不混在一条曲线里。
- 请求失败:
  - `403` / `401`:不是瞬态,停用该接口并显示所需权限(集群 `monitor`;索引表另需索引 `monitor`),不逐秒重试;用户可点"重试"。
  - 超时 / 5xx / 网络错误:保留上次成功数据,标出"数据已过期",下个 tick 自动重试。
  - 部分失败:每个面板独立显示错误;成功的面板照常更新。
- 解析全部在后台任务里;回到 UI 线程只拷贝一个 `Sample` / `IndexRow` 快照并 `cx.notify()`。

### 4.4 数据窗口与内存

- 内存里保留一个环形缓冲:按时间保留最宽窗口(1 小时)再加 30 秒,点数随采样间隔变化(默认 5 秒约 720 点),另有 2000 点硬上限;曲线默认显示最近 5 分钟,可切换 1 / 5 / 15 / 30 / 60 分钟。
- 环形缓冲(`VecDeque`),超过上限丢最旧点;不随运行时间增长。
- 不落盘、不跨重启;不保存原始响应体;只保留最近一次成功样本、每个接口的最后错误文本和最后成功时间。
- 索引表不进入环形缓冲,只保留最近一次慢 tick 的结果与时间。

### 4.5 只读、安全与隐私

- Dashboard 只构造 GET 请求;不经过危险确认,不受连接只读模式影响。
- 不执行用户输入的任意请求,不新增写路径;代码里固定的 4 个路径必须有测试证明。
- 不记录凭据、完整 URL 或 `Authorization`;错误原因沿用 `es_client::Error::reason()` 的处理(其 `Http` 错误已去掉 URL)。
- 不引入遥测;监控数据不上传。

### 4.6 空态与错误态

| 场景 | 显示 |
|---|---|
| 未连接 | 与 Console 未连接态一致的连接 CTA,不轮询 |
| 首次加载 | 骨架/加载态,不显示 0 值假装已就绪 |
| 无权限(403/401) | 说明需要的权限与失败的接口;其他接口的数据照常显示 |
| 部分接口失败 | 该面板显示原因与最后成功时间;其他面板正常 |
| 集群不可达 | 与现有 `online` 状态一致的断开提示;曲线标为过期 |
| 集群为空(无索引) | 节点/健康正常,索引表显示"没有索引" |

## 5. 数据模型与解析(`es-client`,无 UI 依赖)

### 5.1 类型

输入是响应体 `&str`,输出是纯数据;所有可能缺失的字段用 `Option`,不把缺失当成 0。

```rust
pub enum HealthStatus { Green, Yellow, Red, Unknown }

pub struct HealthSample {
    pub status: HealthStatus,
    pub nodes: Option<u32>,
    pub data_nodes: Option<u32>,
    pub active_primary_shards: Option<u32>,
    pub active_shards: Option<u32>,
    pub relocating_shards: Option<u32>,
    pub initializing_shards: Option<u32>,
    pub unassigned_shards: Option<u32>,
    pub pending_tasks: Option<u32>,
    pub active_shards_percent: Option<f64>,
}

pub struct NodeSample {
    pub id: String,
    pub name: Option<String>,
    pub roles: Vec<String>,
    pub cpu_percent: Option<f64>,
    pub load_average: Option<f64>,      // 1m, 若存在
    pub heap_percent: Option<f64>,
    pub heap_used_bytes: Option<u64>,
    pub heap_max_bytes: Option<u64>,
    pub disk_total_bytes: Option<u64>,
    pub disk_available_bytes: Option<u64>,
    pub indexing_total: Option<u64>,    // 累计计数,用于算速率
    pub search_total: Option<u64>,      // 累计计数
    pub rejected_total: Option<u64>,    // 线程池 rejected 之和
}

pub struct ClusterSample {
    pub at: SystemTime,
    pub health: HealthSample,
    pub nodes: Vec<NodeSample>,
}

pub struct IndexStatsRow {
    pub name: String,
    pub docs: Option<u64>,
    pub store_bytes: Option<u64>,
}

pub struct IndexHealth {
    pub status: HealthStatus,
    pub primary_shards: Option<u32>,
    pub replica_shards: Option<u32>,
}

pub struct IndexRow {
    pub name: String,
    pub health: HealthStatus,
    pub docs: Option<u64>,
    pub store_bytes: Option<u64>,
    pub primary_shards: Option<u32>,
    pub replica_shards: Option<u32>,
}

pub struct Rates {
    pub indexing_per_sec: Option<f64>,
    pub search_per_sec: Option<f64>,
}
```

辅助方法:

- `NodeSample::heap_used_percent()`:优先用 ES 报的百分比,缺失时用 `heap_used_in_bytes / heap_max_in_bytes`。
- `NodeSample::disk_used_percent()`:`(total - available) / total`;total 为 0 或缺失时返回 `None`。
- `max_cpu_percent()` / `max_heap_used_percent()` / `max_disk_used_percent()`:取所有节点里的最大值,忽略缺失与非有限值。

纯函数:

- `health_request()` / `nodes_request()` / `stats_request()` / `index_health_request()`,固定路径与参数,表驱动测试。
- `parse_health(&str) -> Option<HealthSample>`
- `parse_nodes_stats(&str) -> Vec<NodeSample>`
- `parse_indices_stats(&str) -> Vec<IndexStatsRow>`
- `parse_index_health(&str) -> HashMap<String, IndexHealth>`
- `merge_indices(stats, health) -> Vec<IndexRow>`(两个慢接口各自失败时仍能显示另一边)
- `rates(prev: &[NodeSample], cur: &[NodeSample], elapsed: Duration) -> Rates`

### 5.2 计算

- **百分比取最差节点,吞吐取总和**:
  - CPU、JVM 堆、磁盘使用率画的是 `max(node)`。监控关心"有没有节点接近上限",平均值会掩盖单点压力。
  - 索引/搜索速率画的是所有节点 `sum(delta) / 实际经过秒数`。
- **磁盘使用率** = `(total_in_bytes - available_in_bytes) / total_in_bytes`;任一缺失就不显示该节点的磁盘百分比。
- **速率按节点先算差再求和**:
  - 每个节点的累计计数先做 `saturating_sub(prev)`;计数下降说明节点重启或计数器被重置,该节点的增量为 0,曲线不出现负值。
  - 节点在两次采样之间加入/离开只影响它自己的差值,不会让集群总和跳变。
  - 时间差用两个样本的实际墙钟差,不是名义采样间隔;暂停期间的计数增量会摊到整个空档,不会把它当成一个采样间隔的突发。
- **健康百分比**直接读 `active_shards_percent_as_number`;缺失时用 `active_shards / (active_shards + unassigned_shards)` 估算并标注为估算。是否值得做估算待确认(§10-5)。
- 索引表按名称合并 `_stats` 与 `_cluster/health?level=indices`;只在一边出现的索引也要显示,缺的列留空。

### 5.3 解析规则

- 只用到的字段才读;未知键忽略,多字段不影响,少字段不失败。
- 数字可能是整数或浮点;接受的字段统一转成 `f64` / `u64`,类型不对就当缺失。
- `status` 只认 `green / yellow / red`,其他字符串归为 `Unknown`。
- `nodes` 缺失或为空:节点表显示空态,健康带照常显示。
- 解析不得 panic;属性测试覆盖任意 JSON 值和被截断的前缀。
- **不手写指标全表**:只维护本设计用到的路径;其余字段不解析、不展示。

### 5.4 不阻塞 UI

- 网络与解析都在 `cx.background_spawn` 里;UI 线程只接收已经算好的 `ClusterSample` / `Vec<IndexRow>`。
- 大型响应(数千节点/索引)在后台解析;若实测耗时明显,再考虑 `filter_path` 或分页(§10-7)。

## 6. 界面落点(`es-deck`)

### 6.1 模块

- 新模块 `navigation.rs`:`Page::{Console, Monitoring}`、rail 渲染、快捷键 Action、选中态。`Console` 持有当前 `Page`。
- 新模块 `monitoring.rs`:页面状态与渲染。
  - `Monitoring` 持有一个 `VecDeque<ClusterSample>`、最近的 `Vec<IndexRow>`、每个接口的状态(`Ok { at } / Failed { reason, at }`)、采样间隔、暂停标志、当前 `Task`。
  - 连接建立时由 `Console` 创建/启动;断开时清空。`Client` 克隆给后台任务使用。
- 不改 `es-dsl-core`、LSP、补全、`safety.rs`。
- GPUI 类型只出现在 `es-deck`;`es-client` 保持无 UI。

### 6.2 根布局

`Console::render`(`console.rs:4381`)的根 `div` 改成:

```
title bar
h_flex {
    navigation rail (48px)
    flex_1 { 现有 body: 左树 + Tab/编辑器/响应,或 Dashboard 页面 }
}
status bar
```

- 标题栏与状态栏仍横跨整个窗口;rail 只在内容区左侧。
- Console 页保持现有布局;Dashboard 页不显示左树与 Tab,直接渲染页面内容。
- 切换页面不销毁 Console 的编辑器状态,只是不渲染。

### 6.3 图表

- 每张图一个 `LineChart` / `AreaChart`;x 用样本的 wall clock 时间,y 用算好的值。
- `interactive(true)` + `tooltip_title` / `tooltip_value`,悬停显示时间和值;`accessibility_label` 写明"CPU,最近 5 分钟,最高 73%"。
- 空数据与单点:显示空态/单点,不画假曲线;`y_domain` 固定 0–100 用于百分比图,吞吐图自动量程。
- 颜色用主题 token;错误/黄色/红色只用于健康语义,不用于普通曲线装饰。

### 6.4 表格

- 节点表与索引表各自用 `TableState` + 新的 `TableDelegate`(不复用 `HitsTable`)。
- 节点表默认按名称排序;索引表默认按存储大小降序。是否提供点击排序见 §10-6。
- 索引表过滤框只过滤已拿到的行,不发新请求(MVP);大集群下先限制显示行数或虚拟滚动。
- 行不使用悬停才出现的操作:Dashboard 不提供任何写操作。

### 6.5 无障碍与键盘

- rail 按钮:tooltip + `accessibility_label` + 键盘可达;选中态有语义。
- 图表:不只用颜色传达,标签里带指标名、窗口和当前值。
- 表头、行、空态可被屏幕阅读器读到;健康状态用文字,不只靠颜色。
- `Ctrl/Cmd+1..4` 不抢编辑器的按键;只在全局绑定,和现有绑定冲突时先核对(实现前按 `bind_keys` 的现有清单检查)。

## 7. 架构落点

依赖方向不变:`es-deck → es-client`。

- **`es-client/src/monitoring.rs`**:请求构造、响应解析、速率计算。纯函数,可表驱动单测,不触网、不依赖 UI。
- **`es-deck/src/navigation.rs`**:rail 与页面枚举。
- **`es-deck/src/monitoring.rs`**:采样循环、页面状态与渲染。
- **`es-deck/src/console.rs`**:只加"当前页"和 rail 的挂载点,不把监控逻辑塞进这个已经很大的文件。
- 不新增 crate;不新增 feature;不改存储格式。

## 8. 提交顺序(一个提交只做一件事)

1. `es-client`:`monitoring.rs` 的请求构造、解析、速率计算 + 表驱动/属性测试(不接 UI)。**已完成 2026-12-03。**
2. `es-deck`:rail、`Page` 枚举、快捷键、选中态 + 无头测试(先不做 Dashboard 内容)。**已完成 2026-12-03。**
3. `es-deck`:Dashboard 页骨架,健康带 + 快 tick + 暂停/间隔。
4. `es-deck`:曲线网格。**已完成 2026-12-03。**
5. `es-deck`:节点表。**已完成 2026-12-03。**
6. `es-deck`:索引表、慢 tick、部分失败降级。**已完成 2026-12-03。**
7. 测试与文档:7.x / 8.x fixture、`it-cluster`、把实测结论回填本文与 `docs/research-log.md`。**已完成 2026-12-03。**

## 9. 测试

- **单测(表驱动)**:
  - health JSON → `HealthSample`(完整、缺字段、未知 status、数字为字符串)。
  - nodes JSON → `NodeSample`(缺少 os/jvm/fs、空 nodes、线程池多池、计数重置)。
  - indices JSON + index health → `IndexRow`(只在一边出现、别名、文档数缺失)。
  - 速率:正常增量、计数下降、节点加入/离开、零时间差、暂停后恢复。
  - 请求构造:路径与参数固定,只有 GET。
- **属性测试**:任意 `serde_json::Value` 与任意被截断的 JSON 前缀调用解析函数,不得 panic,不得把缺失字段当成错误。
- **UI(无头)**:
  - rail 三项/四项存在、点击切换、`Ctrl/Cmd+1..4`、选中态与无障碍名。
  - Dashboard 首次加载显示加载态;成功后有健康带与图;403 显示权限说明;部分失败保留其他面板。
  - 暂停后不再发请求(mock client 计数);切页/后台停止;切连接清空曲线。
  - 空集群、无索引、单节点、单点曲线不崩溃。
- **真实响应 fixture**:`crates/es-client/tests/fixtures/monitoring/{7x,8x}/` 是从 7.17.29 与
  8.19.25 单节点集群抓取、脱敏后的四个接口响应;`monitoring_fixtures.rs` 断言页面读取的每个字段
  都能解析、两个测试索引能合并,并用版本差异字段防止两份 fixture 变成同一版本。
- **集群集成测试**(`it-cluster`,默认不跑):`crates/es-client/tests/it_cluster.rs` 读取
  `ES_DECK_IT_7X_URL` / `ES_DECK_IT_8X_URL`(可选 `_USER` / `_PASS`),在 7.x 与 8.x 上各建一个
  临时索引,断言 4 个接口返回 200 且能解析、索引行合并正确,最后删除索引。
  `tests/it-cluster/docker-compose.yml` 提供两个安全关闭的一次性集群;README 说明启动与运行方式。
- **规模**:`monitoring_scale.rs` 用合成的 1000 节点 / 5000 索引响应解析,报告耗时,不设硬性
  时间断言(机器差异太大,硬断言会变成噪声)。
- **性能**:解析在后台任务里,UI 线程只接收快照。已用 1000 节点 / 5000 索引的合成响应测得解析耗时(§13 第 7 步);监控暂不设硬指标,真实大集群仍待测。

## 10. 决定记录(2026-12-03,按推荐方案确认)

1. **范围与优先级**:Dashboard(PRD 5.11 称 Monitoring)纳入 v1,P1;PRD 5.11 同步。
2. **rail 形态**:首版固定 48px,不做 Argus 式展开到 184px。
3. **History / Settings**:首版继续用现有对话框,不改成页面。
4. **默认节奏**:快 tick 5 秒、慢 tick 30 秒;可选 2 / 5 / 10 / 30 秒。
5. **健康百分比**:缺失时不估算,显示"未知"。
6. **索引表**:纳入 MVP;优先虚拟滚动,行数策略在实现时用真实大集群验证。
7. **采样窗口**:内存按时间保留最宽 1 小时(2000 点硬上限),默认显示 5 分钟,可切 1 / 5 / 15 / 30 / 60 分钟。
8. **多集群**:只监控当前连接,不做同屏。
9. **9.x**:先按 7.x / 8.x 实现,9.x 有样本再评估。
10. **页面记忆**:重启后回到 Console。
11. **最后更新时间**:页头显示相对时间(`Updated 12s ago`),不显示 `HH:MM:SS`。理由是不引入额外的时间格式化/时区依赖,且与现有 History 的年龄标签一致;时钟的本地化格式若以后需要,再统一在展示层加。
12. **暂停时的刷新**:暂停只停自动计时;页头的 Refresh 仍会做一次单次采样,不改变暂停状态。这样用户可以在暂停时手动确认集群状态。

## 11. 未验证

- 已在真实 7.17.29 与 8.19.25 单节点集群上跑通四个接口和 `it-cluster` 测试;7.x 用官方 tarball 集群(`xpack.security.enabled=false`),8.x 用本机 tarball 集群(Basic auth)。未覆盖多节点、Elastic Cloud Serverless 和受限托管服务,也未验证这些服务对 `_nodes/stats` 的字段裁剪。
- 403 行为用只授予 `it-cluster-a` 读权限的角色手工核对:四个接口都返回 403,错误体分别指向 `cluster:monitor/health`、`cluster:monitor/nodes/stats`、`indices:monitor/stats`、`cluster:monitor/health`,与界面提示的 cluster monitor / index monitor 权限一致。没有纳入自动测试。
- 真实响应大小(单节点、2–3 个索引):8.x 为 health 419 B、nodes 9.8 KB、stats 6.4 KB、index health 1.6 KB;7.17 为 389 B、7.2 KB、3.9 KB、393 B。本机 curl 计时 3–18 ms,含首请求预热和网络,不是解析耗时。合成的大响应解析耗时见 §13。
- Docker Compose 未实际启动:采集时本机没有可用的 Docker daemon,7.x / 8.x 都是用官方 tarball 单节点集群;`tests/it-cluster/docker-compose.yml` 与 `--wait` 的健康检查未验证。
- 已渲染 GPUI Kit `chart::LineChart`(5 张图),无头测试覆盖空态、单点、窗口切换、宽布局与 300 点绘制;真实窗口中的窄窗口换行、高 DPI、tooltip 手感尚未人工验证。
- 节点表已用 `DataTable` + 自定义 `TableDelegate` 无头渲染,覆盖单元格文本(含单位与缺失值)、按名称排序、每节点速率、无障碍单元格名,以及窗口变窄时隐藏 Roles 列再恢复;真实窗口中的列宽、滚动与 tooltip 未人工验证。页面改为单一纵向滚动容器(图表网格不再单独滚动),以便图表与表格共存。
- 索引表与慢 tick 已用无头测试验证:索引端点每 6 个快 tick 请求一次,合并两边的行、按存储降序、按名称过滤、单侧慢接口失败时保留另一侧、禁止访问时显示 Retry、窄窗口隐藏两个分片列。真实窗口中的过滤输入、表格横向滚动与 tooltip 未人工验证。
- 慢 tick 用"剩余快 tick 数"计数,而不是墙钟时间:设计本身按快 tick 定义节奏(2 秒间隔时慢 tick 12 秒),计数让无头测试能确定地推进,也不受暂停/系统时钟跳变影响。代价是改动采样间隔后,新的慢节奏从下一次 tick 开始计算。
- 大索引表的真实规模未测:虚拟滚动已由 `DataTable` 承担,但 5000 行在真实窗口中的滚动、过滤输入与横向滚动均未人工验证。
- rail 的 48px 收起宽度已由无头测试断言,图标选中态与按钮焦点也已验证。
- 图表的时间轴与 tooltip 用相对时间(`-2m`、`12s ago`),与页头一致,不引入时区/日期格式化依赖;因此不显示本地 `HH:MM:SS`。这是设计取舍,不是待修项。
- `Sidebar` 只读了 0.12.0 源码,没有做并排渲染对比;不采用它的原因是菜单项没有 focus handle / tab stop,而不是视觉结论。
- Argus 只读了 README、`layout.rs` 与 `charts.md`,没有运行;其导航的完整行为和视觉效果未实测。
- Kibana Stack Monitoring 只读了官方文档,没有读源码、没有安装试用;信息架构可能随版本变化。
- `_stats` / `_nodes/stats` 在真实大集群上的响应大小与耗时仍未测量;合成响应的解析耗时只说明解析本身不是瓶颈,不包括网络、序列化和 UI 渲染。
- **已确认 2026-12-07**:采样不再依赖窗口激活/可见性 API;Dashboard 只按页面是否打开与是否暂停启停,避免最小化事件在各平台不一致。无头测试覆盖暂停、切页和窗口隐藏。

## 12. 实现前核对清单

写对应步骤(§8)之前先核对,结论回填本节或 `docs/research-log.md`:

| 步骤 | 要核对的 | 方式 |
|---|---|---|
| 1 | 4 个接口的路径、参数、权限、7.x/8.x 字段 | **已核对 2026-12-03**:spec 之外,用 7.17.29 与 8.19.25 单节点集群抓了真实响应;字段差异见 §13 第 7 步 |
| 1 | `_stats` 指标过滤的合法值;`_nodes/stats` 的 `os,jvm,fs,indices,thread_pool` 指标名 | **已核对 2026-12-03**:两个版本都接受这组指标名,响应包含页面读取的字段 |
| 1 | `filter_path=indices` 在 `_cluster/health?level=indices` 下的返回形状 | **已核对 2026-12-03**:7.x 与 8.x 都返回 `{"indices":{...}}`;7.x 的每索引项没有 `unassigned_primary_shards` |
| 2 | `Sidebar` 在 48px 收起时能否只放图标、是否自带边框/内边距影响岛屿布局 | **已核对 2026-12-03**:48px 宽度符合,但菜单项是树行,无 focus/tab stop,改用 `Button`;无头测试断言 48px、焦点与切换 |
| 2 | `Ctrl/Cmd+1..4` 是否与编辑器/系统快捷键冲突 | **已核对**:与现有 `bind_keys` 无冲突;macOS 无头测试覆盖 1..4,Windows / Linux 未实机试 |
| 3 | 指标图标是否在默认图标包,否则登记到 `ExtraIcons` | **已核对 2026-12-03**:`Pause` / `Play` / `RefreshCw` / `TriangleAlert` / `Clock` 是默认图标,`ChartLine` 已在 `ExtraIcons`;`assets.rs` 的测试逐个检查 |
| 3 | 图表空数据/单点/300 点、窄窗口、高 DPI | **部分核对 2026-12-03**:无头测试覆盖空态、单点不画线、300 点绘制、宽布局与窗口切换;窄窗口换行、高 DPI 要在真实窗口里看 |
| 4 | `LineChart` 的尺寸、唯一 id、tooltip 与无障碍标签 | **已核对 2026-12-03**:读 0.12.0 源码;图表填充父容器,所以卡片给固定高度;同源多图必须显式 `id`;`accessibility_label` 走 `Role::Image` |
| 3 | 窗口后台/隐藏的判定 API | **已核对 2026-12-07**:不按窗口激活/可见性判定;采样只跟随 Dashboard 页与暂停状态,避免各平台最小化事件差异导致停采 |
| 6 | `TableState` 的排序/列宽/虚拟滚动 API;大索引表的行数策略 | **已核对 / 部分核对 2026-12-03**:节点表与索引表都用 `TableState` + `TableDelegate` + `DataTable`;行数每帧读取,更新行不必 `refresh`,但改列集合必须 `refresh`;排序、列移动与列宽调整已关闭;索引表排序与过滤在 delegate 之外完成。真实大集群下 `DataTable` 的虚拟滚动表现仍未测量 |
| 7 | Docker Compose 能否启动两个集群;真实 7.x/8.x 的字段、403 body | **部分核对 2026-12-03**:用官方 tarball 单节点集群跑通 `it-cluster`;字段差异与 403 action 见 §13 第 7 步。本机没有 Docker daemon,compose 未启动 |

## 13. 实现状态

**第 1–7 步已完成(2026-12-03)。**

### 第 1 步:`es-client` 解析层

已实现(`crates/es-client/src/monitoring.rs`):

- 4 个轮询只读请求构造:`/_cluster/health`、`/_nodes/stats/os,jvm,fs,indices,thread_pool`、`/_stats/docs,store,indexing,search,merge,refresh,flush,segments`、`/_cluster/health?level=indices&filter_path=indices`;另有 2 个按需请求见 §16。
- `HealthStatus`、`HealthSample`、`NodeSample`、`ClusterSample`、`IndexStatsRow`、`IndexHealth`、`IndexRow`、`Rates`。
- `parse_health`(非对象返回 `None`;缺 status 时是 `Unknown`)、`parse_nodes_stats`、`parse_indices_stats`(total 回退 primaries)、`parse_index_health`、`merge_indices`、`rates`。
- `NodeSample::heap_used_percent` / `disk_used_percent`,以及 `max_cpu_percent` / `max_heap_used_percent` / `max_disk_used_percent`。
- 表驱动测试覆盖官方 health 示例、字段缺失、字符串数字、节点排序、索引合并、计数器重置、节点增减与零时间差;`proptest` 覆盖任意文本与任意 JSON,以及被截断的前缀不 panic。

### 第 2 步:`es-deck` rail 与 `Page`

已实现:

- `crates/es-deck/src/navigation.rs`:`Page::{Console, Monitoring}`、`ShowConsole` / `ShowMonitoring` action、48px 固定 rail、四个语义化 `Button`(Console / Dashboard / History / Settings)、tooltip、`accessibility_label`、选中态与 `Navigation` landmark。
- `Console` 持有当前 `page`;rail 切换只改变渲染分支,不销毁编辑器、Tab 或请求状态。切页后焦点落在目标 rail 按钮上,不会继续输入隐藏的编辑器。
- `Ctrl/Cmd+1..4` 绑定 Console / Dashboard / History / Settings;History 与 Settings 仍打开现有对话框,不产生持久页面选中态。
- 标题栏在 Dashboard 页只显示页面 crumb,不显示作用于 REST console 的工具栏。
- 无头测试覆盖:rail landmark 与四项名称、点击切换、页面隐藏/恢复后编辑器文本保留、焦点位置、`Ctrl/Cmd+1..4`、History / Settings 对话框、以及切页不改变 Console 页状态。

**实现选择**:没有采用 `Sidebar`。其收起宽度是 48px,外观符合,但 `SidebarMenuItem` 是树行(`Role::TreeItem`),没有 focus handle、tab stop 或键盘激活;直接用它会让 rail 只能点、不能用 Tab/Enter/Space。改为 48px `v_flex` + `Button`,符合设计文档允许的回退方案。

### 第 3 步:Dashboard 页骨架、健康带与快 tick

已实现(`crates/es-deck/src/monitoring.rs`):

- `Monitoring` Entity:持有 `Arc<Client>`、当前页/前台/暂停三个启动条件、采样间隔、在途 `Task`、两个端点的最近值与错误、以及按时间保留最宽 1 小时的 `VecDeque<ClusterSample>`。`Console` 持有这个 Entity;切页只显示/隐藏,不重建。
- 快 tick:并行请求 `/_cluster/health` 与 `/_nodes/stats/...`;响应体在 `cx.background_spawn` 中解析,回到 UI 只应用已解析的值并 `notify()`。
- 生命周期:已连接 + 当前页 + 窗口前台 + 未暂停才采样。暂停、切回 Console、窗口失活都会丢弃 `Task`(取消计时与在途请求);恢复时立即采一次。切换连接清空样本和错误。
- 间隔:2 / 5 / 10 / 30 秒,默认 5 秒;改动后立即按新节奏重新开始。页头同时提供 Pause/Resume 和 Refresh。
- 失败:
  - 401/403 把该端点标为永久失败,不再逐 tick 重试;显示权限说明和 Retry。
  - 5xx / 网络错误 / 非 JSON 响应保留上一次成功数据,显示"已过期"原因,下个 tick 自动重试。
  - 两个端点各自失败、各自保留数据;只有两者在同一次 tick 都成功时才写入一个 `ClusterSample`。
- 健康带:状态文字 + 语义色(`Green` / `Yellow` / `Red` / `Unknown`),外加节点数、活动分片、未分配分片、待处理任务;首帧显示 `Unknown` 和 Spinner,不显示 0 值。页头在超过两个间隔没有成功数据时显示 `Stale`。
- 曲线与表格区域当时为占位文字;曲线网格在第 4 步替换,表格留给第 5–6 步。
- 无头测试:
  - 模块测试:健康带显示状态与计数、部分失败保留旧数据、403 才出现 Retry、首帧/暂停不是 Green、过期判定、页头控件可达(暂停/恢复、刷新、间隔菜单)、300 点缓冲不增长、坏 node stats body 视为失败、401/403 与 5xx 分类。
  - `Console` 集成测试(`httpmock`):切到 Dashboard 立即请求两个端点;暂停后 20 秒内不再请求;恢复后立即请求;切回 Console 后停止;返回后立即请求;403 端点跳过后续 tick,Retry 后重新请求。测试使用 `cx.executor().allow_parking()`,因为真实 HTTP 响应从客户端的线程返回。

**后台采样已在真实窗口验证(2026-12-07)**:Windows 最小化与关闭到托盘后继续请求并写入本地历史;无头测试另行覆盖暂停与切页。

### 第 4 步:曲线网格

已实现(`crates/es-deck/src/monitoring.rs`):

- 五张卡片,顺序固定:CPU、JVM heap、Disk 取节点最大值,Indexing、Search 取各节点增量的合计。标题直接写成 `CPU (max node)` / `Indexing (sum)`。
- 每张卡片用 `LineChart`:`x` 是样本时间(相对当前时刻的 `-2m` / `12s ago`),`y` 是算好的值;百分比图固定 `y_domain(0,100)`,吞吐图按窗口峰值从 0 起量程(峰值为 0 时保底 1)。线条一律 `linear`,避免自然曲线在稀疏点上造出不存在的走势。
- 交互与无障碍:显式唯一 `id`(同源多图共享默认 id 会串 hover 和缓存)、`interactive(true)`、tooltip 标题为样本年龄、值为带单位文本;`accessibility_label` 形如 `CPU (max node), last hour, latest 42%`。颜色用 `appearance.rs` 的七色调色板:CPU 蓝、JVM heap 紫、Disk 琥珀、Indexing 绿、Search 品红、Indexing latency 青、Search latency 黄绿;深浅色各一套。`chart_1..chart_5` 覆盖前五个指标,延迟图用 `chart_tone` 取后两个,所以速率图和延迟图不会共用颜色;黄/红仍只保留给健康语义,不用于曲线。
- 窗口:默认 1 小时,可切 1 / 5 / 15 / 30 / 60 分钟;控件是 `Last 1h` 下拉,只过滤已有缓冲,不发请求。窗口按最新样本回溯,暂停后仍显示暂停前那段数据。实时图最多保留 30 个点:窗口越长,每个点聚合的采样越多(1 小时约 2 分钟一个点,5 分钟约 10 秒一个点),历史不足 30 个点时直接画原始采样。
- 空态:没有样本时显示 `Waiting for the first sample.`;有样本但该指标缺失时显示 `No data in this window.`;少于两个点时显示 `Waiting for more samples.`(速率图的首个点也是单点,同样不画线);暂停时显示 `Sampling is paused.`。单点或空数据不画假曲线。
- 布局:卡片 `flex_1 + min_w(300px)` 放在 `flex_wrap` 网格里,宽时两列、窄时一列;网格区超过可用高度时纵向滚动。无头测试用元素 bounds 断言宽窗口下 CPU 与 JVM heap 在同一行,窄窗口换行尚未人工验证。
- 测试:模块表驱动/无头测试覆盖最热节点与吞吐合计、窗口回溯与跨窗口首点的速率、单点空态、两列图的出现与宽布局、300 点绘制、窗口切换与无障碍标签文本。

### 第 5 步:节点表

已实现(`crates/es-client/src/monitoring.rs`、`crates/es-deck/src/monitoring.rs`):

- `es-client` 新增 `node_rates(prev, cur, elapsed)`:与 `rates` 相同的规则(只配两个样本里都有的节点、计数回退按 0 处理、用实际墙钟差),但按节点 id 返回;`rates` 改为对这些结果求和,规则只写一份。
- 行数据来自最近一次成功的 `_nodes/stats` 响应,速率与上一个节点响应及其时间配对,因此某个 tick 的健康接口失败不影响节点表的速率。名称缺失时回退到节点 id;`heap_used_percent` / `disk_used_percent` 沿用 `es-client` 的派生规则;非有限的数值当作缺失,显示 `—` 而不是 `NaN`。行按名称排序(忽略大小写,同名字段用 id 决定顺序),避免响应对象顺序让表格跳动。
- 表格用 `DataTable` + 自定义 `NodeTable` delegate,不复用 `HitsTable`:列为 Node / Roles / CPU / Heap / Disk / Indexing/s / Search/s,数字右对齐;Roles 用弱化前景;名称或角色可能被省略时悬停给出完整值。排序、列移动与列宽调整关闭,首版只按名称排序。
- 无障碍:`DataTable` 以 `Nodes` 命名;每个单元格实现 `cell_label`,屏幕阅读器读到的值与画面一致;行名由各单元格标签拼接。空态按情况显示 `Waiting for node stats.` / `The cluster reported no nodes.` / `Sampling is paused.`。
- 布局:表格由表格自己纵向/横向滚动;页面详情区只保留一个外层纵向滚动容器(表格自身的行视口除外),图表网格不再单独滚动,这样图表与表格可以同时存在。表格上方显示节点数;行数不设上限,由表格虚拟化处理。(初版视口固定 240px;§16.10 起按行数定高、上限 240px,单节点时不再留空表体。)
- 窄窗口:窗口宽度低于 960px 时隐藏 Roles 列,再窄时由表格横向滚动。宽度通过 `Context::observe_window_bounds` 观察;只在列集合真正变化时 `refresh`,避免每个 tick 重置列布局。无头测试把窗口缩到 800px 再放大,断言 7 → 6 → 7 列且隐藏的是 Roles。

300 点缓冲已被图表读取;真实窗口中的 300 点性能与换行效果仍待人工确认。

### 第 6 步:索引表、慢 tick 与部分失败降级

已实现(`crates/es-deck/src/monitoring.rs`):

- 慢 tick:采样循环里维护"剩余快 tick 数",初值为 0,所以连接、恢复采样、切换间隔或点 Refresh 后的第一次 tick 同时请求 4 个接口;慢 tick 执行后置为 5,之后每个快 tick 减一,第 6 个快 tick 再次执行慢 tick。按次数而不是墙钟计算,与设计的"慢 tick = 6 个快 tick"一致,也让无头测试可以确定地推进。任一慢接口都不与自己的上一次请求重叠:整个 tick 先等待全部请求返回,再进入下一次计时。
- 慢接口:并行请求 `GET /_stats/docs,store,indexing,search,merge,refresh,flush,segments` 与 `GET /_cluster/health?level=indices&filter_path=indices`;解析在后台任务里,响应必须带 `indices` 对象,否则算失败而不是"没有索引"。
- 合并:两边各自的最后一次成功响应独立保存,再用 `merge_indices` 按索引名合并。一边超时/5xx/403 时,另一边的新数据照常进入表格;失败那一边提供的列显示 `—`,并在表下方标出原因与最后成功时间。慢接口的 403/401 只停用它自己,直到用户点 Retry;超时/5xx 保留旧数据,并在这个接口的下一个慢 tick(最多 30 秒后)重试,不会因为一次失败就按快 tick 反复请求。
- 索引表:列为 Index / Health / Docs / Storage / Primary shards / Replica shards;默认按存储降序(无大小的行排最后,同大小按名称),这是设计指定的排序。文档数在 1 万以内显示精确值,更大时用 k/M/B;存储沿用左树的 `format_size`。
- 过滤:表格上方一个 `Input`,按名称子串、忽略大小写过滤已取到的行,不发请求;行数标签在过滤时显示 "1 of 3 indices"。过滤无匹配与"集群没有索引"是两种不同的空态,暂停时另有说明。
- 无障碍:表格以 `Indices` 命名,每个单元格的 `cell_label` 与画面一致(健康状态是文字 `Green / Yellow / Red / Unknown`,颜色只是补充),过滤框有 `Filter indices`,空态与失败行都可被读到。
- 窄窗口:与节点表同一阈值(960px),同时隐藏 Primary shards 与 Replica shards 两列;Health 与 Docs/Storage 保留,再窄时由表格横向滚动。
- 测试:模块测试覆盖存储排序与过滤、窄列集合、坏响应判定、慢 tick 计数(含 Retry 立即到期)、索引表单元格/排序/过滤/空态、单侧慢接口失败与 Retry;`Console` 集成测试用 `httpmock` 断言首 tick 请求 4 个接口,随后 5 个快 tick 内不再请求索引接口,第 6 个快 tick 才请求。

尚未实现:真实大集群上的响应大小与耗时;两个慢接口在真实窗口中的滚动与过滤手感也未人工验证。

### 第 7 步:真实集群 fixture 与 `it-cluster`

已实现:

- **fixture**:`crates/es-client/tests/fixtures/monitoring/{7x,8x}/` 保存四个接口的真实响应,采集自
  7.17.29 与 8.19.25 单节点集群。提交前替换了集群名、节点 id/名字、地址与文件系统路径,并只保留
  `it-cluster-a`、`it-cluster-b` 两个测试索引;采集命令与脱敏规则见同目录 README。
- **fixture 测试**(`monitoring_fixtures.rs`,3 个):两个版本各解析 health / nodes / stats /
  index health,断言页面读取的每个字段存在、两个索引合并后文档数 / 存储 / 主分片正确;第三个测试
  检查两份 fixture 仍来自不同版本。
- **`it-cluster`**:`crates/es-client/tests/it_cluster.rs` 由 feature `it-cluster` 启用,读
  `ES_DECK_IT_7X_URL` / `ES_DECK_IT_8X_URL`(可选 `_USER` / `_PASS`)。对每个集群断言版本 major、
  建索引、写一条文档、等绿色,再断言四个接口 200 且解析结果与合并行正确,最后删除索引。缺少地址时
  直接失败,不静默跳过。`tests/it-cluster/docker-compose.yml` 与 README 提供 7.17.29 / 8.19.25 的
  一次性集群;本机没有 Docker daemon,这一步用官方 tarball 集群验证。
- **规模测试**:`monitoring_scale.rs` 合成 1000 节点与 5000 索引,单次解析后报告耗时,不设时间断言。

实测结论(2026-12-03,本机):

| 项目 | 7.17.29 | 8.19.25 |
|---|---|---|
| health 响应 | 389 B | 419 B |
| nodes 响应 | 7.2 KB | 9.8 KB |
| stats 响应 | 3.9 KB | 6.4 KB |
| index health 响应 | 393 B | 1.6 KB |
| `it-cluster` | 通过 | 通过 |

- 两个版本都返回页面读取的全部字段;字段差异都不影响解析:8.x health 多 `unassigned_primary_shards`;
  8.x 节点的 `indices` 计数多 `dense_vector`、`sparse_vector`、`bulk`、`mappings`;8.x `_stats` 的
  `indexing` 多 `write_load` 与 `index_failed_due_to_version_conflict`;7.x 的 bulk 响应仍带 `_type`。
- 403:用只授予一个索引读权限的角色请求四个接口,均返回 403,错误体给出的 action 依次是
  `cluster:monitor/health`、`cluster:monitor/nodes/stats`、`indices:monitor/stats`、
  `cluster:monitor/health`,与界面的 cluster monitor / index monitor 提示一致。
- 合成大响应的解析耗时:`nodes` 405,714 B / 1000 节点、`stats` 720,594 B / 5000 索引、索引健康
  385,013 B / 5000 索引。debug 构建 30.5 / 50.7 / 20.2 ms,合并 5.6 ms;release 构建 12.8 / 14.3 /
  3.9 ms,合并 2.3 ms。这是单机测量,不是基准;真实大集群的响应大小、网络与 UI 渲染仍未测。

## 14. 真实窗口人工验证(2026-12-04)

环境:macOS(2x 显示)、debug 构建、窗口 1280×801;连接本机 Elasticsearch 8.19.25(单节点,Basic auth)。操作通过窗口级鼠标/键盘事件完成,Click 与键入均以窗口坐标发送。

已确认(逐项实际操作):

- 连接后状态栏显示 `127.0.0.1:9200 · elastic (Basic) · Elasticsearch 8.19.25`;健康带为 Green、1 个节点(1 data)、5 个活跃分片、0 未分配。
- 第二个采样到达后 5 张曲线开始画线。磁盘卡片标 71%,按像素测量线位于 70.5%(72% 网格线下方 3.5 px),与 0–108% 的刻度一致,数值没有画错。
- 索引表列出 5 个索引:`es-deck-demo` 为 102 docs / 28.2 KB,只在健康侧出现的系统索引统计列显示 `—`;过滤 `security` 后为 `1 of 5 indices`,切页往返后过滤值与数据仍在。
- 暂停:页头改为 `Paused · updated Ns ago`,8 秒内数值不变;暂停时点 Refresh 会单次采样(时间重置)并保持暂停;Resume 后恢复自动采样。
- 采样间隔 5s→2s 立即生效;慢 tick 的索引表按独立节奏更新。
- 图表窗口切到 15 分钟时,累积约 10 分钟的数据按真实时间轴显示(-10m…now)。
- 窗口失焦时停止采样:窗口未激活的 10 秒内,`nettop -p <pid>` 的进程累计字节数完全不变(1,280,534 / 26,265),即没有发出请求;重新激活后立即采样。(2026-12-07 已改为失焦、最小化都继续采样。)
- Console:发送 `DELETE no-such-index-xyz` 弹出确认框(标题、请求内容、Cancel / Delete),Cancel 关闭;只读模式下同一请求不弹框,显示通知 `Readonly is on` / `This request would change the cluster.`,响应区保持未执行。

未验证或需要说明:

- 确认框和只读通知在窗口失焦时会冻结在入场动画中途(截图中出现半透明、位置偏移或被窗口边缘裁切);窗口重新激活后显示正常。这是失焦不重绘的表现,不是请求逻辑问题。
- 有一次 Escape 没有关闭确认框,当时窗口正处于上述失焦冻结状态;窗口稳定后点 Cancel 可正常关闭。Escape 关闭确认框仍待在焦点稳定时复核。
- Dashboard 的滚动位置不随切页保留(数据、过滤与采样设置保留);属于体验差异,未改动。
- 自动化每次操作后会把焦点还给原应用,因此没有做"窗口持续前台时连续采样"的长时间观测;当时确认的是失焦停止、回到前台立即采样。该行为已在 2026-12-07 取消。
- 验证中途页头一度显示 10s 与 Last 15m,并非本次操作所设(期间没有点这两个菜单);原因未定位,后续复核。
- 窄窗口换行与高 DPI 缩放下的图表、表格手感仍未人工验证。


## 15. Dashboard 扩充与 Argus 图表样式(2026-12-04)

起因:用户要求参考 `Ray-lea/Argus` 的图表样式,并指出 Dashboard 功能过少。以下结论来自 2026-12-04 读取 Argus 源码与截图、本机 Elasticsearch 8.19.25 的真实响应,以及 Kibana / Cerebro 的现有界面。**本次没有复制 Argus 的代码、常量或资源**;只借鉴信息层级与图表构成。Argus 为 AGPL-3.0-or-later,本仓库为 `MIT OR Apache-2.0`。

### 15.1 Argus 图表的构成(截图 + `src-gpui/src/frontend/pages/vitals.rs`)

Argus 的指标带是一个圆角容器里的 5 张等宽卡片,卡片由纸面颜色分隔,没有独立边框:

- 左上:6px 圆点 + 12px 次要色指标名;右上:11px 次要色量程上限(如 `100%`)。
- 大数字:等宽数字、细字重,单位紧随其后且更小、更次要;例如 `41 %`、`12.3 / 32.0 GB`。
- 一行次要读数:如 `3.94 GHz 75 °C 88 W`。
- 曲线占卡片下半部,横向铺满;面积填充从顶部约 0.2 不透明度淡出到底部,线宽 1.5px,平滑曲线;没有坐标轴与网格;顶部有一条随曲线颜色淡入的量程线。
- 不同指标用不同色相(CUP 蓝、内存紫、磁盘琥珀、网络绿、GPU 粉),深色/浅色各一套。

采纳:卡片构成、大数字 + 单位的层级、次要读数、圆点 + 名称、量程标签、面积淡出、无坐标轴 sparkline、指标色相。
不采纳:Argus 自研的纹理缓存/栅格化管线(理由同 §3.3);它的字体与 Windows 专用材质;精确的 128px 高度与 34px 字号等常量按本文档的布局重新取值。

### 15.2 Elasticsearch 可补的只读指标(本机 8.19.25 响应核对)

现有请求已经包含这些字段,只是解析/界面没用:

| 指标 | 响应路径 | 用途 |
|---|---|---|
| 1 分钟负载 | `nodes.<id>.os.cpu.load_average.1m` | CPU 卡片次要读数;节点表 Load 列 |
| 堆已用/上限 | `nodes.<id>.jvm.mem.heap_used_in_bytes` / `heap_max_in_bytes` | 堆卡片次要读数 `used / max` |
| GC 时间/次数 | `nodes.<id>.jvm.gc.collectors.*.collection_time_in_millis` / `collection_count` | 节点表 GC% 列(两次采样间花在 GC 上的时间比例) |
| 索引/搜索耗时 | `nodes.<id>.indices.indexing.index_time_in_millis` / `indices.search.query_time_in_millis` | 每次操作平均延迟曲线(增量耗时 ÷ 增量次数) |
| 线程池拒绝 | `nodes.<id>.thread_pool.*.rejected` | 节点表 Rejected/s 列 |
| 集群文档/存储合计 | `_stats` 的 `_all.total.docs.count` / `_all.total.store.size_in_bytes` | 健康带 Docs / Storage |

说明:

- 不新增轮询接口。`_nodes/stats/os,jvm,fs,indices,thread_pool` 与 `_stats/docs,store,indexing,search,merge,refresh,flush,segments` 已经返回上述全部字段。
- 不使用 `_cluster/stats`:索引数、分片数已有来源,文档/存储可从同一次 `_stats` 的 `_all` 取得,没必要为合计多发一个重请求。
- 延迟按集群加权:先分别累加所有节点的耗时增量与次数增量,再相除;不平均各节点的百分比,否则一个空闲节点会稀释热点节点的延迟。
- 增量为 0 时延迟没有定义(没有操作),留空而不是记 0;GC% 与 Rejected/s 同样需要两次采样,首次采样显示 `—`。
- 线程池拒绝数只求和 `rejected`,不区分 pool;节点表列名写 `Rejected/s`,累计值不展示,避免把自启动以来的累计数当成当前压力。

### 15.3 同类产品对照

- **Kibana Stack Monitoring · Cluster overview**:健康、节点、分片、文档、存储,配 indexing rate、search rate、indexing latency、search latency 四张时间曲线;告警与分片明细在下一层。采纳前六项与两张延迟曲线;不采纳告警与下钻。
- **Cerebro · Overview**:每个节点一行,用 heap / disk / cpu / load 四条进度条表达压力,未分配分片在顶部用一行警示。采纳按节点展示负载与 GC/拒绝;不采纳分片拖动/重分配(PRD 5.11 非目标)。
- **Kopf**:节点、分片、索引三张表加集群健康。其表格密度接近现有节点/索引表,不额外照搬。

### 15.4 本次改动(保持在 PRD 5.11 的只读实时总览内)

1. **指标带**:替换原 5 张独立曲线卡片,改为一个圆角带内 5 张 Argus 式卡片(CPU / JVM heap / Disk / Indexing / Search)。每张有圆点、名称、量程、大数字 + 单位、次要读数、无坐标轴面积 sparkline;悬停仍显示时间与数值。等待数据、暂停、单点等空态逐卡保留。
2. **延迟曲线**:指标带下方新增 Indexing latency 与 Search latency 两张带坐标轴的曲线(单位 ms),与现有曲线共用窗口选择和空态规则。
3. **健康带**:增加 Active shards 百分比、Docs、Storage(来自 `_stats` 合计);Relocating / Initializing 仅在非零时出现。
4. **节点表**:增加 Load(1m)、GC%(两次采样之间)、Rejected/s;窄窗口仍按 960px 阈值收起次要列(新增列里 Load 保留,GC / Rejected / Roles 收起)。
5. **索引表**:增加 Search/s 与 Indexing/s(慢 tick 的 `_stats` 增量),让热点索引可以直接看出来;窄窗口收起速率与分片列。

范围判断:这些都是同一页面内的只读指标,没有新增下钻页、告警、长期存储或写操作,仍是 v1 PRD 5.11 的范围。2026-12-04 用户确认把 5.11 原非目标(下钻、分片、本地历史、应用内告警)升为 v2 目标,见 §16。

### 15.5 未验证

- 新的指标带与延迟曲线只在无头测试中渲染;真实窗口的观感、深浅色对比、窄窗口与高 DPI 表现待人工确认。
- 7.x 的 GC collector 名称与 8.x 不同,解析按 collectors 对象求和,不依赖名称;7.x fixture 已核对含 `jvm.gc`(`young` / `old`)与 `index_time_in_millis`,回归通过。
- 真实大集群上,新增字段不会增加响应大小(请求 metric 未变),但节点表列变多后的可读性未验证。

### 15.6 实现状态(2026-12-04)

已实现:

- `es-client`:节点样本新增 GC 时间/次数、索引与搜索累计耗时;`Rates` 增加加权延迟、GC%、Rejected/s;`StatsSample` 带 `_all` 文档与存储合计;新增 `index_rates`;解析器覆盖新增字段,proptest 加入 `parse_stats`。
- `es-deck`:指标带替换原 5 张独立曲线卡片;新增两张延迟曲线;健康带增加活跃百分比、Docs、Storage 与非零的 Relocating / Initializing;节点表增加 Load / GC / Rejected/s;索引表增加 Search/s 与 Indexing/s;窄窗口列集合相应调整。
- 测试:es-client 75 项、es-deck 203 项全部通过;新增用例覆盖加权延迟、无操作时延迟留空、GC/拒绝比率、索引增量、指标带数值与读数、延迟卡片空态、节点表新列、索引表保留上一轮速率、健康带合计与无障碍摘要。`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`ES_SPEC_SCHEMA=... cargo test --workspace` 均通过。

未验证:

- 真实窗口/真实集群的观感未验证:准备截屏时 macOS 处于锁屏状态,Orca 拒绝读取窗口。无头测试确认了五张卡片在默认窗口各占至少 100px、高度 190px、同一行,面积图有真实尺寸;但渐变填充、分割线、深浅色对比与窄窗口下的字号截断需要人工看一眼。
- 7.x fixture 已核对:节点样本含 `jvm.gc`(`young` / `old`)与 `index_time_in_millis`,`_stats` 含 `_all` 合计;回归用例通过。查询耗时 fixture 为 0,延迟留空的分支由单元测试覆盖。

## 16. v2 范围扩充:下钻、分片、本地历史与应用内告警(2026-12-04)

起因:用户指出 PRD §1.4 里标为 v1 非目标的条目现在是下一版的目标,并通过选择确认了方向。范围分为三批,本批实现前两项;§16.6 记录选择与理由。

### 16.1 指标深化(本批已实现)

在 §15 的基础上补全**同一批轮询响应**里已有、但此前未解析的字段,不新增轮询请求:

- 节点:`os.cpu.load_average.5m/15m`、`jvm.gc.collectors.*` 拆成 young/old、`thread_pool.*` 的 active/queue/completed/threads、`fs.io_stats` 的读写操作与字节、节点级 `indices.docs/store/segments/merges/refresh/flush`。
- 索引:`indexing.index_time_in_millis`、`search.query_time_in_millis`、`merges`、`refresh`、`flush`、`segments.count`。
- 速率:`Rates` 增加 GC young/old 时间占比、IO 读/写 ops/s 与 KB/s;索引速率增加加权索引/搜索延迟。
- `_stats` 请求扩展为 `docs,store,indexing,search,merge,refresh,flush,segments`;响应大小仍只随索引数增长,与原先同一数量级。

### 16.2 节点下钻(本批已实现)

- 节点表行可选中(单选)并支持双击;表头有 Details 按钮,未选中时禁用。双击等价于打开详情。
- 详情是 Dashboard 页内的一个分支,不是新页面、不做路由跳转;采样继续运行,详情读取当前最新样本,返回按钮回到总览。
- 内容:负载 1/5/15 分钟、CPU、堆 used/max、磁盘 used/total、GC young/old 时间占比、IO 读写速率与累计、线程池逐行(active/queue/rejected/completed/threads)、节点级文档/存储/段与 merge/refresh/flush。
- 缺失字段显示 `—`,不把缺失当成 0;节点从新样本里消失时关闭详情回到总览。
- 无障碍:详情区域有标题与 `accessibility_label`;行选择与按钮都可用键盘访问。

### 16.3 索引下钻与分片表(本批已实现)

- 索引表同样支持行选择、双击与 Details 按钮。
- 详情显示索引健康(状态、主/副分片、未分配与初始化/重分配计数)、文档与存储、索引/搜索速率与延迟、merge/refresh/flush/段数。
- 分片按需加载,只在打开索引详情时请求,不进入轮询:
  - `GET /_cluster/health/{index}?level=shards&filter_path=indices`:分片路由状态、主/副、节点、未分配计数。
  - `GET /{index}/_stats?level=shards`:每个分片的文档与存储。
  - 两个请求并行;任一个失败仍展示另一个的结果,并标出失败原因;刷新按钮可重试。
  - 索引名作为路径段做百分号编码(除 `-._~` 外全部编码),防止 `+`、`/`、空格破坏路径。
  - 结果带索引名守卫:切换索引或关闭详情后,迟到的响应被丢弃。
- 表格列:Shard、Kind(primary/replica)、State(started/initializing/relocating/unassigned)、Node、Docs、Store;未分配分片没有节点与文档数,按 ES 返回的 unassigned 计数合成为空值行。
- 排序:先按分片号,再按主/副,再按节点名,保证同一索引两次加载顺序稳定。

### 16.4 本地历史(已实现 2026-12-04)

- 用户选择:**本地 SQLite 或 JSONL**。实现采用 **JSONL**(见 §16.11 的取舍):不新增任何依赖,写入是逐行追加,读取和清理在后台线程完成。
- 只存数值样本与时间戳(集群标识用本地生成的连接 ID,不存 URL、用户名、凭据),不存原始响应体。
- 存储位置在应用数据目录,进入配置文件的内容只有"是否启用/保留期",不含数据本身。
- 总览底部的历史区块可查跨重启曲线;默认保留期 7 天,可关闭;提供清除按钮。关闭后不写任何文件。
- 不构成遥测:文件只在本机,不上传。

### 16.5 应用内告警(P2,已实现,见 §16.16)

- 用户选择:**仅应用内**。不做邮件、Slack、PagerDuty、Webhook 等外部渠道,不引入网络发送。
- 规则建议(阈值可调,默认关闭或保守):健康状态变红、未分配分片 > 0、节点从样本中消失、JVM 堆 > 90%、磁盘 > 90%、Rejected/s > 0。
- 触发后写入应用内通知列表并显示角标;同一规则在冷却期内不重复刷屏;规则与静音状态保存在本地配置。
- 不读取或写入集群;告警不会触发任何请求。

### 16.6 决定记录(2026-12-04)

- 第一批范围:**指标深化 + 节点/索引下钻 + 分片表**。理由:全部复用只读接口与现有采样,能在不引入新存储和后台服务的前提下显著提高 Dashboard 的信息密度。
- 历史存储:**本地 SQLite/JSONL**。理由:满足跨重启查看;本地文件不涉及上传;SQLite 比自研 JSONL 索引更容易做保留期与查询,但依赖体积需要评估。
- 告警:**仅应用内**。理由:符合"不引入遥测、默认不外发"的约束;外部通知渠道涉及凭据与网络副作用,不在本版。
- 仍然不做:对集群的写操作、分片重分配/恢复操作、自定义拖拽面板、读取 Metricbeat 监控索引、日志查看。

### 16.7 实现状态(2026-12-04,第一批)

已实现:

- `es-client`:扩展 `NodeSample`、`IndexStatsRow`、`IndexRate`、`IndexHealth`、`IndexRow`、`Rates`;新增 `ThreadPoolStats`、`ShardRow`、`ShardState`、`ShardHealth`;新增 `shard_health_request` / `shard_stats_request` 与对应解析、合并、排序;路径段百分号编码;分片解析加入 proptest。
- `es-deck`:节点表与索引表支持行选择、双击、Details 按钮;新增节点详情、索引详情、线程池列表与分片表;分片按需并行加载,带在途/失败/过期守卫;切换连接与停止采样时清理新状态。
- 测试:es-client 监控 25 项通过;es-deck 监控相关 34 项通过(含 Console 慢 tick 的 mock 路径更新,以及双击下钻、按需分片请求、分片表节点名与空态)。
- 真实窗口核对(2026-12-04,本机 8.19.25):Dashboard 指标带、节点表、索引表正常绘制;选中节点打开详情,资源/JVM/线程池/IO 数值来自真实响应;索引详情按需请求分片,表格显示 `0 / Primary / Started / hefeideMacBook-Air.local / 102 / 28.2KB`;详情内滚动可用。核对时修复了线程池表头 `Completed` 换行和详情标题/副标题溢出。
- 门禁:`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings` 通过;`ES_SPEC_SCHEMA=<8.19 schema> cargo test --workspace` 全部通过(含 `completion_cases` 与 `diagnostic_cases`)。`monitoring_samples_only_while_visible_and_running` 在并发满负载的整仓测试中出现过一次超时,单独重跑与随后整仓重跑均通过。

未验证:

- 分片接口在真实大集群上的响应大小与耗时;本批只用单节点真实集群与 fixture 验证。
- 7.x 的分片 `_stats?level=shards` 字段形状;解析按"缺了就不显示"处理,未用真实 7.x 响应核对。
- 窄窗口与浅色主题下的详情/分片表观感,以及键盘焦点顺序。
- 本地历史已实现(§16.11);应用内告警已实现(§16.16)。

### 16.8 详情页视觉重构(2026-12-04,第二批)

起因:用户反馈"Node 和 index 的详情咋全是字"。第一版详情以键值文本列表为主,信息齐全但难以扫读。本次把两个详情页改成"卡片 + 仪表 + 迷你趋势 + 图表"的结构,数据仍全部来自现有采样,不新增轮询请求。

第二轮按用户提供的 Magpie 桌面应用截图收紧密度。可借鉴的点:首屏先给一排大号 KPI,卡片只保留一个主数值和 1–2 行次要信息;图表卡片高度克制、不画纵轴刻度;不可用的区块直接隐藏,不用一块空面板解释"没有数据"。对应调整见下面的高度与空态说明。

节点详情(自上而下):

- 资源带(固定高 160px):CPU、Heap、Disk、GC share 四张卡片。每张含大号数值、全宽进度条(75% / 90% 阈值着色)、阅读值(load 1/5/15、堆 used/max、磁盘 used/total/free、young/old)和当前时间窗内的 sparkline。历史不足时显示"正在采样"而不是 0。
- 图表区 2×2(每张 150px):indexing rate、search rate、indexing latency、search latency;每张图右上角显示最新读数。图表不画纵轴与网格,只留横轴和时间标签,减少刻度文字对画面的切割;数值由右上角读数和 hover tooltip 承担。两列布局由 `chart_rows` 固定分组,避免 `flex_wrap` 出现 3+1。
- 累计带(固定高 110px):Documents、Storage(附段数)、Segments(附 merges)、Merges、Refresh、Flush 六张统计卡。
- IO 带(固定高 140px):Read / Write 两张卡片,ops/s 大数值 + KB/s 与累计操作数 + sparkline。只有节点报告 IO 计数或历史时才渲染;macOS 的 ES 不返回 `fs.io_stats`,整条带隐藏,不再留一块"No history"。
- 线程池表保留在最后,表头 sticky。

索引详情(自上而下):

- 头部:健康状态 chip 与标题同行,标题可省略、不挤压 chip。
- 摘要带(固定高 120px):Documents、Storage、Active shards(附 active/unassigned 迷你条)、Segments 四张卡。
- Shard health 面板:active/unassigned 的堆叠条,下方是 Active / Initializing / Relocating / Unassigned 图例(带计数),颜色与健康语义一致。
- 图表区 2×2(每张 150px):indexing/search 速率与延迟,与节点图同样的时间窗和轻量坐标。
- Shard details 面板:分片表保留在最后;两个分片面板用不同标题,避免同名。

数据与内存:

- 节点趋势直接由已保留的 `samples`(最多 300 个)推导(`node_series`),不新增请求。
- 索引趋势新增 `IndexPoint`,每个索引最多 300 点(`MAX_INDEX_SAMPLES`),最多跟踪 400 个索引(`MAX_TRACKED_INDICES`),当前打开的索引总是保留;只存数值与时间戳,不存完整 `IndexRow`。连接切换、停止采样、索引从响应中消失时清理。
- 所有图表遵循页面顶部选择的时间窗(`self.window`),与总览图一致。

实现:

- 新增 `DetailMetric` / `DetailChart` 两个渲染描述结构;`render_detail_metric`、`render_detail_chart`、`render_detail_band`、`render_detail_panel` 统一卡片与面板外观;`mix_bar`、`legend_item`、`stat_card`、`percent_meter`、`pressure_color` 为纯展示辅助函数。
- 元素 id 稳定(`monitoring-node-cpu`、`monitoring-index-shard-mix` 等)并带 `test_support()`,无头测试可直接查找。
- 删除了被卡片替代的 `fact`、`heap_text`、`disk_text`、`merge_text`、`io_rate_text`。

测试与验证:

- `cargo test -p es-deck`:213 项通过;其中监控模块 35 项。新增 `an_index_detail_shows_cards_and_a_shard_mix`,断言摘要卡、分片堆叠条与图例存在;新增 `a_node_with_io_counters_shows_the_io_band`,并在双击下钻用例中断言没有 IO 计数时不渲染空 IO 带。
- `cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` 通过;`ES_SPEC_SCHEMA=<8.19 schema> cargo test --workspace` 全部通过(357 项)。
- 真实窗口(本机 8.19.25,优先点击后被前台连接):节点详情首屏同时容纳资源卡、2×2 图表和累计带;资源卡高 160px、图表 150px,纵向空白明显减少;IO 带因 macOS 无 `fs.io_stats` 整条隐藏,线程池只需一次滚动即可看到。索引详情首屏容纳摘要卡、Shard health、2×2 图表,分片表在底部;`on 1 active shard`、`1 segment` 文案已在真实窗口确认。

未验证:

- 用户截图中的大面积空白未在重建后的 1280×801 窗口中复现;若在其它窗口尺寸或旧构建中出现,需要按截图尺寸继续排查。
- 窄窗口(卡片三列挤压)、浅色主题、纯键盘焦点顺序与屏幕阅读器朗读顺序未核对。
- macOS 的 ES 不返回 `fs.io_stats`,IO 带在真实窗口处于隐藏路径;非 macOS 集群的 IO 曲线与 IO 带只由无头测试覆盖,未用真实数据核对。

### 16.9 详情页头部排版(2026-12-04,第三批)

起因:用户截图指出 Node 详情顶部的文字布局很差——返回按钮、"Overview"、节点名和角色粘在一起,角色是一行贯穿窗口的逗号列表,节点 id 被挤在列表末尾;随后又指出索引详情头部同样差劲。

调整:

- 返回按钮移出内容区,放进页面头部(Sampling 控件那一行)左侧:详情页显示 `‹ Overview`,总览页仍是 "Sampling" 标签。标题因此从页面左边缘开始,和下方卡片共用同一列,不再被按钮挤出一个 L 形缩进,也少占一行高度。
- "Sampling" 标签本身从 16px 半粗改为 12px 弱化标签。它标注的是右侧采样控件,不是页面标题;此前和详情标题同为 16px 半粗,两个标题互相抢层级。
- 详情标题提升到 18px(`text_lg`),独占第一行;元信息统一放到标题下方、与标题左对齐的一行,空间不足时换行。
- 节点详情:元信息行 = 等宽字体节点 id chip + 每个角色一个 chip。id chip 是按钮(role=Button,tooltip "Copy node id"),点击写入剪贴板;不再把 id 拼在角色列表末尾。
- 索引详情:健康 chip 与标题同行。标题不再 `flex_1`,过长时先收缩并省略,chip 保持紧邻标题、不会被挤出头部;分片数改为 `1 primary shard · 0 replicas` 这样的完整短语,放在标题下方的弱化文本行。
- 详情页的降级头部(节点已消失/索引统计未到)不再用副标题重复正文已经说明的文案,改为只显示标题和正文。
- 新增稳定 test id:`monitoring-detail-title`、`monitoring-detail-meta`、`monitoring-node-id`、`monitoring-detail-health`;`monitoring-detail-back` 随按钮移到页面头部,id 不变。

测试与验证:

- `cargo test -p es-deck`:216 项通过;`ES_SPEC_SCHEMA=<8.19 schema> cargo test --workspace`:360 项通过。新增 `a_node_header_lists_the_roles_under_the_name`(断言元信息行在标题下方、与标题左对齐、id 只占一个 chip)和 `a_long_index_name_truncates_before_the_health_chip`(超长索引名先被截断,健康 chip 仍在头部内);`a_double_click_opens_a_node_detail_and_back_keeps_the_samples` 继续覆盖移到页面头部后的返回按钮。
- `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings` 通过。
- 真实窗口(本机 8.19.25,1280×801):详情页头部左侧显示 `‹ Overview`,其下标题与卡片左边缘对齐;节点详情标题下为 id chip 与 11 个角色 chip,一行内无横向溢出。索引详情头部结构由同一组件渲染,分片短语与健康 chip 由无头测试覆盖。

未验证:

- 索引详情头部本批未在真实窗口截到图(窗口交互受限),只由无头测试与同一头部组件的节点页实测覆盖。
- 窄窗口下角色 chip 会换行成多行,未逐一核对换行后的头部高度与下方卡片间距。
- id chip 的点击复制只在无头测试之外由可访问性树确认是按钮,tooltip 与剪贴板写入未在真实窗口实际点击验证。
- 浅色主题、纯键盘焦点顺序与屏幕阅读器朗读顺序未核对。



### 16.10 紧凑化改版(2026-12-04,第四批)

起因:用户指出界面与 Magpie 的差距明显——Magpie 的页面紧凑、只呈现关键信息,而我们的详情页堆了四张大图、重复面板和大面积空白。目标从"把数据都画出来"改为"站在功能导向,为人服务"。

取舍原则:

- 一屏先回答"现在怎么样":指标数字条 → 一处趋势 → 明细表。
- 同一信息只出现一次;没有数据时用一行说明原因,而不是保留一个空面板。
- 历史只保留一个图表区,用切换看吞吐或延迟,不再让四条曲线各占一张卡。

调整:

- 详情页指标卡改为紧凑单元格:色点 + 标签、28px 数字、可选的进度条/分片条、一行弱化说明;卡内不再画迷你曲线。资源带 160→112,累计带 110→96,IO 带 140→96,索引摘要带 120→112。
- 节点/索引详情的 2×2 图表(每张 150px)和总览的两张延迟卡合并为一个 Trends 面板:标题右侧是 Throughput / Latency 两个分段按钮,下方两个并排图表(绘图区 136px、3 个 x 刻度、无 y 轴和网格)。两个序列都还画不出线时,面板折叠为一行说明,不显示两个空图。
- 总览:删除独立延迟卡片区,由同一个 Trends 面板承担;vital 卡右上角的刻度(如 "100%")删除——它与当前值并列,容易被读成第二个数值。
- 索引详情:删除 Shard health 面板;active/unassigned 堆叠条移入摘要带的 Active shards 卡(id 仍为 `monitoring-index-shard-mix`),Initializing/Relocating 只在非 0 时追加到说明行。页面结构变为 4 张摘要卡 + Trends + 分片表,与节点页一致。
- 节点表、索引表、分片表高度按行数计算(28px 表头 + 30px/行 + 12px),上限 240px;1 个节点不再显示 240px 的空表体。
- 修复索引副标题丢失计数的问题,现在显示 `1 primary shard · 0 replicas`。
- 本节的高度、图表区和 Shard health 描述取代 §16.8 中详情页的对应部分;§16.9 的头部排版仍然有效。
- 删除随之不再使用的 `render_detail_chart`、`chart_rows`、`legend_item`、`render_detail_panel`、`Unit::axis_text`。

测试:

- `cargo test -p es-deck`:218 项通过;`ES_SPEC_SCHEMA=<8.19 schema> cargo test --workspace`:362 项通过。
- 新增 `the_overview_trends_wait_for_two_rates`(只有一个速率点时折叠为一行)与 `the_overview_trends_draw_when_rates_exist`(两个速率点后出现两个图)。
- `the_band_shows_the_newest_figure_and_one_reading` 增加 Throughput/Latency 切换断言;`an_index_detail_shows_cards_and_a_shard_mix` 断言摘要内的分片条存在、独立的 Shard health 面板不存在;`the_dashboard_fits_its_scroll_area_to_the_window` 先把窗口缩到 1280×600 再断言溢出,避免紧凑布局下内容恰好放下而测试失去意义。
- `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings` 通过。

真实窗口(本机 8.19.25,1280×801):

- 总览:vital 条 + 一个 Trends 面板 + 节点表(单节点约 70px)+ 索引表;单节点时不再有大片空表体,索引列可见。
- 节点详情:资源 4 卡(含进度条)、Trends、累计 6 卡、线程池同屏;IO 带因 macOS 不返回 `fs.io_stats` 而隐藏。
- 索引详情(es-deck-demo):4 卡摘要含分片条、Trends、Shard details;副标题为 `1 primary shard · 0 replicas`,没有重复面板。
- 图表的 x 轴刻度不再重复,显示为 `-1m / -58s / -9s` 这样的三个点。

未验证:

- 窄窗口(<1000px)下两个图表并排、切换按钮与表头的排布;浅色主题。
- 切换按钮的纯键盘焦点顺序与屏幕阅读器朗读顺序。
- 真实集群有非零延迟样本时的 Latency 曲线(本机空闲,延迟样本为 0,只有无头测试覆盖)。
- 一次全量 workspace 测试在并行负载下出现 1 个偶发失败;随后单独重跑 6 次与两次全量测试均通过,失败用例名未捕获,未能定位。

### 16.11 本地历史实现(2026-12-04)

#### 存储取舍:JSONL 而不是 SQLite

`rusqlite`(bundled)会引入 C 依赖、构建脚本和可观的编译/包体积,而本需求只有一个写入模式(追加数值样本)和两个读取模式(按时间窗读取、按保留期清理)。按 CLAUDE.md 的"依赖要保守",本批不新增 crate,改用 JSONL:

- 一行一个 `HistoryPoint`;解析失败的行被跳过并计数,崩溃留下的半行不会让整个历史不可读。
- 写入由 `es-deck` 中一个后台 writer task 串行完成,追加、清理、清除走同一个队列,避免清理重写文件时与追加互相覆盖。
- 读取、清理都在后台执行,UI 线程只接收 `Vec<HistoryPoint>` 快照。
- 读取是线性的。默认 5 秒采样、保留 7 天约 12 万行;文件大小随保留期与采样间隔增长,本批未做真正的规模基准。

代价:不能像 SQLite 那样用索引查询任意时间窗;切换时间范围要重新读文件。以默认规模这是后台的一次线性扫描,但真实大集群/长保留期尚未实测。若以后需要复杂查询或长时间保留,再评估 SQLite,并按 `docs/dashboard.md` §16.4 的原始选择迁移。

#### 文件与隐私

- 样本:`dirs::data_local_dir()/elasticsearch-deck/monitoring-history.jsonl`(应用本地数据目录;Windows 为 `%LOCALAPPDATA%`,避免大文件跟随漫游配置)。
- 设置:`dirs::config_dir()/elasticsearch-deck/dashboard.json`,内容只有 `enabled` 与 `retention_days`。
- 每条样本以 `connection_key(connection name)` 的 FNV-1a 输出标识连接;文件里没有连接名、URL、用户名或凭据。FNV-1a 是手写的小函数,因为 `DefaultHasher` 不保证跨 Rust 版本稳定。
- 不存原始响应,不存节点/索引明细;只存总览图需要的集群级数值与时间戳。节点和索引详情的历史仍只在内存中。
- 关闭保存后不再追加样本,但已有文件保留;清除按钮只删当前连接的样本,其他连接不动。保留期清理作用于整个文件。

#### 采集与窗口

- 保存只发生在 Dashboard 正在采样时:离开 Dashboard 页或暂停时不会新增样本;窗口失焦、最小化或隐藏到托盘都继续写入。
- 每条样本包含:健康状态、节点/分片计数、活跃分片百分比、文档/存储合计、CPU/堆/磁盘最大值、索引/搜索速率与加权延迟、GC 占比、拒绝速率。速率在写入时用上一个样本算好,跨重启后仍可直接画线。
- 保留期可选 1 / 3 / 7 / 14 / 30 天,默认 7 天;切换连接、启动采样和修改保留期时触发清理。
- History 区块范围可选 1 小时 / 6 小时 / 24 小时 / 7 天,默认 24 小时;切换范围重新读文件。
- 图表最多 240 点。百分比按桶取最大值(保留最差节点),速率和延迟按桶取平均;桶保留首尾范围,不改变 X 轴跨度。
- 内存中最多保留 20 万条已加载样本,超出后丢最旧的。默认 5 秒 / 7 天约 12 万条,仍在上限内;2 秒间隔跑满 7 天会触顶。

#### 界面

- History 并入总览页底部,与实时采样同屏滚动查看;没有独立 History 页面,也没有页头按钮或标签页。
- History 区块:标题行(范围、是否保存、跳过的坏行 chip),4 张摘要卡(样本数、覆盖时长、最后样本、健康告警),工具栏(范围、保留期、Saving 开关、Clear),一个 Trends 面板(可切 Pressure / Throughput / Latency)。
- 本地文件在页面显示时读取一次,同一连接再次进入复用内存中的样本;切换范围重新读取。关闭保存后不再追加,但已加载的样本仍在图表里。
- Saving 开关与保留期改动立即写入 `dashboard.json`;Clear 先弹确认框,确认后只清当前连接。
- 没有样本、读取中、保存关闭、坏行、读写失败都有各自的说明,不会把"未保存"画成 0。
- 稳定 test id:`monitoring-history`(总览页内的区块)、`monitoring-history-samples/coverage/latest/attention`、`monitoring-history-toolbar`、`monitoring-history-range-*`、`monitoring-history-retention`、`monitoring-history-saving`、`monitoring-history-clear`、`monitoring-history-chart-*`。

#### 测试与验证

- `es-client`:`monitoring_history` 6 项,覆盖连接键稳定且不含名字、两连接隔离、崩溃半行被跳过且下一次追加不被粘连、清理/清除、缺失文件、毫秒时间戳往返。
- `es-deck`:新增下采样(峰值/均值/首尾范围)、历史序列按范围过滤、时长期格式、切换连接清空视图、History 区块摘要卡与控件及两点画图;`cargo test --workspace` 中除依赖 `ES_SPEC_SCHEMA` 的补全用例外全部通过。
- `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings` 通过。

未验证:

- 未在真实窗口中人工查看 History 区块的深浅色、窄窗口和表格排布;本批只有无头测试。
- History 区块位于总览底部,其摘要卡与工具栏在 1280×801 窗口首屏之外;真实滚动、窄窗口下标题行 chip 的换行尚未人工查看。
- 没有用真实运行数日产生的文件测量读取耗时、文件大小和清理停顿;也没有在大集群上验证采样负载与写入开销。
- 保留期恰好在写入过程中到达、磁盘写满、数据目录不可写等真实故障路径只有代码级处理,未做故障注入。
- `dirs::data_local_dir()` 在三个平台上的实际路径与权限未逐一核对。
- 应用内告警(MO12)已在 §16.16 实现。

### 16.12 关闭到托盘(2026-12-04)

Windows 上关闭窗口按钮不再退出进程,也不再在任务栏留一个最小化窗口,而是像 Argus 一样隐藏到系统托盘;窗口失焦、最小化或隐藏都不影响采样。窗口的位置与最大化状态在隐藏、恢复之间保留。点托盘图标显示或隐藏窗口,右键菜单提供 Show / Quit;macOS/Linux 仍调用 `Window::minimize_window`。应用菜单的 Quit(macOS 也可 `Cmd+Q`)始终是明确退出路径。

实现:

- `tray.rs` 只在 Windows 上编译,用 `Shell_NotifyIconW` 添加托盘图标;托盘窗口建在 GPUI 的 UI 线程上,消息由 GPUI 的消息循环分发,因此托盘菜单的 Quit 可以直接 `PostQuitMessage`。Explorer 重启时按 `TaskbarCreated` 重新添加图标。
- `console.rs` 在窗口创建时注册 `Window::on_window_should_close`:Windows 上先隐藏到托盘,托盘不可用时退回最小化;其他平台仍最小化。Linux 客户区标题栏的关闭按钮走 `TitleBar::on_close_window`,接到同一个最小化路径。
- `monitoring.rs` 不观察窗口激活与可见性;采样只跟随 Dashboard 页是否打开与是否暂停。
- 页面切到 Console 时 `active` 仍会让采样停止;回到 Dashboard 或窗口恢复后立即采一次。

测试与验证:

- `cargo test -p es-deck monitoring_samples_while_the_page_is_open_and_running` 覆盖:恢复采样后模拟失焦并隐藏窗口,断言两个接口继续增加;再切到 Console 后断言停止。
- `cargo fmt --all -- --check` 通过。

未验证:

- 在 Windows release 构建上实测:关闭后窗口隐藏而非最小化,托盘点击恢复后矩形与最大化状态不变。托盘右键菜单与真实图标点击尚未用鼠标实测,只验证了消息路径。
- 托盘图标默认落在 Windows 11 的隐藏图标区,需要用户自行拖到任务栏;系统托盘被禁用时关闭会退回最小化。
- Linux 的关闭回调与最小化后的可见性上报未实测。

### 16.13 每个指标一种色相(2026-12-04)

指标带和趋势图原先都取 GPUI Kit 的 `chart_1..chart_5`,而这五个 token 默认是同一个蓝色的五个明度档,五张卡片放在一行时看起来像同一条序列。现在在 `appearance.rs` 里定义七种色相,沿用 §14 参考 Argus 时定下的方案并扩展到延迟图:CPU 蓝、JVM heap 紫、Disk 琥珀、Indexing 绿、Search 品红、Indexing latency 青、Search latency 黄绿;深色模式取同一色相更亮的一档。`chart_1..chart_5` 取前五个指标,延迟图通过 `chart_tone` 取后两个,因此速率图和对应的延迟图颜色不同,应用里不会出现两条同色曲线。圆点、线、面积填充和详情页图表都从这里取色。

新增表驱动用例按 HSL 色相角检查两套调色板,任意两条线的色相差都不小于 30°,防止以后又退回同一色相的不同明度。

### 16.14 相对时间自己走(2026-12-07)

起因:页头的 `Updated 12s ago`、`Stale` 标记、索引表的 `last success` 等相对时间只在新样本到达时才重绘。暂停后 `Paused · updated 5s ago` 永远停在 5 秒;请求挂住(最长一个超时)时页头一直写着"刚刚更新",`Stale` 要等响应回来才出现。

调整:

- `Monitoring` 新增一个年龄时钟(`clock`),独立于采样任务:页面成为可见页时启动,切走时丢弃。每秒醒一次,只在页头文字与上次不同时才 `notify`:数据新鲜时每秒一次,超过一分钟后约每分钟一次,文字不变的秒不重绘。
- 暂停的页面和挂住的请求因此也会变老、也会在超过两个采样间隔后显示 `Stale`。
- `clock_tick(now)` 接收时间参数,测试不用睡眠就能推进。
- **后续修正(抖动)**:最初的实现每秒 `notify` 整个 `Monitoring`,整页重绘,趋势图/迷你图的相对时间刻度(`-12s`)每秒跟着变;状态文字又随文案长度变化,把左边的间隔/暂停/刷新按钮每次推开约 15px。现在状态文字是独立的 `AgeStatus` 视图,时钟只通知它、且只在文字与上次绘制不同时才通知,页面不再被时钟重绘;文字放进固定宽度的盒子,不再推动相邻控件。图表刻度回到只在新样本到达时更新。

测试与验证:

- 新增 `the_age_clock_redraws_only_the_age_and_only_when_it_changes`(时钟只重绘状态文字、文字不变不重绘、暂停后仍变老、页面本身不被重绘)、`a_changing_age_does_not_move_the_header_controls`(文案在 just now / 3s / Stale / 2m / 1h 间变化时三个控件的 x 坐标不变;在修复前的代码上确认会失败,位移 15px)与 `the_age_clock_follows_the_visible_page`(切页启停)。
- `console::tests::monitoring_samples_only_while_visible_and_running` 需要调整:时钟让测试执行器逐秒推进,`advance_clock(10s)` 内轮询任务会完成一次采样并开始下一次,原先在第一次响应后立即取快照会抢在第二次之前。该用例现在取快照前先等采样落定;被测行为(隐藏页不发请求)没有变。

未验证:

- 状态文字的固定宽度(10.5rem)按最长文案 `Stale · updated 59m ago` 估计,没有在真实窗口、不同字号缩放下核对是否被裁切。
- 页面在后台但可见时时钟仍在走(只在切走页面时停),未区分最小化/托盘隐藏。

### 16.15 拒绝数的变化量(2026-12-07)

起因:线程池表只显示累计 `Rejected`,看不出哪个池在拒绝、是不是还在涨;节点表的 `Rejected/s` 是各池之和的速率,0.2/s 这样的小数会把"5 秒内被拒绝 1 次"藏起来。

调整:

- `es-client`:新增 `pool_rejections`(同一节点两次采样之间每个池的差值)与 `cluster_rejections`(两次采样都在的节点求和)。计数回退(节点重启)记 0;只在一边出现的池/节点、没有 `rejected` 计数的池不计入,不当成 0;没有任何节点报告线程池时集群合计为 `None`。
- 节点详情的线程池表在 `Rejected` 后新增 `New` 列:非 0 显示 `+12`(警告色),0 显示 `0`,没有可比较的上一次采样显示 `—`。符号和文字区分,颜色只是重复。面板标题旁标明覆盖的时长(`New: rejected in the last 5s`),因为暂停后恢复时对比的是暂停前的样本。
- 概览健康带在最近一次间隔内集群有拒绝时出现 `Rejected  +N in 5s`(警告色),没有时不显示,与 Relocating / Initializing 的约定一致;页头 aria 摘要同步加入。
- 节点统计请求失败时数据不变但仍会走一遍同步,拿它和自己比较会得到"0",所以只有这次确实拿到新响应才更新;失败期间保留上一次的真实计数。
- 没有新增请求,也没有新增存储;历史文件里已有的 `rejected_per_sec` 不变。

测试与验证:

- `es-client`:`pool_rejections_are_the_difference_per_pool`、`cluster_rejections_sum_the_nodes_present_in_both_samples`(重启回退、新池、无计数、节点加入/离开)。
- `es-deck`:`rejections_show_as_a_change_since_the_previous_sample`(详情页每池标签与覆盖时长、概览摘要、失败调用保留旧计数、零拒绝时健康带不再提及)、`rejection_counts_read_differently_from_the_cumulative_column`。
- `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test -p es-client -p es-deck` 通过(es-deck 247 项)。没有跑含 `ES_SPEC_SCHEMA` 的整仓测试。

未验证:

- 没有在真实窗口里看新列与健康带的排布,也没有在真实产生 rejected 的集群上核对(本机无集群)。窄窗口下健康带多一项后的换行未查看。
- 只做了当前一次间隔的变化量,没有画 rejected 的历史曲线(历史文件里已有速率,图表未接)。
- 两次采样跨度很长(暂停后恢复)时,变化量覆盖整个空档,只靠标题旁的时长文字说明。

### 16.16 应用内告警实现(2026-12-21)

按 §16.5 的范围实现 MO12,没有新增依赖、请求或轮询。

**调研(CLAUDE.md "调研优先")**:本仓库已有的采样、`cluster_rejections`、`NodeSample::heap_used_percent` / `disk_used_percent`、历史配置的读写模式都直接复用;通知界面用 GPUI Kit 自带的 `Button` + `PopupMenu`(与采样间隔、保留期菜单同一模式),没有自建面板。没有适合的第三方告警规则 crate(规则只有六条阈值比较,引入通用规则引擎得不偿失),判定逻辑因此手写,放在无 UI 依赖的 `es-client`。

**文件**

- `crates/es-client/src/monitoring_alerts.rs`:`AlertRule`、`AlertConfig`(serde,缺字段取默认值)、`AlertEngine`。纯函数式判定,无 I/O。
- `crates/es-deck/src/dashboard_alerts.rs`:`AlertCenter`(设置文件读写、本次会话的告警列表、未读数),不含 GPUI 类型,可直接单元测试。
- `crates/es-deck/src/monitoring.rs`:表头的铃铛按钮与菜单;`apply` 在产生新样本时调用 `AlertCenter::observe`;切换连接时 `reset_connection`。
- 设置文件:`<config dir>/elasticsearch-deck/dashboard-alerts.json`,只含开关与阈值,不含集群地址和凭据。

**规则与默认值**

| 规则 | 条件 | 默认 |
|---|---|---|
| 集群变红 | `status == red`(`unknown` 不算) | 开 |
| 未分配分片 | `unassigned_shards > 0` | 开 |
| 节点离开 | 上一个样本有、当前样本没有的节点 | 开 |
| 堆内存 | 某节点堆使用率 > 阈值(默认 90%) | 开 |
| 磁盘 | 某节点最满的数据路径 > 阈值(默认 90%) | 开 |
| 拒绝任务 | 两个样本之间线程池拒绝数增量 > 0 | **关**(繁忙集群偶发拒绝很常见,默认开会让人学会忽略告警列表) |

- **边沿触发**:条件开始成立时告警一次,持续期间不重复;条件消失后再次成立才会新告警。
- **冷却**:同一规则与同一节点在冷却期(默认 15 分钟,可选 5/15/30/60)内再次开始时不告警,防止在阈值附近抖动的值刷屏。
- 阈值在 50–99% 之间取值,冷却至少 1 分钟;手改文件写出非法值时按范围夹取,非有限数取默认值。
- 缺失的指标不算超限(与表格里"缺了不当成 0"一致);重启节点导致的计数器回退不算拒绝。
- 总开关关闭时仍记住上一个样本,重新打开不会对关闭期间离开的节点补报。

**界面**:铃铛在表头采样控件左侧,有未读时显示数字。菜单依次为:最近告警(最多 12 条,新的在前,带相对时间)、全部标为已读、清除告警、告警设置子菜单(总开关、六条规则、堆阈值、磁盘阈值、冷却)。告警只在应用内显示,不写入历史文件,重启后清空。

**行为边界**:告警只在 Monitoring 采样运行时判定(页面可见或隐藏到托盘时继续采样,见 §16.12);页面不在前台且未采样时不会产生告警。铃铛只在 Monitoring 页内,侧栏图标栏暂无角标。

**测试**

- `es-client`:14 项,覆盖每条规则、阈值边界(严格大于)、未知与缺失值、持续不重复、冷却内抖动、节点离开只比较相邻样本、拒绝数与计数器回退、总开关与单条开关、阈值夹取、部分配置文件、无名节点。
- `es-deck`:`AlertCenter` 5 项(未读与已读、上限与顺序、切换连接、设置读写与非法文件、总开关);`a_polled_alert_reaches_the_bell` 经 `apply` 注入样本并断言铃铛在表头内;`alert_texts_resolve_for_every_rule` 防止缺翻译键时菜单显示键名;资源测试加入 `Bell` 图标。

**未验证**

- 真实窗口里菜单的弹出、键盘导航与子菜单焦点:无头测试只断言了铃铛的布局和状态,没有点开菜单。
- 中文界面下菜单的实际宽度与换行、浅色主题下的观感。
- 7.x 集群与真实大集群上的告警频率(拒绝数规则尤其依赖真实流量)。
- 侧栏图标栏角标、系统通知不在本次范围。
