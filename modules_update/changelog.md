### v3.4.0-beta11更新日志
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
