### v3.4.0-beta8更新日志
### 归因收口（3.7 批 + 3.6）

- **N19 单一判定**：新增 `AppOpt/src/verdict.rs`——`VerdictCtx`（tid/组路径/组 cpus/eff/exported/tick）+ `classify(expect, actual, allowed) -> (Kind, 交集)`，13 条穷举单测不碰 `/proc`。`classify_cap` 不再调 `snap.verdict`，改调它，判据只剩一处
- **N18 一次采样**：`CapVerdict::NotCap { ctx }` 携带判定现场，`note_group_cap` 返回、`handle_trimmed` 透传、`note_ineffective` 直接回放，**不再二次 `read_thread_cpuset`**；裁剪明细的组 cpus/eff 与判定同源
- **N20 三态**：`Counters/AffinityStats` 新增 `clip_group` / `clip_other` / `clip_unknown`，由 `verdict::classify` 判定；周期行改为「组上限裁窄 X、其它写入方裁窄 Y、组集合读不到 Z（三者之和应为总数）」；`/api/diag` 暴露三字段，首页只在 `clip_unknown > 0` 时提示
- **3.6 N3 前哨**：`attach_task` 成功后按桶记时间戳（`bucket_of` 取第一段，`/background`、`/AppOpt`），`BucketChange.since_ms` 随事件带出「距我方上次写该桶 Nms」；周期行输出「桶变更 N 次：k 次在我方写后 1 秒内（疑似对攻）」

### 验证

- `cargo test --release`：524 passed / 2 failed / 2 ignored（失败仍为两条 proot 环境用例）
- web：`build.mjs`、`check_web` 22 片段、`test_web` 141、`test_model` 20、`test_views` 9 视图
