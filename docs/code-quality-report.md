# 代码质量评估报告

日期:2026-12-03
快照:工作区 22:25–22:27(审查期间有并发修改,行号可能漂移)
基线:commit `e43cebe` + 未提交改动(monitoring / navigation)
方法:静态阅读 + `cargo fmt/clippy/test` + 规范化重复窗口扫描 + 三条独立审查线交叉验证
配套文档:[`code-review.md`](./code-review.md)(逐条问题、证据与修复建议)、[`rust-api-review.md`](./rust-api-review.md)(公共 Rust API 专项)

## 1. 结论摘要

整体工程质量**明显高于一般原型**:依赖方向干净,补全引擎分层合理,测试量充足,生产代码几乎没有 `unwrap/expect/panic`。主要风险不在 Rust 技巧,而在结构与生命周期:

1. **单体文件**:`console.rs` 8,682 行(生产约 4,966 行),`Console` 60 个字段,承担连接、LSP、编辑器、标签页、响应表格、树、持久化、菜单、页面导航九类职责。
2. **语义重复集中**:文本级重复仅 0.7%,但 `Console` 与 `DataBrowser` 各有一套响应/表格实现,`es-client` 的请求与解析辅助分散,`es-dsl-core` 的类型下钻重复约十处。
3. **高优先级正确性/安全问题**:草稿文件绕过凭据保护、危险请求确认不复检只读/连接、`meta` 非 200 响应清空缓存并误报在线、LSP 数组 snippet 生成非法 JSON。
4. **测试门禁失效**:`cargo test --workspace` 在 macOS 上因 3 个菜单栏测试失败;真实 schema 基准用例在未设置环境变量时静默跳过;仓库没有 CI。

## 2. 量化基线

| 指标 | 数值 |
|---|---|
| Rust 总行数 | 26,661 |
| 生产代码 / 测试代码 | 17,185 / 9,476(测试占 35.5%) |
| `es-deck` | 17,399(生产 11,652 / 测试 5,747) |
| `es-dsl-core` | 4,118(生产 2,418 / 测试 1,700) |
| `es-client` | 3,603(生产 2,184 / 测试 1,419) |
| 文本级重复率(非测试有效行) | 82 / 11,537 = **0.7%** |
| `cargo fmt --check` | 通过 |
| `cargo clippy --workspace --all-targets -- -D warnings` | 通过 |
| `cargo test --workspace` | 失败:es-deck 169 通过 / 3 失败 |

> 重复率口径:对 52 个 `.rs` 文件做 7 行规范化窗口扫描(去注释、字符串归一、跳过 `mod tests`),统计落在重复窗口中的有效行。它衡量的是复制粘贴,不衡量“结构相同、命名不同”的语义重复,后者见 §4。

## 3. 大文件与复杂度

| 文件 | 总行数 | 生产 / 测试 | 判断 |
|---|---:|---:|---|
| `crates/es-deck/src/console.rs` | 8,682 | 4,966 / 3,716 | **严重超标**,应拆分 |
| `crates/es-dsl-core/src/complete.rs` | 2,002 | 991 / 1,011 | 大,但函数拆得细,主要是测试占地 |
| `crates/es-deck/src/targets.rs` | 1,459 | 1,130 / 329 | 偏大,`render_item` 365 行 |
| `crates/es-deck/src/connect.rs` | 1,007 | 882 / 125 | 表单与持久化编排混杂 |
| `crates/es-client/src/monitoring.rs` | 822 | 438 / 384 | 结构合理,不建议按行数拆 |
| `crates/es-deck/src/data_browser.rs` | 817 | 636 / 181 | 可接受,但与 Console 重复 |
| `crates/es-dsl-lsp/src/lib.rs` | 767 | 457 / 310 | 可接受 |
| `crates/es-deck-schema/src/lib.rs` | 774 | 474 / 300 | `convert` 约 99 行,可拆 |

### 超长函数(>100 行)

| 函数 | 位置 | 行数 |
|---|---|---:|
| `Console::render` | `console.rs:4521` 起 | ~396 |
| `Console::new` | `console.rs:866` 起 | ~347 |
| `Console::render_response` | `console.rs:4188` 起 | ~289 |
| `Console::render_status` | `console.rs` | ~170 |
| `Console::render_tabs` | `console.rs` | ~157 |
| `Console::dispatch` | `console.rs` | ~103 |
| `Console::connected` | `console.rs` | ~101 |
| `Targets::render_item` | `targets.rs:753` | ~365 |
| `DataBrowser::render` | `data_browser.rs` | ~225 |
| `palette::groups` | `palette.rs` | ~166 |
| `HistoryList::render_item` | `history_list.rs` | ~117 |
| `body_edit` | `lsp/lib.rs:317` | ~80 |

`console.rs` 的测试占 3,716 行且与生产代码同文件,进一步放大了维护成本。

### 拆分建议

沿用仓库已有的“能力 Entity”先例(`DataBrowser`、`Targets`、`HistoryList`),而不是新建全局 `models/`、`views/`:

- `Console` 保留为窗口壳与组合根;
- `ConnectionSession`:http / summary / meta / online / refresh / schema;
- `TabSet`:tabs / panes / browsers / closed_tabs / active;
- `ResponseArea`:run / hits / parsed / hidden / sort / detail / tree / full_body / view;
- `Diagnostics`:lint / flagged / problems / paint;
- 菜单与快捷键独立模块;
- 测试移到 `console/tests.rs`。

## 4. 重复代码

### 4.1 量化结论

文本级重复 **0.7%**,说明代码不是靠复制粘贴堆出来的。真正的问题是**语义重复**,且集中在会持续放大的位置。

### 4.2 热点清单

| # | 重复内容 | 位置 | 影响 |
|---|---|---|---|
| D1 | 表格重建 + `SelectRow` 订阅 | `console.rs:1494` `rebuild_hits` ↔ `data_browser.rs` `load` | 改一处漏一处 |
| D2 | 列显隐按钮 + 下拉 + 回调 | `console.rs` `render_response` ↔ `data_browser.rs` `render` | 约 30 行近似复制,Data Browser 已缺 `accessibility_label` |
| D3 | `toggle_column` / `show_all_columns` | `console.rs` ↔ `data_browser.rs:359` | 除重建调用外逐行相同 |
| D4 | 文档详情面板 | `console.rs` ↔ `data_browser.rs` | 宽度、字号已分叉 |
| D5 | 传输错误文案 / 失败 toast | `console.rs` `dispatch` ↔ `data_browser.rs` `load`;`connect.rs` | 同一错误两套文案 |
| D6 | 命令元数据 | 菜单、`menu_icon`、`KeyBinding`、右键菜单、`*_SHORTCUT`、帮助、Palette 六处 | 新增命令需同步 5–7 处 |
| D7 | 字节格式化 | `console.rs:4513` `human_size` ↔ `targets.rs:184` `format_size` | GB 级显示 `2048.0 MB`,行为不同 |
| D8 | GET 构造 / 成功判定 / JSON 数字 / 路径编码 | `es-client` 的 `monitoring/meta/catalog/browse/lib` | 成功判定 `==200` 与 `<300` 混用;两套编码器字符集不同 |
| D9 | `TypeRef` 下钻 | `complete.rs`、`analyze.rs`、`candidate.rs` 约 10 处 | 版本过滤缺口正是由此产生 |
| D10 | 引号/裸词扫描 | `lsp/lib.rs` `body_edit` ↔ `json_path::{scan,bare_word}` | 客户端与引擎对光标位置理解可能漂移 |
| D11 | 测试 fixture | `Client::new(...).unwrap()` 约 10 处、`LspClient::start(...)` 约 10 处、三套 `Index` | 测试维护成本 |

### 4.3 优先处理

1. 提取 `HitsView`,同时消除 D1–D4;
2. 建立命令注册表,消除 D6;
3. `es-client` 增加 `Request::get`、`Response::{ok_body,is_success}`、`json::{as_u64,as_f64}`、`encode_path_segment`,消除 D8;
4. core 增加统一的 `TypeRef` 访问器(`children`/`values`/`walk`),消除 D9,并统一版本语义。

## 5. 设计模式与架构约束

| # | 问题 | 证据 | 建议 |
|---|---|---|---|
| A1 | God Object | `Console` 60 字段(`console.rs:740`),3 个 `impl` 块,生产约 4,966 行 | 按 §3 拆分;`Pane` 手工快照应改为 `ResponseArea` 的 park/restore |
| A2 | 缺少 `ui_adapter` 层 | CLAUDE.md 架构约束 2;仓库无该模块;`docs/data-browser.md:155` 已承认 | 补齐,或正式修订约束,避免文档与代码不一致 |
| A3 | 页面模型半途而废 | `navigation::Page` 只有两项;Monitoring 仍以 `Console::render_monitoring` 占位方法存在 | 让 Monitoring 成为独立 Entity,Console 退回组合根 |
| A4 | 字符串建模状态 | 标签页 = 裸 `String` + `"table:"` 前缀 | 引入 `enum TabKey { Console(String), Browser(String) }` |
| A5 | 错误语义未建模 | `Task::poll` 把所有 `JoinError` 映射为 `Cancelled`;`meta.refresh` 用空串代表 HTTP 失败 | 区分 cancel/panic;失败用 `Option`/`Result` |
| A6 | 生命周期无代际 | 连接切换/断开后,旧 schema、浏览器、hover 结果仍可落地 | 引入 `connection_generation`,异步结果落地前比对 |
| A7 | 命名冲突 | `console::View`、`navigation::Page`、`hover_card::Page` | 重命名以区分“窗口页面 / 响应视图 / 文档卡阶段” |
| A8 | 渲染阶段有副作用 | `render` 内修改 `tree_shown` 并操作 split 状态 | 移到事件处理 |

## 6. 正确性与安全概览

完整清单见 [`code-review.md`](./code-review.md)。最高优先级:

1. **REV-01** `draft.txt` 绕过凭据保护,明文落盘;
2. **REV-02** LSP 数组容器 snippet 生成 `[$0}`;
3. **REV-03** 危险请求确认不复检只读与连接代际;
4. **REV-04** `ClusterMeta::refresh` 非 200 时清空缓存并误报在线;
5. **REV-05** 隐藏页面仍轮询、全局 action 仍作用于隐藏 Console;
6. **REV-06** 断开连接不取消 schema 加载,过期结果可落地;
7. **REV-07** 关闭 Console 标签后 `panes` 永不清理;
8. **REV-08** Hover 的 revision 只在 close 时递增,旧答案可覆盖新卡片;
9. **REV-09** 公共补全 API 在越界/非字符边界游标上 panic;
10. **REV-10** 枚举值与 query 参数诊断未按集群版本过滤。

## 7. 做得好的部分

- **依赖方向**完全符合约束;`es-dsl-core` 无 UI/网络依赖;`es-dsl-lsp` 是薄适配层,复用 core 的补全/诊断/hover。
- **引擎设计**:容错扫描器、`NoCompletion` 为每种空结果说明原因、endpoint/property 版本门控、表驱动用例、proptest。
- **取消语义**:`Task` 的 `Drop → abort` 简洁一致。
- **凭据路径**:`Auth`/`Connection` 的 Debug 脱敏、钥匙串封装、`reqwest::Error::without_url()` 都处理了。
- **测试**:9,476 行,占 35.5%;Data Browser 用 httpmock 走真实 HTTP;`active_frame` 的纯几何函数与测试质量高。
- **文档**:`docs/*` 对调研、取舍、未验证项记录清楚。

## 8. 改进路线

按“先让门禁可信,再修高风险,最后做结构整形”的顺序:

| 阶段 | 动作 | 预期收益 |
|---|---|---|
| 0 | 修 3 个 macOS 菜单测试 + 加 CI(fmt/clippy/test) | 让“提交前必须通过”可执行 |
| 1 | REV-01、REV-03、REV-04 | 消除凭据泄漏、错发请求、静默清空 |
| 2 | REV-05、REV-06、REV-07、REV-08 | 修正页面生命周期与异步竞态 |
| 3 | REV-02、REV-09、REV-10 + 基准 | 引擎正确性与性能预算 |
| 4 | 拆 `console.rs`,抽 `HitsView`,建立命令注册表 | 降低后续修改成本 |
| 5 | `es-client` 辅助收敛 + `ui_adapter` 决策 | 消除语义重复,统一错误/编码语义 |

## 9. 未验证项

- 未连接真实 Elasticsearch 运行(`it-cluster` 未启用);403/5xx、连接切换等结论来自代码阅读,没有运行时复现。
- 未测补全 P95,也没有 criterion 基准;`_bulk` O(n²) 为静态分析结论。
- 只在 macOS 跑了测试;Windows/Linux 未验证。
- Monitoring 页面仍是占位实现,其生命周期结论基于当前快照。
- 审查期间工作区被并发修改,`console.rs` 行号可能漂移;引用请以函数名为准。
