### v3.4.0-beta15更新日志
### Auto Assign 候选一直是空的（eBPF 模式）

现象：`@auto_assign=on`，规则页始终没有「推荐规则」卡片，一条候选都没出现过。

根因：候选要求**前台累计观察 ≥60 秒**，而 eBPF 稳态下会调用 `auto_assign::note` 的只有三条路径——启动/配置变更的全量扫描（每个线程一次）、fork/改名/外部改写事件（再一两次）、周期同步（只遍历已经命中规则、进了 `tasks` 的线程，而这些线程已被 `covered()` 过滤，不可能成为候选）。未命中规则的前台线程只会被看到一次，`fg_secs` 停在 0，60 秒门永远到不了。

修复：`flush()`（60 秒一轮）之前先扫一次前台 cpuset 的线程表——`/dev/cpuset/top-app/tasks` 与 `/dev/cpuset/foreground/tasks`，按 `comm → 包名` 解析后以 `fg=true` 记一次样本。前台线程通常几十到几百个，每个两次小文件读，与已有的全量 /proc 扫描相比可忽略。

- 认不出包名的线程（前台组里混着的系统线程）不进建议表，避免给 `HWC release` 这类名字乱配规则。
- 新增 `parse_tids` 单测（脏行、负数、空文件）。

### 验证

`cargo test --release`：538 passed / 2 failed / 2 ignored（仍只有 `load.rs:204`、`pmu_allocator.rs:841` 两条 proot 环境用例）。

### 真机验收

把某个**尚未配规则**的 App 放前台 >60 秒（刷一会儿再退回），进 WebUI →「规则」页顶部应出现「推荐规则 N 条」卡片，点「采纳」写规则、点垃圾桶忽略。若仍为空，日志里 `候选 新增 N 条` 会和 `grep 候选` 对上，可据此定位是扫不到前台线程还是 `comm_to_pkg` 认不出包名。
