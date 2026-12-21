# 索引与别名操作

日期:2026-12-07;2026-12-21 增加创建与删除索引(PRD RM2)、模板只读详情(RM3)、任务详情与取消(RM4)和分片恢复只读视图(RM5)。状态:**已实现并通过无头测试;未在真实窗口与真实集群上验证。**
入口是左侧树中索引行与别名行的右键菜单(`crates/es-deck/src/targets.rs` 的 `target_menu`),请求由 `crates/es-client/src/manage.rs` 发出。

## 1. 范围

| 行 | 菜单项 | 请求 |
|---|---|---|
| 模板 | Show template | `GET _index_template/<name>` 或 `GET _template/<name>`(取行自带的请求行,只接受这两个前缀);结果以只读对话框展示格式化 JSON,可复制;不写入编辑器,双击行仍把请求放进 REST 控制台 |
| 索引、Indices 标题 | Show shard recovery | `GET _cat/recovery[/<index>]?format=json&h=index,shard,type,stage,source_node,target_node,files_percent,bytes_percent,time`;只读对话框展示对齐的文本表,未完成的恢复排在前面,最多 500 行;行菜单只看该索引,标题菜单看全部;已关闭的索引行不提供。不提供重试或移动分片等任何操作 |
| 任务 | Show task | `GET _tasks/<id>`(取行自带的请求行,只接受 `_tasks/` 前缀);只读对话框展示格式化 JSON,可复制 |
| 任务 | Cancel task… | `POST _tasks/<node>:<number>/_cancel`;写操作:只读模式置灰并在执行时再检查,点击后先弹确认框(说明已完成的部分不回滚、只有标明可取消的任务能取消、取消后任务可能继续运行一会儿)。只接受 `<节点id>:<数字>`,空 id、通配符、列表都在本地拒绝,不会变成无 id 或按 `actions`/`nodes` 的批量取消 |
| 索引 | Show / Hide mapping | 无请求;展开或收起 mapping 字段,与行首箭头同一操作 |
| 索引 | Add alias… | `POST _aliases` `{"actions":[{"add":{"index":…,"alias":…}}]}` |
| 索引 | Remove alias ▸ `<name>` | `POST _aliases` `{"actions":[{"remove":{"index":…,"alias":…}}]}` |
| 索引(已打开) | Close index… | `POST {index}/_close` |
| 索引(已关闭) | Open index | `POST {index}/_open` |
| 别名 | Remove alias… | 先 `GET _alias/{alias}`,再对每个索引发 `remove` action |
| 索引 | Delete index… | `DELETE {index}` |
| Indices 分组标题 | Create index…(标题右键菜单,以及标题行右侧的 `+` 按钮) | `PUT {index}`,仅在填写时带 `{"settings":{"number_of_shards":n,"number_of_replicas":m}}` |

别名行没有"Add alias":别名不能拥有别名。已关闭的索引不提供 Show mapping,因为关闭状态读不到 mapping;行首箭头同样隐藏。

## 2. 交互与安全

- **只读模式**:所有写操作在菜单中置灰;`Console::run_tree_op` 在真正执行前再检查一次,因此打开菜单后切换只读也无法写入。
- **二次确认**:Close index、Delete index、Remove alias、Remove alias everywhere 都先弹确认框(危险色按钮)。Open index、Add alias 和 Create index 不弹确认(创建对话框本身就是确认)。Delete index 的确认框写明索引名和"全部文档将被删除,且无法恢复"。
- **创建对话框**:索引名必填,主分片数与副本数可选,留空则使用集群默认值。名称按创建索引文档的规则在发请求前检查:必须小写,不含 `\ / * ? " < > |`、空格、`,`、`#`,不以 `-`、`_`、`+` 开头,不是 `.` 或 `..`,不超过 255 字节;冒号文档只说 7.0 之前可用且已弃用,不在本地拒绝,交给集群判断。主分片数须为不小于 1 的整数,副本数须为不小于 0 的整数。有问题时用提示说明原因并保持对话框打开,不丢失已输入内容;集群仍是最终裁判,本地通过的名字也可能被拒绝。
- **删除的边界**:`manage::delete_index` 只接受单个具体索引名;空名、`_` 开头(如 `_all`)、含 `*` 或 `,` 的名字在本地直接拒绝并返回 400,不发请求,所以树里的一行永远不会扩大成批量删除。只有索引行提供删除;别名行和数据流行没有(数据流的后备索引不能单独删除)。已关闭的索引可以删除。
- **连接切换**:对话框记录打开时的 `Console::generation`;连接在对话框打开期间变化时,确认不会把写操作发到新集群。请求返回后同样按 generation 丢弃过期结果。
- **失败提示**:非 2xx 时用 `browse::error_reason` 取 `error.root_cause[0].reason`(或扁平 `error`),显示状态码与原因;传输错误显示底层原因。成功用 success toast。
- **权限**:需要的集群权限与对应 REST API 相同(aliases 需要 `manage_aliases`,open/close 需要 `manage`)。403 原样显示服务端原因。

## 3. 刷新

写操作成功后调用 `ClusterMeta::invalidate()`,现有的 2 秒刷新循环会重新读取 `_cat/indices`、`_alias` 与已展开行的 mapping。因此:

- 新增/移除别名后,索引行的别名胶囊与 Aliases 分组在一个刷新周期内更新。
- 关闭索引后,行移到 `CLOSED` 分组;它原有的 mapping 展开被收起(`Targets::set` 中处理)。重新打开后再次展开会使用缓存字段,不发第二次请求。
- 新打开或新创建的索引在下一个周期出现;被删除的索引随下一次刷新消失。已为它打开的 Data Browser 标签不会自动关闭,重新加载时会显示集群的错误。

## 4. 未验证

- 真实 7.x / 8.x 集群上的 `_aliases`、`_open`、`_close` 响应与权限差异。
- 名称含特殊字符时的 URL 转义(已在 `manage::segment` 实现,单测覆盖空格)。
- 真实窗口中右键菜单、子菜单与对话框的观感,以及中文输入法下的别名输入。
- 只读模式下禁用菜单项的无障碍朗读。
- **RM2 只有 mock 验证**:真实 7.x / 8.x 上 `PUT {index}` 与 `DELETE {index}` 的响应、`action.destructive_requires_name` 等集群设置的影响、`create_index` / `delete` 的权限拒绝文案、`.` 开头的隐藏或系统索引(删除它们没有额外的警告)。Indices 标题的 `+` 按钮、右键菜单和创建对话框没有在真实窗口渲染过,中文文案宽度也未看过。
