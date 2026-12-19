# docs/HANDOFF.md

更新时间：2026-12-19
当前任务：文档体系重写（无代码任务在跑）
状态：完成，待用户确认

## 已完成（可验证）

- 文档体系重写为 9 份，职责单一、互不重复：
  - `AGENTS.md`（硬规则：命令优先、边界 Always/Ask/Never、不可协商 4 条、Plan→Guide→Verify→DoD 闭环、文档分层、本项目事实约束）
  - `docs/ARCHITECTURE.md`（目录、25 个模块索引、内核态与前端、统一底层封装、已知重复、分层现状与目标）
  - `docs/ROADMAP.md`（4.0–5.0 计划：原则 G1–G10、复用与边界、基线、减与并、兜底、安全、夯与立、批次、验收、风险、不做、盲区、术语、附录 A 细则）
  - `docs/TASKS.md`（31 个任务的 ID / 依赖 / DoD / 状态，唯一进度源）
  - `docs/DECISIONS.md`（D-001…D-011，只追加）
  - `docs/ENVIRONMENT.md`、`docs/TESTING.md`、`docs/CONSTANTS.md`（174 条常量清单）
- 常量表按源码复算：`const` 174 / `static` 69，分类合计 TIME 36 + CAP 52 + THR 31 + ABI 22 + PATH 7 + OTHER 26 = 174；作用域 166 模块级 / 8 函数内。
- 未改任何源码：`AppOpt/**`、`AppOpt-ebpf/**`、`web/**`、`module/**`、`tools/**`、`build.sh`、`.github/**`。

## 环境与产物

- 工作区 `/workspace`；HEAD `c160503`（该提交只新增了另一项目的计划文档），AppOpt 源码基线仍是 `618bf4a`。
- 本次产物全部**未跟踪**：`AGENTS.md` + `docs/` 下 8 份（`ARCHITECTURE` / `ROADMAP` / `TASKS` / `DECISIONS` / `ENVIRONMENT` / `TESTING` / `CONSTANTS` / `HANDOFF`）。
- 常量表生成脚本在 `/tmp/gen_consts.py`（未入库；口径见 `docs/CONSTANTS.md` §0）。
- 旧 `docs/roadmap/` 五份与 `.uploads/` 四份任务书已不在工作区；本套文档是唯一现存版本。

## 已知问题与限制

- `cargo test` / `cargo clippy` **未执行**：离线环境无依赖缓存（`cargo metadata --offline` 失败）；fmt 现状 7 处 diff、`test_web.mjs` 85 项通过。
- 真机指标、`EINVAL` base 中转（D1'）触发次数均未测；自证协议（`tools/collect.sh`）尚未建立。
- 常量表生成脚本未入库：要做 R3「新增常量登记 + 行数比对」需先把它落到 `tools/`。
- D-003（指令 17→15，其中 `@group=mask` 废弃为 Breaking）尚未确认。

## 下一步（只写一个动作）

在有网络的环境执行 `cd AppOpt && cargo test --release`，把真实输出写进 `docs/TESTING.md` §1 与本文件「已完成」。

## 待用户回答 / 操作

1. 是否接受 D-003：指令 17→15 与 `@group=mask` 的 Breaking 窗口。
2. 是否提交本次文档重写（9 份未跟踪文件）。
