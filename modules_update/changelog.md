### v3.4.0-beta6更新日志
批 3.6 归因：只加日志，不改绑定行为。

- **桶 `cpus` 变更**（`AppOpt/src/main.rs`）：「事件 系统桶 cpus 被改」改为带旧值→新值（旧值取自 `cpuset::note_bucket_cpus_changed` 的去抖 memo，事件到达时文件已改，重读只能拿到新值），并附「距我方上次写线程掩码 Nms」
- **写入时刻记账**（`AppOpt/src/cpuset.rs`）：`CpuSet::set_affinity` 成功后记 `LAST_WRITE_MS` 原子时间戳与按 tid 的最近 512 条 `(tid, 掩码, 时刻)`；覆盖快路径、重绑、EINVAL 改窄重写三条路径
- **残留窄掩码归因**（`AppOpt/src/diag.rs`）：`clip_reason` 的「不是组裁的」分支补「我方上次写它 X（N 秒前）」或「我方 10 分钟内没写过它，更像外部组件写的」
- **回读强度**（`diag.rs`）：`note_group_read` 同时统计窗口内回读总数与「距上次写 <500ms」的写后回读；周期总账输出「回读/轮 N.N ｜ 写后回读 NN%」
- **账本差额**（`AppOpt/src/diag_fmt.rs`）：`tally_line` 在受管与账本不一致时标「差 ±N = 待落账/被拦」

证据：beta5 真机日志 228 行、0 WRN/ERR；前 10 窗回读 20–88/轮，末窗受管降到 743 时改写 816 次、回读 24999（145/轮），指向「写后回读」而非「每轮多读」；+643–709s 十秒内 19 条桶事件、桶重设 12 次，需旧值/毫秒归因才能判「系统抖桶」还是「我方写顶回」。

测试：`cargo test --release` = 510 passed / 2 failed / 2 ignored（新增 4 条用例）；`cargo fmt --check` 与 clippy 未纳入门禁（仓库整仓未 fmt）。

# AppOptR 变更记录
