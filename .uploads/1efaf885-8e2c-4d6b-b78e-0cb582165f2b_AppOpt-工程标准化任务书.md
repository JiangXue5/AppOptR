# AppOpt 工程标准化任务书（允许大改版）

日期：2026-12-06
基线：beta12 / `63c0ad0`（`cargo test --release` = 538 passed / 2 failed / 2 ignored，`src/*.rs` 33 000+ 行）
性质：只出方案，不实施；相对上一版《调用统一与接口标准化任务书》，本文**允许结构性大改**
定位：这一版解决「以后谁来改都不容易改坏」，不是修 bug

---

## 0 为什么现在该做（用测出来的数说话）

| 维度 | 现状（实测） | 判断 |
|---|---|---|
| 格式化 | `cargo fmt --all -- --check` = **75 块 / 19 文件** | 已经没人跑过 fmt，等于没有格式标准 |
| 静态检查 | `cargo clippy --release -- -D warnings` = **17 error / 6 文件** | 门禁一开就红，所以一直不开 |
| `unsafe` | **89 处**，`// SAFETY:` 注释 **1 处** | 88 处调用没有说明为什么安全 |
| 接口返回形态 | `pub fn -> bool` **42**、`-> Option<…>` **47**、`-> Result<…>` **6** | 同一种失败有三种表达，失败原因随手丢 |
| 吞错误 | `let _ = ` **126 处** | 无法区分「有意忽略」与「忘了处理」 |
| 时间字面量 | `Duration::from_secs(` **106 处** | 6 秒 / 60 秒 / 300 秒散落各处 |
| 文件规模 | `diag.rs` 4077、`config.rs` 3314、`cpuset.rs` 2689、`web.rs` 2669、`sched.rs` 2387 | 单文件已超一次改动能安全审阅的上限 |
| 函数规模 | `main()` **943 行**、`load_config_with()` **764 行**、`periodic_summary()` **496 行**、`pmu::tick()` 376、`affinity_sync()` 322 | 一个函数里塞了整条流水线 |
| 仓库级配置 | 没有 `rustfmt.toml`、`clippy.toml`、`deny.toml`、`.editorconfig` | 规则只活在人的记忆里 |
| CI | `.github/workflows/ci.yml` 只构建，注释写明「不跑单元测试」 | 环境差异的理由成立，但把 fmt/clippy 也一起省了 |

对应业界通行做法（本文每条规范都对齐其中一条）：

- [Rust API Guidelines Checklist](https://rust-lang.github.io/api-guidelines/checklist.html)：`C-QUESTION-MARK`、`C-FAILURE`（文档写清 error/panic/safety）、`C-METADATA`
- [Google Rust Style Guide](https://google.github.io/styleguide/rustguide.html)：可读性优先、能自动化的一律自动化、应用代码「简单直接优先于通用复用」
- [cargo-mutants](https://mutants.rs/)（Thoughtworks Radar 列为 Trial）：用变异测试衡量「测试是否真的会失败」
- [ADR / 一决策一文件](https://spec-kitty.dev/) 与 [Jacqui Read 的 ADR 讨论](https://www.software-architecture-gathering.com/decisions-worth-remembering-jacqui-read-on-adrs-trade-offs-and-the-why-behind-architecture/)：记录「为什么这么选」，避免同一个问题被反复重议
- [Working Effectively with Legacy Code](https://github.com/ciembor/agent-rules-books/blob/893a88a6fce3a80c565bf39ac65021b43a8b2990/working-effectively-with-legacy-code/working-effectively-with-legacy-code.md)：没有可信测试的代码即 legacy，改之前先造 seam 和测试
- [Trunk-Based Development + Feature Flags](https://www.getunleash.io/blog/how-to-implement-trunk-based-development-a-practical-guide)：小步合并、用开关而不是长分支藏功能
- [Keep a Changelog](https://keepachangelog.com/en/1.1.0/) + Conventional Commits（仓库已在用 `feat/fix/chore/refactor` 前缀）

---

## 0.5 六条硬要求（2026-12-06 追加，优先级高于本文件任何条款）

用户原话：「代码尽可能高效简洁优雅，性能要好，优化到位，非必要不冗余，非必要不添加功能，精简合并现有功能，安全防护也是非必要不添加，准备用 4.0~5.0 一整个大版本来进行重构。」

每条都必须落成可数判据，否则不算执行：

| # | 要求 | 可执行判据 | 违反的典型形态 |
|---|---|---|---|
| G1 | 高效 | 热路径（每轮每线程）非必要 syscall = 0；`回读/轮`、`组归属回读/分钟`、`写前不一致/分钟` 进 `docs/metrics.md` | 为了一句日志多读一次 `/proc`；为归因再采一次样 |
| G2 | 简洁 | 单文件 ≤ 1000 行、单函数 ≤ 120 行、单函数 `let` ≤ 40 行 | `main()` 943 行、`load_config_with()` 764 行 |
| G3 | 优雅 | 每模块一句职责；每个 `pub fn` 在 `API.md` 一行契约；失败只有 `Result<T, Fail>` | 同一判据三处实现；`bool` 表达失败 |
| G4 | 性能 | rc 前 24 h 真机：自身 CPU < 1%、RSS < 12 MB、单次持锁 < 1 ms、无 WRN | 日志锁里做文件 IO；每轮重建整表 |
| G5 | 不冗余 / 不加功能 | 新增开关必须删掉一个旧开关；同一判据只有一个实现点；「顺手加的功能」一律拒收 | `widen` 双计数；`@pmu`/`@pmu_alloc`/`@lambda` 三开关管一件事 |
| G6 | 精简合并现有功能 | 指令 22 → ≤10、`/api/*` 23 → ≤14、面板 41 → 12 格、计数器 40 → ≤20（见 §10） | 面板 41 格、9 种标签、40 个 u64 |
| G7 | 安全防护非必要不加 | 只保留「真实可触发」的 6 条，删 3 条（见 §11）；新增防护必须能说出「谁在什么条件下会打进来」 | 对三个枚举值写三条 400 文案；为理论越界加静默截断 |
| G9 | 变量集中一张表 | 所有调参常量只在 `consts.rs` 定义；业务文件出现内联 `Duration::from_secs(<数字>)` 即失败；新增常量必须登记 `docs/consts.md` | 在 `cache.rs` 里就地写 `const MY_TTL`；`sleep(6)` 直接写字面量 |
| G8 | 兜底不套娃、不静默改语义 | 同一失败点只允许一层兜底；每层必须「记证据 + 可解释 + 可关闭」，禁止三级 fallback 与「失败仍删证据」 | 写组失败 → base 中转 → sched_setaffinity 三层；恢复时间片失败仍删备份；把 `#` 注释当线程名 |

**判定方式**：每次提 PR 先自问 G1–G7 各一句，写进 commit body；4.0/5.0 每个 beta 收尾按 §12 的指标表打勾，任一项回退即阻止发布。

**版本用途**：4.0 只做「减与并」（G5/G6），5.0 只做「夯与立」（G2/G3/G4 的机制化）。两个大版本都不新增用户可见功能。

---

## 1 规范总表（12 条，每条都有可执行判据）

| 编号 | 规范 | 判据（可 grep / 可跑） | 期限 |
|---|---|---|---|
| S1 | 格式标准只有 rustfmt 一种 | `cargo fmt --all -- --check` 退出 0 | beta14 |
| S2 | clippy 债只减不增 | `cargo clippy --release -- -D warnings` 退出 0（存量 17 条先清零） | beta14 |
| S3 | `unsafe` 集中在 `sys.rs`，且每处有 `// SAFETY:` | `grep -rl "unsafe" AppOpt/src/*.rs` = 1；`grep -c unsafe` ≤ `grep -c "// SAFETY"` | beta14 |
| S4 | 失败只有一种表达：`Result<T, Fail>` | 新增 `pub fn` 返回 `bool` 的差量为 0；`let _ =` 只允许出现在 `diag`/`close` 白名单 | beta15 |
| S5 | 常量与时间单位集中 | `grep -c "Duration::from_secs([0-9]" AppOpt/src` = 0，改用 `consts::` 命名常量与 `secs(n)` | beta15 |
| S6 | 单文件 ≤ 1000 行，单函数 ≤ 120 行 | 脚本按 `fn` 切块统计，超限必须给出理由清单 | beta15 |
| S7 | 每模块一句职责 + `pub` 面登记在 `API.md` | `tools/check_src.sh`：`pub fn` 未登记即失败 | beta14 |
| S8 | 关键决策写 ADR，一决策一文件 | `docs/adr/` 存在且每个 beta 至少一条；`CHANGELOG` 引用 ADR 编号 | beta16 |
| S9 | 测试命名与豁免显式 | `#[ignore = "原因"]`（裸 `#[ignore]` 为 0）；测试名 `对象_断言()` | beta16 |
| S10 | 变异测试衡量测试有效性 | `cargo mutants --file src/snap.rs --file src/policy.rs` survive < 10% | beta16 |
| S11 | 一条命令跑完所有门禁 | `bash tools/check_all.sh` 退出 0（fmt / clippy / test / web / 源码禁令） | beta14 |
| S12 | 每版记录可维护性指标 | `docs/metrics.md` 追加一行：行数 / `pub fn` / clippy 债 / 最长函数 / 测试数 | 每次发版 |

---

## 2 结构性大改：把 5 个巨型文件按职责切开

原则：**先搬后改**。每个 commit 只搬代码不改逻辑，用「新旧文件的行多重集 diff = 0」验证；搬完稳定一个 beta 再动逻辑。

### 2.1 `main.rs`（1949 行，`main()` 943 行）

| 新文件 | 内容 |
|---|---|
| `cli.rs` | 参数解析、`usage()`、`-c/-s/-b/-w/-v/-h` |
| `app.rs` | 启动编排（`App::new()`：配置、拓扑、eBPF、web、cgwatch、账本） |
| `pulse.rs` | `Cadence` 表 + `pulse::due()` + 周期调度（取代 11 个 deadline 与 2 段重复 `pending` 分支） |
| `main.rs` | 只留 `fn main()` ≤ 60 行：解析 → 构建 `App` → 进 `pulse::run()` |

### 2.2 `config.rs`（3314 行，`load_config_with()` 764 行）

| 新文件 | 内容 |
|---|---|
| `config/parse.rs` | 行切分、注释剥离、单行块语法、`@` 指令分派 |
| `config/rules.rs` | `Rule` 表构建、包/线程名归并、`split_names` |
| `config/reload.rs` | `config_reload*`、`content_sig`、epoch 发布（T5 落点） |
| `config/inotify.rs` | `init_inotify` / `inotify_handle` / `rewatch` |
| `config/directives.rs` | **单一来源**的指令表：名字、取值域、默认值、是否属于 per-app（现在名字散在 6 处 match 分支里） |

### 2.3 `diag.rs`（4077 行，`periodic_summary()` 496 行）

| 新文件 | 内容 |
|---|---|
| `diag/sink.rs` | `Sink`、`sink()`、`IN_SINK`、环形缓冲、`emit` |
| `diag/stats.rs` | `Snapshot` 与 40 个计数器的自增函数 |
| `diag/reasons.rs` | `unreachable_group` / `classify_cap` / `cap_verdict` / `note_drift` / `clip_reason`（归因） |
| `diag/summary.rs` | `periodic_summary` 拆成 5 个 `section_*()`，每个 ≤ 120 行 |
| `diag/fmt.rs` | 文案渲染（与 `diag_fmt.rs` 合并），零采样约束写在这里 |

### 2.4 `web.rs`（2669 行，18 个 handler）

| 新文件 | 内容 |
|---|---|
| `web/router.rs` | 路由表 + `token_match` + `/api/*` 分发 |
| `web/api_rules.rs` | 规则增删改、`rule_apply`、`rule_err` |
| `web/api_cfg.rs` | 配置、`/api/ui`、`/api/settings` |
| `web/api_diag.rs` | `diag_json` 六区块 |
| `web/static.rs` | `INDEX_HTML`、token 文件 |

### 2.5 `sched.rs`（2387 行）

拆 `sched/{decide,judge,state,report}.rs`：`decide` 纯函数（可 loom 测）、`judge` 读 `ProcCache` 的落点、`state` 模式与降频、`report` 日志。这一步与 T7a（loom）合并做，收益最大。

**工作量**：五个文件合计约 2.5 人日（纯搬 + 校验），其中 `main.rs`/`sched.rs` 各 0.6，`diag.rs` 0.6，`config.rs` 0.4，`web.rs` 0.3。

**风险与对策**

| 风险 | 对策 |
|---|---|
| 搬的过程中改逻辑（最常见） | 每个 commit 附带「行多重集 diff」脚本输出，非零即拒 |
| 与其他 beta 并行冲突 | 拆文件期间冻结 `AppOpt/src/**` 的其他改动，一次 Beta 只做这件事 |
| 拆完反而更难读 | 拆之前先在 `API.md` 写清每块的职责与契约；拆完对照检查有没有把 `pub` 面变大 |
| `include_str!` 之类路径失效 | `web/static.rs` 用 `include_str!("../../web/index.html")`，路径按新层级改，构建期就能发现 |

---

## 3 接口形态统一（S4 / S5 的具体做法）

### 3.1 失败用 `Result<T, Fail>`

```rust
pub enum Fail {
    Errno(i32),          // 现有 FailClass 的分类继续用在这里
    NotFound,
    Empty,               // 求交为空
    NoDir,               // 组不存在/没权限建
    Ignored(&'static str), // 明确不做事，但不是错误
}
pub type Res<T> = Result<T, Fail>;
```

- `-> bool` 只保留**谓词**（`is_running`、`cooling_ok` 这类无副作用的判断），有副作用的返回 `Res<()>`；
- `Option` 只保留「真的可能没有」的取值（`comm(tid)`、`group_effective()`），读失败要能区分时改 `Res<Option<T>>`；
- 全量替换顺序：`sys.rs`（0 处 bool）→ `procfs` / `cgroup`（新增即 `Res`）→ `apply_affinity` / `cpuset`（42 条 bool 里的主要来源）→ `web`（HTTP 状态从 `Fail` 映射）。

### 3.2 `let _ =` 的 126 处要分类

| 类别 | 例子 | 处理 |
|---|---|---|
| 诊断写失败可忽略 | `let _ = fs::write(log_path, …)` | 改 `.ok()` 并加一行注释说明为什么可忽略 |
| 关闭 FD / 删除临时文件 | `let _ = close(fd)` | 保留，留在白名单 |
| **可能吞掉真错误** | 写 `cpuset` 属性、写账本、改掩码 | 必须处理，返回 `Res` 或记 WRN |

判据：`tools/check_src.sh` 维护白名单文件路径 + 行内 `// ok: 原因`，新增未标注的 `let _ =` 直接失败。

### 3.3 常量集中（106 处 `from_secs`）

```rust
pub const AFFINITY_GAP: Duration = secs(6);
pub const PROC_GAP: Duration = secs(10);
pub const RELAX_GAP: Duration = secs(60);
pub const STUCK_BACKOFF: [Duration; 3] = [secs(30), secs(120), secs(300)];
pub const FAIL_TTL: Duration = secs(600);
pub const EFF_TTL: Duration = secs(5);
pub const BUCKET_MEMO: Duration = secs(10);
pub const LOG_ROTATE_AT: u64 = 512 * 1024;
```
`const fn secs(n: u64) -> Duration`，`ms(n)` 同理。收益：调参只改一处，日志里能打印常量名而不是魔数。

完整的 197 条常量清单与三类划分见 `AppOpt-常量表-清单.md`（TIME/CAP/THR/PATH 进 `consts.rs`，PERF_/FLAG_/SCHED_ 这类 ABI 值进 `sys/abi.rs`，禁止混放）。

---

## 4 文档与决策记录（S7 / S8）

| 文件 | 内容 | 现状 |
|---|---|---|
| `AppOpt/src/API.md` | 每模块一节，一行一个 `pub fn`（签名 + 契约 + 允许谁调） | 无 |
| `docs/adr/000N-*.md` | 一决策一文件：背景 / 选项 / 决定 / 后果。**首批必写 6 条**：①放弃 T3 走 M2 ②`reuse` 只认 Own 组 ③不做 tokio ④不做全量 loom、只对纯状态机 ⑤归因三态而不是通用分级框架 ⑥3.4.1 只动 WebUI | 无（这些讨论现在只在聊天记录里） |
| `README.md` | 指令表补 `@pin/@pin.app/@follow/@log.level`（3.3.5/3.3.6 加了代码没写文档） | 缺 4 项 |
| `CHANGELOG.md` | Keep a Changelog 三节（Added/Changed/Fixed），条目引用 ADR | 已在用，但无 Fixed 分节 |
| `docs/metrics.md` | 每版一行指标 | 无 |

**为什么 ADR 值得写**：本项目已经出现过「同一个归因谓词修了 11 次、跨 9 个版本」「N21–N23 在 beta10 已经实现、方案又写了一遍」这类返工，根因都是决策只存在于对话里。

---

## 5 测试体系（S9 / S10）

| 项 | 做法 | 现状 |
|---|---|---|
| 组织 | 纯函数单测留在源文件 `#[cfg(test)]`；跨模块行为放 `AppOpt/tests/`（集成） | 全内联，538 条 |
| 命名 | `对象_断言()`（如 `cap_verdict_group_limit_marks_cap`） | 基本一致，个别 `tests::xxx` 混排 |
| 豁免 | `#[ignore = "proot 无逐核 /proc/stat"]` | 2 条裸 `#[ignore]` |
| 环境无关 | `Sys`/`Procfs` 泛型桩（T6），让 proot 也能跑那 2 条 | 未做 |
| 有效性 | `cargo mutants --file src/snap.rs --file src/policy.rs --file src/cpu.rs`（纯函数，跑得动） | 未做 |
| 反例优先 | 新增判定逻辑必须带「能失败」的用例（本条已被 `cap_verdict`/`clip_reason` 的三态测试证明有效） | 部分做到 |

**变异测试成本**：本机 8 核跑 `snap.rs`（295 行）约 3–5 分钟；CI 不跑，只在本地 `check_all.sh --deep` 触发。

---

## 6 CI 与发布（S11 / S12）

`tools/check_all.sh`（约 60 行）：

```
1. cargo fmt --all -- --check
2. cargo clippy --release -- -D warnings
3. tools/check_src.sh            # 四条禁令 + API.md 登记 + let _ 白名单
4. cargo test --release          # 允许 2 条已知 proot 失败，其余 0
5. node tools/build.mjs --check && node tools/check_web.mjs && node tools/test_web.mjs && node tools/test_model.mjs
6. bash tools/preflight.sh       # 干净 checkout 也能跑（补另两个包的 [ ! -f ]）
```

`.github/workflows/ci.yml` 增加 fmt + clippy + `cargo check --all-targets` 三步（**仍不跑 test**，保留原注释里的环境差异理由），把「格式与 lint」这类环境无关的门禁搬到云端。

发布检查单（写进 `docs/release.md`）：版本四处一致（`Cargo.toml` / `module.prop` / `AppOpt.json` / zip 名）→ `check_all.sh` 绿 → CHANGELOG 有条目并引用 ADR → 设备装包后 `grep` 三条标志行（`已迁组`/`clip_reason`/`桶变更 N 次`）→ 24 h 日志 0 WRN 才转正。

---

## 7 分期与工作量

| Beta | 内容 | 人日 | 与其他工作的关系 |
|---|---|---|---|
| beta13 | T1b + `reuse_hit/miss` + M2（已定） | 0.75 | 不动 |
| **beta14** | 门面 `sys`/`procfs`/`cgroup` + `Cadence` + `API.md` + `check_src.sh` + `check_all.sh` + fmt 一次 + clippy 清零 | **3.6** | 可与 beta13 并行评审 |
| **beta15** | 拆五个巨型文件（纯搬）+ `consts.rs` + `Fail` 类型落地 | **3.5** | 期间冻结 `src/**` |
| **beta16** | `let _ =` 分类、`-> bool` 收敛、ADR 六条、`metrics.md`、mutants 试点 | **1.8** | 依赖 beta15 |
| beta17 | T4 `Cmd` 命令通道（拆完 `main` 之后做最省） | 1.2 | 依赖 beta15 |
| beta18 | T5 epoch + T6 `ThreadOps` + T7a loom（`sched/decide` 已纯函数化） | 2.3 | 依赖 beta15/17 |
| rc + 3.4.1 | 回归 + 面板 41→12 格 | 0.5 | — |

合计 **13.65 人日**（含既有 4.3 人日的工作）。不建议一次做完：beta14 与 beta15 之间至少留一次真机 24 h（结构改动最容易在「行为等价」上翻车）。

---

## 8 明确的「不做」

1. 不引入 `tokio`/`async-std`（常驻单进程 + 阻塞 syscall，改异步只增加调度层）。
2. 不把 `futures`/`tracing`/`anyhow`/`thiserror` 拉进来——3 个依赖是这套代码能在手机上静态编译的前提；`Fail` 手写 40 行够用。
3. 不做全量 `cargo fmt` 之外的美化重排（如 `imports_granularity`），避免产生巨量无关 diff。
4. 不追求 100% 文档注释——只要求 `pub fn` 在 `API.md` 有一行契约。
5. 不为了「可测试」把调度逻辑抽成 `dyn Trait`（T6 已定泛型桩）。
6. 不把 `AppOpt-ebpf` 纳入 rustfmt/clippy 门禁（vmlinux ABI 类型不兼容，且改它风险与收益不成比例）。
7. 不在拆文件的同时改行为——同一 commit 里既搬又改，评审必然看漏。

---

## 9 与已有任务书的关系

| 文档 | 关系 |
|---|---|
| `/root/workspace/report/AppOpt-调用统一与接口标准化任务书.md` | 本文 §2（门面）、§3（常量）、§7「beta14」的前身；两文冲突处以本文为准 |
| `/root/workspace/report/AppOpt-扫描与触发统一任务书.md` | 并入本文 §2.1 的 `pulse.rs` 与 `procfs::pids/threads` |
| `/root/workspace/report/AppOpt-3.3.9-3.4.0-两版实施总方案-v23.md` | 本文替换其中 beta14 之后的结构安排，M2/T1b 保持不动 |

---

## 10 精简合并清单（服务 G5 / G6，全部按实测计数）

### 10.1 指令 22 → 10

现状（`AppOpt/src/config.rs:1560-1860` 的 match 分支实测）：`rt`、`rt.max`、`rt.timeslice`、`rt.app`、`lambda`、`lambda.app`、`pmu`、`pmu_alloc`、`group`、`sysgroup`、`pin`、`pin.app`、`sched`、`screen`、`unmatched`、`auto_assign`、`foreground_demote`、`blacklist`、`exempt`、`names`、`log.level`、`follow` —— **22 个**。

三组「一个功能多个开关」是主要冗余来源：

| 合并项 | 现状 | 目标 | 理由 |
|---|---|---|---|
| PMU | `@pmu`（observe/execute）+ `@pmu_alloc`（off/shadow/on）+ `@lambda`（global/off） | `@pmu=off\|observe\|execute` + `@pmu.alloc=` + `@pmu.lambda=` | 三者描述同一取数链路，用户却要记三行 |
| 接管 | `@sysgroup`（respect/takeover/ignore/force）+ `@group`（own/mask）+ `@pin` + `@pin.app` | `@group=respect\|takeover\|pin` + `@group.mask` + `@pin.app` | `@pin` 与 `@sysgroup=takeover` 语义重叠（pin 就是「按线程自适应的 takeover」） |
| RT | `@rt` + `@rt.max` + `@rt.timeslice` + `@rt.app` | `@rt` + `@rt.limit=<优先级>/<时间片>` + `@rt.app` | 两个数值参数合并成一行 |

再删/并：`@names`（旧写法，`config.rs:1150` 仍解析但不产生新语义）→ 只做兼容期读取；`@log.level` 改为 `@log=level`（与其他指令同构）。

**兼容窗口**：读侧先认旧名并 `WRN` 提示新写法，写入仍用旧名；两个大版本后删旧分支。判据：`grep -c '("pmu_alloc"' config.rs` 在 4.0 结束后应为 0（只剩兼容表一行）。

### 10.2 API 23 → 14

现状实测 23 条：`adv`、`behavior`、`candidate/accept`、`candidate/del`、`candidates`、`config`、`diag`、`lambda`、`lambda/app`、`log`、`names`、`pin/app`、`rt`、`rt/app`、`rule`、`rule/del`、`rule/rename`、`rules`、`sched`、`status`、`suggest`、`ui`。

| 合并 | 从 | 到 |
|---|---|---|
| 改指令 | `adv` / `behavior` / `log` / `names` / `sched` | `POST /api/directive {name,value}`（内部仍走 `rule_edit::directive_put`，保住顺序与 409 语义） |
| 规则 | `rule` / `rule/del` / `rule/rename` | `POST /api/rule {op:add\|del\|rename}` |
| 候选 | `candidate/accept` / `candidate/del` | `POST /api/candidate {op}` |

保留：`status`、`diag`、`rules`、`config`、`ui`、`rt`、`rt/app`、`lambda`、`lambda/app`、`pin/app`、`suggest`、`candidates`（12 条）+ 上述 3 条合并后接口 = **15 条**，其中 `candidates`/`suggest` 若前端合并为「候选列表 + 操作」可再降到 **14**。

前端改动集中在 `web/src/api/endpoints.js`；`tools/check_web.mjs` 的「`fetch(` 只允许出现在 `platform/http.js`」规则正好防住散落调用。

### 10.3 面板 41 → 12 格、计数器 40 → ≤20

- 面板：3.4.1 已定稿三组 11–12 格（`写入失败`/`cpuset 写入失败`/`规则解析错误` + `亲和性被收窄(小字三态)`/`已恢复绑定`/`组集合变更`/`退避重试中`/`目标核不可达` + `外部加核`/`外部收窄`/`疑似 boost`/`接管已生效`）。
- 计数器取舍判据（G5）：**只在「会改变用户动作」或「能终止排查」时保留**。

| 动作 | 对象 | 依据 |
|---|---|---|
| 删 | `noop` | = `calls - writes - failed`，可推 |
| 删 | `sched` / `sync` / `rule`（按 reason 的 calls 分组） | 面板与周期行都不显示，只进诊断 JSON |
| 删 | `reset` | 并入 `bucket_reset` |
| 并 | `clip_group` / `clip_other` / `clip_unknown` | 保留三态，但只上面板一格 + 小字，不再各占一格 |
| 移 | `widen_residual` | 只进周期日志 |
| 留 | `failed` / `einval` / `cpuset_fail` / `ineffective` / `widen_heal` / `bucket_reset` / `stuck` / `unreachable` / `external_widen` / `external_narrow` / `boost` / `pin_writes` / `follow_merges` | 每一条都对应一个用户动作 |

### 10.4 功能冗余（同一能力两种入口，只留一种）

| 冗余对 | 现状证据 | 合并后 | 影响 |
|---|---|---|---|
| `@pin` / `@pin.app` 与 `@sysgroup=takeover` | `cache.rs` 里 `should_take_group(respect, group, pinned)` —— `@pin` 本质是「按线程自适应的 takeover」 | `@group=respect\|takeover\|pin` 三档，`@pin.app` 只在 pin 档下生效 | 少了两个指令、一条 `pin_hit` 分支 |
| `@group=own` 与 `@pin` | `group_own` 只决定是否迁组；`@pin` 决定「即使系统组不裁也迁」 | 合成同一档位语义（own 保留为 `@group.mask` 的互斥项） | 用户不用再猜两者同时打开会发生什么 |
| `@pmu` / `@pmu_alloc` / `@lambda` | 三者共用 `pmu.rs`→`pmu_allocator.rs`→`pmu_lambda.rs` 一条链路，却是三行独立配置 | `@pmu=` 一个主开关 + 两个子键 | 配置行从 3 降到 1 |
| `@sched=shadow` 与 `@pmu_alloc=shadow` | 两个「影子模式」用词相同、语义不同（一个只采样迁移决策，一个只采样容量） | 统一叫 `shadow` 但挂在各自主开关下 | 文案一致，减少误配 |
| 设置页开关 与 分应用弹层 | `@rt`、`@foreground_demote`、`@auto_assign` 在设置页有全局面板，同时又能按包覆盖 | 全局默认在设置页，按包覆盖只在弹层；设置页不再重复列出「当前生效值」 | 面板格减少，避免两处显示不同步 |
| 面板 41 格 与 周期日志 | 同一计数在两处各写一遍（`ineffective`/`unreachable`/`stuck` 甚至在同页面渲染两次） | 面板只留「改变动作」的 12 格，其余只在日志 | 见 §10.3 |

**判据**：每个用户可感知的能力，只能有一个「配置入口」和一个「读数出口」；出现第二种入口即视为冗余。

### 10.5 兜底盘点：只留必要的，其余一律删

现状实测：`unwrap_or*` **225 处**、`or_else(` **75 处**、源码里「兜底」注释 **40 处**（`config.rs` 8、`apply_affinity.rs` 4、`auto_assign.rs` 4、`ebpf_mode.rs` 4、`cache.rs` 3、`diag.rs` 3…）。多数是合法的「取值缺省」，但写路径上存在**层层套娃**与**假兜底**。

| 兜底链 | 现状 | 判定 | 处理 |
|---|---|---|---|
| 亲和性写入 | ①写 `cpuset` 组 → ②`EINVAL` 时「先写 base 再写目标」`apply_affinity.rs:543-549` → ③仍失败只靠 `sched_setaffinity`（`apply_affinity.rs:501` 注释） | ②是**从未触发**的死兜底：真机日志 `grep -c "INF 迁组"` = **0** | 4.0 删 ②；保留 ①（正常路径）与 ③（真降级），且 ③ 必须打一条 `WRN` 只此一处 |
| 目录被外部删除 | `dir_ready` 重建一次（`apply_affinity.rs:500`） | 合法：只重建一次、失败带原因 | 保留 |
| 组集合读取 | `snap::of()` 5 s 内复用 → 过期后直读 → 仍失败用父链求交 `EffectiveCpuSource::FallbackCpus` | 合法但**两层**（直读失败后还有父链） | 保留，但父链分支必须记 `eff_source=walk`，避免与直读混淆 |
| 规划期有效集合 | `plan_eff()` 用「回读值」兜底交集 | 合法（一层，且回读值本身是证据） | 保留 |
| 配置读取 | `Settings::from_json` 失败 → `Default`；`load_config` 读不到 → 保持上一份配置 | 合法（一层） | 保留 |
| 令牌 | 令牌不可用 → **拒绝启动 web** | 正确做法：不给兜底 | 保留，并写进 ADR |
| 时间片恢复 | `rt.rs` `restore_timeslice` 写失败仍 `remove_file(backup)` | **假兜底**：以为恢复了，其实证据被删 | 4.0 修：写失败保留备份并 `WRN`，退出时再试一次 |
| `@rt` 指令解析 | 落到「名字列表」兜底分支（`config.rs:1545` 注释自述「把 off 和 # 一起当名字，RT 从关变成全线开启」） | **静默改语义**的兜底，2.5.x 修过注释剥离但分支还在 | 4.0 改为：无法识别即 `Err` 并保留上一份配置 |
| eBPF → `/proc` 模式 | 整条链路两套实现（`ebpf_mode.rs` / `proc_mode.rs`） | 合法降级，但**成本最高**：两套扫描、两套计数、两套日志 | 5.0 收窄为「降级模式只做规则绑定与周期对账，不做事件驱动与回读审计」，并共用 §2 的 `procfs`/`cgroup` 门面 |

### 10.6 兜底白名单（4.0 之后只允许存在这 6 条）

| 编号 | 兜底 | 落点 | 为什么必要（主路径为何会失败） | 必须伴随的证据 |
|---|---|---|---|---|
| K1 | 写组失败 → `sched_setaffinity` 降级 | `apply_affinity.rs:501` 附近 | `cpuset` 控制器被厂商裁剪、组被删、EINVAL | 一条 `WRN`（只此一处）+ `cpuset_fail` 计数 + 熔断 |
| K2 | 组目录被外部删除 → 重建一次 | `apply_affinity.rs:500 dir_ready` | 系统或用户删了 `/dev/cpuset/AppOpt/*` | 重建成功/失败各一条日志，失败带 errno |
| K3 | 配置读不到/解析失败 → 沿用上一份 | `config.rs load_config_with` | 用户正在编辑、文件被写一半 | `WRN` + 保留上一份（不能降级到空配置） |
| K4 | 快照过期 → 直读一次 | `snap::of` + `effective_at_with_source` 的父链求交 | 缓存只是加速，事实在 cgroupfs | `eff_source=direct\|walk` 打进证据，禁止混用 |
| K5 | 设置文件损坏 → 默认值 | `Settings::from_json` → `Default` | 文件被截断/手改坏 | 一条 `WRN`，且不覆盖损坏文件（留证据） |
| K6 | eBPF 不可用 → `/proc` 模式 | `proc_mode.rs` | 内核未开 `CONFIG_FTRACE`/LSM 拒绝/加载失败 | 启动行写明模式 + `scan.mode=fallback` |

**不在白名单内的，一律按下面处理，不允许「再加一层试试」：**

| 删除项 | 现状 | 改成 |
|---|---|---|
| D1 写 `cpuset` EINVAL 时的「base 中转」 | `apply_affinity.rs:543-549`，真机 `grep -c "INF 迁组"` = **0**，从未触发 | 直接进 K1 降级，并在日志里写「原组与目标无交集」 |
| D2 时间片恢复失败仍删备份 | `rt.rs restore_timeslice` 无条件 `remove_file(backup)` | 写成功才删；失败保留备份 + `WRN`，下次启动重试 |
| D3 `@rt` 解析不出来当「名字列表」 | `config.rs:1545` 分支（注释自述「RT 从关变成全线开启」） | 报错并保留上一份配置 |
| D4 同语义第二条路径 | 例如「回读不一致时再写一次」这类第二遍写入 | 记证据后放弃本轮，下一轮正常重来（天然就是重试） |
| D5 「失败也当成功」的返回值 | `stuck_hit` 曾返回 `(Set,false)` 这类 | 已有 `AffinityOutcome::Stuck`，其余一律返回真实状态 |

**为什么要收口到白名单**：兜底每多一层，可观测性就少一分——真机上 `INF 迁组` 为 0 却一直被当成「在生效」，就是死兜底掩盖了主路径的失败；`rt` 那条则是「失败被当成成功」。白名单的作用是让「降级」变成一件必须在日志里显式发生的事，而不是悄悄发生。

**兜底的三条铁律（写进 ADR）**

1. **一层原则**：同一失败点不允许出现第二个「再试一次的方法」；要降级就换成明确的低能力模式并记一条日志。
2. **不许静默改语义**：解析不出来就报错并保留上版配置，不能「猜一个更激进的值」——历史事故：`@rt=off # 先关掉` 被解析成全开。
3. **不许失败仍删证据**：恢复类操作失败必须保留备份（`rt` 时间片、`@pin` 快照）并在下次启动重试。

**判据（可 grep）**

- `grep -c "INF 迁组"` 的产出行在 4.0 后为 0（删掉 base 中转）；
- `grep -n "remove_file(backup_path" rt.rs` 必须紧跟在「写入成功」判断之后，不能无条件调用；
- 文件级「兜底注释」40 处，4.0 后每处都要能回答「主路径为什么可能失败」，否则降为普通缺省并用 `unwrap_or` 表达。

---

## 11 安全防护取舍（服务 G7）

### 11.1 保留（每条都能说出「谁在什么条件下会打进来」）

| 防护 | 落点 | 真实威胁 |
|---|---|---|
| 令牌 32 hex + `O_NOFOLLOW` + 0600 + `fchmod` | `web.rs` token 读写 | 同 uid 的普通应用读 `/data/adb/modules/AppOpt/web.token` |
| `token_match` 常量时间比较 | `web.rs` 鉴权 | 本地进程暴力猜令牌 |
| `Host`/`Origin` 白名单 + POST 必须 `application/json` | `web.rs` 头校验 | 浏览器跨站请求、DNS rebinding |
| `path_allowed`（拒 `..`、只收 `.conf`、拒软链与非普通文件） | `web.rs` 配置路径 | 借 WebUI 读写任意文件（KernelSU WebUI 就是浏览器内核跑的） |
| `MAX_CONNS=32` + 5 s 读写超时 | `web.rs` 连接层 | 本地端口被占满导致面板打不开 |
| 建组后 `chmod`/`chown` 归位 | `cpuset.rs:1066-1078` | 组目录被其他应用写入，进而影响调度 |

### 11.2 删（非必要）

| 拟删 | 现状 | 为什么不算风险 |
|---|---|---|
| `ui_api` 的三条 400 文案 + 枚举校验 | `theme` 只接受 auto/light/dark，越界单独报错 | 调用方是本机前端，取值为三个常量；越界回落到 `auto` 即可，不需要三套报错 |
| 每个 `rule_*` 各自的 409 分支（现存 4 处） | 已收口到 `rule_err` 后仍是四处独立文案 | 同一原因的 409 只需一处构造 |
| 理论越界的静默截断（如整型参数 clamp） | 部分 handler 里 | 输入源是本机前端或 `/api/rule` 的合法请求；越界即 bug，宁可让断言在测试里炸，也不要静默改用户输入 |

判据：删完之后 `grep -c 'err_json(400'` 与 `grep -c 'err_json(409'` 各 ≤ 3（分别留给「请求体不是 JSON」「缺字段」「状态冲突」三类）。

### 11.3 重复防护（同一件事防了三遍，只留一处）

「非必要不冗余」在安全上指的不是少防，而是**同一个校验不要写三份**——三份就会漂移，其中一份漏掉时另外两份让人误以为还安全。

| 重复点 | 现状（实测） | 保留哪一处 | 删掉什么 |
|---|---|---|---|
| `theme` 取值校验 | ①`web.rs:1927 ui_api` 校验失败返回 400；②`web.rs:2258 Settings::from_json` `.filter(|s| theme_code(s).is_some())`；③`web.rs:2309 settings_load` `theme_code(&s.theme).unwrap_or(0)` | 只留 `settings_load` 的 `unwrap_or(0)`（读侧兜底），写入侧不再单独报错 | 删 ① 的 `err_json(400,"主题只能是…")` 分支与 ② 的 filter，`ui_api` 直接把原始字符串交给 `settings_save()` |
| 路径是否可写 | ①`components().any(ParentDir)` ②`canonicalize(parent)` ③`extension == "conf"` ④`symlink_metadata` 拒软链/非普通文件 | 全留——四条各自挡不同的绕过（`..`/换链/FIFO/非规则文件） | 无（这是「各挡一面」，不是重复） |
| 请求体解析 | 每个 handler 各自 `serde_json::from_slice` + 400 文案（beta3 已收口到 `body_json`） | `body_json` 一处 | 已删净（复查 `grep -c 'from_slice::<Value>' web.rs` 应为 1） |
| 令牌前缀处理 | `token_json` 与 `token_load_or_create` 都做 32 hex 形状检查 | `token_match` 一处比较 | 删 `token_json` 里的形状复检 |

**判据**：任意「同一取值/同一路径/同一请求体」的判断，`grep` 全仓只能命中一处实现 + 一处调用包装；出现第二处实现即视为回归。


---

## 12 性能与可维护性指标表（每版追加一行到 `docs/metrics.md`）

| 指标 | 当前基线（beta12 实测） | 4.0 目标 | 5.0 目标 |
|---|---|---|---|
| `回读/轮` | 566 均值 / 1029 峰（beta11 273.6） | < 80（M2 后） | < 30 |
| `组归属回读`/分钟 | 8 132 均值 / 98 724 峰 | < 2 000 | < 500 |
| `写前不一致`/分钟 | 约 6 200/h | 不增 | 不增 |
| 自身 CPU（息屏 relax） | 未测 | 测出来并冻结 | < 0.5% |
| RSS | 未测 | 测出来并冻结 | < 12 MB |
| 单次持锁 | 未测 | 采样热点函数 | < 1 ms |
| `cargo test` | 538 / 2 / 2 | 不减 | ≥ 538 |
| clippy 债 | 17 | 0 | 0 且门禁开 |
| fmt 债 | 75 块 / 19 文件 | 0 | 0 |
| 最长函数 | 943 行 | ≤ 300 | ≤ 120 |
| 单文件最大 | 4077 行 | ≤ 1500 | ≤ 1000 |
| 指令数 / API 数 / 面板格 / 计数器 | 22 / 23 / 41 / 40 | 10 / 14 / 12 / 20 | 同 4.0 |

**测试输出说明**：`2 failed` 是 proot 无逐核 `/proc/stat` 的环境限制（`src/load.rs:204`、`src/pmu_allocator.rs:841`），不是回归；真机不跑这两条。

---

## 13 4.0 与 5.0 的分工（版本边界）

| 版本 | 只做 | 明确不做 | 出口条件 |
|---|---|---|---|
| **4.0** | 减法：指令 22→10（含兼容窗口）、API 23→14、面板 41→12、计数器 40→20、删 3 条非必要防护 | 不改架构、不动并发模型、不加任何新功能 | `check_all.sh` 绿 + 24 h 真机 0 WRN + 指标表「4.0 目标」列全达标 |
| **5.0** | 夯基：`sys`/`procfs`/`cgroup` 门面、`Result<T, Fail>`、`Cadence` 周期表、拆五个巨型文件、`sched/decide` 纯函数 + loom、mutants 覆盖率、ADR 六条、门禁 | 不新增功能、不改用户可见行为（配置兼容层仍在） | 同上，且「5.0 目标」列全达标 |

两个大版本之间留一次 24 h 真机对照；每个大版本内部仍按 beta 小步推进，单 beta 只允许一类改动（搬 / 删 / 接口），禁止混合。

