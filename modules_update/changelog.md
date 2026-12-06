### v3.4.0-beta17更新日志
按 v23 排期做波二的 T5/T6（T7a loom 暂缓，见下）。

- **T5 配置发布代**（`AppOpt/src/config.rs`）：新增 `CONFIG_EPOCH`，`config_reload` 在解析前记代、发布前 `compare_exchange` 抢代；抢不到说明期间已有更新的配置落地，本次解析结果丢弃并打「配置 丢弃一份并发重载」。`RELOAD_LOCK` 仍保留，这一层防的是将来把解析挪出锁外。
- **T6 `ThreadOps`/`GroupOps`**（`AppOpt/src/cpuset.rs`）：`get_affinity`/`set_affinity` 与 `mkdir/chmod/chown/读/写组文件` 收敛到两个 trait，`Real` 是唯一真实现；`create_cpuset_dir` 改为 `ensure_group_dir(&Real, ..)`。
- **建组单测**（Mock 记录调用并注入失败）：5 步顺序、EEXIST 仍接管、mkdir 非 EEXIST 立刻返回、chmod 失败不写 cpus、mems 失败上报。
- **T7a loom 暂缓**：`cgwatch`/`snap` 的原子量是文件级 `static`，直接挂 `#[cfg(loom)]` 只会在同一模型里复用上一轮的残留状态，测不到真实语义；要上 loom 得先把它们重构成可实例化结构（约 1.5 人日，含 `Breaker` 注入时钟的 T7b），单独安排。

验证：`cargo test --release` 545 passed / 2 failed / 2 ignored（失败仍是 `load::tests::util_tracks_real_activity`、`pmu_allocator::tests::self_measured_reads_proc_stat` 两条 proot 环境用例）；web 侧 22 片段、`test_web` 141、`test_model` 20、`test_views` 9 视图不变；`tools/preflight.sh` 0 失败。
