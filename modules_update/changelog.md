### v3.4.0-beta7更新日志
### 修

- **N16 桶事件路径**：`note_bucket_cpus_changed` 把 `/top-app` 这种相对路径直接交给 `group_cpus`，后者拼成 `/top-app/cpus`，永远读不到 → 旧值/新值都是 `-`，且 `cpus_memo_changed` 因 `cur` 恒空永远判「变了」。后果是每条桶事件都 `invalidate_all` + 清退避（128 条/100 分钟）。现在挂载点前缀收进 `group_dir()` 一处，读不到不再算变更、也不写入 memo。新增单测 `group_dir_adds_mount_point_once`
- **N17 回读/轮分母**：分子取本窗口回读、分母取累计轮次，指标单调下降（141 → 4.4）。改为并列「轮次 N（本窗口 M）｜回读/轮 X」，分母用窗口增量
- **N20 首页误报**：「被裁剪」不再计入首页「绑核异常」，只有组集合读不到（`clip_unknown`）才提示；文案从「被内核裁小」改为「线程卡在重试里」/「组集合读不到，无法归因」

### 验证

- `cargo test --release`：511 passed / 2 failed / 2 ignored（失败仍是 `load::tests::util_tracks_real_activity`、`pmu_allocator::tests::self_measured_reads_proc_stat` 两条 proot 限制）
- web：`build.mjs` 230493 字符、`check_web` 22 片段、`test_web` 141、`test_model` 20、`test_views` 9 视图
