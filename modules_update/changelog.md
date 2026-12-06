### v3.4.0-beta13更新日志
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
