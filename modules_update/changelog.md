### v3.4.0-beta12更新日志

- 抽屉右上角关闭按钮补 `data-act="sheet-close"`：它注册在静态壳里，不经过 mount，之前点 X 没反应（mask 点击与 Esc 可用）。
- `check_web` 新增「onAct 名 ↔ data-act」一致性检查（模板属性与 setAttribute 两种写法都算），删掉 data-act 会报错。
- `mig_recent` 把身份读取（`/proc/<tid>/stat`）移出 `MIG` 锁，周期同步不再持锁做 IO。
- 修 `build.sh` 的随机失败：`set -o pipefail` 下 `unzip -l | grep -q` 会因 grep 提前退出、unzip 吃 SIGPIPE 让整条管道失败（先把清单存变量再 grep）。
- 本版**不含** v20 的 T3/T4：T3 的轮内 memo 经查两个调用点每轮已只读一次，无法兑现 30–40% 降幅；T4 命令通道需要真机逐项点按验证，留到下版。
