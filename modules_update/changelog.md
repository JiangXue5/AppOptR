### v3.4.0-beta9更新日志
### 3.7c 渲染零采样 + 补测

- `diag_fmt::drift_line(&Drift)` 去掉 `now_cpus/now_eff` 两个参数，**打印阶段不再读组**，日志里不会出现「判定后组又变了」；判定证据与判定同源
- `Snapshot.clip_view`（判定时的 expect/actual/cpuset/cpus/eff/tick）经 `/api/diag` 暴露，`web::diag_affinity` 在**请求时**读一次「现在」并给出 `changed`；日志零采样，面板按需并列
- 诊断面板：「被裁剪」旁新增「组上限裁窄 / 其它写入方 / 组未知」三格与最近样本行（判定时 vs 现在）
- `cpuset::near_write` 抽出并补边界用例（0/999 算紧随，1000/5000/None 不算）
- 三态之和 ≠ 总数时打「内部计数不一致」；`ineffective_states_are_counted_separately` 断言三格分别增长

### 验证

- `cargo test --release`：526 passed / 2 failed / 2 ignored（失败仍为两条 proot 环境用例）
- web：`build.mjs` 231286 字节、22 片段、141、20、9 视图，`preflight` 0 失败
