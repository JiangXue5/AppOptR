### v3.4.0-beta16更新日志
### Auto Assign 候选：改成「进程 → 线程」

beta15 的前台扫描取的是 cpuset 的 **线程表**，再用 `comm_to_pkg(线程名)` 反查包名——这条路径只对主线程成立（主线程的 comm 就是包名），`RenderThread`、`GPU completion` 这类真正的候选线程全部被当成「认不出包名」丢掉，所以装上也依然没有推荐。

现在改成两步：

1. 读 `/dev/cpuset/top-app/cgroup.procs`（进程），为空时回退 `foreground`；
2. 用 `/proc/<pid>/cmdline` 的 argv[0] 认出包名（必须是配置里出现过的包），再枚举 `/proc/<pid>/task` 下每个线程，取各自的 comm 记前台样本。

这样线程名不用反查包名，`RenderThread` 这类线程也能进建议表；主线程仍然按角色跳过（Unknown 不出单条建议）。

- 命令行工具、shell 这类 argv[0] 不是包名的进程直接跳过；
- 线程读 `comm` 走 `/proc/<pid>/task/<tid>/comm`，线程刚退出或 tid 被复用时这次读失败即跳过，不猜；
- 新增 `argv0_name` 单测（包名、路径 basename、空 argv）。

### 验证

`cargo test --release`：539 passed / 2 failed / 2 ignored（新增 1 条；仍只有 `load.rs:204`、`pmu_allocator.rs:841` 两条 proot 环境用例）。

### 真机验收

用**配置里已有的**应用（先确认它在这份 applist.conf 里），前台连续用 2 分钟以上（第一分钟只累计样本，第二分钟才过 60 秒门），然后进 WebUI「规则」页——顶部应出现「推荐规则 N 条」。日志里会同时出现 `候选 新增 N 条`；若仍为空，先看这行有没有、再看应用是否在配置里。
