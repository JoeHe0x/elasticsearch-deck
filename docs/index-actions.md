# 索引与别名操作

日期:2026-12-07。状态:**已实现并通过无头测试;未在真实窗口与真实集群上验证。**
入口是左侧树中索引行与别名行的右键菜单(`crates/es-deck/src/targets.rs` 的 `target_menu`),请求由 `crates/es-client/src/manage.rs` 发出。

## 1. 范围

| 行 | 菜单项 | 请求 |
|---|---|---|
| 索引 | Show / Hide mapping | 无请求;展开或收起 mapping 字段,与行首箭头同一操作 |
| 索引 | Add alias… | `POST _aliases` `{"actions":[{"add":{"index":…,"alias":…}}]}` |
| 索引 | Remove alias ▸ `<name>` | `POST _aliases` `{"actions":[{"remove":{"index":…,"alias":…}}]}` |
| 索引(已打开) | Close index… | `POST {index}/_close` |
| 索引(已关闭) | Open index | `POST {index}/_open` |
| 别名 | Remove alias… | 先 `GET _alias/{alias}`,再对每个索引发 `remove` action |

别名行没有"Add alias":别名不能拥有别名。已关闭的索引不提供 Show mapping,因为关闭状态读不到 mapping;行首箭头同样隐藏。

## 2. 交互与安全

- **只读模式**:所有写操作在菜单中置灰;`Console::run_tree_op` 在真正执行前再检查一次,因此打开菜单后切换只读也无法写入。
- **二次确认**:Close index、Remove alias、Remove alias everywhere 都先弹确认框(危险色按钮)。Open index 和 Add alias 不弹确认。
- **连接切换**:对话框记录打开时的 `Console::generation`;连接在对话框打开期间变化时,确认不会把写操作发到新集群。请求返回后同样按 generation 丢弃过期结果。
- **失败提示**:非 2xx 时用 `browse::error_reason` 取 `error.root_cause[0].reason`(或扁平 `error`),显示状态码与原因;传输错误显示底层原因。成功用 success toast。
- **权限**:需要的集群权限与对应 REST API 相同(aliases 需要 `manage_aliases`,open/close 需要 `manage`)。403 原样显示服务端原因。

## 3. 刷新

写操作成功后调用 `ClusterMeta::invalidate()`,现有的 2 秒刷新循环会重新读取 `_cat/indices`、`_alias` 与已展开行的 mapping。因此:

- 新增/移除别名后,索引行的别名胶囊与 Aliases 分组在一个刷新周期内更新。
- 关闭索引后,行移到 `CLOSED` 分组;它原有的 mapping 展开被收起(`Targets::set` 中处理)。重新打开后再次展开会使用缓存字段,不发第二次请求。
- 新打开的索引在下一个周期出现。

## 4. 未验证

- 真实 7.x / 8.x 集群上的 `_aliases`、`_open`、`_close` 响应与权限差异。
- 名称含特殊字符时的 URL 转义(已在 `manage::segment` 实现,单测覆盖空格)。
- 真实窗口中右键菜单、子菜单与对话框的观感,以及中文输入法下的别名输入。
- 只读模式下禁用菜单项的无障碍朗读。
