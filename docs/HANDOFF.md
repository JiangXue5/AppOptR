# docs/HANDOFF.md

更新时间：2026-12-19
当前任务：文档体系精简（无代码任务在跑）
状态：完成，待用户确认

## 已完成（可验证）

- 文档从 9 份收敛为 **5 份常驻 + 1 个按需生成脚本**：
  - `AGENTS.md`（硬规则：命令、边界、不可协商 4 条、Plan→Guide→Verify→DoD、文档分层、本项目事实约束、交接）
  - `docs/ARCHITECTURE.md`（目录、25 个模块索引、内核态与前端、统一底层封装、已知重复、分层与拆文件目标）
  - `docs/ROADMAP.md`（计划 + 任务进度 §8 + 关键决策 §14）
  - `docs/ENVIRONMENT.md`（环境自检、踩坑、验证命令、固定样本、冒烟与回归底线、自证协议、真机矩阵、产物约定）
  - `docs/HANDOFF.md`（本文件）
- 合并与删除：`TASKS` → ROADMAP §8；`DECISIONS` → ROADMAP §14（只留 7 条反直觉决策）；`TESTING` → ENVIRONMENT；`CONSTANTS` 改为 `python3 tools/gen_consts.py` 按需生成（复算：`const` 174 / `static` 69，TIME 36 + CAP 52 + THR 31 + ABI 22 + PATH 7 + OTHER 26 = 174）。
- 未改任何源码。

## 环境与产物

- 工作区 `/workspace`；HEAD `c160503`（只含另一项目计划文档），AppOpt 源码基线仍是 `618bf4a`。
- 未提交改动：`AGENTS.md`、`docs/ARCHITECTURE.md`、`docs/ROADMAP.md`、`docs/ENVIRONMENT.md`、`docs/HANDOFF.md`；删除 `docs/TASKS.md`、`docs/DECISIONS.md`、`docs/TESTING.md`、`docs/CONSTANTS.md`（均可从 git 恢复）；新增 `tools/gen_consts.py`。
- 旧 `docs/roadmap/` 与 `.uploads/` 旧任务书已不在工作区。

## 已知问题与限制

- `cargo test` / `cargo clippy` **未执行**（离线无依赖缓存）；fmt 现状 7 处 diff；`test_web.mjs` 85 项通过。
- 真机指标、`EINVAL` base 中转（D1'）触发次数未测；自证协议（`tools/collect.sh`）尚未建立。
- 指令 17→15 与 `@group=mask` Breaking 待确认（ROADMAP §14 第 2 条）。

## 下一步（只写一个动作）

在有网络的环境执行 `cd AppOpt && cargo test --release`，把真实输出写进 `docs/ENVIRONMENT.md` §3 与本文件「已完成」。

## 待用户回答 / 操作

1. 是否接受 ROADMAP §14 第 2 条：指令 17→15 与 `@group=mask` 的 Breaking 窗口。
2. 是否提交本次精简（4 改 / 4 删 / 1 新增）。
