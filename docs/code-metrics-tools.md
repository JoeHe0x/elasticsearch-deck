# 代码评测指标与开源工具调研

日期:2026-12-14
状态:调研,尚未在仓库中运行或引入任何工具
配套文档:[`code-quality-report.md`](./code-quality-report.md)(一次性评估)、[`research-log.md`](./research-log.md)(研究结论汇总)

## 1. 范围与可信度

- 工具信息来自搜索结果摘要(docs.rs、GitHub、技术雷达),**没有**读源码、没有试跑。
- 许可证、近期维护状态、体积均**未核实**;按 CLAUDE.md 的"调研优先"规则,引入任何一项前先补全这三项并记入 `research-log.md`。
- 工具自带的性能宣称(如"快 10–100 倍")是项目自述,未经验证,不要引用为事实。

## 2. 指标分类

单个指标都能被"刷",因此成组使用,看趋势和热点,不设全局硬阈值。先测基线,CI 只拦"变差"。

| 类别 | 指标 | 回答的问题 |
|---|---|---|
| 结构 | 认知复杂度、圈复杂度、函数/文件长度、参数个数、嵌套深度 | 哪些代码难读、难改 |
| 重复 | 完全重复、近似重复(归一化后) | 同一逻辑是否散落多处 |
| 测试质量 | 行/分支覆盖率、变异测试存活数 | 测试能否真正抓到错误 |
| 健壮性 | 属性测试/fuzz 发现的 panic 数、`unwrap`/`expect`/`unsafe` 数、clippy 告警数 | 是否满足"任意 JSON 前缀不 panic" |
| 依赖 | 许可证、已知漏洞、未用依赖、重复版本、依赖总数 | 供应链与体积风险 |
| 架构 | 依赖方向、模块耦合 | 是否违反 CLAUDE.md 架构约束 |
| 产品性能 | 补全 P95 ≤ 50 ms、10 万行表格滚动、启动时间、内存 | PRD 硬指标(部分标【待验证】) |
| 过程 | 热点(改动频率 × 复杂度)、PR 大小、回归缺陷数 | 重构应从哪里开始 |

优先级建议:产品性能基准与补全 fuzz > 覆盖率与变异测试 > 复杂度与重复率。

## 3. 候选工具

### 3.1 复杂度与代码度量

| 工具 | 说明 | 备注 |
|---|---|---|
| clippy `cognitive_complexity`、`too_many_lines`、`too_many_arguments` | 已在工具链内,无需新增依赖 | `cognitive_complexity` 属 nursery 组,需手动开启 |
| [rust-code-analysis](https://webthesis.biblio.polito.it/24508/1/tesi.pdf)(Mozilla) | 多种静态度量 | 只在论文中见到,**未找到项目主页**,维护状态未确认 |
| [complexity](https://github.com/rossmacarthur/complexity) | 认知复杂度,Apache-2.0 / MIT | |
| [cccc](https://github.com/moznion/cccc/wiki) | 同时算认知与圈复杂度的 CLI | |
| [debtmap](https://docs.rs/crate/debtmap/0.8.0) | 复杂度分析,MIT | |
| [SonarQube](https://docs.sonarsource.com/sonarqube-server/analyzing-source-code/languages/rust) | 支持 Rust 两种复杂度 | 需部署服务,对本项目偏重 |
| `tokei` | 行数统计 | 仅用于观察 crate 是否膨胀;本次未做搜索核实 |

### 3.2 重复代码

| 工具 | 说明 | 备注 |
|---|---|---|
| [cargo-dupes](https://docs.rs/crate/cargo-dupes/0.2.1/source/) | 基于 `syn` 归一化函数/方法/闭包;指纹找完全重复,Dice 系数找近似重复(默认阈值 0.8) | cargo 子命令,最贴近 Rust 工作流 |
| [jscpd-rs](https://docs.rs/crate/jscpd-rs/latest) | jscpd 的 Rust 版,多语言,支持改名和近似克隆 | |
| [echoes](https://docs.rs/crate/echoes/latest) | 主要查重复 doctest 与函数,带 GitHub Action,可用 `// echoes: allow` 豁免 | 偏 CI 评审 |

### 3.3 测试质量与覆盖率

| 工具 | 说明 | 备注 |
|---|---|---|
| [cargo-mutants](https://github.com/sourcefrog/cargo-mutants) | 变异测试:注入缺陷,检查测试是否发现 | Thoughtworks 技术雷达(2026-04)列为 Trial,建议本地只跑指定模块,完整套件在 CI 异步运行 |
| `cargo-llvm-cov` | 基于 LLVM 的源码级覆盖率 | 本次未单独核实项目页 |
| `proptest` / `cargo-fuzz` | JSON 前缀属性测试(CLAUDE.md 已要求)与覆盖率引导 fuzz | fuzz 仅在属性测试不够深时加入 |

### 3.4 依赖与结构

| 工具 | 说明 | 备注 |
|---|---|---|
| `cargo-deny` | 许可证、漏洞、禁用依赖 | 契合 MIT / Apache-2.0 优先的规则 |
| `cargo-machete` | 未使用依赖 | |
| `cargo-modules` | crate 模块树 | 可辅助检查依赖方向 |
| `cargo build --timings`、`cargo-bloat` | 编译耗时、二进制体积 | |

### 3.5 综合类(暂不考虑)

[rustqual](https://docs.rs/crate/rustqual/1.4.1) 与 [cargo-quality](https://docs.rs/crate/cargo-quality/0.5.0) 打包多种指标,但来历和成熟度不明,未深入查看。

## 4. 建议的落地顺序

1. **零新增依赖**:开启 clippy 的复杂度与长度 lint(先统计告警数,不直接设为错误);用 `git log` 做热点分析(改动频率 × 文件规模)。
2. **一次性基线**(临时目录运行,不改仓库):`cargo-dupes`、`cargo-llvm-cov`、`cccc` 或 `rust-code-analysis`;记录结果与各工具的许可证、维护状态。
3. **仅对 `es-dsl-core`**:`cargo-mutants`。
4. **纳入 CI 前**:确定哪些只报告、哪些拦"变差";新增依赖在 PR 中写明理由。

## 4.1 手动触发的报告脚本

`scripts/quality-report.sh` 只在你手动运行时才执行,CI 和 git hook 都不会调用它。

```bash
bash scripts/quality-report.sh              # 默认:规模、clippy 复杂度/长度/unwrap、非测试代码的 unsafe/unwrap、热点、依赖
bash scripts/quality-report.sh --coverage   # 另跑 cargo-llvm-cov(会跑全部测试)
bash scripts/quality-report.sh --mutants    # 另跑 cargo-mutants,仅 es-dsl-core(很慢)
```

- 输出在 `target/quality-report/<时间戳>.md`(已被 `.gitignore` 忽略),不改任何受控文件,不安装工具。
- 未安装的工具在报告里标为 `SKIPPED`,不会显示成通过。
- 所有数字都是趋势用的启发式统计,不是通过/失败门槛。工作区的未提交改动也计入。
- 首次运行含 clippy 编译,本机耗时 3–5 分钟(未做性能结论,仅一次观察)。
- 重复代码检测尚未接入:`cargo-dupes` / `jscpd-rs` 的命令行用法还没核实。

## 5. 待办与未验证项

- [ ] 核实各候选工具的许可证、最近提交时间、体积。
- [ ] 确认 `rust-code-analysis` 的项目主页与当前状态。
- [ ] 在当前代码上跑出一次基线,并与 `code-quality-report.md` 的数据对照(该报告的快照为 2026-12-03)。
- [ ] 未验证:Windows 下各工具能否构建运行。

## 6. 来源

- [Politecnico di Torino 论文(rust-code-analysis)](https://webthesis.biblio.polito.it/24508/1/tesi.pdf)
- [rossmacarthur/complexity](https://github.com/rossmacarthur/complexity)
- [moznion/cccc](https://github.com/moznion/cccc/wiki)
- [debtmap](https://docs.rs/crate/debtmap/0.8.0)
- [SonarQube Rust 文档](https://docs.sonarsource.com/sonarqube-server/analyzing-source-code/languages/rust)
- [cargo-dupes](https://docs.rs/crate/cargo-dupes/0.2.1/source/)
- [jscpd-rs](https://docs.rs/crate/jscpd-rs/latest)
- [echoes](https://docs.rs/crate/echoes/latest)
- [cargo-mutants](https://github.com/sourcefrog/cargo-mutants)
- [Thoughtworks Radar: cargo-mutants](https://www.thoughtworks.com/en-cn/radar/tools/cargo-mutants)
- [rustqual](https://docs.rs/crate/rustqual/1.4.1)
- [cargo-quality](https://docs.rs/crate/cargo-quality/0.5.0)
