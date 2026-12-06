### v3.4.0-beta14更新日志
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
