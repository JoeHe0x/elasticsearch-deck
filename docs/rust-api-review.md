# 公共 Rust API 审查

日期:2026-12-03
快照:工作区 22:25–22:40
范围:`es-dsl-core`、`es-client`、`es-dsl-lsp`、`es-deck-schema` 的**公共 API 与库级惯用法**;不覆盖 `es-deck` 的 UI 内部实现
配套文档:[`code-quality-report.md`](./code-quality-report.md)、[`code-review.md`](./code-review.md)

## 审查方法

- 读取各 crate 的 `pub` 面与 crate 级文档,核对构造器、字段可见性、trait 设计、错误类型与资源所有权。
- `RUSTDOCFLAGS='-D warnings' cargo doc --no-deps --workspace`:**通过**(内部文档链接无损坏)。
- `cargo test --doc --workspace`:**0 个 doctest**。
- `cargo clippy -p ... --lib -- -W clippy::pedantic`:117 条提示(core 41 / client 62 / lsp 6 / schema 4,其余为汇总行)。
- 公开项计数(精确):core 52、client 97、lsp 2、schema 2;缺少前导文档注释的公共项 24 个(core 9 / client 15)。

## 结论摘要

公共 API 的整体骨架是健康的:**core 零运行时依赖、LSP 是薄适配层、`Fields` trait 把网络/缓存挡在引擎之外、`Auth` 的 Debug 脱敏与 `Task` 的 Drop 取消语义都处理得当**。

不足主要集中在“类型没有把不变量表达出来”:

1. `Version` 是 `[u32; 3]` 别名,`Option<Version>` 贯穿所有 API,无法表达“未知版本”的独立语义。
2. `Request` / `Response` 是字符串/裸字段结构,HTTP 方法与成败语义靠约定。
3. 公共错误类型不完整:`NoCompletion` 没有 `Display`/`Error`;`Error` 暴露 `reqwest::Error` 且全部 `String` 变体都无法携带状态码。
4. 同一个 `Edit` 在 core 与 LSP 各定义一份,`inside` 这个引擎信息滞留在协议层。
5. 数据不变量(等宽 `Hits`、`Candidate` 的 shape 仅限 key、`Index` 的可选字段)没有构造器或类型约束。
6. 公共 API 没有 doctest,`#[must_use]`/`# Errors`/`#[non_exhaustive]` 基本缺失。

---

## 1. 公共 API 面

| crate | 公共面 | 评价 |
|---|---|---|
| `es-dsl-core` | 52 项:请求块、JSON 路径、补全、hover、诊断、格式化、mapping/名称解析、安全判定、schema 类型 | 模块边界清晰;函数式 API,无全局状态 |
| `es-client` | 97 项:`Client`/`Task`、`Request`/`Response`、`Error`、`Auth`/`Config`、连接与钥匙串、browse/meta/catalog/hits/monitoring/history/saved | 资源所有权集中;但内部模块大量直接 `pub` |
| `es-dsl-lsp` | 2 项:`serve`、`serve_with` | 薄适配,方向正确 |
| `es-deck-schema` | 2 项:`convert`、`fill_docs` | 构建期工具,职责单一 |

---

## 2. 类型设计

### API-01 `Version` 用类型别名,无法表达“未知”

- 位置:`crates/es-dsl-core/src/schema.rs:11`
- 证据:

```rust
pub type Version = [u32; 3];
pub fn parse_version(s: &str) -> Option<Version>
```

- 问题:`Option<[u32;3]>` 出现在 `complete`、`candidates`、`hover`、`diagnostics`、`match_endpoint` 等几乎每个公共入口;`None` 同时表示“未连接/未知”和“调用方没传”。数组也不能挂方法(`is_at_least`、`branch()`),`doc_url` 只能自己解构 `[major, minor, _]`。
- 建议:改为 `struct Version { major, minor, patch }` + `Version::parse` / `impl FromStr`;需要“未知”时用 `Option<Version>` 或 `enum StackVersion { Known(Version), Unknown }` 明确语义。
- 验证方式:代码。

### API-02 `Request.method: String`,path 混合 query

- 位置:`crates/es-client/src/lib.rs` `Request`
- 证据:

```rust
pub struct Request {
    pub method: String,
    pub path: String,   // includes the query string
    pub body: Option<String>,
}
```

- 问题:方法没有类型约束,任意字符串可进入;`path` 同时承载路径与 query,`base_url` 校验、编码、`?pretty` 追加都只能做字符串判断(参见 REV-19、REV-23)。`reqwest::Method` 已在依赖里,却只用于内部。
- 建议:`method: reqwest::Method` 或自有 `enum Method`;把 query 拆成 `query: Option<String>` 或结构化参数;提供 `Request::get(path)`。
- 验证方式:代码。

### API-03 `Response` 只有 status/body

- 位置:`crates/es-client/src/lib.rs` `Response`
- 证据:

```rust
pub struct Response {
    pub status: u16,
    pub body: String,
}
```

- 问题:没有 headers(重定向、`content-type`、`Warning` 都拿不到);body 全量缓冲,`shortcut` 注释已承认;没有 `is_success()`、`body_or_error()` 之类的公共语义,导致调用方各自写 `== 200` / `< 300`(D8)。
- 建议:至少添加 `is_success() -> bool` 与 `body_ok() -> Result<&str, StatusError>`;长期把 body 改为可流式/可截断类型。
- 验证方式:代码。

### API-04 公共 `Error` 暴露 `reqwest::Error`,且变体不可扩展

- 位置:`crates/es-client/src/lib.rs:32`
- 证据:

```rust
#[derive(Debug, thiserror::Error)]
pub enum Error {
    Config(String),
    Method(String),
    Http(reqwest::Error),
    Response(String),
    Cancelled,
    Keychain(String),
}
```

- 问题:
  - `Http(reqwest::Error)` 把依赖类型写进公共 API,升级 reqwest 可能破坏下游;
  - `Config/Response(String)` 丢失状态码、URL、响应体等结构信息,UI 只能显示字符串;
  - 没有 `#[non_exhaustive]`,新增变体是破坏性变更。
- 建议:`Http(#[source] Box<dyn std::error::Error + Send + Sync>)` 或自有传输错误;`Response { status: u16, detail: String }`;加 `#[non_exhaustive]`。
- 验证方式:代码。

### API-05 `NoCompletion` 不是完整的错误类型

- 位置:`crates/es-dsl-core/src/complete.rs:15`
- 证据:枚举有 7 个明确原因(设计是好的),但未实现 `Display`/`std::error::Error`;`NoRequest`/`UnknownEndpoint`/`NoMatch` 也没有文档。
- 问题:调用方无法 `?` 到 `anyhow`/`thiserror` 链,只能手写 `match` 转文案;作为公共错误类型不完整。
- 建议:实现 `Display + Error`(手写或引入 thiserror;core 若坚持零依赖,手写即可),补齐变体文档。
- 验证方式:代码(grep 无 `impl ... NoCompletion`)。

### API-06 `Candidate` 的构造器是 `pub(crate)`,字段却是 `pub`

- 位置:`crates/es-dsl-core/src/candidate.rs`
- 证据:

```rust
pub struct Candidate {
    pub label: String,
    pub kind: Kind,
    ...
    pub shape: Option<Shape>,
    ...
}
impl Candidate {
    pub(crate) fn new(...) -> Self
}
```

- 问题:外部既不能调用 `Candidate::new`,又可以用结构体字面量绕过所有不变量;`shape` 仅对 key 有效的约定既没有文档强制,也没有类型强制。LSP 测试正是因为 `new` 不可见而手写结构体字面量。
- 建议:二选一:字段改私有 + 提供 `new`/builder/getter,或公开 `new` 并把不变量写进文档。对只读消费者,前者更好。
- 验证方式:代码。

### API-07 `Index` 是不设防的公开数据袋

- 位置:`crates/es-dsl-core/src/schema.rs:33`
- 证据:所有字段 `pub`,无构造器/校验;`enums: BTreeMap<String, Vec<String>>` 无法携带成员级 `since`(REV-10)。
- 问题:任何调用方都能构造不一致的索引(例如 `types` 里引用了不存在的类型);枚举版本信息在**数据模型层**就丢失了,不是过滤时补得回来的。
- 建议:枚举成员改为 `struct EnumValue { name: String, since: Option<Version> }`;为 `Index` 增加 `Index::from_parts`/校验或至少文档化不变量。
- 验证方式:代码。

### API-08 两个 `Edit` 类型,`inside` 滞留在 LSP

- 位置:core `crates/es-dsl-core/src/format.rs:10`;LSP `crates/es-dsl-lsp/src/lib.rs:308`
- 证据:

```rust
// core
pub struct Edit { pub range: Range<usize>, pub text: String }

// LSP
struct Edit { range: Range<usize>, text: String, inside: bool }
```

- 问题:`inside` 表达的是“插入后光标应落在容器内部”,属于补全语义,不是 LSP 协议;现在只有 LSP 客户端能享受该信息,应用内 GPUI 路径走另一套 `InputEditsEvent`,规则开始分叉。REV-02 的数组括号 bug 也源于这个拆分。
- 建议:core 的 `Edit` 增加 `inside: bool`(或 `CaretPlacement` 枚举),LSP 只做协议映射。
- 验证方式:代码。

### API-09 `monitoring::parse_*` 只接收 body,主动丢失 HTTP 状态

- 位置:`crates/es-client/src/monitoring.rs:164–284`
- 证据:

```rust
pub fn parse_health(body: &str) -> Option<HealthSample>
pub fn parse_nodes_stats(body: &str) -> Vec<NodeSample>
pub fn parse_indices_stats(body: &str) -> Vec<IndexStatsRow>
pub fn parse_index_health(body: &str) -> HashMap<String, IndexHealth>
```

- 问题:ES 的错误响应也是 JSON object,`parse_health` 会返回“字段全空的 Sample”,其余返回空集合;调用方拿不到状态码,无法区分 403、5xx 与“确实没有数据”。这正是 REV-04 同类错误语义问题的 API 根因。
- 建议:`parse_*_response(status: u16, body: &str) -> Result<Option<T>, Error>`;或让 `Response` 提供 `body_ok()` 后由调用方先判成败,并在文档里写明这一契约。
- 验证方式:代码。

### API-10 `Hits` 的等宽不变量没有类型保障

- 位置:`crates/es-client/src/hits.rs:26`
- 证据:

```rust
pub struct Hits {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<String>>,
    pub kinds: Vec<Vec<CellKind>>,
    pub docs: Vec<String>,
    ...
}
```

- 问题:`rows/kinds/docs` 必须与 `columns` 等宽,但结构体是公开字段,`es-deck` 直接按索引访问(REV-26);解析器一旦产生 ragged 数据,UI 会 panic。
- 建议:字段私有 + `Hits::new` 校验(或 `Rows` newtype 保证每行长度);至少添加 debug 断言与文档契约。
- 验证方式:代码。

### API-11 `Task<T>`:设计好,契约不完整

- 位置:`crates/es-client/src/lib.rs:174`
- 证据:

```rust
pub struct Task<T>(JoinHandle<Result<T>>);
impl<T> Task<T> { pub fn abort(&self) }
impl<T> Drop for Task<T> { ... abort ... }
```

- 问题:`Drop` 即取消的设计清晰,但没有 `#[must_use]`(丢弃即取消是重大语义,容易误用);`JoinError` 全部映射为 `Cancelled`(REV-13);未文档化 `Send`/`Sync` 条件与“在哪个 executor 上可以 await”。
- 建议:加 `#[must_use = "dropping the task cancels the request"]`;区分 panic/cancel;在类型文档里写明 executor 与线程要求。
- 验证方式:代码。

---

## 3. 惯用法与 API 指南

| ID | 问题 | 证据 | 建议 |
|---|---|---|---|
| API-12 | 缺少 `#[must_use]` | pedantic:53 条(core 纯函数、`Task`、`format_body`、`parse_*` 等) | 对纯函数与 `Task` 加属性 |
| API-13 | `Result` 返回函数缺 `# Errors` 文档 | pedantic:16 条 | 按 rustdoc 惯例补文档段 |
| API-14 | 公共枚举未加 `#[non_exhaustive]` | `Error`、`Kind`、`Shape`、`FieldKind`、`Severity`、`TypeRef`、`NoCompletion` 均无 | 库 crate 加 `#[non_exhaustive]`,避免下游穷尽匹配 |
| API-15 | `parse_version` 是自由函数,未实现 `FromStr` | `schema.rs` | 实现 `FromStr for Version`,保留便捷函数 |
| API-16 | const 名与导出名重叠 | `lib.rs` 的 `pub use complete::{... complete ...}` 与函数同名 | 保持现状可接受,但文档需说明 |
| API-17 | `Fields::names()/aliases()` 每次返回 `Vec<String>` | `fields.rs` | 热路径每键调用;缓存方每次克隆全部名称,建议返回 `Arc<[String]>` 或 `&[String]` 的拥有型句柄 |
| API-18 | `format!` 追加到已有 `String` | pedantic:11 条 | 用 `write!`/`push_str` 减少临时分配 |
| API-19 | 数值转换告警 | pedantic:7 条 `u64→f64`、2 条 `usize→u32`、2 条 `f64→u64` | 监控数值链路确认精度/截断是否有意;必要时使用 `try_into` |
| API-20 | `&Option<T>`、`Option<&T>`、`HashMap` hasher 泛化 | pedantic 各 1 条 | 按提示调整签名 |

> 说明:pedantic 不属于仓库当前的门禁(默认 clippy 已通过),以上是“公共库 API 硬化”建议,不是缺陷。逐条 `cargo clippy --fix` 可自动处理约 63 条。

---

## 4. 文档与可执行示例

- **Rustdoc 构建干净**:`RUSTDOCFLAGS='-D warnings' cargo doc --no-deps` 通过,说明 intra-doc link 没有损坏。
- **0 个 doctest**:公共 API 没有任何可执行示例。对 `complete`/`candidates_with`/`Client::send`/`Task` 这类核心入口,示例比文字更能固定契约。
- **文档缺口**(精确统计 24 个):core 9 个、client 15 个,结构体/枚举级集中在:
  - `json_path::Cursor` 及其字段(客户端最需要理解的结构之一);
  - `schema::{Index, Endpoint, Url, Prop, TypeRef}`;
  - `analyze::Severity`、`candidate::Candidate`、`highlight::Token`;
  - `es-client` 的 `Error`、`Auth`、`Config`、`Client`、`Hits`、`Catalog`、`Saved`、`AuthKind` 等。
  - 另有变体/字段级缺口:`Shape` 变体、`Diagnostic` 字段、`NoCompletion::NoRequest/UnknownEndpoint/NoMatch`。
- **文档与实现不一致**:`es-deck-schema` crate 文档写着 “`behaviors` / `attachedBehaviors` 被忽略”,但代码已实现 `open_key` 与 `attachedBehaviors`(schema `lib.rs:83–141、377、425`)。这是公共 crate 的误导性文档。
- 建议:核心入口补 doctest(`no_run` 也可);启用 `#![warn(missing_docs)]`;修正 schema crate 文档。

---

## 5. 边界正确性(API 契约)

- **REV-09**:`complete`/`candidates_with`/`path_at` 接受裸 `usize`,越界或非字符边界直接 panic。公共 API 应钳制并回退到 `is_char_boundary`,或引入 `Cursor` newtype(文档里已有一个同名结构 `json_path::Cursor`,但 `complete` 仍收裸 `usize`)。
- **`NoCompletion` 的原因设计很好**:每个空结果说明为什么为空,符合 CLAUDE.md 的“不得返回空结果而不说明原因”;但需要 `Display` 才能被调用方自然使用。
- **`parse_version` 的输入边界**:`"8.11.2.3"` 返回 `None`,`"8"` 返回 `[8,0,0]`;行为合理,但没有文档说明前导 `v`、空格、`-SNAPSHOT` 的处理(后者在 `Client::version` 里另行裁剪)。
- **`Request::at` 的游标契约**:文档写“byte offset”,但同样未说明非法游标的处理;虽然内部 `block_at` 不切片,后续使用仍可能 panic。

---

## 6. 依赖与分层

| 项 | 评价 |
|---|---|
| `es-dsl-core` 仅依赖 serde/serde_json | ✅ 零网络/UI 依赖,符合约束;也解释了为何不用 thiserror |
| `es-client` 公共错误暴露 `reqwest::Error` | ⚠️ 见 API-04 |
| `es-dsl-lsp` 仅 2 个公共函数,复用 core | ✅ 适配层方向正确 |
| `es-dsl-lsp` / `es-deck-schema` 使用 `anyhow::Result` | ⚠️ CLAUDE.md 写“库 crate 用 thiserror,应用层用 anyhow”;这两者是适配器/构建工具,可视为应用层,但规范需要明确,否则每次评审都要重新解释 |
| `es-client` 内部模块大量 `pub mod` | ⚠️ `browse/catalog/connection/history/meta/saved` 全部公开,公共面 94 项;若只想暴露 UI 需要的能力,可收窄为 `pub(crate)` 或 `pub use` 精选 |

---

## 7. 公共 API 测试

- 现有测试以“内部行为”为主;公共契约缺少:
  - 非法游标/非字符边界的 panic 测试(REV-09);
  - `Task` 的取消、panic、运行时关闭三种路径(REV-13);
  - `NoCompletion` 每种原因对外可见的文案;
  - `Error::reason()` 对每类错误的输出;
  - `Auth`/`Config`/`Connection` 的 Debug/序列化不泄漏凭据(已有部分);
  - doctest(当前为 0)。
- proptest 只有 `candidates_with` 一个入口,`hover`、`format_body`、`tokens`、`split_blocks`、`parse_mapping`、`parse_names` 都没有 fuzz。

---

## 8. 优先级建议

| 优先级 | 动作 | 理由 |
|---|---|---|
| P1 | 修 REV-09 游标契约;给 `NoCompletion` 实现 `Display/Error` | 公共 API 的 panic 与错误可用性 |
| P1 | core `Edit` 增加 `inside`,删除 LSP 本地 `Edit` | 同时修复 REV-02,消除规则分叉 |
| P1 | 修正 `es-deck-schema` crate 文档(behaviors 已实现) | 公共 crate 的误导性说明 |
| P1 | `Error` 加 `#[non_exhaustive]`,`Http` 不再直接暴露 reqwest 类型 | 降低下游耦合 |
| P2 | `Version` 改 newtype;`Request`/`Response` 增加方法枚举与 `is_success` | 类型安全与错误语义 |
| P2 | `Candidate`/`Hits`/`Index` 收敛构造器与不变量 | 防 ragged 数据与非法状态 |
| P2 | `monitoring::parse_*` 增加状态感知入口 | 修复“错误 body 当数据”的 API 诱因 |
| P2 | 补 `#[must_use]`、`# Errors`、doctest、`missing_docs` | 公共 API 的可发现性与契约 |
| P3 | pedantic 清理(`format!` 追加、数值转换、`&Option`) | 不改变语义的硬化 |

## 9. 未验证项

- 未发布到 crates.io,`#[non_exhaustive]` 的 semver 影响按“将来可能发布”评估。
- 未运行下游消费者编译测试;公共 API 的破坏性变更影响范围基于仓库内调用点。
- pedantic 的 117 条仅统计数量与类别,未逐条判断是否为有意写法。
