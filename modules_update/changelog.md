### v3.4.0-beta5更新日志
**日志复核后的四项修正：三处「跨时刻拼句子」，一处概率落到不可达层**

- **N11 裁剪解释用采样时的组集合求交**（`AppOpt/src/diag.rs`）：`clip_reason` 改吃整个 `Drift`，`group_clip_reason(d, want)` 不再打印时重读 `group_evidence()`，而是用 `d.cpus`/`d.eff` 求 `want ∩ gset`；回读与交集不一致时补「回读 X 与采样时的组集合 Y 不一致：组在采样之后被改过」。`Drift` 新增 `exported: bool`，保留「effective 未导出，按父链推算」这层弱证据标注。真机原文（`+3042.4s`）：「期望 0-6 实际 0-5，/background(cpus=0-3)，取交只能是 0-5」——`0-6 ∩ 0-3 = 0-3`，且 0-5 不在组集合里，句子自相矛盾
- **N12 组上限的次数配「计数时」的可用集合**：`CapVerdict::Cap` 改为携带 `{ path, eff }`，`classify_cap` 从同一份 `GroupSnap` 填 eff，`count_cap` 把 `(次数, Option<eff>)` 一起存进 `cap_groups`；打印用存下的值，仅在与现值不同时并列。真机原文（`+6070.9s`）「/foreground 342 次（该组可用 0-7）」与更早窗口的「可用 0-5」矛盾，根因是打印时现读
- **N13 前哨：周期行加「轮次 N」**：`ProcCache::round()` 暴露周期同步轮次，`main.rs` 周期摘要处传入，`periodic_summary` 在「组归属回读」后追加。回读 1,473,960 次 / 101 个窗口的日志看不出是「桶事件把轮次从 30/分拉到 90/分」还是「同一轮重复读」，下一份真机日志据此定性，再决定 memo 还是分桶
- **N14 λmod 不给 `rho=0` 的层分配概率**：`thread_w` 现在只让可达层进入 softmax 归一分母，不可达层概率置 0（最优层也只在可达层里选）；全不可达时退回均匀，避免除零。真机 `+2013.3s`「分配 16/56/28% → 容量 57/43/0% ｜ 误差 71.7%」：hp 层不可达却拿到 28%，`rel_err` 又按 `rho>0` 过滤，误差被结构性地钉在 ~72%
- **测试**：新增 4 条用例（`clip_reason_prints_intersection_not_readback`、`cap_line_pairs_count_with_count_time_value`、`unreachable_tier_gets_no_probability`、`all_unreachable_falls_back_to_uniform`），`cargo test --release` = 506 passed / 2 failed / 2 ignored（失败仍是 `load::tests::util_tracks_real_activity`、`pmu_allocator::tests::self_measured_reads_proc_stat` 两条 proot 限制）
- **未做**：N15 事件队列调大（可选，Q_CAP 2048→8192）、N5/N7 两条 P3 展示细节、整仓 fmt 与 clippy（§7「不做」）
