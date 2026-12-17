# docs/HANDOFF.md

> 当前迭代状态，**覆盖更新**，严格 ≤100 行。已闭环的历史只留一行结论。
> 新会话先读 `AGENTS.md` + 本文件；需要定位模块或复用底层时再读 `docs/ARCHITECTURE.md`。

## 1 当前进度

- 2026-12-17：把四份旧任务书重排为 `docs/roadmap/`（一主三附 + 索引），事实按本仓库 `3.0.0` / `618bf4a` 实测重算。
- 2026-12-17：建立文档治理三件套：`AGENTS.md`（硬规则）、`docs/ARCHITECTURE.md`（模块与统一封装索引）、本文件。
- 2026-12-17：文档审计与精简——修正 15 处事实错误（`let _ =` 29、deadline 表述、B-02/B-09 编号、术语表标识、`daemon.sh` 停止逻辑、`lifecycle` 写侧入口名、批次依赖倒置等）；删主纲原 §12 交付物与 §13.0 外部参考；4.0 合并为两个 beta；门禁收敛为 `check_all.sh` 一条命令 + 6 行 PR 模板。
- **未改任何源码**：代码基线仍是 `618bf4a`（3.0.0）；后续 commit `965a836` 只新增文档（`docs/roadmap/` 5 份 + `.uploads/` 4 份原件），`AppOpt/**` 等源码零改动。

## 2 关键决策与原因

1. **基线从 `beta12 / 63c0ad0` 改为 `3.0.0 / 618bf4a`**：旧文档描述的代码（33,000+ 行、`snap`/`evict`/`log`/`cmd`/`cgwatch`、`web/src/*`）在本仓库不存在，按旧文档执行会对着空气改。
2. **冲突裁决以 4.0–5.0 大纲为准**：12 条互斥点逐条裁决，记录在 `docs/roadmap/README.md` §4。
3. **指令目标 17→15（原写 22→10）**：3.0.0 只有 17 个有效指令，真正冗余只有 2 组（`@sysgroup`+`@group`、`@rt.max`+`@rt.timeslice`）；其中 `@group=mask` 废弃属 Breaking，**待确认**。
4. **兜底 D1'（`EINVAL` base 中转）暂不动**：需要 24 h 真机触发次数作证据；旧文档「0 次」来自 beta12 日志。
5. **人日 20.2**（4.0 6.6 + 5.0 13.6）：工程估算，不含 24 h 真机等待。

## 3 改动文件清单

- 文档：`AGENTS.md`、`docs/ARCHITECTURE.md`、`docs/HANDOFF.md`（未跟踪）+ `docs/roadmap/` 5 份（已由 `965a836` 入库，本轮有未提交改动）。
- 未改：`AppOpt/**`、`AppOpt-ebpf/**`、`web/**`、`module/**`、`tools/**`、`build.sh`、`.github/**`。

## 4 验证结果

| 验证 | 结果 |
|---|---|
| `cargo fmt --all -- --check` | 退出 1，7 处 diff / 7 文件（`config`/`lifecycle`/`main`/`pmu`/`rt`/`rule_edit`/`web`） |
| `node tools/test_web.mjs` | 85 项通过，退出 0 |
| `cargo test --release` / `cargo clippy` | **未执行**：离线环境无依赖缓存（`cargo metadata --offline` 失败） |
| 文档自检 | 8 份文档表格列数校验 0 异常；编号体系无冲突；行号与源码逐条核对（含本轮 15 处修正）；残留引用（`4.0-β3`、`terminology.md`、`@log.privacy`、`cpuset.rs:851`、`let _ =` 30）已清零 |

## 5 遗留问题 / 风险

- **测试与 lint 基线缺失**：主纲 §3/§9 的「测试全绿、clippy 0」目前无法判定，需在有网络的环境补一次。
- **真机证据缺失**：性能指标、`EINVAL` 触发次数、24 h WRN 均未测；B-02 自证协议（`collect.sh`；`bench_compare.mjs` 可选）尚未建立。
- **附件 C 生成脚本未入库**：表格按附件 C §0 口径由一次性脚本生成；若要长期做 R3「新增常量登记 + 行数比对」，需把脚本落到 `tools/`。
- **未提交**：三件套（`AGENTS.md`、`docs/ARCHITECTURE.md`、`docs/HANDOFF.md`）与两处 roadmap 改动尚未提交；`.uploads/` 4 份原件已被 `965a836` 纳入版本库（仅作历史参照，不再作为执行依据）。
- **Breaking 待确认**：`@group=mask` 废弃、`@pmu*`/`@lambda*` 改名兼容窗口是否接受。

## 6 下一步明确动作

1. 在有网络的环境跑一次 `cargo test --release` 与 `cargo clippy --release -- -D warnings`，把结果写进主纲 §3 与本文件 §4。
2. 确认第 2 节第 3、5 条（指令 17→15 与 Breaking 窗口、人日估算），确认后提交三件套与两处 roadmap 改动（提交信息沿用仓库风格，如 `docs: 补充工程规范与交接文档`）。
3. 按主纲 §8 从 `4.0-β1` 开工前，先落地 `-05` 自证协议，其余改造才有基线可比。
4. 改代码时遵守 `AGENTS.md` §7：先查 `docs/ARCHITECTURE.md` §4 的统一封装，不新建重叠入口；跑不了的验证如实说明。
