# 代码审查发现

日期:2026-12-03
快照:工作区 22:25–22:27(审查期间有并发修改;行号以函数名为准)
基线:commit `e43cebe` + 未提交改动(monitoring / navigation)
配套文档:[`code-quality-report.md`](./code-quality-report.md)(整体评估、重复代码、大文件与设计模式)、[`rust-api-review.md`](./rust-api-review.md)(公共 Rust API 专项)

## 严重度定义

| 级别 | 定义 |
|---|---|
| P0 | 凭据/数据安全、数据静默丢失、生成非法输出 |
| P1 | 用户可见的错误行为、生命周期/竞态缺陷、测试门禁失效 |
| P2 | 健壮性、一致性、性能与可维护性问题 |

每条标注**验证方式**:`运行` 表示实际执行命令或复现;`代码` 表示静态阅读确认;`风险` 表示基于代码结构判断、未构造运行时复现。

## 修复状态(2026-12-03)

P0 与 P1 已全部修复,`cargo fmt`、`cargo clippy --workspace --all-targets -- -D warnings` 和
`ES_SPEC_SCHEMA=<spec>/schema.json cargo test --workspace` 均通过。

| 编号 | 修复 | 新增测试 |
|---|---|---|
| REV-01 | 草稿复用 `saved::sensitive`;命中时删除旧草稿,不落盘 | `a_draft_that_may_hold_credentials_is_never_written` |
| REV-02 | `Edit` 携带容器闭合符;数组 snippet 生成 `[$0]` | `snippets_follow_the_client_capability` 增加数组用例 |
| REV-03 | `generation` + `confirm_blocked`;确认时复查连接、页面、标签与只读 | `a_confirmed_request_is_rechecked_against_the_current_state` |
| REV-04 | 名单读取非 200 时不再覆盖缓存,返回 `Error::Response` | `a_refused_name_read_keeps_the_previous_names` |
| REV-05 | 隐藏 Console 页停止元数据轮询;Console 专属 action 加页面门控 | `a_hidden_console_page_stops_its_metadata_polling` |
| REV-06 | `generation` 守卫 schema 加载与延迟创建的 Data Browser;断开时取消加载 | 同上(断开后 `generation` 变化) |
| REV-07 | 关闭 Console 标签时总是移除 `Pane` | `closing_a_console_tab_drops_its_response_pane` |
| REV-08 | `begin()` 每次提问递增 revision,旧答案不能覆盖新卡片 | `only_the_latest_question_can_open_the_card` |
| REV-09 | `safe_cursor` 钳制越界游标并回退到字符边界 | `an_out_of_range_or_split_cursor_does_not_panic`;proptest 不再钳制 |
| REV-10 | 枚举成员携带 `since` 并过滤;query 参数诊断区分“未知”和“版本过新” | 版本矩阵测试 |
| REV-11 | macOS 菜单栏测试及其辅助方法加 `cfg(not(target_os = "macos"))` | `cargo test --workspace` 恢复通过 |
| REV-12 | 缺少 `ES_SPEC_SCHEMA` 时失败而不是静默通过 | README 两种语言同步 |
| REV-13 | 新增 `Error::Panicked`,不再把后台 panic 报成取消 | `a_panicked_task_is_not_reported_as_cancelled` |

---

## P0

### REV-01 `draft.txt` 绕过凭据保护,明文落盘

- 位置:`crates/es-deck/src/library.rs:50` `save_draft`;调用点 `crates/es-deck/src/console.rs:1259` `lint`
- 对照:`crates/es-client/src/saved.rs:44` `sensitive`;`crates/es-client/src/history.rs:28` `record`
- 证据:

```rust
// saved.rs / history.rs: saved and history refuse sensitive text
fn sensitive(text: &str) -> bool {
    text.contains("_security") || text.contains("_xpack")
}

// library.rs: the draft has no such guard
pub fn save_draft(&self, text: String, cx: &mut Context<Self>) {
    let path = self.draft_path.clone();
    cx.background_spawn(async move {
        let _ = std::fs::write(path, text);
    })
    .detach();
}
```

- 影响:用户在 Console 输入 `PUT _security/user/...` 后,400 ms 防抖即把全文写入配置目录的 `draft.txt`;下次启动原样恢复。保存 Console 与历史记录都会被拒绝,唯独草稿绕过,直接违反“凭据只存系统钥匙串”的产品约束。
- 建议:复用 `saved::sensitive`;命中时只在内存保留草稿(或明确提示不会恢复),并补一条防泄漏测试。
- 验证方式:代码(已确认三处保护逻辑)。

### REV-02 数组容器 snippet 生成非法 JSON `[$0}`

- 位置:`crates/es-dsl-lsp/src/lib.rs:223` `item`;`crates/es-dsl-lsp/src/lib.rs:317` `body_edit`
- 证据:

```rust
// body_edit: arrays and objects both mark `inside`
Some(Shape::Array) => {
    new_text.push_str("[]");
    inside = true;
}

// item: unconditionally replaces the last character with `$0}`
expanded.truncate(expanded.len() - 1);
expanded.push_str("$0}");
```

- 影响:对象 `{}` 正确;数组 `[]` 变成 `[$0}`。所有 `Shape::Array` 的 schema key(如 `fields`、`docvalue_fields`)在支持 snippet 的外部 LSP 客户端上会插入非法 JSON。应用内 GPUI 路径走 `InputEditsEvent`,所以现有测试与应用内表现都掩盖了它。
- 建议:`Edit` 携带闭合符,或按 `Shape` 选择 `]`/`}`;补 Object/Array 两组 snippet 表驱动测试。
- 验证方式:代码(已确认 `snippets_follow_the_client_capability` 只覆盖 Object)。

### REV-03 危险请求确认不复检只读模式与连接代际

- 位置:`crates/es-deck/src/console.rs:1317` `send`;`crates/es-deck/src/console.rs:1358` `confirm`
- 证据:

```rust
// send checks readonly before opening the dialog
if self.readonly && es_dsl_core::is_write(&req.method, &req.path) { ... return; }

// confirm's on_ok only re-reads the current http client
.on_ok(move |_, window, cx| {
    this.update(cx, |this, cx| {
        if let Some(http) = this.http.clone() {
            this.dispatch(http, req, window, cx);
        }
    });
    true
})
```

- 影响:对话框打开期间若连接被切换,或只读模式被开启,确认按钮仍会把旧请求发到新集群;`dispatch` 还会把结果写进当前活动标签页。与二次确认、只读拦截的产品目标相悖。
- 建议:记录发起时的连接 generation 与 target tab;`on_ok` 校验两者一致,并重新执行 `readonly && is_write` 判断;不一致时取消并提示。
- 验证方式:代码。

### REV-04 `ClusterMeta::refresh` 非 200 时清空缓存并误报在线

- 位置:`crates/es-client/src/meta.rs:56` `refresh`
- 证据:

```rust
// doc comment says a failed call leaves the previous data in place
let ok = |r: crate::Response| {
    if r.status == 200 { r.body } else { String::new() }
};
let (cat, alias) = (ok(cat), ok(alias));
...
let mut s = self.lock();
s.closed = closed;
s.sizes = sizes;
s.bound = bound;
s.names = names;
s.aliases = aliases;
s.names_at = Some(Instant::now());
```

- 影响:`_cat/indices` 或 `_alias` 返回 403/401/5xx 时被当作空 body,随后把 names/sizes/aliases/closed/bound 全部覆盖为空并刷新 TTL;`refresh` 仍返回 `Ok(())`,UI 因此继续显示 Connected。权限收紧或瞬时 5xx 会让整棵资源树空 60 秒,并给出错误的“连接正常”结论。
- 建议:非 200 不更新对应缓存;把“状态码 → 可选 body”显式化为 `Option`/`Result`,或返回带状态的错误。
- 验证方式:代码(与函数文档注释矛盾)。

---

## P1

### REV-05 隐藏页面仍轮询,全局 action 仍作用于隐藏 Console

- 位置:刷新循环 `crates/es-deck/src/console.rs` `connected`(约 3050 起);快捷键 `console.rs:274` `bind_keys`;根节点 action 注册 `console.rs` `render`
- 证据:

```rust
loop {
    if cx.update(|cx| cx.active_window().is_none()) { ... continue; }
    let reached = meta.refresh(&http).await.is_ok();
    ...
}
```

```rust
KeyBinding::new("ctrl-tab", NextTab, None),
KeyBinding::new(NEW_CONSOLE_KEY, NewConsole, None),
KeyBinding::new(CLOSE_TAB_KEY, CloseTab, None),
```

- 影响:停留在 Monitoring 页时,Console 仍每 2 秒醒一次、每 60 秒请求 `_cat/indices` + `_alias`;`NextTab/NewConsole/CloseTab/ReopenTab` 是 `None` 上下文,会操作看不见的标签页。`Send` 已加 `page != Console` 早退,说明问题已被部分意识到,但只覆盖了一个入口。
- 建议:循环内检查 `self.page == Page::Console`;Console 专属 action 按 page 门控或绑定上下文;补页面切换的无头测试。
- 验证方式:代码。

### REV-06 断开连接不取消 schema 加载,过期结果可落地

- 位置:`crates/es-deck/src/console.rs:2676` `disconnect`;`connected` 内的 `schema_load`
- 证据:

```rust
// disconnect
(self.refresh, self.catalog, self.sending) = (None, None, None);
// schema_load, client, index, cluster_version are not reset

// connected
self.schema_load = Some(cx.spawn(async move |this, cx| {
    let loaded = cx.background_spawn(schema_source::load(dir, version)).await;
    ...
    this.use_index(index, version, fields, cx)
}));
```

- 影响:断开或快速切换连接后,旧 schema 加载完成仍会 `use_index`,导致补全索引/版本与当前集群不一致;同类问题也存在于延迟创建的 Data Browser。
- 建议:引入 `connection_generation: u64`;所有异步结果落地前比对;`disconnect` 取消 `schema_load`。
- 验证方式:代码。

### REV-07 关闭 Console 标签后 `panes` 永不清理

- 位置:`crates/es-deck/src/console.rs:1980` `close_tab`;`Pane` 定义在 `console.rs:718`
- 证据:

```rust
let browsing = self.browsers.remove(&closed).is_some();
if browsing {
    self.panes.remove(&closed);
}
```

- 影响:只有 Data Browser 会删除 pane;普通 Console 关闭标签时 pane 留在 `panes` 中。`Pane` 持有 `full_body`(完整响应,不受 2 MB 展示限制)、`parsed`、`tree` 等;`closed_tabs` 上限 10,`panes` 没有上限。长时间会话可积累数十到数百 MB。
- 建议:Console 标签关闭时同样移除 pane(重开时重建空响应),或给 pane 响应体加容量上限。
- 验证方式:代码。

### REV-08 Hover 的 revision 只在 close 时递增,旧答案可覆盖新卡片

- 位置:`crates/es-deck/src/hover_card.rs` `revision/show/close`;`crates/es-deck/src/completion.rs` `LspHover::hover`
- 证据:

```rust
let asked_at = self.card.read(cx).revision();   // same revision for every token
...
card.show(asked_at, range, request, markdown, cx);

pub fn show(&mut self, asked_at: u64, ...) {
    if asked_at != self.revision { return; }
    self.open = Some(Open { range, ... });       // does not verify the token
}
```

- 影响:指针从 A 快速移到 B 时,两个请求持有同一 revision;A 的答案晚到会覆盖 B 的卡片,位置按 A 的 range 计算。
- 建议:每次打开新 token 时递增 revision(或增加 token/range 标识),`show/finish` 要求标识完全匹配;补乱序返回测试。
- 验证方式:代码(机制确认,未构造运行时复现)。

### REV-09 公共补全 API 在越界/非字符边界游标上 panic

- 位置:`crates/es-dsl-core/src/complete.rs:55` `candidates_with`;`crates/es-dsl-core/src/json_path.rs:74` `path_at`
- 证据:

```rust
let line_start = text[..cursor].rfind('\n').map_or(0, |i| i + 1);
...
let (root, body) = body_root(endpoint, &text[start..cursor])?;
```

```rust
let start = block.body.start.min(cursor);
cursor_at(&text[start..cursor]).path
```

- 影响:`cursor > text.len()` 或落在多字节字符中间会 panic。文档只写“byte offset”,没有约定必须合法;proptest 主动把游标钳到边界,恰好绕开了该缺陷。违反“对任意 JSON 前缀不得 panic”的承诺。
- 建议:入口统一 `cursor.min(text.len())` 并回退到 `is_char_boundary`,或引入已验证的 `Cursor` newtype;补越界/UTF-8 中间偏移测试。
- 验证方式:代码(与 `complete.rs` 末尾 proptest 的游标钳制对照)。

### REV-10 枚举值与 query 参数诊断未按集群版本过滤

- 位置:`crates/es-deck-schema/src/lib.rs:152` `SpecMember`;`crates/es-dsl-core/src/complete.rs:778` `values`;`crates/es-dsl-core/src/analyze.rs:247` `query_params`
- 证据:

```rust
#[derive(Deserialize)]
struct SpecMember { name: String }          // member-level availability is dropped
```

```rust
// values(): no version parameter at all
.map_or_else(Vec::new, |m| m.iter().map(|v| (v.clone(), true)).collect())
```

```rust
// query_params(): name-only check
if !name.is_empty() && !endpoint.query.iter().any(|p| p.name == name) { ... }
```

- 影响:8.15 集群连接 8.19 索引时,8.18 新增的枚举值会被补全;query 参数也不会像属性那样提示“needs version X”。直接违反“候选按当前集群版本过滤”。
- 建议:枚举成员改为带 `since` 的结构并在 `values` 中过滤;`query_params` 复用属性分支的 `visible/since` 逻辑;补版本矩阵测试。
- 验证方式:代码。

### REV-11 `cargo test --workspace` 在 macOS 上失败(3 个菜单栏测试)

- 位置:`crates/es-deck/src/console.rs` `render_titlebar:3346`;测试 `the_menu_bar_opens_on_press_follows_the_pointer_and_steps_with_the_arrows`、`hovering_the_closed_menu_bar_opens_nothing`、`a_focused_menu_opens_from_the_keyboard`
- 证据:

```rust
// menu bar is rendered only off macOS
.when(!cfg!(target_os = "macos"), |this| {
    this.child(div().flex_none().child(self.menu_bar.clone()))
})
```

```
missing ElementId NamedInteger("menu-trigger", 0) in scope []
test result: FAILED. 169 passed; 3 failed
```

- 影响:HEAD 已存在,不是本次改动引入;但项目要求“提交前必须通过 test”,而仓库没有 CI,门禁实际失效。
- 建议:测试加 `#[cfg(not(target_os = "macos"))]`,或让测试构建也渲染窗口菜单栏;补最小 CI。
- 验证方式:运行(`cargo test -p es-deck --bin es-deck menu`),并对照 `git show HEAD:...` 确认既有。

### REV-12 真实 schema 基准用例默认静默跳过

- 位置:`tests/completion_cases.rs:48` `completion_cases`;`tests/diagnostic_cases.rs` 同型
- 证据:

```rust
let Ok(schema) = std::env::var("ES_SPEC_SCHEMA") else {
    eprintln!("ES_SPEC_SCHEMA is not set: completion cases NOT run");
    return;
};
```

- 影响:`cargo test` 显示绿色,但 `tests/completion_cases/*.cases`(200 行真实 schema 用例)可能长期未执行。比失败更危险。
- 建议:CI 中设为必需;本地未设置时 `#[ignore]` 并在 CI 检查,或直接 panic 提示配置。
- 验证方式:代码。

### REV-13 `Task` 把后台 panic 伪装成“请求已取消”

- 位置:`crates/es-client/src/lib.rs:187` `Task::poll`
- 证据:

```rust
Pin::new(&mut self.0)
    .poll(cx)
    .map(|r| r.map_err(|_| Error::Cancelled)?)
```

- 影响:`JoinError` 既表示 abort,也表示任务 panic 和运行时关闭。真实 bug 会被报告为用户取消,无法诊断。
- 建议:区分 `e.is_cancelled()` 与 `e.is_panic()`;panic 映射为内部错误并保留文本。
- 验证方式:代码。

---

## P2

| ID | 问题 | 位置 | 说明 / 建议 | 验证 |
|---|---|---|---|---|
| REV-14 | NDJSON payload 行没有语法诊断 | `analyze.rs:128` `units` | `body_root` 对普通文档行返回 `Err(FreeForm)`,`filter_map` 丢弃该行,`_bulk` 的 payload JSON 错误永远不会报;改为“自由格式”状态继续做 `syntax_error` | 代码 |
| REV-15 | 内层 nested 作用域回退到外层 | `complete.rs:269` `nested_scope` | 最近的内层 nested 尚无 `path` 时,`find_map` 继续向外找,补全外层字段;找到第一个 nested 即停 | 代码 |
| REV-16 | `_bulk` 分析近似 O(n²),请求块重复切分 | `analyze.rs:128`、`complete.rs`、`request.rs:36` | 每个换行前缀重新 `body_root`;多个入口各自 `split_blocks`;无 completion P95 基准 | 风险(静态分析) |
| REV-17 | `GET /` 补出空 label 候选 | `complete.rs` 路径补全 | `"/".trim_matches('/').split('/')` 得到 `[""]`,`match_rank("", "")` 通过;过滤 `!next.is_empty()` | 代码 |
| REV-18 | 请求行空前缀落到 body key 补全 | `complete.rs` `complete_request_line` | 光标在 `POST` 首字符/行首空白时弹出 body key,而非方法候选 | 代码 |
| REV-19 | `?pretty` 污染历史路径 | `console.rs` `dispatch` / `remember` | 先追加 `?pretty` 再记录;历史显示用户没输入的 URL;`contains("pretty")` 也会误判索引名 | 代码 |
| REV-20 | Palette 显示 `table:` 前缀;重命名可制造假 Browser | `palette.rs` `groups`;`console.rs` `rename_console` / `title_context` | 标签页用裸字符串 + 魔法前缀;引入 `TabKey` enum | 代码 |
| REV-21 | 重命名失败静默关框 | `console.rs` `rename_console` | 空名/重名时 `rename_saved` 返回 false,对话框仍关闭,无提示 | 代码 |
| REV-22 | 字节格式化两套实现 | `console.rs:4513` `human_size`、`targets.rs:184` `format_size` | GB 级显示 `2048.0 MB`;统一为一个函数 | 代码 |
| REV-23 | `base_url` 未拒绝 query/fragment | `es-client/src/lib.rs` `Client::new` | 字符串拼接会拼出 `host?x=1/index/...`;改用 `Url::join` 或 `path_segments_mut` | 代码 |
| REV-24 | `meta::fetchable` 允许 `.`/`..`,拒绝 `+` | `es-client/src/meta.rs:211` | `../_mapping` 会规范化到根;复用统一编码并显式拒绝 `..` | 代码 |
| REV-25 | 持久化并发写固定 `.tmp` 路径 | `es-client/src/store.rs:15` `write_atomic` | 多个 `detach` 写入可并发,临时文件同名;每文件串行队列或唯一后缀 | 代码 |
| REV-26 | 对网络数据做未校验索引与递归 | `console.rs` `rebuild_hits`;`hits_table.rs` `width_for`;`targets.rs` `field_tree` | 依赖 rows/kinds/docs 等宽;字段树无深度上限;边界加 `get` 与深度限制 | 风险 |
| REV-27 | 非测试 `unreachable!` | `es-client/src/lib.rs:304` `spawn` | 逻辑上不可达,但与“库代码不 panic”精神不符;重构为不可为 `None` 的结构 | 代码 |
| REV-28 | LSP 重复实现 core 的游标/范围规则 | `es-dsl-lsp/src/lib.rs:317` `body_edit` | 与 `json_path::{scan,bare_word}` 同套知识;由 core 提供 `replacement_range` 与 markdown 渲染 | 代码 |
| REV-29 | 公共 API 文档缺口 | `json_path.rs:24` `Cursor`、`analyze.rs` `Severity/Diagnostic`、`candidate.rs` `Shape` 变体、`schema.rs` `Index/Endpoint/Prop` | 违反“公共 API 写文档注释”;优先补 `Cursor` | 代码 |
| REV-30 | 清除全部历史无二次确认 | `console.rs` `clear_history` | 不可撤销;与删除 Console 的确认流程不一致 | 代码 |

---

## 测试缺口

| 缺口 | 说明 |
|---|---|
| 安全关键路径零覆盖 | 未发现测试触发 `send`、`danger`、只读拦截或“取消确认不发送”;REV-03 因此不会被发现 |
| `meta.refresh` 非 200/403 | REV-04 无回归测试 |
| 页面切换与 rail | 新导航没有 UI 测试(切换、快捷键、焦点、选中态、无障碍名) |
| 异步生命周期 | 连接切换、断开后 schema 落地、hover 乱序返回均无测试 |
| 草稿敏感内容 | REV-01 无测试 |
| 版本过滤矩阵 | 枚举值、query 参数的“版本未到”无测试 |
| 真实 schema 用例 | 默认静默跳过(REV-12) |
| 性能基准 | 无 criterion;O(n²) 与 P95 预算未验证 |

## 复现命令与结果

```bash
cargo fmt --all -- --check
# 通过

cargo clippy --workspace --all-targets -- -D warnings
# 通过

cargo test --workspace --no-run
# 通过(所有测试目标可编译)

cargo test --workspace
# es-deck: 169 passed / 3 failed
# 失败:console::tests::{a_focused_menu_opens_from_the_keyboard,
#       hovering_the_closed_menu_bar_opens_nothing,
#       the_menu_bar_opens_on_press_follows_the_pointer_and_steps_with_the_arrows}
# 因 es-deck 先失败,cargo 未继续运行 es-dsl-core/lsp/schema 的测试目标
```

## 核实说明

- 审查期间工作区被并发修改;`show_page` 的“同页不聚焦”问题在核实过程中已由后续编辑修复,故未列入。
- REV-08、REV-16、REV-26 为机制/结构判断,未做运行时复现,已在表中标注。
- 其余 P0/P1 均对照当前源码逐条确认;“影响”描述基于代码路径,未连接真实集群验证。
