# docs/ENVIRONMENT.md

> 工具链、踩坑记录（含可复制命令）、真机矩阵、产物约定。只写事实与命令，不写愿望。
> 开工前先跑一遍 §1；跑不通就先修环境，不要改代码绕过。

## 1 环境自检

| 项 | 命令 | 3.0.0 / 本工作区现状 |
|---|---|---|
| Rust | `rustc -V && cargo -V` | 可用；**无 `rust-toolchain.toml`**（待建，见 4.0-β1-04） |
| eBPF 工具链 | `rustup toolchain list` | 需 nightly + `rust-src`（`build-std`）；CI 里显式安装 |
| Node | `node -v` | 可用（`tools/test_web.mjs` 依赖） |
| Python | `python3 -V` | 可用（`tools/release.py`、`tools/asopt2appopt.py`） |
| 依赖缓存 | `cd AppOpt && cargo metadata --offline --format-version 1 >/dev/null` | **失败**：无 crates 缓存 → `cargo test` / `clippy` 不可执行 |
| 格式 | `cargo fmt --all -- --check` | 退出 1，7 处 diff / 7 文件 |
| 前端测试 | `node tools/test_web.mjs` | 85 项通过 |

待建：`scripts/check-env.sh`（把上表固化成一条命令，4.0-β1-04 一并交付）。

## 2 踩坑记录（可复制）

| 现象 | 原因 | 处理 |
|---|---|---|
| `cargo metadata --offline` 报缺 `libc`/`aya`/`serde_json` | 离线环境无 crates 缓存 | 只能跑 `cargo fmt` 与 `node tools/test_web.mjs`；单测/lint 标「未执行」，不要写「已通过」 |
| `cargo fmt --all -- --check` 退出 1 | 7 处历史 diff（`config`/`lifecycle`/`main`/`pmu`/`rt`/`rule_edit`/`web`） | 4.0-β1 统一格式化；格式化与逻辑改动分开 commit |
| eBPF 构建失败 | 需要 nightly + `rust-src`（`build-std`） | 按 `build.sh` 的工具链检查步骤安装；不要改用 stable 硬编 |
| `Cargo.lock` 被忽略但已入库 | `.gitignore` 仍列 `Cargo.lock` | 4.0-β1-04 移除该忽略行，保持与事实一致 |

## 3 仓库级配置现状

| 文件 | 现状 | 计划 |
|---|---|---|
| `rust-toolchain.toml` | 无 | 4.0-β1-04（钉 stable 精确版本；nightly 在 CI 显式安装并写明理由） |
| `rustfmt.toml` / `clippy.toml` / `.editorconfig` | 无 | 5.0-β1 随门禁一起加 |
| `Cargo.lock` | 已入库（`.gitignore` 仍忽略） | 4.0-β1-04 对齐 |
| `.github/workflows/ci.yml` | 只构建 + 产物核对 + 发布，不跑 fmt/clippy/test | 5.0-β4 改为调用 `tools/check_all.sh`（仍不跑 test：云端 4 核 x86 与手机大小核拓扑不同） |
| `tools/` | `release.py`、`test_web.mjs`、`asopt2appopt.py` | 新增 `collect.sh`（4.0-β1-05）、`check_src.sh`（5.0-β1-04）、`check_all.sh`（5.0-β4-04） |

## 4 真机矩阵（全部「未验证」，5.0-β4 补 `docs/ops.md`）

| 维度 | 取值 | 状态 |
|---|---|---|
| root 环境 | KSU / APatch / Magisk | 未验证 |
| cgroup 形态 | v1 / v1 + `v2_mode` / v2 | 未验证（v1 组内 CPU 全下线不迁移任务；v2 继承祖先） |
| 核数档 | 4 核无大核 / 6 核 / 8 核有大核 | 未验证（默认值档位见 5.0-β2-04） |
| ABI | `arm64-v8a`（发布）/ 其它 | 未验证 |

## 5 产物与交付约定

- 构建产物：`dist/AppOpt-<版本>-<ABI>[-<后缀>].zip`（`./build.sh -a all`，`-o` 可改输出目录）；发布包与 `modules_update/AppOpt.json` 由 `tools/release.py` 处理。
- 交付给用户时给出：**路径 + 大小 + sha256 + 安装 / 回滚说明**。
- 构建产物、缓存、测试样本的大文件不进仓库。
- 设备侧会留下的文件（卸载清理的依据）：`appopt.pid`、`appopt.log(.1)`、`.AppOpt.<cpuset>.lock`、`.AppOpt.rt.bak`、`web.token`、`AppOpt.json`、`AppOpt.autocache.conf`、`core_ctl.bak`、`keep_cores`、`/dev/cpuset/AppOpt/*`。
