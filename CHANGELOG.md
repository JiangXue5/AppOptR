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

