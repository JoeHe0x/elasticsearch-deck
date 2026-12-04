# 界面设计优化建议

日期:2026-11-19。以下是对本项目界面的优化建议;涉及的 GPUI Kit API 已按 `gpui-kit = "=0.12.0"` 的源码复核(2026-12-03 从 0.10.0 重新核对)。

范围:与 PRD 已有条目(5.8 界面与体验、5.5 资源浏览、5.4 响应查看、5.9 多 Tab)对得上的才列入建议;不纳入本期的相邻能力列在 §3。

## 1. 标题栏面包屑(首选)

### 1.1 设计要点

- 标题栏左边用一行面包屑回答「现在在哪」:`连接 › 目标 › 当前请求/Tab`。
- 每段一个图标,段间用 `chevron-right` 分隔;名称过长时截断,不把标题栏撑开。
- 能切换的那一段带下拉提示:连接段切换连接,目标段打开 REST Console / 复制名字。
- 同一信息只在标题栏出现一次,树顶部不再重复连接名。

### 1.2 本项目现状

- 改造前,标题栏由 GPUI Kit 的 `TitleBar` 画(`crates/es-deck/src/console.rs:1911-1935`):Windows/Linux 先放菜单栏,然后是常用命令(`render_toolbar`,`console.rs:2064-2152`),右端是 ES 版本号和「连接名 + Database 图标 + 下拉」按钮。
- 连接下拉已经能切换连接、新建、管理(`render_connection_crumb`,`console.rs:1976-2033`),和面包屑的「连接」段是同一件事。
- 左侧树顶部已经有连接名和在线/离线点(`console.rs:2573` 附近),与标题栏的连接信息重复。
- Tab 名:`Data Browser` 存成 `BROWSER_PREFIX + 目标名`,`REST Console` 存成用户给的 console 名(默认 `Default`),见 `console.rs:1202-1289`。
- 当前光标下的请求块已经能解析出 `method`/`path`(`es_dsl_core::request::{Block, block_at}`),`active_block` 目前只记了范围(`console.rs:348`、`446-453`)。

### 1.3 建议方案

把标题栏的连接按钮升级成面包屑,信息按当前 Tab 变化:

```
macOS:      [红绿灯]  [DB] dev-cluster ▸ [Table2] logs-2026.11 ▸ [SquareTerminal] GET logs-2026.11/_search      ……  [命令按钮]  8.19.0
Windows/Linux: [菜单栏] [DB] dev-cluster ▸ [Table2] logs-2026.11 ▸ …                                          ……  [命令按钮]  8.19.0
```

- **连接段**:Database 图标 + 连接名,保留现在的下拉(切换 / Add / Manage)。连接断开或连不上时该段变灰或加危险色,替代树顶部那个点。
- **目标/请求段**:
  - Data Browser Tab:Table2 图标 + 索引或别名。点击弹菜单:`Open in REST Console`、`Copy name`,和树里的右键菜单同源。
  - REST Console Tab:显示光标所在请求的 `METHOD path`(例如 `GET _cluster/health`),没有请求行时显示 console 名。这比只显示 console 名有信息量,也符合「路径」的直觉。
- **可选第三段**:console 名(仅当第二段显示请求时)。已实现为只读段,尚未做成点击弹出已保存 console 列表;那需要复用现在的 `select_tab` 逻辑。
- 连接不存在或未连接时,连接段显示 `Connect…` 并打开连接对话框,保持现有行为。
- 左侧树顶部去掉连接名,只保留在线点和操作按钮,避免同一信息出现两次。

### 1.4 落地要点

- 0.12.0 自带 `gpui_component::breadcrumb::Breadcrumb`(`breadcrumb.rs`),但它只接受纯文本 label,没有图标、圆点和自定义 child。两种选择:
  1. 用它做骨架,段与段之间自动加 `chevron-right`,但图标/圆点做不进去;
  2. 在 `es-deck` 内拼一个小的 crumb 行(`div` + `Icon` + 截断 + `max_w`),与下面的结构一致。**推荐 2**,它只是布局组合,不是重写组件。
- 点击区域必须 `on_mouse_down(MouseButton::Left, no_drag)`,否则和标题栏拖动冲突——现有连接按钮已经这么处理(`console.rs` 的 `no_drag`)。
- 目标是 Data Browser 时从 `self.browsers` 取键;是普通 Tab 时用 `active_block` 重新解析 `Block`,不要每帧解析整篇文档。
- 窄窗口下三段都要截断,连接名和目标名优先保留,console 段可以先隐藏(按宽度阈值)。
- 改动集中在 `render_titlebar`,外加一个小函数 `fn crumb_label(&self) -> (String, …)`;不影响 `Library` 持久化和任何 es-client 逻辑。

### 1.5 工作量

小:半天左右(含无头测试断言 crumb 文本随 Tab 变化)。未渲染验证的红绿灯间距、截断观感要实际跑一次。

### 1.6 实现状态

两段式已实现(`render_crumbs`):连接段保留下拉切换,连接名左侧是在线状态点(连不上时用危险色),树顶部不再有连接名和状态点。第二段有两个来源:在左树选中一行时显示该行的路径(`Nodes › n1`;文件夹行只显示文件夹名,索引/别名的名字段仍带打开 REST Console 与复制名字的菜单;展开后的字段行是三级 `Indices › logs › msg`);否则 REST Console 显示 `console 名 › 光标所在请求行`(两段都有图标,请求行沿用编辑器同一套 token 配色与字重:method、路径、query 分别着色,没有请求行时只显示 console 名),Data Browser 显示索引/别名。单行选择、方向键移动、打开节点/索引、切换或重开 Tab 都会更新它;在编辑器里移动光标会把标题栏交还给请求行,即使光标仍停在同一个请求块内。树顶只剩右对齐的操作按钮,下方一条分割线;再往下是常驻的过滤输入框(不再由工具栏图标开关),输入即过滤,清空即复原。无头测试覆盖了目标段、请求行、树路径随选择变化、console 名与请求行两级以及重开请求后的标题栏,真实窗口渲染未验证。

## 2. 其他可借鉴项

| # | 能力 | 本项目对应 | 价值 | 工作量 | 建议 |
|---|---|---|---|---|---|
| 1 | 标题栏面包屑 | 标题栏 | 位置感、少一层点击 | S | **做**(§1) |
| 2 | 命令面板 `⌘/Ctrl+K` | U3(键盘优先) | 索引/命令/连接统一入口 | M | **做**,0.12.0 自带 `Command` |
| 3 | 状态栏连接信息 | V2 / U3 | 一眼看到连的是谁、什么身份、是否加密 | S | **做** |
| 4 | Tab 管理 | E5 / 5.9 | 关闭其他/右侧、重开、拖拽排序 | M | 做(已完成,见 §2.3) |
| 5 | 树行元信息 | B1 | 索引的文档数/大小/健康 | M | 做(需要扩 `_cat/indices` 字段) |
| 6 | 树的加载/失败/空态行 | B1 / U4 | 连接慢或失败时不是空白 | S | 做 |
| 7 | 结果表格右键菜单 | V3 / V6 | 复制单元格、列名、所选行为 CSV/JSON | S–M | 做(复制),导出属 V6 另行确认 |
| 8 | 会话恢复 | 5.9 持久化 | 窗口大小、面板开合、当前 Tab | S | 做 |
| 9 | 生产连接标记 | S3 只读模式 | 防止在生产集群误操作 | S | 建议(见 §2.7) |
| 10 | 空态引导卡片 | U5/U6 | 首次打开的落点 | S | 可做,现有空态已够用 |
| 11 | 键帽提示 | U3 | 快捷键可发现 | S | 随命令面板一起做 |

### 2.1 命令面板(最大的单项收益)

命令面板把连接、索引、已保存 console、命令、当前 Tab 切换都做成同一种条目,分组显示,每行可带图标、提示和快捷键;上下键移动、回车执行、Esc 关闭。对我们最合适的条目集:

- 连接:切换、新建、管理。
- 目标:每个索引/别名,回车开 Data Browser,`⌘Enter` 开 REST Console(和树的右键菜单一致)。
- 已保存 console:切换。
- 命令:发送当前请求、取消、格式化、历史、设置、主题、显示/隐藏树、断开连接、复制当前请求。
- 最近历史:按文本搜索后插入编辑器(可选,受 H1 范围)。

**调研结论(2026-12-03,对着 `gpui-component 0.12.0` 源码核过)**:按「仓库已有 → Kit 自带 → 第三方 → 手写」的顺序,Kit 自带的 `Command` 在第二级就够用,不手写、不引入新依赖(Apache-2.0,与 Kit 同一依赖)。核对到的事实:
- 条目 `CommandItem` 有 `label`、`icon`、`keywords`、`checked`、`disabled`、`child`;分组用 `CommandGroup`;`on_confirm(IndexPath)` 的 `section` 是组的位置、`row` 是组内位置,过滤不改变这些坐标。
- 条目绑 `Action` 时,确认会 `window.dispatch_action`。但面板放在 `open_dialog` 里,对话框由窗口的 `Root` 绘制、不在 `Console` 的元素树内,所以分发的 Action 到不了 `Console` 的处理器。因此**不绑 Action,按坐标路由**(`palette::pick_at`),直接调 `Console` 的方法。
- 自定义 `child` 的行每次渲染都会重新测量;所以只有命令行(十行左右,要显示键帽)用它,Tab、索引、连接行保持纯文本,让几千个索引的集群仍能用 Kit 缓存的行高(未对大集群实测)。
- 快捷键:文档原写 `Ctrl/Cmd+K`,但它是编辑器已有和弦(`Ctrl+K Ctrl+I` 文档、`Ctrl+K Ctrl+0/J` 折叠)的第一击,单独绑定会等第二击才触发,所以改用 `Ctrl/Cmd+Shift+P`(VS Code 习惯)。

0.12.0 自带 `gpui_component::command::{Command, CommandState, CommandGroup, CommandItem}`,条目可以绑 `Action` 并自动显示键位提示;`on_confirm(IndexPath)` 能拿到条目坐标,按坐标路由即可。宿主放进现有 `window.open_dialog` 或一个自绘 `occlude` 覆盖层;`Command` 的 `on_cancel` 文档写明应由宿主 Dialog 负责关闭。入口:标题栏中央或工具栏按钮 + `Cmd/Ctrl+K`,菜单里也加一项。

**实现状态**(`palette.rs`,`Console::show_palette` / `run_pick`):已做 `Ctrl/Cmd+Shift+P` 和 View › Command palette…,面板是一个 `open_dialog` 里的 `Command`,打开时对控制台取一次快照,分四组:Commands(发送、取消、格式化、新建 console、关闭 Tab、重开已关闭的 Tab、History、切换树、只读开关——按当前状态写成 `Turn readonly on/off`、Settings、快捷键;需要连接的在无连接时置灰,最后一个 Tab 不能关)、Tabs(当前的带勾)、Indices and aliases(回车开 Data Browser)、Connections(当前的带勾,回车切换)。空的组不显示。无头测试覆盖了按键打开、输入过滤、回车执行并关闭、置灰项不执行,以及分组、坐标映射的表驱动断言。**还没做**:`Cmd+Enter` 在 REST Console 打开索引(`Command` 的确认只给坐标,不区分 `secondary`,要自己处理)、已保存 console 条目、最近历史条目、标题栏上的入口按钮;焦点在关闭后是否回到编辑器、面板在真实窗口里的观感都未验证。置灰项上按回车会让面板关闭(没有命令执行),是 Kit 在没有可选行时的行为,没有追究具体是哪一层关的。

### 2.2 状态栏

状态栏约 22px,左端回答「光标在哪」,右端回答「上次请求结果如何」。已实现:左端是只读徽标(开启时)和光标所在的 JSON 路径——等宽字体,键与数组下标分开着色,下标做成小圆角块,整条路径可点击复制为 `query.bool.must[0]` 这种点号形式(含点或数字开头的键改用 `["…"]`);路径过长时保留末尾几段。右端是上次响应的状态码(2xx 用成功色、4xx/5xx 用危险色)、耗时、大小、命中数与截断提示,以及编辑器的诊断问题数(图标 + 文本)。集群 ES 版本已在状态栏右端显示(取自连接后的 `summary.version`)。连接身份也已接线(`connection-identity`,在版本号左侧):锁图标加 `host[:port] · 身份`——Basic 显示 `用户名 (Basic)`,其余显示 `API key` / `Bearer token` / `No auth`;`https` 用锁,`http` 用开锁,`https` 但证书不校验时用警告三角。图标悬停与无障碍文本补上传输方式(例如 `over HTTPS, certificate not verified`)。数据来自 `es_client::Connection::identity()`,host 经 URL 解析、不含 userinfo 和路径,不含任何密钥;连接名已在标题栏面包屑里,不必重复。真实窗口里的间距与窄窗口下的截断未验证。注意 CLAUDE.md 的凭据规则:URL 只能显示 host,不能带 userinfo 或 API Key。

### 2.3 Tab 管理

Tab 条可以有 `+ 新建`、拖拽排序、右上角「重开已关闭的 Tab」;右键菜单是 Close / Close Others / Close Tabs to the Right。我们只需要:`+` 新建 console、拖拽排序、重开最近关闭的 Tab。已实现:
- `+` 按钮(Tab 条末尾)、File 菜单的 New console 和 `Ctrl/Cmd+T`;新 console 命名为 `Console N`(N 取第一个空闲数),有文本后才保存,需要已连接。
- 右键菜单:Close / Close others / Close tabs to the right,已保存的 console 另有 Rename/Delete(最后一个 Tab 与没有右邻时置灰)。
- 拖拽排序(2026-12-03):Tab 上用 GPUI 的 `on_drag` / `on_drop`,拖到另一个 Tab 上就占它的位置(向右拖落在其后,向左拖落在其前);悬停目标用 Kit 的 `drop_target` 色高亮,拖动时跟手的是一个同样图标与名字的小卡片。落点按 Tab 的名字而不是下标查,拖动期间条目变了也不会错位。只改顺序,不切换当前 Tab。顺序不持久化,重启回到打开顺序(会话恢复见 §2.6)。
- 重开最近关闭的 Tab(2026-12-03):`Ctrl/Cmd+Shift+T`、File › Reopen closed tab、命令面板里的同名命令(没有可重开的 Tab 时置灰)。只记 Tab 的键,最多 10 个,换连接或断开即清空;文本在 `Library` 里,Data Browser 按目标重建。从未保存过的空 console 关闭时不记;重开时若 console 已被删除或改名则跳过,已经又被打开的也跳过,不会弹提示。重开的 Tab 放在条尾,不回到原位。
- 无头测试覆盖:`reorder` 的表驱动、真实拖放(`drag_to`)后顺序变化且当前 Tab 不变、重开顺序(后关先开)、跳过已删除与已重复的、断开连接清空、命令面板置灰条件。**未验证**:真实窗口里的拖动手感、拖动卡片的位置与观感、Tab 超出宽度滚动时拖到可视区之外。

### 2.4 树

- 行右侧的灰色 meta(如 `1.2M docs · 340 MB`):索引行显示文档数与大小、关闭索引显示 `closed`(PRD B1)。现在 `_cat/indices` 只取了 `index,status`(`es-client/src/meta.rs:61`),要加 `health,docs.count,store.size`,并在 `Row` 上加字段——会牵动 `es-client` 的解析和测试,故估 M。
- 加载/失败/空态行:连接中显示 `loading…`,失败显示可点击的 `Connection failed`,没连显示 `Connect to browse…`。我们的树在未连接时整个侧栏都不在(`render` 里 `self.http.is_some()`),所以这条价值中等。
- 键盘:树可以用 `tab_group` + `focus_next/focus_prev`;我们的树是 Kit 的 `ListState`,本身已有上下键和 `Confirm`,不必改。
- 已实现:索引/别名行左侧有展开箭头(独立的按钮,点击不会打开对象),展开后按 mapping 列出字段:对象与 `nested` 字段再带一层箭头,可逐级展开子字段,行首按层级缩进并在每级画一条竖线辅助对齐;多字段(`title.keyword`)和父级不在映射里的字段保持完整点号名,不平铺成假层级。每行按类型取图标(`text`/`keyword`/数值/日期/布尔/IP/地理/对象),字段名用等宽小字,类型名在右端弱化显示(右侧留出一列滚动条的宽度,避免被浮层滚动条挡住);mapping 还没取回时显示 `Loading fields…`,展开会向补全用的 `ClusterMeta` 缓存登记该目标,由同一个刷新循环取回,一次请求两处共用。关闭的索引不提供展开。过滤时展开的行仍显示字段。树收起时整组可调分栏只保留内容面板,不再在窗口左缘留一条分割线;树宽按上次拖动的位置记住。

### 2.5 结果表格

- 表头右键:`Copy column name`、按该列排序、隐藏列。我们的 `HitsTable::context_menu`(`hits_table.rs:206`)只给了整行 `Copy row as JSON`,因为 0.12.0 的 `TableDelegate::context_menu` 只给 `row_ix`。单元格选中已经做了,复制单元格值还差在 `render_td` 里给单元格挂一个复制动作(或把 `selected_cell` 暴露到工具栏),工作量 S。
- 行/选区导出 CSV/JSON:右键菜单和底栏都可以有,我们按 PRD V6 属 P1、不在本期,先把「复制」做好。
- 已实现(两个表格共用 `hits_table`):点击表头排序;右上角列菜单逐列显隐,隐藏过列时提供 `Show all`;最左固定 `#` 行号列,点 `#` 选中整行并在右侧打开该行完整文档(可复制、关闭),点字段单元格只选中单元格、不改变右侧文档;表头 tooltip 显示 mapping 类型(缓存里有才有)。Data Browser 的排序是服务端 `_search` 的 `sort`,改的是它自己生成的请求;REST Console 的排序只排已经返回的行,不重写用户的 DSL,所以不会把整个索引排好——要全局排序得自己在请求里加 `sort`。Console 的隐藏列、排序方向与打开的文档按 Tab 保存,切换 Tab 后回来仍在。
- 响应保存:对话框保留输入的名字;没写扩展名时补 `.json`,用户自己写的扩展名(含 `.txt`)保持原样。

### 2.6 会话恢复

会话恢复要存窗口 bounds、树与响应区的开合及尺寸、当前 Tab。我们的 `Library` 已经按连接保存 console 文本;缺窗口大小、面板开合和「上次激活的 Tab」。这与 PRD 5.9「重启后恢复 Tab」一致,建议补齐;文件格式沿用现有 `saved.json` 的写法。

### 2.7 生产/只读标记

可以给连接设颜色、把连接标成生产、危险操作用醒目配色。我们的 `readonly` 是全局开关,不区分连接。建议给连接配置加一个「生产」标记,开启后默认只读并在标题栏/状态栏用醒目颜色;这是 PRD S3 的自然延伸,但要先确认是否算范围变化。

### 2.8 菜单外观(2026-12-03)

应用里有三种菜单,能改什么各不相同(Windows 上实际运行后截图核对,浅色与深色各一张):

| 菜单 | 谁画 | 字体 / 样式 | 图标 | 快捷键 |
|---|---|---|---|---|
| 编辑器与响应区的右键菜单 | `NativeMenu`,Windows/macOS 由系统画 | 系统决定(Windows 是 Segoe UI 与系统行高、配色),**应用改不了** | 可以,`menu_with_icon` | Windows 可以:标签里 `\t` 之后的文字进系统菜单的右对齐快捷键列;macOS 的 `NativeMenu` 没有设置快捷键的口子 |
| 标签右键、树右键、连接下拉 | Kit 的 `PopupMenu`,GPUI 绘制 | 跟随主题字体与 `surfaces.elevated` | 可以,`PopupMenuItem::icon` | 绑定了 Action 就自动显示 |
| 顶部菜单栏(File / Request / View / Help,Windows/Linux) | `menu_bar.rs` 自己的 `MenuBar`(原先是 Kit 的 `AppMenuBar`);下拉是 Kit 的 `PopupMenu` | 触发器与下拉都跟随主题 | 可以:Kit 的 `AppMenuBar` 从 `gpui::MenuItem` 生成下拉,而它没有图标字段,所以改为自建,按动作名查图标(`menu_icon`) | 绑定了 Action 就自动显示 |

已做(右键菜单):
- 每一行带图标,Windows 上右侧显示快捷键(`Ctrl+Enter`、`Ctrl+K Ctrl+0` 这类;键名来自绑定用的同一组常量,有测试保证能被解析)。
- Cut / Copy / Paste / Select all 改为自己用同样的 Action 构建,带图标与快捷键;Kit 的 `default_context_menu` 没有图标,还会在代码编辑器前面放 Go to Definition 和 Show Code Actions,这里两者都没有提供者,所以永远是灰的,已去掉。只读的响应区里 Cut/Paste 置灰,Copy 与 Select all 照常。
- Windows 的系统菜单把 SVG 栅格化成位图,`currentColor` 会变成黑色:深色菜单里看不见,置灰行也不会变淡。所以图标在 Windows 上按菜单文字的颜色(与 `appearance.rs` 的主文字色同值)改写后再交给系统,置灰行用更暗的一档(`menu_look.rs`)。深色与浅色模式都实测过。
- 顺带修了一个遗漏:命令面板用到的 `Keyboard`、`TextAlignStart`、`X` 三个图标不在 `ExtraIcons` 里(资源源只打包 Kit 默认图标与这个清单),对应三行会是空白。已补进清单,并加了测试:面板每一行与两个右键菜单每一行的图标都必须能从资源源取到。

已做(顶部菜单栏,`menu_bar.rs`):
- 自建而不是改 Kit 的 `AppMenuBar`:它的触发器是写死的 ghost 按钮,字号、闲置色、悬停与展开色都不对外开放,下拉又没有图标。自建的保留了 Kit 版的行为:按下即展开、已展开时指向另一个菜单就换过去、Left/Right 逐个切换、Esc 关闭并把焦点还给原处(命令作用在原来获得焦点的控件上),下拉仍是 Kit 的 `PopupMenu`;触发器是 tab stop,聚焦后 Enter/Space 能展开。
- 触发器的样式与标签页同一套:悬停用 `surfaces.hover`,展开用 `surfaces.inset`,圆角取主题的小圆角;13px、Medium 字重(比其余界面的 14px 小一档、重一档:常规字重配淡色看着发虚,小一点而更实的字形既清楚又不盖过旁边的位置面包屑)。
- 闲置文字用完整的主文字色。第一版用 Kit 的 `muted_foreground`(浅色下约 4.2:1,低于 AA),实际看着发灰;改成前景色 75% 仍然偏淡,最终不再压低,层次只靠悬停和展开的底色。有测试保证主文字色对两种模式的底色都在 7:1 以上。
- 下拉里每条命令有图标;键入的快捷键提示由 Kit 的 `PopupMenu` 按绑定查找:**补全**显示的是 `Ctrl+I`(同一动作的第二个绑定,Kit 取了它),**文档**这类和弦只显示第一击(`Ctrl+K`)。这是 Kit 的行为,旧的 `AppMenuBar` 也一样,`PopupMenuItem` 没有覆盖提示文字的口子,尚未处理。
- 无头测试:按下展开、已展开时悬停切换、方向键环绕、Esc 关闭、聚焦后 Enter 展开、关闭时悬停不展开、每条命令的图标都存在且已打包。

没做:
- macOS 的顶部菜单是系统原生菜单,没有图标,也不受这里的样式影响;`MenuBar` 只在 Windows/Linux 用。
- macOS 与 Linux 上右键菜单的快捷键列(macOS 缺口子;Linux 走 Kit 的绘制回退,会把 `\t` 当文字打印,所以只在 Windows 加)。macOS 与 Linux 的外观**未实测**。
- 想让右键菜单也用应用字体,只能不用 `NativeMenu`:`Editor::context_menu` 只接收 `NativeMenu` 的构建器,要换成 `PopupMenu` 得拦截编辑器自己的右键处理,没有现成的口子,风险高,未做。

## 3. 不纳入本期

| 能力 | 理由 |
|---|---|
| 文档新增、删除、编辑单元格 | PRD 5.9 明确只读 |
| 导入数据、导出 CSV/JSON 文件 | 导出属 V6(P1),导入不在 PRD |
| 聚合结果的高级分析面板 | PRD V5 只到聚合结果表格(P2)。`_profile` 结果视图已于 2026-12-03 纳入范围,见 PRD 5.10 与 `docs/explain-profile.md` |
| 分屏 | PRD 没有 |
| AI 面板、自动更新、插件 | PRD 非目标 / 未在范围 |
| SSH 隧道 | PRD C6 为 P2 |
| 连接文件夹、颜色分组 | PRD 未提;可作后续开放问题 |
| 自建主题 token 体系 | 我们已有 `surface.rs` / `appearance.rs`,跟随 Kit 主题 |

## 4. 建议顺序

1. 标题栏面包屑(§1)+ 状态栏连接信息(§2.2):改动小、和现有标题栏/状态栏同一处。
2. 命令面板(§2.1)和键帽提示(表格第 11 项):U3 的核心;面板入口放标题栏。
3. Tab 管理(§2.3,已完成)、会话恢复(§2.6,下一项)。
4. 树行元信息(§2.4,需要动 `es-client`)、表格复制菜单(§2.5)。
5. 生产标记(§2.7)先确认范围再动。

## 5. 未验证

- 没有运行任何 UI,界面细节(间距、动画、菜单弹出位置)来自代码审阅,不是实测。
- 没有渲染本项目的面包屑/命令面板;0.12.0 的 `Breadcrumb`、`Command` 观感、`TitleBar` 在三种平台下的可用宽度都未实测。
- 标题栏面包屑在 1200px 以下窗口的截断策略、macOS 红绿灯左侧 80px 与 Windows/Linux 菜单栏的排布,需要实际跑一次再定。
- 树行元信息依赖 `_cat/indices` 的 `health,docs.count,store.size` 在 7.x/8.x 的返回格式,尚未对照真实集群。
- REST Console 表格的列菜单、行详情面板与客户端排序只做了无头断言,没有在真实窗口里看过;380px 的详情面板在窄窗口下的表现未实测。表头类型依赖 mapping 已经缓存,首次响应时可能还空着,重发或改列后才补齐。
