# docs/ROADMAP.md

- 基线：`3.0.0` / commit `618bf4a`（2026-12-01）
- 状态：方案，未实施；**本文件同时是任务进度源**（§8 状态列）
- 环境与验证命令见 `docs/ENVIRONMENT.md`；现状索引见 `docs/ARCHITECTURE.md`
- 取代：旧版 `docs/roadmap/` 五份，以及曾短暂存在的 `TASKS` / `DECISIONS` / `TESTING` / `CONSTANTS` 四份（已合并进本文件或改为按需生成）

## 0 目标与边界

4.0 只做「减与并」，5.0 只做「夯与立」；两个大版本都不新增用户可见功能。目标是「以后谁来改都不容易改坏」。

| 做 | 不做 |
|---|---|
| 合并等价指令、删冗余计数、收口兜底与重复校验 | 新增任何用户可见功能 |
| 拆巨型文件（纯搬，行多重集 diff = 0） | 改调度行为、改阈值、改默认值 |
| 建 `sys` / `procfs` / `cgroup` 门面与契约登记 | 引入 tokio / tracing / anyhow / thiserror |
| 加 fmt / clippy / 源码禁令门禁（一条命令） | 美化重排、追求 100% 注释 |
| 补齐环境、验证、指标文档 | 引入插件 / 脚本热加载 / 远程代码下发 |

## 1 十条原则

| # | 原则 | 判据 | 3.0.0 现状 |
|---|---|---|---|
| G1 | 高效 | 热路径非必要 syscall = 0；关键计数进指标 | 待测 |
| G2 | 简洁 | 单文件 ≤1000 行、单函数 ≤120 行 | 最大文件 `config.rs` 2668；最长函数 `main()` 696 |
| G3 | 优雅 | 模块一句职责；门面与跨模块契约登记；失败只有 `Result<T, Fail>` | `pub fn` 281：bool 39、Option 47、Result 4 |
| G4 | 性能 | 24 h 真机：CPU <1%、RSS <12 MB、持锁 <1 ms、0 WRN | 待测 |
| G5 | 不冗余 / 不加功能 | 新增开关必须删一个旧开关；同一判据只有一个实现点 | `from_slice` 16、`read_dir("/proc")` 3、`eprintln!` 11、内联 `Duration` 15 |
| G6 | 精简合并 | 指令 17→15、API 20→13、诊断格 22→12、计数器 36→20 | 17 / 20 / 22 / 36 |
| G7 | 安全非必要不加 | 保留 6 条防真实威胁，删 3 类重复校验 | `err_json(400` 55、`err_json(409` 14 |
| G8 | 兜底不套娃 | 只留 6 条白名单；禁止三层 fallback 与「失败仍删证据」 | 违规 2 处（`rt.rs:450-452`、`rt.rs:670-673`） |
| G9 | 复用优先 | 新增前先查统一封装清单；同一能力第二次实现即缺陷 | 见 §2.2 |
| G10 | 不过度防御 | 每处 `if`/`match`/`unwrap_or` 都要能说出真机触发频率 | 见 §2.5 |

## 2 复用与边界

**统一底层封装**清单与行号在 `docs/ARCHITECTURE.md` §4（锁、日志、`/proc` 遍历、cpuset 根、配置写、设置写、令牌、熔断、TTL 淘汰、账本写侧、配置热加载、单实例锁）。新增能力前先查这张表；已有入口不得新造第二套。

### 2.1 反模式（出现即打回）

| # | 反模式 | 为什么坏 | 3.0.0 实例 |
|---|---|---|---|
| A1 | 同一桩事实第二次读 | 两次采样 → 结论与证据自相矛盾 | 有效集合「缓存 + 过期直读 + 父链求交」必须带 `eff_source`（`cpuset.rs:293-328`） |
| A2 | 同一判据第二份实现 | 改一处另一处继续错 | `from_slice` 16 处；`err_json(400` 55 处 |
| A3 | 包一层同名薄函数 | 调用者要理解两份语义 | `load_config` / `reload_config` / `load_config_with` 三层（`config.rs:1213-1232`） |
| A4 | 复制粘贴分支 | 分支漂移后无人知道哪份是真理 | 组目录枚举 2 处；`/proc` 遍历 3 处 |
| A5 | 新开关绕开旧开关 | 用户面对两个重叠旋钮 | `@sysgroup` 与 `@group`；`@pmu` / `@pmu_alloc` / `@lambda` |
| A6 | 同一能力第二条调用链 | 两条链各自演化，行为分叉 | 写入路径必须只有「规则 → 校验 → 写组 → 记账」一条 |
| A7 | 同一计算做两次 | 浪费且可能不一致 | 解析 / 解码 / 哈希只做一次；并发同资源请求需去重 |

### 2.2 模块合并准则

**同时满足才合并**：生命周期相同、数据模型相同、UI/流程 ≥70% 重合、以后会一起改。
**必须各自实现**：业务规则不同、失败语义不同、强行合并需要大量 `if kind`。

| 候选 | 决策 | 理由 |
|---|---|---|
| `diag` + `diag_fmt` | 合并 | 纯函数排版与计数无状态依赖，生命周期相同 |
| `rule_match` + `rule_edit` | 不合并 | 读路径与写路径失败语义不同；写侧要处理并发与原子写 |
| `pmu` + `pmu_allocator` + `pmu_lambda` | 不合并 | 采样 / 配额 / 乘子三段数据结构与节奏不同，合并会出现大量 `if mode` |
| `cache` + `apply_affinity` | 不合并 | 一个是缓存与同步，一个是写入与熔断 |
| `proc_mode` + `ebpf_mode` | 不合并，但共享 `scan` / `Trigger` | 事件源不同，遍历入口与触发原因必须统一 |
| `config` 的解析 / 指令 / 热加载 | 拆 | 解析是纯函数，热加载是长驻监听 |
| `consts` + `sys/abi` | 不合并 | 一个可调、一个不可调；混在一起会被误调 |

**新模块准入三问**：① 现有哪个函数已经做了 80%（写出名字与行号）？② 为什么不改它？③ 新写后旧实现是否删除？

### 2.3 不过度防御（G10）

**三问**：① 触发条件是什么，真机多久出现一次？② 上游/类型系统是否已保证？③ 代价是什么？答不上来就不写。

| 禁止 | 替代 |
|---|---|
| F1 给内部函数入口加参数校验 | 用类型表达或 `debug_assert!` |
| F2 对内部 `Option`/`Result` 用 `unwrap_or(default)` 静默降级 | 只允许 §5 白名单兜底，其余明确报错 |
| F3 同一数据读两遍「再确认一次」 | 读一次，把值随证据一起传 |
| F4 为「将来可能要支持」预留分支/参数/开关 | 用到时再加，加时删旧 |

| 必须保留 | 判据 |
|---|---|
| K1 用户输入边界（集合语法、包名/线程名长度、指令取值范围） | 真实用户会手写错 |
| K2 跨进程/跨权限边界的系统调用返回值 | 外部环境可变，失败必须让用户看见 |
| K3 会导致数据损坏的写操作（`O_NOFOLLOW` + 原子 rename、恢复失败不删备份） | 一次失败 = 用户配置丢失 |
| K4 安全边界（令牌、路径穿越、`content-length` 上限） | 本机其它 App 与 WebView 可达 |

PR 模板（3 行）：新增防御分支逐条填「位置 / 触发条件与真机频率 / 上游是否已保证」；代价 > 收益就删；另写本次删掉的防御分支与依据。

## 3 现状基线（3.0.0 实测，2026-12-17）

口径：剔除 `#[cfg(test)]` 区块后的生产代码；行数含测试区块。

| 维度 | 数字 |
|---|---|
| 规模 | `AppOpt/src` 25 个 `.rs`，28,280 行；`web/index.html` 4,821 行（单文件，无构建） |
| 最大文件 | `config.rs` 2668、`diag.rs` 2536、`web.rs` 2308、`sched.rs` 2257、`cpuset.rs` 2213、`rt.rs` 1574、`pmu_lambda.rs` 1514、`pmu.rs` 1497、`lifecycle.rs` 1461 |
| 最长函数 | `main()` 696、`load_config_with()` 590、`pmu::tick()` 326、`cache::task_apply()` 268、`diag::periodic_summary()` 255、`cache::affinity_sync()` 251、`sched::decide()` 191、`web::diag_json()` 174 |
| 函数 | 生产函数 630；`pub fn` 281（bool 39、Option 47、Result 4） |
| 吞错误 | `let _ =` 29 处（分类见 §7.3） |
| `unsafe` / `// SAFETY:` | 64 / 1（9 个文件，`ebpf_mode.rs` 18、`config.rs` 11、`web.rs` 10、`cpuset.rs` 8） |
| 系统调用面 | `libc::` 250 处（15 文件）；`"/proc` 24 处（12 文件）；`/dev/cpuset` 53 处（7 文件） |
| 兜底面 | `unwrap_or*` 165、`or_else(` 10、「兜底」注释 24、内联 `Duration` 45（30 处在 `const` 定义、15 处在表达式） |
| 常量面 | 生产 `const` 174（TIME 36 / CAP 52 / THR 31 / ABI 22 / PATH 7 / OTHER 26）、生产 `static` 69 |
| 配置面 | 指令 17 有效 + 1 已下线（`@render_guard`）；`/api/*` 20（6 GET + 14 POST）；诊断面板 22 格；计数器 36（累计 21 + 周期 15） |
| 主循环 | 11 个 deadline（`main.rs:393-428`，含 `ebpf_retry_at`）；`main.rs` 10 处表达式内联 `Duration` |
| 格式 / lint | fmt 退出 1（7 处 diff / 7 文件）；clippy **待测** |
| 测试 | `#[test]` 405；`#[ignore]` 2（均带原因）；`test_web.mjs` 85 项通过；`cargo test` **待测** |
| 依赖 | 用户态 3 个（`libc` / `aya` / `serde_json`）；eBPF 侧 `aya-ebpf` |

**未能验证**：单测与 clippy（离线无依赖缓存）、全部真机指标、`EINVAL` 触发次数——补测方式见 `docs/ENVIRONMENT.md`。

## 4 4.0：减与并

### 4.1 指令 17 → 15

计数口径：`@x` 与 `@x.y` 各算一个键；名单类指令各算一个。

| 合并组 | 现状（`config.rs:1315-1387`） | 目标 | 理由 |
|---|---|---|---|
| 组 | `@sysgroup=respect\|takeover`（+`keep`/`ignore`/`force`）、`@group=own\|mask` | `@group=respect\|takeover`；`own` 成为唯一行为，`mask` 进别名窗口 | `mask` 是 2.6.1 退回行为，与 `own` 互斥且长期只有一个默认值。**Breaking**：窗口结束后按 `own` 生效 |
| RT | `@rt`、`@rt.max`、`@rt.timeslice`、`@rt.app` | `@rt`、`@rt.limit=<上限>/<时间片>`、`@rt.app` | 两个数值参数合并成一行 |
| 采样 | `@pmu`、`@pmu_alloc`、`@lambda`、`@lambda.app` | `@pmu`、`@pmu.alloc`、`@pmu.lambda`、`@pmu.lambda.app` | 只统一命名；三者是独立能力，合进一个开关会造出组合旋钮 |
| 保留 | `@unmatched`、`@sched`、`@screen`、`@foreground_demote`、`@auto_assign`、`@blacklist`、`@exempt` | 不动 | 各自对应独立能力 |

兼容窗口：读侧认旧名 + 一条 `WRN`；窗口 = 4.0 全程，5.0 删除并写进 CHANGELOG 的 Breaking 段。

### 4.2 API 20 → 13

| 合并 | 从 | 到 |
|---|---|---|
| 改指令 | `adv` / `behavior` / `sched` | `POST /api/directive {name,value}` |
| 规则 | `rule` / `rule/del` / `rule/rename` | `POST /api/rule {op}` |
| 候选 | `candidate/accept` / `candidate/del` | `POST /api/candidate {op}` |
| RT | `rt` / `rt/app` | `POST /api/rt {scope,…}` |
| λmod | `lambda` / `lambda/app` | `POST /api/lambda {scope,…}` |

合并后 7 POST + 6 GET = **13 条**。前端只有 1 个请求出口 `api()`（`web/index.html:1876`）、33 处路径字符串。

### 4.3 诊断面板 22 → 12 格、计数器 36 → 20

面板保留 12 格：真写、失败、cpuset 失败、cpuset 暂停、裁剪、外部改写（重置 + 改簇小字）、被裁剪、暂停重绑（含跳过重绑小字）、后台组跳过、无交集、规则来源（含同步小字）、动态调度。
删：调用、短路（可由 `calls - writes - failed - gone` 推）、无权限 / 无效参数 / 不支持 / 其它错误（并入失败明细）、线程已退出（并入失败小字）。

计数器：累计 21 → 12（删 `calls`/`noop`/`gone`/`eperm`/`einval`/`enosys`/`other`/`sync`，合并 `reset`+`shifted` 为 `external`）；周期 15 → 8（删 `cap`/`sysgroup`/`group_read`/`rule_hits`/`rule_hit_repeat`，`kinds[3]` 合并为 `external`）。

### 4.4 删重复实现

| 重复 | 现状 | 收口到 |
|---|---|---|
| 请求体解析 | `from_slice` 16 处 + 14 条同文案 | `body_json` 一处 |
| 400/409 文案 | `err_json(400` 55、`err_json(409` 14 | 400 ≤3、409 ≤3 |
| `/proc` 遍历 | 3 处 `read_dir("/proc")` | `procfs` 门面 |
| 组目录枚举 | `cpuset.rs:852`、`lifecycle.rs:1068` | `cgroup` 门面 |
| 日志出口 | `eprintln!` 11 处 | `diag::tag` |

## 5 4.0：兜底收口

### 5.1 白名单（之后只允许这 6 条）

| 编号 | 兜底 | 落点 | 必须伴随的证据 |
|---|---|---|---|
| K1 | 写组失败 → `sched_setaffinity` 降级 | `apply_affinity.rs:322-382` + `CpusetFail` 三态 | 一条 `WRN` + `cpuset_fail` 计数 + 熔断 |
| K2 | 组目录被外部删除 → 重建一次 | `apply_affinity.rs:346-354` | 重建成功 / 失败各一条日志，失败带 errno |
| K3 | 配置读不到 / 解析失败 → 沿用上一份 | `config.rs:1914-1948`（`reload_config` 返回 `None` 即不动） | `WRN` + 保留上一份 |
| K4 | 有效集合缓存过期 → 直读；导出文件缺失 → 父链求交 | `cpuset.rs:293-328`、`cpuset.rs:470-507` | `eff_source=direct\|walk` 打进证据 |
| K5 | 设置文件损坏 → 默认值（不覆盖损坏文件） | `web.rs:1992-2016` | 一条 `WRN` |
| K6 | eBPF 不可用 → `/proc` 模式 | `main.rs:645-667`、`main.rs:763-769` | 启动行写明模式；`/api/status.mode`（`web.rs:677`） |

### 5.2 删除项

| 编号 | 现状 | 处理 | 判定条件 |
|---|---|---|---|
| D1' | `EINVAL` 时「先写 base 再写目标」（`apply_affinity.rs:355-380`，失败写回原组） | **暂不动**，先取证据 | 24 h 触发次数 = 0 且无回退价值 → 删；>0 → 保留并补 `WRN` |
| D2 | 时间片恢复失败仍删备份（`rt.rs:450-452`、`rt.rs:670-673`） | 必修：写成功才删；失败保留备份 + `WRN`，下次启动重试 | 单测：恢复失败时备份仍在 |
| D3 | `@rt` 未知取值落「线程名列表」（`config.rs:1379-1385`） | 改为 `Err` 并保留上一份配置 | 单测：`@rt=turbo` 不改变 RT 范围且记失败行 |
| D4 | 同语义第二遍写入 | 待核（`cache.rs` 回读不一致分支、`apply_affinity.rs` 重试路径） | 4.0-β2 前给结论 |
| D5 | 「失败也当成功」的返回值 | 待核（`AffinityOutcome`、`lifecycle` 恢复路径） | 同上 |

三条铁律：一层原则；不许静默改语义；不许失败仍删证据。

## 6 4.0：安全收口

**威胁模型**：root 进程 + 回环 Web 面板（8889）+ 本机其它 App 与 WebView 可直连。据此保留 6 条、删 3 类重复。

| 保留（各挡一种真实威胁） | 落点 |
|---|---|
| SEC-K1 令牌 32 hex + `O_NOFOLLOW` + 0600 + `fchmod`，读侧校验长度 / 十六进制 / 属主 / 权限位 | `web.rs:136-205` |
| SEC-K2 `token_eq` 常量时间比较 | `web.rs:217-232` |
| SEC-K3 空 `Origin` 或白名单 + POST 必须 `application/json` | `web.rs:481-495` |
| SEC-K4 `path_allowed`（拒 `..`、父目录 `canonicalize` 前缀、只收 `.conf`、拒软链 / 非普通文件） | `web.rs:1848-1895` |
| SEC-K5 `MAX_CONNS=32` + 5 s 读写超时 | `web.rs:42`、`web.rs:300-303` |
| SEC-K6 建组后 `chmod 0755` + `chown 0,0` | `cpuset.rs:763-778` |

| 删（同一判断的第二三份） | 判据 |
|---|---|
| SEC-D1 每个 handler 各自的「请求体不是合法 JSON」与字段校验文案 | `err_json(400` ≤ 3 |
| SEC-D2 各 `rule_*` 独立的 409 分支 | `err_json(409` ≤ 3 |
| SEC-D3 理论越界的静默截断 | 越界即报错；`Settings::from_json` 的 `clamp(1,3600)` 保留（K1） |

## 7 5.0：夯与立

### 7.1 门面（2.0 人日）

`sys.rs`（libc 唯一处）、`procfs.rs`、`cgroup.rs`；规模：`libc::` 250、`unsafe` 64、`"/proc` 24、`/dev/cpuset` 53。判据：`unsafe` 只在 `sys.rs` 且每处有 `// SAFETY:`；`"/proc` 字面量只在门面；组目录枚举只剩一处。

### 7.2 扫描与触发（2.0 人日）

现状：eBPF 5 类事件（fork / exec / rename / exit / affinity，`AppOpt-ebpf/src/main.rs:16-21`、`:206`/`:211`/`:217`/`:250`/`:295`），无 `sched_setscheduler`；配置 inotify 只监听配置文件；**无 cgroup 文件监听**；主循环两条分支（事件 `main.rs:714-740` / 轮询 `main.rs:741-761`，断开回退 `main.rs:763-769`）；`rt::reconcile` 跟随全量扫描（`ebpf_mode.rs:888`、`ebpf_mode.rs:979`、`proc_mode.rs:291`）；账本对账 60 s 无条件（`main.rs:737-740`）。

| ID | 项 | 落点 | 人日 | 要点 |
|---|---|---|---|---|
| T-01 | `scan.rs` + `Trigger`（Boot / Ev / Demand / Reconcile / Periodic） | 5.0-β1-05 | 0.8 | 收口 3 处 `/proc` 遍历与 2 处组目录枚举；每入口记 `diag::note_scan(trigger)`；不加时间缓存 |
| T-02 | RT 复核事件化 | 5.0-β3-03 | 0.6 | 新增 `sched_setscheduler` kprobe（`required = false`），只对 `APPLIED_MAP` 命中的 tid 发事件（复用 `applied_lookup`），`event_type = 6`，两侧常量与一致性单测同步；收益是即时发现「被打回 CFS」，不是省扫描成本 |
| T-03 | 账本对账 dirty 标记 | 5.0-β3-03 | 0.3 | 7 个写侧入口（`note_managed`/`note_applied`/`note_rt`/`clear_rt`/`forget`/`forget_pid`/`release_unmanaged`）置 `LEDGER_DIRTY`；60 s 定时器仅在 dirty 时执行；保留 `LEDGER_ALWAYS` 一行可切回 |
| T-04 | 周期表 `pulse.rs` | 5.0-β3-02 | 0.8 | `Cadence{name,base,relax,events}` + `due()`，取代 11 个 deadline 与 `main.rs` 内联 `Duration`；`relax` 统一为「息屏降到 60 s」；`awake_gap()` 处理冻结 |
| T-05 | 间隔分支合并 | 5.0-β3-03 | 0.1 | `main.rs:730` / `main.rs:749` 抽 `fn gap(base, relax)`；等待方式保持各自实现 |
| T-06 | 触发分档可观测 | 5.0-β3-03 | 0.2 | 五档计数进周期摘要与 `/api/diag.scan` |

不做：不引事件总线 / 观察者框架；不给 `scan::pids()` 加时间缓存；不把 `full_scan` 改成增量；不给策略钩子加 `required`；不补 cgroup 文件监听（组归属变化已由事件 + 60 s 对账覆盖）。

### 7.3 失败表达（1.2 人日）

`Fail` 作为顶层表达，**不替换** `CpusetFail`（三态）与 `ApplyErrorKind`（六类）——它们回答「哪一类失败」，`Fail` 回答「调用方该怎么办」：

```rust
pub enum Fail { Errno(i32), NotFound, Empty, NoDir, Ignored(&'static str) }
pub type Res<T> = Result<T, Fail>;
```

- `-> bool` 只保留**谓词**；有副作用的返回 `Res<()>`；`Option` 只保留「真的可能没有」，要区分读失败时用 `Res<Option<T>>`。
- 替换顺序：`sys.rs` → `procfs` / `cgroup` → `apply_affinity` / `cpuset` / `cache` → `web`（HTTP 状态从 `Fail` 映射）→ `rt` / `lifecycle`。
- `let _ =` 29 处分类：可忽略的改 `.ok()` + 一行原因（`web.rs:148`/`149`/`301`–`303`/`475`–`477`、`main.rs:212`、`diag.rs:349`/`1909`、`pmu_lambda.rs:528`、`cpuset.rs:662`/`664`）；关闭 / 清理类留白名单（`ebpf_mode.rs:115`/`207`/`658`/`667`、`rt.rs:421`/`451`/`667`/`673`，其中 `rt.rs:451`/`673` 属 D2 必须改）；**可能吞真错误**必须处理（`rt.rs:385`、`rt.rs:442`、`cpuset.rs:960`/`966`、`apply_affinity.rs:375`）；有意忽略但需说明（`main.rs:807`、`apply_affinity.rs:301`）。

### 7.4 常量（1.2 人日）

| 类 | 判据 | 归属 | 能否调 |
|---|---|---|---|
| 调参常量 | 改它只影响策略强度 | `consts.rs`（唯一一张表） | 能 |
| ABI 常量 | 内核 / 协议约定，改了就崩（`PERF_*`、`FLAG_*`、`SCHED_*`、`EBPF_EVENT_*`、`CPU_SETSIZE`、`READ_FORMAT*`、`INDEX_*`） | `sys/abi.rs` | 不能，**禁止**进调参表 |
| 运行时状态 | 可变、有并发语义 | 各模块 `static`（69 条） | 不是常量 |

| 规则 | 检查 | 现状 |
|---|---|---|
| R1 业务文件禁止内联时间字面量 | `Duration::from_(secs\|millis)([0-9]` 只允许在 `consts.rs` | 45（表达式内 15 处必须清零） |
| R2 常量只能定义在 `consts.rs`（白名单 `sys/abi.rs`） | 其他文件新增 `const NAME: (Duration\|usize\|u32\|u64\|u8\|f64)` 即失败 | 174 条待迁 |
| R3 新增常量必须登记清单 | `python3 tools/gen_consts.py` 重新生成并比对行数（按需，不常驻） | — |
| R4 ABI 禁止进调参表 | `consts.rs` 里 `PERF_\|FLAG_\|SCHED_\|EBPF_EVENT_` 命中 = 0 | 22 条归 `sys/abi.rs` |
| R5 命名带单位语义 | `Duration` 常量不加 `_MS`/`_SECS` 后缀；纯数字才用 | 5 条裸数字待改 |

迁移步骤：建空壳 + `secs()`/`ms()` → 按模块搬（一个 PR 一个文件）→ 每步跑单测与 `check_src.sh` → 最后删各文件 `const` → 逐条勾选生成清单。已知问题 6 条（`pmu.rs` 两处同名 `QUIET`、裸数字秒、`main.rs` 内联混用、枚举下标、`const _` 断言、`WEB_PORT` 归类）由生成脚本的 §3 输出。

### 7.5 拆文件（3.0 人日）

目标结构与各文件目标切分见 `docs/ARCHITECTURE.md` §6。原则：先搬后改，行多重集 diff = 0；拆文件期间冻结 `AppOpt/src/**` 其他改动。

### 7.6 验证与文档（2.2 人日）

loom（`sched::decide` / `policy` / `rule_match`）、`cargo mutants` 试点、`AppOpt/src/API.md`（只登记门面与跨模块契约）、`docs/ops.md`（指标 / 环境矩阵 / 发布）、`tools/check_all.sh` + CI 接入。命令与清单见 `docs/ENVIRONMENT.md`。

## 8 批次与任务

每个 beta 只允许表内那一类改动，混改打回；每版之间留一次 24 h 真机。状态：待办 / 进行中 / 完成 / 阻塞。

### 4.0-β1 配置面 + 工具链 + 自证（2.2 人日）

| ID | 任务 | 依赖 | DoD | 状态 |
|---|---|---|---|---|
| 4.0-β1-01 | 指令 17→15 + 旧名兼容表 | — | 旧名可读且各记一条 `WRN`；`grep -c '"pmu_alloc"\|"lambda"\|"rt.max"\|"sysgroup"' config.rs` 只剩兼容表 | 待办 |
| 4.0-β1-02 | 配置 schema + 链式迁移 + 降级保护 | — | `# schema=4` 可读；更高版本记 `ERR` 且不写回；3 条单测 | 待办 |
| 4.0-β1-03 | README 指令表补齐 | 01 | 17 条指令全覆盖，取值与代码一致 | 待办 |
| 4.0-β1-04 | 工具链冻结 | — | `rust-toolchain.toml` 存在；`.gitignore` 不再忽略已入库的 `Cargo.lock` | 待办 |
| 4.0-β1-05 | 自证协议（`tools/collect.sh`） | — | 一次 24 h 采集产出 JSON；CPU / RSS / `WRN` 可读 | 待办 |

### 4.0-β2 接口 + 读数 + 兜底安全 + 设备侧（4.4 人日）

| ID | 任务 | 依赖 | DoD | 状态 |
|---|---|---|---|---|
| 4.0-β2-01 | API 20→13 | — | 路由 13 条；`index.html` 33 处路径同步；`test_web.mjs` 路由断言通过 | 待办 |
| 4.0-β2-02 | 面板 22→12、计数器 36→20 | — | 面板 12 格；累计 12 + 周期 8 | 待办 |
| 4.0-β2-03 | D2 时间片备份修正 | — | 恢复失败时备份仍在（单测） | 待办 |
| 4.0-β2-04 | D3 `@rt` 未知取值改报错 | — | `@rt=turbo` 不改变 RT 范围且记失败行（单测） | 待办 |
| 4.0-β2-05 | D1' 判定 | 4.0-β1-05 | 24 h 触发次数有结论；删或留二选一并写进 §14 | 待办 |
| 4.0-β2-06 | 请求体解析收口 `body_json` | — | `grep -c "from_slice" web.rs` = 1 | 待办 |
| 4.0-β2-07 | 400/409 文案收敛 | — | `err_json(400` ≤ 3、`err_json(409` ≤ 3 | 待办 |
| 4.0-β2-08 | 日志脱敏（`diag::tag` 出口哈希） | — | 包名在日志中为哈希；**不新增指令** | 待办 |
| 4.0-β2-09 | `uninstall.sh` + 锁文件写 pid/启动时间/版本 | — | 卸载后残留清单为空；锁文件含三项 | 待办 |

### 5.0-β1 门面与门禁（3.2 人日）

| ID | 任务 | 依赖 | DoD | 状态 |
|---|---|---|---|---|
| 5.0-β1-01 | `sys.rs` | — | `unsafe` 只在 `sys.rs` 且每处有 `// SAFETY:` | 待办 |
| 5.0-β1-02 | `procfs.rs` | — | `"/proc` 字面量只在门面；`read_dir("/proc")` 只剩一处 | 待办 |
| 5.0-β1-03 | `cgroup.rs` | — | 组目录枚举只剩一处；`/dev/cpuset` 拼装只在门面 | 待办 |
| 5.0-β1-04 | `tools/check_src.sh`（C1–C5 + R1/R2/R4/R5） | 01–03 | 脚本可跑并给出已知命中数 | 待办 |
| 5.0-β1-05 | `scan.rs` + `Trigger`（T-01） | 02, 03 | 遍历与枚举收口；五档触发计数进诊断 | 待办 |

### 5.0-β2 接口与常量（2.4 人日）

| ID | 任务 | 依赖 | DoD | 状态 |
|---|---|---|---|---|
| 5.0-β2-01 | `Result<T, Fail>` 与签名收敛 | 5.0-β1-01 | 新增 `pub fn` 返回 `bool` 的差量为 0 | 待办 |
| 5.0-β2-02 | `let _ =` 29 处分类 | — | 全部带白名单标注或改为 `Res` | 待办 |
| 5.0-β2-03 | `consts.rs` + `sys/abi.rs`（174 条） | — | 业务文件内联 `Duration` = 0；22 条 ABI 在 `sys/abi.rs` | 待办 |
| 5.0-β2-04 | 机型档位 `defaults_for(topo)` | 03 | 4 核 / 8 核默认值不同且不新增指令 | 待办 |

### 5.0-β3 结构与扫描（5.8 人日）

| ID | 任务 | 依赖 | DoD | 状态 |
|---|---|---|---|---|
| 5.0-β3-01 | 拆文件（6 个） | 5.0-β1 | 行多重集 diff = 0；单文件 ≤1000 行 | 待办 |
| 5.0-β3-02 | `pulse.rs`（T-04）+ 冻结补轮 | 5.0-β2-03 | `main.rs` 内联 `Duration` = 0；deadline 变量 = 0 | 待办 |
| 5.0-β3-03 | T-02 / T-03 / T-05 / T-06 | 5.0-β1-05 | RT 策略事件可用或明确降级；账本 dirty 生效；触发分档可见 | 待办 |
| 5.0-β3-04 | 假 procfs fixture | 5.0-β1-02 | 依赖真 `/proc` 的用例改 fixture 且通过 | 待办 |

### 5.0-β4 验证与文档（2.2 人日）

| ID | 任务 | 依赖 | DoD | 状态 |
|---|---|---|---|---|
| 5.0-β4-01 | loom | 5.0-β3-01 | loom 用例通过且不进默认路径 | 待办 |
| 5.0-β4-02 | `cargo mutants` 试点 | — | survive < 10% 或逐条列豁免 | 待办 |
| 5.0-β4-03 | `API.md`（门面与跨模块契约）+ `docs/ops.md` | 5.0-β1 | 门面与跨模块契约登记完整 | 待办 |
| 5.0-β4-04 | `tools/check_all.sh` + CI 接入 | 01–03 | `bash tools/check_all.sh` 退出 0；CI 调用它 | 待办 |

合计 **20.2 人日**（4.0 6.6 + 5.0 13.6），不含 24 h 真机等待。前置：4.0-β1-05 是所有性能与 D1' 判定的依据，没有基线不要动兜底与阈值。

## 9 验收与度量

| 层 | 判据 |
|---|---|
| 代码 | `bash tools/check_all.sh` 退出 0（fmt、clippy、`check_src.sh`、单测、`test_web.mjs`、构建） |
| 功能 | 3.0.0 已修审计项逐条复验不退（清单见 `docs/ENVIRONMENT.md` §5） |
| 性能 | 4.0 / 5.0 两列指标达标；基线由 4.0-β1-05 建立，阈值建基线后重定 |
| 规模 | 单文件 ≤1000、最长函数 ≤120、指令 15、API 13、面板 12、计数器 20 |
| 复用 | C1–C5 全绿；新模块准入三问有答案；同名 `fn` 只剩白名单 |
| 不过度防御 | 每个 PR 的防御分支逐条填三问；F1–F4 零违规；白名单外无静默降级 |
| 日志 | 24 h 真机 0 WRN 0 ERR（日志轮转除外） |

## 10 风险与回退

| 风险 | 失败形态 | 回退 |
|---|---|---|
| 指令合并打乱用户配置 | 启动行「N 条规则」突变、`WRN` 暴增 | 保留兼容读取，单 commit 可 revert |
| API 合并漏改前端 | 面板某块空白、控制台 404 | 路由表与 `index.html` 同 commit；`test_web.mjs` 断言路径存在 |
| 删兜底后主路径失败无人接 | `失败` 计数上涨、熔断触发 | 删除前先跑 24 h 基线；删除后第一份日志只看 `失败` / `WRN` |
| 拆文件时改了逻辑 | 单测变红、行为差异难查 | 行多重集 diff = 0 硬门禁；期间冻结 `AppOpt/src/**` |
| 门面收敛漏掉一处 `libc` | 编译期失败（`check_src.sh` 禁令） | 白名单只允许 `sys.rs`，其余按 `grep` 逐个搬 |
| loom / mutants 拖慢测试 | 单测时长翻倍 | 只在 `check_all.sh --deep` 跑 |
| D1' 误删 | 目标组与线程原组无交集时再也绑不上 | 先取 24 h 证据；证据不足默认保留 |

## 11 不做

1. 不引 `tokio` / `async-std`（阻塞 syscall 为主）。
2. 不引 `tracing` / `anyhow` / `thiserror`（3 个依赖是静态编译前提）。
3. 不做美化重排（`imports_granularity` 等）。
4. 不追求 100% 文档注释（只要求门面与跨模块契约一行说明）。
5. 不为可测试性引 `dyn Trait`（用泛型桩）。
6. 不把 `AppOpt-ebpf` 纳入 fmt / clippy 门禁。
7. 不在同一 commit 里「搬 + 改」。
8. 不给前端加构建步骤；不改视觉语言与交互结构（4.0 只删格、并格）。
9. 不引入插件 / 脚本热加载 / 远程代码下发。

## 12 盲区与前置条件

| ID | 项 | 优先级 | 落点 | 要点 |
|---|---|---|---|---|
| B-01 | 配置 schema 与迁移 | P0 | 4.0-β1 | `grep -i schema AppOpt/src` 零命中；首行 `# schema=4`，只支持当前 + 上一版；更高版本记 `ERR` 且不写回 |
| B-02 | 自证协议 | P0 | 4.0-β1 | `collect.sh` + 3 指标 + 一次 24 h |
| B-03 | 工具链与依赖冻结 | P1 | 4.0-β1 | 无 `rust-toolchain.toml`；`Cargo.lock` 已入库但仍被忽略；`aya` 升级单独 PR 并过自证 |
| B-04 | 卸载与残留 | P1 | 4.0-β2 | 停止逻辑已足够（TERM → 等待 → `kill -9`），缺卸载清理；恢复时间片**仅当当前值等于我们写过的值** |
| B-05 | 锁、备份与杀进程恢复 | P1 | 4.0-β2 | flock 只写 pid → 改 pid + 启动时间 + 版本；备份恢复失败不删（D2） |
| B-06 | 组目录累积 | P2 | 4.0-β2 | gc 条件「无引用 + tasks 为空」→ 升级为「连续 3 轮无规则引用且非 base 组」 |
| B-07 | 机型档位 | P1 | 5.0-β2 | 默认值按 8 核档写死 → `defaults_for(topo)`；不新增指令 |
| B-08 | 日志脱敏 | P1 | 4.0-β2 | 在 `diag::tag` 出口哈希，**不新增指令**；调试开关默认关 |
| B-09 | 时钟与进程冻结 | P2 | 5.0-β3 | TTL / 退避用 `Instant`；`awake_gap()`，`>60 s` 视为冷启动，单轮写入上限 256 |
| B-10 | 测试盲区与假 procfs | P1 | 5.0-β3 | `procfs` 门面加 `PROC_ROOT`，依赖真 `/proc` 的用例改 fixture |
| B-11 | 环境矩阵 | P2 | 5.0-β4 | root 环境 × cgroup 形态 × 核数档，逐格标已验证 / 未验证 / 不适用 |
| B-12 | 发布工程 | P2 | 5.0-β4 | versionCode 单调表（现 400）；beta 与正式共用 `modules_update/AppOpt.json` → 明写「设备只装一个」；留上一版 zip 作回滚件；CHANGELOG 补 Breaking 段 |
| B-13 | 术语表 | P2 | 持续 | 三列对照见 §13；新增术语先登记 |

## 13 术语表（3.0.0 实际用词）

| 用户可见文案 | 代码标识 | 说明 / 已知歧义 |
|---|---|---|
| 裁剪 | `clip` | 校验时读回是期望的子集 |
| 重置 | `reset` | 校验时读回是期望的超集 |
| 改簇 | `shifted`；`Counters.kinds[2]` 注释写「挪簇」 | 读回与期望互不包含；**面板「改簇」与注释「挪簇」不一致** |
| 被裁剪 | `ineffective` | 写入成功后回读仍不一致；与「裁剪 `clip`」名字相近但语义不同，最易混淆 |
| 暂停重绑 | `stuck`（表）/ `STUCK`（map） | 写进去也会被裁，已暂停重写 |
| 跳过重绑 | `stuck_skip` | 因上述原因被跳过 |
| cpuset 暂停 | `Breaker`（`apply_affinity.rs:106-185`） | 连续失败后的熔断暂停，与「暂停重绑」是两件事 |
| 后台组跳过 | `sysgroup_skip` | 系统把线程放进受限组 |
| 无交集 | `unreachable` | 目标与线程所在组生效集合无交集 |
| 短路 | `noop` | 读回已一致 |
| 真写 | `writes` | 内核接受了新掩码 |
| 落位率 | 前端 `lg.consistent` / `lg.managed`；JSON 键 `managed` / `consistent`（`web.rs:1318`） | 面板自定义指标，分母不含被裁剪的 `stuck` |
| 组归属补写 | `group_fix` | 掩码已对但线程不在自己的组里 |
| 目标来源变化 | `target_shift` | 规则 / 组集合变化导致目标变档 |

## 14 关键决策与理由（反直觉的才记）

1. **基线是 3.0.0，不是旧文档写的 `beta12`**：旧基线的 `snap`/`evict`/`log`/`cmd`/`cgwatch`、`web/src/*` 在本仓库不存在；所有规模、计数、行号以本仓库实测为准。
2. **指令合并 17→15，不是 22→10**：3.0.0 只有 17 个有效指令，真正冗余只有 2 组；压到 10 只能砍功能。`@group=mask` 废弃属 Breaking。
3. **D1'（`EINVAL` base 中转）暂不动**：旧文档「真机 0 次」来自 beta12 日志；先取 24 h 证据，证据不足默认保留。
4. **安全保留 6 条**：威胁模型是 root 进程 + 回环面板 + 本机其它 App 可直连；另一项目「自用优先不做防护」的结论不适用。
5. **不引 tokio / anyhow / thiserror**：3 个依赖静态编译是前提；失败表达用 `Result<T, Fail>` 并保留 `CpusetFail` / `ApplyErrorKind` 作为来源分类。
6. **前端保持单文件**：无 `web/src/`、无构建；4.0 只改 33 处路径与请求体字段。
7. **`API.md` 只登记门面与跨模块契约**：281 个 `pub fn` 全量登记的维护成本远超收益。

## 附：与既有文档的关系

| 文档 | 关系 |
|---|---|
| `AGENTS.md` | 硬规则与工作闭环；本文件的判据不得与之冲突 |
| `docs/ARCHITECTURE.md` | 现状索引：目录、模块、统一封装、已知重复、目标结构 |
| `docs/ENVIRONMENT.md` | 环境自检、踩坑、验证命令、固定样本、冒烟清单、自证协议、产物约定 |
| `docs/HANDOFF.md` | 当前迭代状态（覆盖更新，≤100 行） |
| `docs/S7_负载感知调度策略设计.md`、`docs/RT_实时调度说明.md`、`docs/AsoulOpt_配置迁移.md`、`docs/UPSTREAM_LAGRANGE.md` | 既有设计文档，本文件不改其内容；冲突登记在 §13 与 B-13 |
| `CHANGELOG.md` | 发布记录；4.0 / 5.0 的 Breaking 段需与 §11 对齐（B-12） |
