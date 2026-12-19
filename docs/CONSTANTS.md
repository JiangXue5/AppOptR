# docs/CONSTANTS.md

- 基线：`3.0.0` / commit `618bf4a`
- 状态：数据清单，可直接当迁移勾选表
- 上游：`docs/ROADMAP.md` 附录 A.3（三类分离与 R1–R5）
- 取代：旧版 `docs/roadmap/04-附件C-常量表清单.md` 与 `.uploads/…AppOpt-常量表-清单.md`（beta12 基线，声称 197 条、含重复项与分类错误）

本文件按 §0 口径由一次性脚本从 `AppOpt/src/*.rs` 生成（脚本未入库）；表格勿手改，改代码后按 §0 口径重新生成并整体替换。

## 0 生成口径

1. 只统计生产代码：剔除 `#[cfg(test)]` 区块内的 `const` / `static`。
2. 逐条给出行号（1 起）、类型与**原始值文本**；值超过 70 字符时截断并以 `…` 结尾。
3. `static`（可变运行时状态）单列，不进常量表，只用于确认「哪些不是常量」。
4. 归类与去向规则见 `docs/ROADMAP.md` 附录 A.3；分类只决定迁移目标模块，不改变取值。

## 1 现状计数

| 项 | 数量 |
|---|---|
| 生产 `const` | **174** |
| 生产 `static`（运行时状态，不迁移） | **69** |
| 内联 `Duration::from_*` 字面量（生产） | 45（30 处在 `const` 定义内、15 处在表达式内） |

| 归类 | 数量 | 去向 |
|---|---|---|
| TIME | 36 | `consts::time` |
| CAP | 52 | `consts::cap` |
| THR | 31 | `consts::thr` |
| PATH | 7 | `consts::path` |
| ABI | 22 | `sys/abi.rs`（禁止进调参表） |
| OTHER | 26 | 保留原处 / 随类型迁移 |
| 合计 | 174 | — |

作用域：模块级 166 条，函数内 8 条（函数内 `const` 同样受 R2 约束，迁移时一并搬走）。

## 2 归类与去向

三类分离（调参 / ABI / 运行时状态）与逐条归类判定规则统一在 `docs/ROADMAP.md` 附录 A.3；本表只按该规则给每条常量的归类与去向。

## 3 已知问题（迁移时顺手处理）

| # | 问题 | 位置 | 处理 |
|---|---|---|---|
| 1 | 同名同值的函数内常量重复定义（两处日志节流 5 分钟） | `pmu.rs:405`、`pmu.rs:972` | 合并为 `consts::time` 里一个名字 |
| 2 | 裸数字时间常量（`TTL_SECS` / `MIN_ALIVE_SECS` / `HIGH_ALIVE_SECS` / `MAX_GAP_SECS` / `SLOW_SCAN_US`） | `auto_assign.rs`、`proc_mode.rs` | 改 `Duration` + `secs()/ms()`，符合 R5 |
| 3 | `Duration` 常量与内联字面量混用 | `main.rs` 10 处表达式内联 `Duration`，另有 `diag::SUMMARY_GAP`、`pmu::SAMPLE_WINDOW` 等已命名常量 | 表达式内联必须清零（R1） |
| 4 | 枚举下标常量（`SKIP_ALLOW`…`SKIP_DEMOTE`、`E` / `P` / `HP`） | `sched.rs`、`pmu_allocator.rs` | 改用枚举判别式，避免下标与标签顺序漂移 |
| 5 | 编译期断言（`const _: () = assert!(size_of::<CpuSet>() == size_of::<cpu_set_t>())`） | `cpuset.rs:529` | 不迁移；它守的是 ABI，留在 `sys/abi.rs` 旁更合适 |
| 6 | 端口常量 `WEB_PORT` 归入 CAP | `web.rs:34` | 归类 debatable：它是配置面而非容量；迁移时放 `consts::cap` 并在契约里注明 |

## 4 全量清单（按文件）

列含义：常量 / 类型 / 当前值 / 行 / 归类 / 去向 / 作用域。

### `apply_affinity.rs`（const 5）

| 常量 | 类型 | 当前值 | 行 | 归类 | 去向 | 作用域 |
|---|---|---|---|---|---|---|
| `CPUSET_TRIP_FAILS` | `u32` | `3` | 99 | CAP | `consts::cap` | 模块级 |
| `CPUSET_PAUSE` | `Duration` | `Duration::from_secs(120)` | 101 | TIME | `consts::time` | 模块级 |
| `CPUSET_PAUSE_MAX` | `Duration` | `Duration::from_secs(600)` | 104 | TIME | `consts::time` | 模块级 |
| `STUCK_PAUSE` | `Duration` | `Duration::from_secs(300)` | 195 | TIME | `consts::time` | 模块级 |
| `STUCK_CAP` | `usize` | `2048` | 196 | CAP | `consts::cap` | 模块级 |

运行时状态（`static`，不进常量表）：`READY_DIRS: Mutex<Option<HashSet<String>>>`、`BREAKER: Mutex<Breaker>`、`STUCK: Mutex<Option<std::collections::HashMap<i32, (Instant, CpuSet)>>>`

### `arbiter.rs`（const 3）

| 常量 | 类型 | 当前值 | 行 | 归类 | 去向 | 作用域 |
|---|---|---|---|---|---|---|
| `CONVERGED_ERR` | `f64` | `0.08` | 46 | THR | `consts::thr` | 模块级 |
| `LAMBDA_COOLDOWN` | `Duration` | `Duration::from_secs(60)` | 50 | TIME | `consts::time` | 模块级 |
| `MAX_TRACKED` | `usize` | `512` | 53 | CAP | `consts::cap` | 模块级 |

运行时状态（`static`，不进常量表）：`GATE: Mutex<Option<HashMap<i32, Instant>>>`、`OWNERS: [AtomicU64; 4]`、`VETOES: [AtomicU64; 8]`

### `auto_assign.rs`（const 5）

| 常量 | 类型 | 当前值 | 行 | 归类 | 去向 | 作用域 |
|---|---|---|---|---|---|---|
| `TTL_SECS` | `u64` | `30 * 24 * 3600` | 21 | TIME | `consts::time`（裸数字，需改 `Duration`） | 模块级 |
| `MIN_ALIVE_SECS` | `u64` | `60` | 24 | TIME | `consts::time`（裸数字，需改 `Duration`） | 模块级 |
| `HIGH_ALIVE_SECS` | `u64` | `300` | 26 | TIME | `consts::time`（裸数字，需改 `Duration`） | 模块级 |
| `MAX_GAP_SECS` | `u64` | `120` | 30 | TIME | `consts::time`（裸数字，需改 `Duration`） | 模块级 |
| `SEEN_CAP` | `usize` | `4096` | 73 | CAP | `consts::cap` | 模块级 |

运行时状态（`static`，不进常量表）：`SEEN: Mutex<Option<HashMap<(String, String), Seen>>>`

### `background.rs`（const 3）

| 常量 | 类型 | 当前值 | 行 | 归类 | 去向 | 作用域 |
|---|---|---|---|---|---|---|
| `BACKGROUND_OOM` | `i32` | `700` | 30 | THR | `consts::thr` | 模块级 |
| `APP_CACHE_TTL` | `Duration` | `Duration::from_secs(1)` | 35 | TIME | `consts::time` | 模块级 |
| `APP_CACHE_CAP` | `usize` | `64` | 36 | CAP | `consts::cap` | 模块级 |

运行时状态（`static`，不进常量表）：`APP_CACHE: Mutex<Option<HashMap<i32, (Instant, bool)>>>`

### `cache.rs`（const 1）

| 常量 | 类型 | 当前值 | 行 | 归类 | 去向 | 作用域 |
|---|---|---|---|---|---|---|
| `GROUP_RECHECK_ROUNDS` | `u64` | `32` | 45 | CAP | `consts::cap` | 模块级 |

### `config.rs`（const 8）

| 常量 | 类型 | 当前值 | 行 | 归类 | 去向 | 作用域 |
|---|---|---|---|---|---|---|
| `RT_DEFAULT_MAX` | `u8` | `2` | 143 | CAP | `consts::cap` | 模块级 |
| `RT_DEFAULT_TIMESLICE` | `u32` | `3` | 145 | CAP | `consts::cap` | 模块级 |
| `RT_MAX_LIMIT` | `u8` | `8` | 147 | CAP | `consts::cap` | 模块级 |
| `RT_TIMESLICE_LIMIT` | `u32` | `100` | 149 | CAP | `consts::cap` | 模块级 |
| `MAX_FAIL_SAMPLES` | `usize` | `5` | 657 | CAP | `consts::cap` | 模块级 |
| `MAX_FAIL_LINE_BYTES` | `usize` | `60` | 659 | CAP | `consts::cap` | 模块级 |
| `SHOW` | `usize` | `6` | 1095 | CAP | `consts::cap` | 函数内 |
| `CAP` | `usize` | `12` | 1107 | CAP | `consts::cap` | 函数内 |

运行时状态（`static`，不进常量表）：`INOTIFY_SUPPORTED: AtomicBool`、`INOTIFY_FD: AtomicI32`、`INOTIFY_WD: AtomicI32`、`CHECK_INTERVAL: AtomicU64`、`FORCE_RELOAD: AtomicBool`、`CONFIG_FILE: Mutex<String>`、`RELOAD_SIG: AtomicU64`、`RELOAD_SIG_SET: AtomicBool`、`CURRENT_CONFIG: Mutex<Option<Arc<AppConfig>>>`、`PARSE_FAILS: AtomicUsize`、`PARSE_FAIL_LINES: Mutex<FailLines>`、`FAIL_SIG: AtomicU64`、`LEGACY_WARNED: AtomicBool`

### `cpuset.rs`（const 9）

| 常量 | 类型 | 当前值 | 行 | 归类 | 去向 | 作用域 |
|---|---|---|---|---|---|---|
| `CPU_SETSIZE` | `usize` | `1024` | 12 | ABI | `sys/abi.rs` | 模块级 |
| `CPU_WORD_BITS` | `usize` | `64` | 13 | ABI | `sys/abi.rs` | 模块级 |
| `CPU_WORDS` | `usize` | `CPU_SETSIZE / CPU_WORD_BITS` | 14 | ABI | `sys/abi.rs` | 模块级 |
| `DEFAULT_CPUSET_NAME` | `&str` | `"AppOpt"` | 19 | PATH | `consts::path` | 模块级 |
| `SYSTEM_GROUPS` | `&[&str]` | `&[ "top-app", "foreground", "background", "system-background", "res…` | 56 | OTHER | 保留原处（表 / 结构体初值） | 模块级 |
| `EFFECTIVE_FILES` | `[(&str, EffectiveCpuSource); 3]` | `[ ( "cpuset.effective_cpus", EffectiveCpuSource::CpusetEffectiveCpu…` | 249 | OTHER | 保留原处（表 / 结构体初值） | 模块级 |
| `EFF_TTL` | `Duration` | `Duration::from_secs(5)` | 434 | TIME | `consts::time` | 模块级 |
| `EFF_CACHE_CAP` | `usize` | `128` | 438 | CAP | `consts::cap` | 模块级 |
| `_` | `()` | `assert!(std::mem::size_of::<CpuSet>() == std::mem::size_of::<libc::…` | 529 | OTHER | 编译期断言，不迁移 | 模块级 |

运行时状态（`static`，不进常量表）：`BASE_CPUSET_PATH: RwLock<Option<String>>`、`PENDING_BASE: RwLock<Option<String>>`、`EFF_CACHE: RwLock<Option<EffCache>>`、`EFF_HIT: AtomicU64`、`EFF_MISS: AtomicU64`

### `diag.rs`（const 13）

| 常量 | 类型 | 当前值 | 行 | 归类 | 去向 | 作用域 |
|---|---|---|---|---|---|---|
| `EVENT_CAP` | `usize` | `12` | 30 | CAP | `consts::cap` | 模块级 |
| `FAIL_CAP` | `usize` | `12` | 33 | CAP | `consts::cap` | 模块级 |
| `FAIL_LOG_GAP` | `Duration` | `Duration::from_secs(5)` | 35 | TIME | `consts::time` | 模块级 |
| `FAIL_LOG_GAP_TID` | `Duration` | `Duration::from_secs(60)` | 38 | TIME | `consts::time` | 模块级 |
| `SUMMARY_GAP` | `Duration` | `Duration::from_secs(60)` | 40 | TIME | `consts::time` | 模块级 |
| `JANK_WARN_MS` | `f64` | `4.0` | 42 | THR | `consts::thr` | 模块级 |
| `JANK_LOG_GAP` | `Duration` | `Duration::from_secs(30)` | 44 | TIME | `consts::time` | 模块级 |
| `THREAD_CAP` | `usize` | `160` | 46 | CAP | `consts::cap` | 模块级 |
| `CONTRA_HITS` | `u32` | `3` | 48 | CAP | `consts::cap` | 模块级 |
| `CONTRA_CAP` | `usize` | `3` | 50 | CAP | `consts::cap` | 模块级 |
| `CPUSET_DETAIL_GAP` | `Duration` | `Duration::from_secs(300)` | 52 | TIME | `consts::time` | 模块级 |
| `DETAIL` | `u64` | `8` | 1271 | CAP | `consts::cap` | 函数内 |
| `GROUP_FIX_DETAIL` | `u64` | `3` | 1328 | CAP | `consts::cap` | 函数内 |

运行时状态（`static`，不进常量表）：`START: OnceLock<Instant>`、`SINK: Mutex<Option<Sink>>`、`INIT: AtomicBool`、`LAST_TALLY: Mutex<Option<SyncTally>>`、`THREADS: Mutex<Vec<ThreadDiag>>`、`JANK: Mutex<Vec<JankSample>>`

### `diag_fmt.rs`（const 1）

| 常量 | 类型 | 当前值 | 行 | 归类 | 去向 | 作用域 |
|---|---|---|---|---|---|---|
| `COMBO_SHOW` | `usize` | `3` | 19 | CAP | `consts::cap` | 模块级 |

### `ebpf_mode.rs`（const 6）

| 常量 | 类型 | 当前值 | 行 | 归类 | 去向 | 作用域 |
|---|---|---|---|---|---|---|
| `EBPF_EVENT_FORK` | `u32` | `1` | 32 | ABI | `sys/abi.rs` | 模块级 |
| `EBPF_EVENT_EXEC` | `u32` | `2` | 33 | ABI | `sys/abi.rs` | 模块级 |
| `EBPF_EVENT_RENAME` | `u32` | `3` | 34 | ABI | `sys/abi.rs` | 模块级 |
| `EBPF_EVENT_EXIT` | `u32` | `4` | 35 | ABI | `sys/abi.rs` | 模块级 |
| `EBPF_EVENT_AFFINITY` | `u32` | `5` | 37 | ABI | `sys/abi.rs` | 模块级 |
| `FIX_MIN_GAP` | `Duration` | `Duration::from_millis(100)` | 75 | TIME | `consts::time` | 模块级 |

运行时状态（`static`，不进常量表）：`DROPPED_TOTAL: AtomicU64`、`AFFINITY_PROBE: AtomicU8`、`COMM_KEYS_SEEN: AtomicU32`

### `lifecycle.rs`（const 0）

运行时状态（`static`，不进常量表）：`LEDGER: Mutex<Option<Ledger>>`、`LEDGER_TEST_LOCK: Mutex<()>`、`LAST_WARN: Mutex<Option<String>>`、`LAST_LEGACY: std::sync::Mutex<Option<(usize, usize, usize)>>`

### `load.rs`（const 1）

| 常量 | 类型 | 当前值 | 行 | 归类 | 去向 | 作用域 |
|---|---|---|---|---|---|---|
| `MIN_GAP` | `Duration` | `Duration::from_millis(800)` | 22 | TIME | `consts::time` | 模块级 |

运行时状态（`static`，不进常量表）：`STATE: Mutex<Option<State>>`

### `main.rs`（const 3）

| 常量 | 类型 | 当前值 | 行 | 归类 | 去向 | 作用域 |
|---|---|---|---|---|---|---|
| `MAX_PKG_LEN` | `usize` | `128` | 59 | CAP | `consts::cap` | 模块级 |
| `MAX_THREAD_LEN` | `usize` | `32` | 60 | CAP | `consts::cap` | 模块级 |
| `SCREEN_FLIP_BRIEF` | `Duration` | `Duration::from_secs(12)` | 137 | TIME | `consts::time` | 模块级 |

运行时状态（`static`，不进常量表）：`CONFIG_UPDATED: AtomicBool`、`EBPF_GAVE_UP: AtomicBool`、`WARNED: AtomicBool`、`SHUTDOWN: AtomicBool`

### `pmu.rs`（const 30）

| 常量 | 类型 | 当前值 | 行 | 归类 | 去向 | 作用域 |
|---|---|---|---|---|---|---|
| `SAMPLE_WINDOW` | `Duration` | `Duration::from_secs(5)` | 36 | TIME | `consts::time` | 模块级 |
| `MAX_THREADS` | `usize` | `128` | 38 | CAP | `consts::cap` | 模块级 |
| `EVENTS` | `usize` | `3` | 40 | CAP | `consts::cap` | 模块级 |
| `FD_RESERVE` | `u64` | `64` | 42 | CAP | `consts::cap` | 模块级 |
| `IDLE_WINDOWS` | `u8` | `3` | 46 | CAP | `consts::cap` | 模块级 |
| `EVICT_IDLE` | `u8` | `2` | 49 | CAP | `consts::cap` | 模块级 |
| `MAX_OPEN_FAILS` | `u8` | `5` | 53 | CAP | `consts::cap` | 模块级 |
| `ZERO_WINDOWS` | `u8` | `3` | 56 | CAP | `consts::cap` | 模块级 |
| `LOG_SAMPLES` | `usize` | `3` | 58 | CAP | `consts::cap` | 模块级 |
| `SNAP_SAMPLES` | `usize` | `8` | 60 | CAP | `consts::cap` | 模块级 |
| `LOG_GAP` | `Duration` | `Duration::from_secs(30)` | 62 | TIME | `consts::time` | 模块级 |
| `HW_RETRY_GAP` | `Duration` | `Duration::from_secs(120)` | 66 | TIME | `consts::time` | 模块级 |
| `IDLE_LOG_GAP` | `Duration` | `Duration::from_secs(300)` | 69 | TIME | `consts::time` | 模块级 |
| `INDEX_INST` | `usize` | `0` | 71 | ABI | `sys/abi.rs` | 模块级 |
| `INDEX_CYCLES` | `usize` | `1` | 72 | ABI | `sys/abi.rs` | 模块级 |
| `INDEX_MISS` | `usize` | `2` | 73 | ABI | `sys/abi.rs` | 模块级 |
| `PERF_TYPE_HARDWARE` | `u32` | `0` | 75 | ABI | `sys/abi.rs` | 模块级 |
| `PERF_TYPE_SOFTWARE` | `u32` | `1` | 76 | ABI | `sys/abi.rs` | 模块级 |
| `PERF_COUNT_HW_CPU_CYCLES` | `u64` | `0` | 77 | ABI | `sys/abi.rs` | 模块级 |
| `PERF_COUNT_HW_INSTRUCTIONS` | `u64` | `1` | 78 | ABI | `sys/abi.rs` | 模块级 |
| `PERF_COUNT_HW_CACHE_MISSES` | `u64` | `3` | 79 | ABI | `sys/abi.rs` | 模块级 |
| `PERF_COUNT_SW_TASK_CLOCK` | `u64` | `1` | 82 | ABI | `sys/abi.rs` | 模块级 |
| `READ_FORMAT_TIME` | `u64` | `1 \| 2` | 85 | ABI | `sys/abi.rs` | 模块级 |
| `PERF_ATTR_SIZE` | `u32` | `64` | 87 | ABI | `sys/abi.rs` | 模块级 |
| `FLAG_EXCLUDE_HV` | `u64` | `1 << 6` | 89 | ABI | `sys/abi.rs` | 模块级 |
| `FLAG_EXCLUDE_KERNEL` | `u64` | `1 << 5` | 91 | ABI | `sys/abi.rs` | 模块级 |
| `FIT_STEP` | `f64` | `0.15` | 404 | THR | `consts::thr` | 函数内 |
| `QUIET` | `Duration` | `Duration::from_secs(300)` | 405 | TIME | `consts::time` | 函数内 |
| `QUIET` | `Duration` | `Duration::from_secs(300)` | 972 | TIME | `consts::time` | 函数内 |
| `ERR_STEP` | `f64` | `0.10` | 973 | THR | `consts::thr` | 函数内 |

运行时状态（`static`，不进常量表）：`PMU: Mutex<Option<Pmu>>`、`SNAPSHOT: Mutex<Option<PmuSnapshot>>`、`QUOTA_LOG: Mutex<Option<(Option<usize>, f64, Instant)>>`、`LAMBDA_LOG: Mutex<Option<(&'static str, f64, Instant)>>`、`LOADS: Mutex<Option<HashMap<(String, String), Sample>>>`

### `pmu_allocator.rs`（const 8）

| 常量 | 类型 | 当前值 | 行 | 归类 | 去向 | 作用域 |
|---|---|---|---|---|---|---|
| `E` | `usize` | `0` | 27 | OTHER | 随枚举迁移（下标） | 模块级 |
| `P` | `usize` | `1` | 28 | OTHER | 随枚举迁移（下标） | 模块级 |
| `HP` | `usize` | `2` | 29 | OTHER | 随枚举迁移（下标） | 模块级 |
| `TIER_NAMES` | `[&str; 3]` | `["e-core", "p-core", "hp-core"]` | 30 | OTHER | 保留原处（表 / 结构体初值） | 模块级 |
| `GAP_EPS` | `f64` | `0.08` | 33 | THR | `consts::thr` | 模块级 |
| `CPU_CAPACITY_FALLBACK` | `u64` | `1024` | 35 | CAP | `consts::cap` | 模块级 |
| `HEAVY_SHARE` | `f64` | `0.50` | 42 | THR | `consts::thr` | 模块级 |
| `MEDIUM_SHARE` | `f64` | `0.85` | 43 | THR | `consts::thr` | 模块级 |

运行时状态（`static`，不进常量表）：`SNAPSHOT: Mutex<Option<ShadowPlan>>`、`CPU_PREV: Mutex<Option<[ClusterTicks; 3]>>`

### `pmu_lambda.rs`（const 25）

| 常量 | 类型 | 当前值 | 行 | 归类 | 去向 | 作用域 |
|---|---|---|---|---|---|---|
| `ETA_TIER` | `f64` | `0.1` | 43 | THR | `consts::thr` | 模块级 |
| `REF_MISS` | `f64` | `0.01` | 45 | THR | `consts::thr` | 模块级 |
| `REF_L2_KB` | `f64` | `1024.0` | 46 | THR | `consts::thr` | 模块级 |
| `TEMP` | `f64` | `0.1` | 47 | THR | `consts::thr` | 模块级 |
| `FLOAT_EPS` | `f64` | `1e-12` | 48 | THR | `consts::thr` | 模块级 |
| `DEFAULT_L2_KB` | `f64` | `512.0` | 50 | THR | `consts::thr` | 模块级 |
| `TOP_L2_KB` | `f64` | `1024.0` | 52 | THR | `consts::thr` | 模块级 |
| `CONGESTION_BETA` | `f64` | `1.0` | 55 | THR | `consts::thr` | 模块级 |
| `V_FR_EWMA` | `f64` | `0.3` | 56 | THR | `consts::thr` | 模块级 |
| `DZ_EWMA` | `f64` | `0.3` | 57 | THR | `consts::thr` | 模块级 |
| `CONE_EWMA` | `f64` | `0.4` | 58 | THR | `consts::thr` | 模块级 |
| `CONE_SCALE_MIN` | `f64` | `0.15` | 59 | THR | `consts::thr` | 模块级 |
| `CONE_SCALE_MAX` | `f64` | `1.00` | 60 | THR | `consts::thr` | 模块级 |
| `DZ_WEIGHT` | `f64` | `5.0` | 61 | THR | `consts::thr` | 模块级 |
| `DN_WEIGHT` | `f64` | `1.0` | 63 | THR | `consts::thr` | 模块级 |
| `MAX_PICKS` | `usize` | `8` | 67 | CAP | `consts::cap` | 模块级 |
| `MIN_SAMPLES` | `usize` | `32` | 77 | CAP | `consts::cap` | 模块级 |
| `SAMPLE_DROP` | `f64` | `0.3` | 80 | THR | `consts::thr` | 模块级 |
| `SHARE_EMA` | `f64` | `0.12` | 93 | THR | `consts::thr` | 模块级 |
| `GAIN_REL_REF` | `f64` | `0.1` | 97 | THR | `consts::thr` | 模块级 |
| `GAIN_MAX` | `f64` | `3.0` | 98 | THR | `consts::thr` | 模块级 |
| `MAX_STEP` | `f64` | `0.08` | 101 | THR | `consts::thr` | 模块级 |
| `STEP_SAT` | `f64` | `0.35` | 104 | THR | `consts::thr` | 模块级 |
| `ERR_DEAD` | `f64` | `0.015` | 107 | THR | `consts::thr` | 模块级 |
| `ADOPT_STABLE` | `u32` | `3` | 110 | CAP | `consts::cap` | 模块级 |

运行时状态（`static`，不进常量表）：`LAMBDA: Mutex<Option<Lambda>>`、`PLAN: Mutex<Option<LambdaPlan>>`、`HINTS: Mutex<Option<HashMap<i32, Hint>>>`、`SALT: AtomicU64`

### `proc_mode.rs`（const 4）

| 常量 | 类型 | 当前值 | 行 | 归类 | 去向 | 作用域 |
|---|---|---|---|---|---|---|
| `FULL_CHECK` | `Duration` | `Duration::from_secs(60)` | 14 | TIME | `consts::time` | 模块级 |
| `COMM_RECHECK` | `usize` | `32` | 18 | CAP | `consts::cap` | 模块级 |
| `SLOW_SCAN_US` | `u64` | `200_000` | 21 | TIME | `consts::time`（裸数字，需改 `Duration`） | 模块级 |
| `EMPTY_METRICS` | `ScanMetrics` | `ScanMetrics { last_full: ScanCost { procs: 0, threads: 0, walk_us: …` | 45 | OTHER | 保留原处（表 / 结构体初值） | 模块级 |

运行时状态（`static`，不进常量表）：`METRICS: Mutex<ScanMetrics>`

### `roles.rs`（const 5）

| 常量 | 类型 | 当前值 | 行 | 归类 | 去向 | 作用域 |
|---|---|---|---|---|---|---|
| `CRITICAL` | `&[&str]` | `&[ "RenderThread", "RHIThread", "UnityMain", "WZ_Main", "_DummyMain…` | 23 | OTHER | 保留原处（表 / 结构体初值） | 模块级 |
| `LATENCY` | `&[&str]` | `&[ "GLThread", "VkThread", "DAVA::RhiThread", "TfLite", "VulkanThre…` | 35 | OTHER | 保留原处（表 / 结构体初值） | 模块级 |
| `LATENCY_PREFIX` | `&[&str]` | `&[ "hwuiTask", "MediaCodec", "Chrome_", "io.flutter.ui", "io.flutte…` | 50 | OTHER | 保留原处（表 / 结构体初值） | 模块级 |
| `WORKER_PREFIX` | `&[&str]` | `&[ "Thread-", "Worker", "worker", "PoolThread", "Job.Thread", "Asyn…` | 77 | OTHER | 保留原处（表 / 结构体初值） | 模块级 |
| `BACKGROUND_PREFIX` | `&[&str]` | `&[ "bg", "Bg", "BG", "Background", "background", // 小米的应用冻结/预加载池。名字…` | 98 | OTHER | 保留原处（表 / 结构体初值） | 模块级 |

### `rt.rs`（const 2）

| 常量 | 类型 | 当前值 | 行 | 归类 | 去向 | 作用域 |
|---|---|---|---|---|---|---|
| `RR_TIMESLICE_PATH` | `&str` | `"/proc/sys/kernel/sched_rr_timeslice_ms"` | 30 | PATH | `consts::path` | 模块级 |
| `SCHED_RESET_ON_FORK` | `libc::c_int` | `0x4000_0000` | 32 | ABI | `sys/abi.rs` | 模块级 |

运行时状态（`static`，不进常量表）：`LAST_DEMOTE_FAIL: Mutex<Option<(usize, i32)>>`、`RT: Mutex<Option<RtState>>`

### `rule_edit.rs`（const 0）

运行时状态（`static`，不进常量表）：`WRITE_LOCK: Mutex<()>`

### `sched.rs`（const 28）

| 常量 | 类型 | 当前值 | 行 | 归类 | 去向 | 作用域 |
|---|---|---|---|---|---|---|
| `SAMPLE_PERIOD` | `Duration` | `Duration::from_secs(1)` | 30 | TIME | `consts::time` | 模块级 |
| `CONFIRM_TICKS` | `u8` | `3` | 32 | CAP | `consts::cap` | 模块级 |
| `MIN_DWELL` | `Duration` | `Duration::from_secs(5)` | 35 | TIME | `consts::time` | 模块级 |
| `COOLDOWN` | `Duration` | `Duration::from_secs(10)` | 37 | TIME | `consts::time` | 模块级 |
| `LOAD_GAP` | `i32` | `150` | 39 | THR | `consts::thr` | 模块级 |
| `MAX_MOVES` | `usize` | `1` | 42 | CAP | `consts::cap` | 模块级 |
| `MAX_PROBE` | `usize` | `64` | 44 | CAP | `consts::cap` | 模块级 |
| `IDLE_ROUNDS` | `u32` | `5` | 46 | CAP | `consts::cap` | 模块级 |
| `IDLE_GAP` | `Duration` | `Duration::from_secs(8)` | 49 | TIME | `consts::time` | 模块级 |
| `DEAD_ROUNDS` | `u32` | `30` | 53 | CAP | `consts::cap` | 模块级 |
| `DEAD_GAP` | `Duration` | `Duration::from_secs(30)` | 55 | TIME | `consts::time` | 模块级 |
| `MAX_ACTIVE_PIDS` | `usize` | `8` | 57 | CAP | `consts::cap` | 模块级 |
| `RING_CAP` | `usize` | `8` | 59 | CAP | `consts::cap` | 模块级 |
| `MIN_TARGET_CORES` | `usize` | `1` | 62 | CAP | `consts::cap` | 模块级 |
| `REVERSE_COOLDOWN` | `Duration` | `Duration::from_secs(90)` | 65 | TIME | `consts::time` | 模块级 |
| `MOVE_WINDOW` | `Duration` | `Duration::from_secs(180)` | 67 | TIME | `consts::time` | 模块级 |
| `MAX_MOVES_WINDOW` | `u8` | `3` | 69 | CAP | `consts::cap` | 模块级 |
| `SKIP_ALLOW` | `usize` | `0` | 72 | OTHER | 随枚举迁移（下标） | 模块级 |
| `SKIP_ROLE` | `usize` | `1` | 73 | OTHER | 随枚举迁移（下标） | 模块级 |
| `SKIP_LOAD` | `usize` | `2` | 74 | OTHER | 随枚举迁移（下标） | 模块级 |
| `SKIP_DWELL` | `usize` | `3` | 75 | OTHER | 随枚举迁移（下标） | 模块级 |
| `SKIP_COOLDOWN` | `usize` | `4` | 76 | OTHER | 随枚举迁移（下标） | 模块级 |
| `SKIP_QUOTA` | `usize` | `5` | 77 | OTHER | 随枚举迁移（下标） | 模块级 |
| `SKIP_SAMPLE` | `usize` | `6` | 80 | OTHER | 随枚举迁移（下标） | 模块级 |
| `SKIP_GROUP` | `usize` | `7` | 83 | OTHER | 随枚举迁移（下标） | 模块级 |
| `SKIP_DEMOTE` | `usize` | `8` | 86 | OTHER | 随枚举迁移（下标） | 模块级 |
| `SKIP_LABELS` | `[&str; 9]` | `[ "允许集合不足两层", "线程角色不可迁移", "目标没有明显更空", "驻留时间不足", "冷却中", "目标簇配额已满", "…` | 87 | OTHER | 保留原处（表 / 结构体初值） | 模块级 |
| `CLUSTER_NAME` | `[&str; 3]` | `["e-core", "p-core", "hp-core"]` | 99 | OTHER | 保留原处（表 / 结构体初值） | 模块级 |

运行时状态（`static`，不进常量表）：`SCHED_SNAPSHOT: Mutex<Option<SchedSnapshot>>`

### `screen.rs`（const 5）

| 常量 | 类型 | 当前值 | 行 | 归类 | 去向 | 作用域 |
|---|---|---|---|---|---|---|
| `CONFIRM` | `Duration` | `Duration::from_millis(250)` | 20 | TIME | `consts::time` | 模块级 |
| `MIN_GAP` | `Duration` | `Duration::from_millis(500)` | 23 | TIME | `consts::time` | 模块级 |
| `SCREEN_STATE` | `&str` | `"/sys/class/thermal/thermal_message/screen_state"` | 25 | PATH | `consts::path` | 模块级 |
| `BACKLIGHT_DIR` | `&str` | `"/sys/class/backlight"` | 26 | PATH | `consts::path` | 模块级 |
| `DRM_DIR` | `&str` | `"/sys/class/drm"` | 27 | PATH | `consts::path` | 模块级 |

### `web.rs`（const 9）

| 常量 | 类型 | 当前值 | 行 | 归类 | 去向 | 作用域 |
|---|---|---|---|---|---|---|
| `WEB_PORT` | `u16` | `8889` | 34 | CAP | `consts::cap` | 模块级 |
| `INDEX_HTML` | `&str` | `include_str!("../../web/index.html")` | 35 | OTHER | 保留原处（文案 / `include_str!`） | 模块级 |
| `TOKEN_NAME` | `&str` | `"web.token"` | 38 | PATH | `consts::path` | 模块级 |
| `MAX_CONNS` | `usize` | `32` | 42 | CAP | `consts::cap` | 模块级 |
| `MAX_HEAD_LINE` | `usize` | `8192` | 44 | CAP | `consts::cap` | 模块级 |
| `MAX_HEAD_TOTAL` | `usize` | `16384` | 46 | CAP | `consts::cap` | 模块级 |
| `SUGGEST_TTL` | `Duration` | `Duration::from_secs(5)` | 1012 | TIME | `consts::time` | 模块级 |
| `SETTINGS_FILE` | `&str` | `"./AppOpt.json"` | 1794 | PATH | `consts::path` | 模块级 |
| `CONFIG_HEADER` | `&str` | `"# 规则编写与使用说明请参考 http://AppOpt.suto.top\n\n"` | 1836 | OTHER | 保留原处（文案 / `include_str!`） | 模块级 |

运行时状态（`static`，不进常量表）：`ACTIVE_CONNS: AtomicUsize`、`WEB_TOKEN: Mutex<String>`、`MODE_FORCE: AtomicU8`、`WEB_ENABLED: AtomicBool`、`WEB_STATS: Mutex<Option<WebStats>>`、`SETTINGS_FRESH: AtomicBool`、`PKG_SCAN: Mutex<Option<ScanCache>>`、`THREAD_SCAN: Mutex<Option<ThreadScanCache>>`、`SAVE_LOCK: Mutex<()>`

## 5 迁移步骤

1. 建 `consts.rs` 与 `sys/abi.rs` 空壳 + `secs()` / `ms()`（`docs/ROADMAP.md` 附录 A.3）。
2. **按模块搬**：一个 PR 只搬一个文件，调用侧 `use crate::consts::*`；搬完在该文件标题下逐行勾选本表。
3. 每搬完一个文件跑单测与 `tools/check_src.sh`，行多重集不变。
4. 最后一步才删各文件里的 `const`（引用全指过去后由编译器找漏）。
5. 新增常量必须在本表追加一行，并按 §0 口径重新生成本文件。
