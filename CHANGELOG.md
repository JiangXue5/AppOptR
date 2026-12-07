## 3.4.0-rc2（2026-12-07）

- 回退 T8 诊断页折叠：真机 WebView 对 `<details>` 没有样式，41 格变成一列长条。`web/src/views/diag.js` 恢复到 beta17 的「按组分格」排列，`test_views` 的 12 格断言一并删除。
- 教训：折叠这类结构改动必须在真机截图验证，单测只能证明「渲染不报错」，证明不了「长得对」。

## 3.4.0-rc1（2026-12-07）

功能冻结。3.4.0 从 beta1 到 beta18 的净变化如下（按用户能看到的行为归类）：

- **配置可靠性**：发布代（`CONFIG_EPOCH`）——并发重载时旧解析结果被丢弃并留痕；规则保存/候选采纳/改名/调度开关统一走主循环 `Cmd::Reload`，Web 线程不再直接改全局。
- **Auto Assign**：修好「桌面上永远没有候选」——候选要求前台累计 60 秒，而此前未命中规则的线程只被看过一次；beta16 起每轮按前台进程（`top-app`，空则 `foreground`）扫线程表补样本。
- **诊断页**：首屏 41 格 → 12 格概览，其余按折叠保留；补了整页白屏回归的守护（`agoTxt`/`fmtAgo` + 声明集合 + 视图冒烟）。
- **工程**：`consts.rs` 收口时间常量；`ThreadOps`/`GroupOps` 收口 syscall；账本对账、受管计数、回读/轮等指标口径统一到「60 秒窗口」。
- **日志**：启动行带版本与 pid；事件按类型分标签（改写/裁剪/已迁组/失败/重绑/命中/周期/事件/目标/PMU/配额）。

**rc 观测（24 h）判据**：`ERR`=0；`账本对账 一致` = 受管；无「丢弃一份并发重载」；`/proc/<pid>/status` 里 RSS 不持续上涨；`回读/轮` 不再升到 4 位数。

## 3.4.0-beta18（2026-12-07）

按 v20/v23 排期的 T8：诊断页从 41 格平铺收敛到 12 格概览。

- `web/src/views/diag.js`：首屏只放 12 个决定「要不要管」的计数（调用/真写/短路/失败/写前不一致/被裁剪/按组重绑/桶重设/外部加核/后台组跳过/规则来源/同步来源）；原 41 格按原来的分组折叠进 `<details>`「全部 41 项计数」，一个数都不丢。
- `tools/test_views.mjs`：新增断言——首屏恰好 12 格、`<details>` 存在、折叠里的「最近失败的线程」仍在（防止以后再把明细弄丢）。

真机 beta17 日志（4263 s / 70 个 60 秒窗口）复核：0 WRN / 0 ERR，账本与受管 100% 一致，没有出现「丢弃一份并发重载」（T5 在锁内不会触发，符合预期）；`回读/轮` 88.8 → 592、复用未命中 24122，写后回读 94% → 74%，仍是下一轮要看的地方。

## 3.4.0-beta17（2026-12-06）

按 v23 排期做波二的 T5/T6（T7a loom 暂缓，见下）。

- **T5 配置发布代**（`AppOpt/src/config.rs`）：新增 `CONFIG_EPOCH`，`config_reload` 在解析前记代、发布前 `compare_exchange` 抢代；抢不到说明期间已有更新的配置落地，本次解析结果丢弃并打「配置 丢弃一份并发重载」。`RELOAD_LOCK` 仍保留，这一层防的是将来把解析挪出锁外。
- **T6 `ThreadOps`/`GroupOps`**（`AppOpt/src/cpuset.rs`）：`get_affinity`/`set_affinity` 与 `mkdir/chmod/chown/读/写组文件` 收敛到两个 trait，`Real` 是唯一真实现；`create_cpuset_dir` 改为 `ensure_group_dir(&Real, ..)`。
- **建组单测**（Mock 记录调用并注入失败）：5 步顺序、EEXIST 仍接管、mkdir 非 EEXIST 立刻返回、chmod 失败不写 cpus、mems 失败上报。
- **T7a loom 暂缓**：`cgwatch`/`snap` 的原子量是文件级 `static`，直接挂 `#[cfg(loom)]` 只会在同一模型里复用上一轮的残留状态，测不到真实语义；要上 loom 得先把它们重构成可实例化结构（约 1.5 人日，含 `Breaker` 注入时钟的 T7b），单独安排。

验证：`cargo test --release` 545 passed / 2 failed / 2 ignored（失败仍是 `load::tests::util_tracks_real_activity`、`pmu_allocator::tests::self_measured_reads_proc_stat` 两条 proot 环境用例）；web 侧 22 片段、`test_web` 141、`test_model` 20、`test_views` 9 视图不变；`tools/preflight.sh` 0 失败。

## 3.4.0-beta16（2026-12-06）

### Auto Assign 候选：改成「进程 → 线程」

beta15 的前台扫描取的是 cpuset 的 **线程表**，再用 `comm_to_pkg(线程名)` 反查包名——这条路径只对主线程成立（主线程的 comm 就是包名），`RenderThread`、`GPU completion` 这类真正的候选线程全部被当成「认不出包名」丢掉，所以装上也依然没有推荐。

现在改成两步：

1. 读 `/dev/cpuset/top-app/cgroup.procs`（进程），为空时回退 `foreground`；
2. 用 `/proc/<pid>/cmdline` 的 argv[0] 认出包名（必须是配置里出现过的包），再枚举 `/proc/<pid>/task` 下每个线程，取各自的 comm 记前台样本。

这样线程名不用反查包名，`RenderThread` 这类线程也能进建议表；主线程仍然按角色跳过（Unknown 不出单条建议）。

- 命令行工具、shell 这类 argv[0] 不是包名的进程直接跳过；
- 线程读 `comm` 走 `/proc/<pid>/task/<tid>/comm`，线程刚退出或 tid 被复用时这次读失败即跳过，不猜；
- 新增 `argv0_name` 单测（包名、路径 basename、空 argv）。

### 验证

`cargo test --release`：539 passed / 2 failed / 2 ignored（新增 1 条；仍只有 `load.rs:204`、`pmu_allocator.rs:841` 两条 proot 环境用例）。

### 真机验收

用**配置里已有的**应用（先确认它在这份 applist.conf 里），前台连续用 2 分钟以上（第一分钟只累计样本，第二分钟才过 60 秒门），然后进 WebUI「规则」页——顶部应出现「推荐规则 N 条」。日志里会同时出现 `候选 新增 N 条`；若仍为空，先看这行有没有、再看应用是否在配置里。

## 3.4.0-beta15（2026-12-06）

### Auto Assign 候选一直是空的（eBPF 模式）

现象：`@auto_assign=on`，规则页始终没有「推荐规则」卡片，一条候选都没出现过。

根因：候选要求**前台累计观察 ≥60 秒**，而 eBPF 稳态下会调用 `auto_assign::note` 的只有三条路径——启动/配置变更的全量扫描（每个线程一次）、fork/改名/外部改写事件（再一两次）、周期同步（只遍历已经命中规则、进了 `tasks` 的线程，而这些线程已被 `covered()` 过滤，不可能成为候选）。未命中规则的前台线程只会被看到一次，`fg_secs` 停在 0，60 秒门永远到不了。

修复：`flush()`（60 秒一轮）之前先扫一次前台 cpuset 的线程表——`/dev/cpuset/top-app/tasks` 与 `/dev/cpuset/foreground/tasks`，按 `comm → 包名` 解析后以 `fg=true` 记一次样本。前台线程通常几十到几百个，每个两次小文件读，与已有的全量 /proc 扫描相比可忽略。

- 认不出包名的线程（前台组里混着的系统线程）不进建议表，避免给 `HWC release` 这类名字乱配规则。
- 新增 `parse_tids` 单测（脏行、负数、空文件）。

### 验证

`cargo test --release`：538 passed / 2 failed / 2 ignored（仍只有 `load.rs:204`、`pmu_allocator.rs:841` 两条 proot 环境用例）。

### 真机验收

把某个**尚未配规则**的 App 放前台 >60 秒（刷一会儿再退回），进 WebUI →「规则」页顶部应出现「推荐规则 N 条」卡片，点「采纳」写规则、点垃圾桶忽略。若仍为空，日志里 `候选 新增 N 条` 会和 `grep 候选` 对上，可据此定位是扫不到前台线程还是 `comm_to_pkg` 认不出包名。

## 3.4.0-beta14（2026-12-06）

### T4：配置重载交给主循环

改配置的 HTTP handler 过去直接调 `config::config_reload_now()`：解析在 Web 线程里跑，与主循环对 `CURRENT_CONFIG` 的「取快照 → 跑一轮」交错。单次重载有 `RELOAD_LOCK` 串行化，不会内存错乱；问题在语义——handler 重载完立刻回执，主循环可能还在用上一份 `cfg` 跑完这一轮，用户看到「已保存」而这一轮仍按旧规则绑核。

新增 `src/cmd.rs`：Web 线程投递 `Cmd::Reload`，主循环每轮开头 drain，**在发布新快照之后**才回执；handler 等到确认再读 `current_cfg()`。覆盖四处：写规则（`rule_apply`）、候选采纳、规则改名、S7 模式。

- 回执延迟有上界：eBPF 模式主循环最多等 200 ms、proc 模式 100 ms 一轮。
- 主循环没起来、退出中或卡住时按 2 秒超时**退回同步重载**，保存语义不变。
- `log_set` 保持同步：它保存后立刻回读 `source_label()`，走通道只会多一层等待。
- 新增 4 条单测：确认到达、超时、通道关闭、drain 先回执后返回。

### 验证

- `cargo test --release`：537 passed / 2 failed / 2 ignored（新增 4 条，仍只有 `load.rs:204`、`pmu_allocator.rs:841` 两条 proot 环境用例）；
- `build.mjs` 231146 字节、22 片段、141 / 20 / 9 视图；preflight 0 失败。

### 真机验收（需要点按）

保存规则、采纳候选、改 S7 模式各一次：响应不应超过 2 秒，保存后立即刷新看到新值；若响应明显变慢（接近 2 秒），说明主循环没在 drain，日志里会看到重载仍由 Web 线程完成（`config_reload` 的耗时口径不变，但可观察「保存后一轮内生效」）。

## 3.4.0-beta13（2026-12-06）

### M2：系统组的线程也能复用组归属

`cache.rs` 的复用判据原来要求 `e.group == SysGroup::Own`，于是**仍在系统桶里的线程每轮都要读一次 `/proc/<tid>/cgroup`**，每次还要抢一次全局日志锁。beta12 日志里 `回读/轮` 均值 566、峰 1029，末窗 45 轮读 477 次——约 358 次/秒的锁争用都花在这条路上。

现在系统组同样复用，前提是「自上次以来系统没有写过任何桶」：

- 亲和性哨兵：线程被搬进别的桶时内核会按新桶重设掩码，同一轮就能发现；
- 桶写序号：`cgwatch` 新增 `MOVES_SEQ`，`take()` 会清位图，序号不会——用来兜住「搬到 `cpus` 完全相同的另一个桶」这种哨兵看不见的情况；
- 32 轮强制复核：兜住事件漏报（既有机制）；
- 复用时保留原 `group`（含 `Unknown`），不再写死 `Own`——写死会让「组读不到」的线程被当成自建组，`blocked`/`exempt` 判定失效。

### 计数器：复用命中 / 未命中

周期行新增「复用命中 N / 未命中 M」。两者之和应≈本轮受管线程数；差值是本轮新接管/刚退出的。这个数比 `回读/轮` 更硬：命中没涨说明 M2 没生效，当场就能判定，不必等两小时日志。

### T1b：静态壳动作名反向检查

`check_web.mjs` 第八段补反向：`shell/*.html` 里的每个 `data-act` 都必须有 `onAct` 注册，动作名打错一个字母也会被拦下（动态模板里的 `add`/`more` 由各自的委派监听器处理，不参与反查）。

### 验证

- `cargo test --release`：533 passed / 2 failed / 2 ignored（仍只有 `load.rs:204`、`pmu_allocator.rs:841` 两条 proot 环境用例）；
- 新增单测 `reuse_extends_to_system_groups_only_without_bucket_writes`（系统组被桶写拦住、自建组不受影响、复核轮不复用）；
- `check_web` 改错一个字母验证过会失败（exit 1）；
- web：22 片段、141 / 20 / 9 视图；preflight 0 失败。

### 回退

出问题时删 `can_reuse` 里的 `(group == SysGroup::Own || !bucket_wrote)` 一段即可恢复旧行为（`cargo test` 回到 532/2/2）。

## 3.4.0-beta12（2026-12-06）

### T1 抽屉关闭按钮 + 动作名闭环

`#sh-x` 在 `web/src/shell/20-mid.html` 里是静态壳的一部分，不经过 `mount` 重绘。
`dom.js` 注册了 `onAct("sheet-close")`，但模板里没有任何元素带 `data-act`，
于是这个按钮一直是死的（mask 点击与 Esc 仍可关）。

- 模板补 `data-act="sheet-close"`；
- `tools/check_web.mjs` 新增第八段：扫 `onAct("x")` 与 `data-act="x"` / `setAttribute("data-act","x")`，
  注册了却没有元素引用即失败。已用「删掉 data-act 再跑」的方式验证它会报错（exit 1）。

### T2 身份读取移出 MIG 锁

`mig_recent` 原来在持 `MIG` 锁时调 `lifecycle::identity_of(tid)`（一次 `/proc/<tid>/stat` 解析）。
周期同步里这条路径逐条线程走，持锁做 IO 会把所有线程排在锁上。
现在身份在锁外读一次，锁内只做比较；`MIG` 里存的仍是「当时读到的身份」语义不变。

### 构建脚本的随机失败

`build.sh` 打完包后会 `unzip -l "$zipname" | grep -q "bin/$abi/AppOpt-ebpf"` 验包。
脚本开了 `set -o pipefail`，grep 命中后立刻退出，unzip 继续写管道会吃 SIGPIPE（141），
整条管道被判失败——表现为「包里明明有对象却报缺对象」，且时好时坏。
现在先把清单存进变量，再对变量 grep。

### 未做，以及为什么

v20 波一的 T3、T4 本版没有做：

- **T3（轮首 `tid→(path,group)` memo）**：`thread_cgroup_counted` 全仓只有 `cache.rs:571`、`:988` 两处，
  且各自在一个循环里对每个 tid 只读一次；`reuse` 快路径已挡掉稳态线程。
  同一轮里两条路径处理同一个 tid 的情况很少，memo 兑现不了 v20 写的 30–40% 降幅。
  要降回读，得先弄清 `回读/轮 273.6` 里事件路径与周期路径各占多少（下版加计数器再定）。
- **T4（`Cmd` 命令通道）**：要改 5 个 web handler 的同步语义与主循环接线，且必须真机逐项点按验证
  （保存规则、刷新、改基线、日志级别），放到下一版单独做。

### 验证

- `cargo test --release`：532 passed / 2 failed / 2 ignored（失败仍只有 `load.rs:204`、`pmu_allocator.rs:841`）。
- `build.mjs` 231146 字节、`check_web` 22 片段、`test_web` 141、`test_model` 20、`test_views` 9 视图。
- `tools/preflight.sh` 0 失败。

## 3.4.0-beta11（2026-12-06）

### 账本写侧收敛（B1b 前半）

周期同步与事件路径原本对每条写成功的线程各调一次 `note_applied` / `note_managed`，
一次同步里几百条线程就是几百次「锁 TAKEOVERS + 锁 LEDGER」。现在热路径只把事实排进
`ProcCache.pending: Vec<LedgerNote>`，由每轮同步结束（或事件提交后）一次 `note_batch`
落账：身份读取（`/proc`）仍在锁外做完，`with_ledger` 只进一次。

顺带修一个顺序问题：`flush_ledger` 必须排在死号清理**之前**，否则「本轮写过、本轮退出」
的线程会在 `forget` 之后被排队的笔记重新插回账本。

### 验证

- `cargo test --release`：532 passed / 2 failed / 2 ignored，失败仍只有 `load.rs:204`、
  `pmu_allocator.rs:841` 两条 proot 环境用例。
- 新增 `note_batch` 空队列、死号丢弃、`flush_ledger` 清空队列三条用例。
- web 侧无改动：`build.mjs` 231123 字节、22 片段、141 / 20 / 9 视图冒烟全过。
- 真机 beta10 日志（`appopt.log.1`，含启动段）：`已迁组` 仅 INF 1 条、无 WRN；
  裁剪 10 条全部命中新三分支（8 条「残留窄掩码」、2 条「10 分钟内没写过」，
  0 条「之后被外部收窄」），N21/N22/N23 的现场表现与设计一致。

## 3.4.0-beta10（2026-12-05）

### 3.8 自愈降噪 + clip_reason 三分支 + 启动文案

- **N21 首页降噪**：`issues()` 的 `bad` 只算「写入失败 / cpuset 写入失败 / 规则格式无效」；无交集、被裁剪、退避、事件丢弃、线程名截断移到诊断页「已自愈（不进首页）」并带解释。依据：这些计数都由我方下一轮改写、退避重试或全量复核自动恢复，不需要用户改配置或提权
  - 护栏：退避连续 5 分钟不退才升一条首页提示（`stuckSince`）
- **N21 日志改名与门控**：标签「跳过」→「已迁组」；无交集默认 INF，同一 tid 连续 3 分钟还在才升 `WRN`（`unreach_warn_after`，180 秒边界有单测）
- **N22 裁剪三分支**：`Drift` 新增 `mine: Option<(String, u64)>`，判定处用 `cpuset::last_mask_write_of` 取一次，渲染只回放；文案分「残留窄掩码 / 之后被外部收窄（查厂商 boost）/ 10 分钟内没写过（外部组件）」
- **N23 启动文案**：「上次运行遗留 N 个：M 个已移回主体全核（其中 K 个仍匹配规则，会在下一轮重新接管）」，不再出现「0 个仍匹配」与「220 个待重新接管」并存
- 说明：v14 的「preflight 缺 `test -f`」已过期——beta3 起包循环有 `[ -f "$p" ] || { bad; continue; }`，eBPF 段有 `[ ! -f "$ARM" ]`，「缺包」提示早已生效

### 验证

- `cargo test --release`：529 passed / 2 failed / 2 ignored（失败仅 `load::tests::util_tracks_real_activity`、`pmu_allocator::tests::self_measured_reads_proc_stat`）
- 新增 3 条：`clip_reason_external_narrow`（三支各断言）、`unreach_warn_after_waits_three_minutes`（179/180 秒）、`legacy_line_consistent`；`test_views` 加「自愈类不进首页」（只给自愈计数时 `issues()` 必须为空）
- web：`build.mjs` 231123 字节、`check_web` 22 片段、`test_web` 141、`test_model` 20、`test_views` 9 视图

