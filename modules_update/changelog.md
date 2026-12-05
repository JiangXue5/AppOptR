### v3.4.0-beta3更新日志
**批 3.5：口径跟随模式、失败明细 10 分钟有效期、账本↔缓存对账、9 视图渲染冒烟**

- **首页「需注意」不再永远挂着旧失败**：`fails` 只按条数封顶（12 条），一条 2.6 小时前的 EINVAL 会一直留在面板上，首页又拿**累计** `failed` 判断，于是每次都报「绑核异常」。现在失败明细有 10 分钟有效期（`FAIL_TTL=600s`），`/api/diag` 在**输出前**过滤，并新增 `failed_fresh` 给首页；累计 `failed` 不变，日志里仍查得到历史。清退点只有输出这一处——没有新失败写入时，旧明细也一定会走
- **「无交集」「组上限」文案跟 `sysgroup_respect` 走**：两句原先写死 respect，takeover 下会劝用户「切强制绑核」（一个已经开着的开关），或说「respect 下按交集绑定」而启动行明写 takeover。现在 `periodic_summary` 显式收一个 `sysgroup_respect: bool`（调用点在主循环，`cfg` 本来就在手边；不在函数里取配置，避免 SINK→CONFIG 锁序），两种模式各说各的事实
- **账本↔缓存对账（只报不修）**：`TAKEOVERS ↔ LEDGER` 早就对账了，`cache.tasks ↔ 账本` 从来没比过——真机日志里 `受管 825（账本 828）` 这种 3–11 个的差没人发现。新增 `lifecycle::audit_against(&cache.tasks)`，每 60 秒比一次键集，差异变化时打「账本对账 账本多 N / 缓存多 M」；只读账本，不删不改
- **9 视图渲染冒烟 `tools/test_views.mjs`**：`check_web` 的冒烟只跑初始化，`renderDiag` 这类懒路径只有真渲染才走到（3.3.13 漏 `agoTxt` 就是这么漏过去的）。新测试给 9 个 `render*` 各喂一份固定 fixture，`affinity.fails` 故意非空，另点名检查 `agoTxt/fmtAgo/paintOffline` 存在；接进 `build.sh` 与 `preflight.sh`，失败即构建失败
- **λmod 空窗口不再留旧误差**：`pause_window()` 清了份额和线程数却没清 `err`，于是出现「0 线程 ｜ 无活跃线程」旁边挂着「误差 10.1%」。现在空窗口把 `err` 归零，`err_text` 判据改成 `frozen || share.is_empty()`
- **日志出口少一次分配**：`emit_line` 先 `tag` 再 `push_event`，省掉每行一次 `String::clone`
- **preflight 缺包误报**：干净 checkout 上没有 `dist/`，原来自检会在 `unzip -p` 上淹掉，现在明确报「缺包，请先跑 ./build.sh」
- **测试**：`cargo test --release` 502 通过 / 2 失败（`load::tests::util_tracks_real_activity`、`pmu_allocator::tests::self_measured_reads_proc_stat`，均为 proot 读不到逐核 `/proc/stat` 的环境限制）；新增 5 条用例覆盖模式文案、`failed_fresh` 口径与双向对账
