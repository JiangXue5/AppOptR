### v3.4.0-beta12更新日志
### T1 抽屉关闭按钮 + 动作名闭环

`#sh-x` 在 `web/src/shell/20-mid.html` 里是静态壳的一部分，不经过 `mount` 重绘。
`dom.js` 注册了 `onAct("sheet-close")`，但模板里没有任何元素带 `data-act`，
于是这个按钮一直是死的（mask 点击与 Esc 仍可关）。

- 模板补 `data-act="sheet-close"`；
- `tools/check_web.mjs` 新增第八段：扫 `onAct("x")` 与 `data-act="x"` / `setAttribute("data-act","x")`，
  注册了却没有元素引用即失败。已用「删掉 data-act 再跑」的方式验证它会报错（exit 1）。

### T2 身份读取移出 MIG 锁

`mig_recent` 原来在持 `MIG` 锁时调 `lifecycle::identity_of(tid)`（一次 `/proc/<tid>/stat` 解析）。
周期同步里这条路径逐条线程走，持锁做 IO 会把所有线程排在锁上。
现在身份在锁外读一次，锁内只做比较；`MIG` 里存的仍是「当时读到的身份」语义不变。

### 构建脚本的随机失败

`build.sh` 打完包后会 `unzip -l "$zipname" | grep -q "bin/$abi/AppOpt-ebpf"` 验包。
脚本开了 `set -o pipefail`，grep 命中后立刻退出，unzip 继续写管道会吃 SIGPIPE（141），
整条管道被判失败——表现为「包里明明有对象却报缺对象」，且时好时坏。
现在先把清单存进变量，再对变量 grep。

### 未做，以及为什么

v20 波一的 T3、T4 本版没有做：

- **T3（轮首 `tid→(path,group)` memo）**：`thread_cgroup_counted` 全仓只有 `cache.rs:571`、`:988` 两处，
  且各自在一个循环里对每个 tid 只读一次；`reuse` 快路径已挡掉稳态线程。
  同一轮里两条路径处理同一个 tid 的情况很少，memo 兑现不了 v20 写的 30–40% 降幅。
  要降回读，得先弄清 `回读/轮 273.6` 里事件路径与周期路径各占多少（下版加计数器再定）。
- **T4（`Cmd` 命令通道）**：要改 5 个 web handler 的同步语义与主循环接线，且必须真机逐项点按验证
  （保存规则、刷新、改基线、日志级别），放到下一版单独做。

### 验证

- `cargo test --release`：532 passed / 2 failed / 2 ignored（失败仍只有 `load.rs:204`、`pmu_allocator.rs:841`）。
- `build.mjs` 231146 字节、`check_web` 22 片段、`test_web` 141、`test_model` 20、`test_views` 9 视图。
- `tools/preflight.sh` 0 失败。
