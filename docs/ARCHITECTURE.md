# docs/ARCHITECTURE.md

- 状态：现状索引（基线 `3.0.0` / commit `618bf4a`）
- 更新方式：模块增删、职责变化或统一封装变更时同步改；**只写路径与函数名，不贴实现代码**
- 目标结构与拆分判据见 `docs/ROADMAP.md` §7 与 §2.3

## 1 仓库目录

| 路径 | 职责 |
|---|---|
| `AppOpt/` | 用户态 Rust 单二进制（`src/main.rs` 入口；依赖 `libc` / `aya` / `serde_json`） |
| `AppOpt-ebpf/` | 内核态 eBPF（`aya-ebpf`；tracepoint + kprobe，事件写 ringbuf） |
| `web/index.html` | 前端单文件（4,821 行，无构建），编译期由 `web.rs` 的 `include_str!` 嵌入 |
| `module/` | KernelSU 模块脚本：`service.sh` / `daemon.sh` / `action.sh` / `hotinstall.sh` / `customize.sh` / `module.prop`；**无 `uninstall.sh`** |
| `tools/` | `release.py`（发布）、`test_web.mjs`（前端纯函数测试）、`asopt2appopt.py`（配置迁移） |
| `docs/` | 设计文档 + `ROADMAP` / `TASKS` / `DECISIONS` / `ENVIRONMENT` / `TESTING` / `HANDOFF` / `CONSTANTS` + 本文件 |
| `modules_update/` | 发布包与 `AppOpt.json`（updateJson） |
| `build.sh` | 工具链检查 → 编译 eBPF → 编译用户态 → 打包 `dist/` |
| `.github/workflows/ci.yml` | 构建 + 产物核对 + 发布；**不跑 fmt / clippy / test** |

## 2 用户态模块索引（`AppOpt/src`，25 个文件）

`README.md` 的「模块说明」表覆盖 21 个模块；下表补齐其余 4 个（`lifecycle` / `arbiter` / `pmu_lambda` / `screen`），并给出已核对的关键入口行号。

| 文件 | 职责 | 关键入口 |
|---|---|---|
| `main.rs` | CLI、设置加载、单实例锁、双模式主循环 | `main()` :216；`instance_lock()` :162；`lock_ignore_poison()` :77 |
| `config.rs` | 配置解析、`@` 指令、inotify 热加载与轮询降级 | `load_config_with()` :1232；`config_reload()` :1914；`init_inotify()` :1850 |
| `cpuset.rs` | CPU 拓扑、cpuset 组、有效集合缓存 | `base_cpuset()` :104；`gc_empty_dirs()` :834；`eff_make_room()` :470 |
| `apply_affinity.rs` | 亲和性写入（cpuset `tasks` + `sched_setaffinity`）、熔断、`/proc` 遍历底座 | `write_task()` :322；`Breaker` :106；`proc_walk()` :704；`proc_walk_set()` :745 |
| `cache.rs` | 统一缓存与同步 | `task_apply()` :233；`affinity_sync()` :527 |
| `lifecycle.rs` | 线程生命周期账本：接管前状态、还原、恢复重试、孤儿处理 | `note_applied()` :303；`tasks_dirs()` :1068 |
| `rule_match.rs` | 规则匹配与决策（按包索引） | — |
| `rule_edit.rs` | 规则增删改与归一化（**配置写入口**） | `target_scan()` :44 |
| `policy.rs` | 目标解析纯函数（规则 → S7 落点 → 降档 → 组裁剪 → 最终集合） | — |
| `arbiter.rs` | 综合裁决：λmod 与 S7 的冲突（双执行器 / 越界 / 边界被覆盖） | — |
| `sched.rs` | S7 负载感知调度（`off` / `shadow` / `on`） | `decide()` :756；`tick()` :504 |
| `roles.rs` | 线程名角色分类（渲染 / 延迟敏感 / 工作 / 后台） | — |
| `background.rs` | 前后台判定（系统组 → stune 组 → `oom_score_adj`） | — |
| `screen.rs` | 息屏判定与确认（四级判据，全不可用按亮屏处理） | — |
| `auto_assign.rs` | Auto Assign 候选采集（只写 `AppOpt.autocache.conf`） | — |
| `load.rs` | 三簇实时占用（`/proc/stat` 逐核忙时归簇） | — |
| `pmu.rs` | PMU 观察（只采样不迁移；硬件计数不可用时退到 CPU 时间） | `tick()` :443 |
| `pmu_allocator.rs` | PMU Shadow 配额（重 / 中 / 轻分档 + 各簇建议承载，只算不执行） | — |
| `pmu_lambda.rs` | λmod 拉格朗日乘子求解（消费 `pmu.rs` 的 `Sample`，不自开 perf fd） | `update()` :316 |
| `rt.rs` | RT 提升 / 降级、时间片备份与恢复 | `ensure_timeslice()` :373；`restore_timeslice()` :434；`restore_stale()` :659 |
| `diag.rs` | 诊断计数、事件环、线程表与卡顿采样、周期摘要 | `tag()` :73；`snapshot()` :2014；`periodic_summary()` :1413 |
| `diag_fmt.rs` | 诊断文本排版（纯函数，不读 `/proc`、不碰全局状态） | — |
| `ebpf_mode.rs` | eBPF 事件驱动：事件分发、全量扫描、对账 | `event_dispatch()` :745；`full_scan()` :842；`reconcile()` :701 |
| `proc_mode.rs` | `/proc` 轮询模式与扫描成本度量 | `proc_scan()` :265 |
| `web.rs` | HTTP 管理面板：20 条 `/api/*`、令牌、路由、诊断 JSON | 路由表 :561；`token_eq()` :218；`path_allowed()` :1848；`diag_json()` :1203 |

## 3 内核态与前端

- `AppOpt-ebpf/src/main.rs`：事件类型 `EVENT_FORK/EXEC/RENAME/EXIT/AFFINITY`（:16-21）；tracepoint `sched_process_fork` :206 / `sched_process_exec` :211 / `task_rename` :217 / `sched_process_exit` :250；kprobe `sched_setaffinity` :295；`APPLIED_MAP` :62-70；`applied_lookup()` :110。**没有** `sched_setscheduler` 钩子。
- 两侧事件编号是 ABI：用户态常量在 `ebpf_mode.rs:32-37`，并有单测断言一致（`ebpf_mode.rs:1093-1094`）。
- `web/index.html`：唯一请求出口 `api()` :1876；诊断面板 `statHTML()` :4228（22 格）；`parseRanges` / `fmtRanges` / `parseSpec` / `specSet` / `semanticVisible` 由 `tools/test_web.mjs` 抠出在 vm 里测。

## 4 统一底层封装（必须复用）

| 能力 | 入口 | 位置 |
|---|---|---|
| 毒锁恢复 | `lock_ignore_poison()` | `main.rs:77-88` |
| cpuset 熔断 | `Breaker`（`cpuset_gate` / `cpuset_ok` / `cpuset_failed`） | `apply_affinity.rs:106-185` |
| 带 TTL 的容量淘汰 + 有效集合缓存 | `eff_make_room()` / `group_effective_cached()` | `cpuset.rs:470-507` |
| `/proc` 遍历底座 | `proc_walk()` / `proc_walk_set()` | `apply_affinity.rs:704-759` |
| 日志出口 | `diag::tag()`（`[+uptime] tag line`） | `diag.rs:71-74` |
| 账本写侧 | `lifecycle::note_applied()` 等 7 个入口 | `lifecycle.rs:253-696` |
| 配置热加载 | `init_inotify()` / `inotify_handle()` / `inotify_rewatch()` | `config.rs:1850-2058` |
| 单实例锁 | `instance_lock()`（flock，锁文件 `.AppOpt.<cpuset>.lock`） | `main.rs:162-214` |
| 设置原子写 | `Settings::save()`（tmp + rename，0644） | `web.rs:1968-1989` |
| 令牌生成 / 校验 / 常量时间比较 | 读侧校验 / `token_eq()` | `web.rs:136-232`（`token_eq` 在 :218） |

## 5 已知重复实现（待收口，勿新增）

| 重复 | 现状 | 收口目标 |
|---|---|---|
| `/proc` 遍历 | 3 处 `read_dir("/proc")`：`proc_mode.rs:309`、`web.rs:975`、`apply_affinity.rs:709`（底座自身） | `procfs` 门面（5.0-β1） |
| 组目录枚举 | `cpuset.rs:852`、`lifecycle.rs:1068` | `cgroup` 门面（5.0-β1） |
| 请求体解析 | `web.rs` 的 `from_slice` 16 处 | `body_json` 一处 |
| 错误文案 | `err_json(400` 55、`err_json(409` 14 | 400 ≤3、409 ≤3 |
| 日志 | `eprintln!` 11 处（`main.rs` 9、`diag.rs` 2） | `diag::tag` |
| 吞错误 | `let _ =` 29 处 | 白名单 + 逐条处置（`docs/ROADMAP.md` §7.3） |
| 绕过统一锁入口 | `apply_affinity.rs:239`、`lifecycle.rs:1036` | `lock_ignore_poison` |

## 6 分层现状与目标

- **现状**：单 crate 平铺模块，模块间 `use crate::` 直接引用；系统调用（`libc::` 250 处）、`/proc` 路径字面量（24 处）、`/dev/cpuset`（53 处）散落在业务模块里；没有门面层。
- **目标**（5.0-β1）：`sys.rs`（libc 唯一处）、`procfs.rs`、`cgroup.rs` 三个门面 + `scan.rs`；5.0-β3 拆 6 个大文件并引入 `pulse.rs` 周期表。

拆文件目标（先搬后改，行多重集 diff = 0；`rt.rs` / `pmu.rs` / `pmu_lambda.rs` / `lifecycle.rs` 留后续批次）：

| 现文件 | 行数 / 生产函数 | 最长函数 | 目标 |
|---|---|---|---|
| `main.rs` | 1016 / 7 | `main()` 696 | `cli.rs`、`app.rs`、`pulse.rs`、`main.rs` ≤60 行 |
| `config.rs` | 2668 / 56 | `load_config_with()` 590 | `config/{parse,rules,reload,inotify,directives}.rs` |
| `diag.rs` | 2536 / 49 | `periodic_summary()` 255 | `diag/{sink,stats,reasons,summary,fmt}.rs`（与 `diag_fmt.rs` 合并） |
| `web.rs` | 2308 / 64 | `diag_json()` 174 | `web/{router,api_rules,api_cfg,api_diag,static}.rs` |
| `sched.rs` | 2257 / 38 | `decide()` 191 | `sched/{decide,judge,state,report}.rs`（`decide` 保持纯函数，供 loom） |
| `cpuset.rs` | 2213 / 70 | 无超长函数 | `cpuset/{set,group,eff,topo}.rs` |
- **依赖方向约定**：门面层在最下，业务模块只依赖门面；前端只经 `web.rs` 的 `/api/*`；内核态与用户态只通过事件类型编号耦合。
- **合并 / 拆分判据**：见 `docs/ROADMAP.md` §2.2（合并四条件、不合并三条件、AppOpt 自己的合并决策表）。

## 7 构建与验证入口

命令、现状与踩坑见 `docs/ENVIRONMENT.md` §1–§3；门禁总入口是 `tools/check_all.sh`（5.0-β4-04 交付）。
