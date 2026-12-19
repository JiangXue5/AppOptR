# docs/ENVIRONMENT.md

> 环境自检、踩坑（含可复制命令）、验证命令、固定样本、冒烟清单、自证协议、产物约定。
> 原则：门禁只在信任边界跑（提交 / 构建前）；跑不了就写「未执行 + 原因」，不写「已通过」。

## 1 环境自检（开工前先跑）

| 项 | 命令 | 现状 |
|---|---|---|
| Rust | `rustc -V && cargo -V` | 可用；**无 `rust-toolchain.toml`**（4.0-β1-04 补） |
| eBPF 工具链 | `rustup toolchain list` | 需 nightly + `rust-src`（`build-std`）；CI 显式安装 |
| Node / Python | `node -v`、`python3 -V` | 可用（`tools/test_web.mjs`、`tools/release.py` 依赖） |
| 依赖缓存 | `cd AppOpt && cargo metadata --offline --format-version 1 >/dev/null` | **失败**：无 crates 缓存 → 单测 / clippy 不可执行 |
| 格式 | `cargo fmt --all -- --check` | 退出 1，7 处 diff / 7 文件 |
| 前端测试 | `node tools/test_web.mjs` | 85 项通过 |

待建：`scripts/check-env.sh`（把上表固化成一条命令，随 4.0-β1-04 交付）。

## 2 踩坑记录（可复制）

| 现象 | 原因 | 处理 |
|---|---|---|
| `cargo metadata --offline` 报缺 `libc`/`aya`/`serde_json` | 离线环境无 crates 缓存 | 只能跑 fmt 与 `test_web.mjs`；单测 / lint 标「未执行」 |
| `cargo fmt --all -- --check` 退出 1 | 7 处历史 diff（`config`/`lifecycle`/`main`/`pmu`/`rt`/`rule_edit`/`web`） | 4.0-β1 统一格式化；格式化与逻辑改动分开 commit |
| eBPF 构建失败 | 需要 nightly + `rust-src` | 按 `build.sh` 的工具链检查步骤安装，不要用 stable 硬编 |
| `Cargo.lock` 被忽略但已入库 | `.gitignore` 仍列 `Cargo.lock` | 4.0-β1-04 移除该忽略行 |

## 3 验证命令

| 目的 | 命令 | 3.0.0 现状 |
|---|---|---|
| 格式 | `cargo fmt --all -- --check` | 退出 1（见 §2） |
| 前端纯函数 | `node tools/test_web.mjs` | 85 项通过 |
| 单测 | `cd AppOpt && cargo test --release` | **未执行**（离线） |
| lint | `cd AppOpt && cargo clippy --release -- -D warnings` | **未执行**（离线） |
| 构建 | `./build.sh -a all` | 未在本环境执行 |
| 门禁总入口 | `bash tools/check_all.sh` | 5.0-β4-04 交付，尚不存在 |

补基线：在有网络的环境跑一次单测与 clippy，把真实输出写进本节与 `docs/HANDOFF.md`。

## 4 测试组织与固定样本

- 纯函数单测留在源文件 `#[cfg(test)]`；跨模块行为放 `AppOpt/tests/`；命名 `对象_断言()`；`#[ignore]` 必须带原因（现状 2 条合规）。
- 新增判定逻辑必须带「能失败」的反例用例。
- 依赖真 `/proc` 的用例改 fixture 驱动（`procfs` 门面加 `PROC_ROOT`，5.0-β3-04）。
- 有效性：`cargo mutants` 试点 `policy.rs` / `rule_match.rs` / `cpuset` 纯函数（5.0-β4-02）。

跨边界协议 / 常量必须有固定向量或两侧一致性单测：

| 边界 | 现状 | 要求 |
|---|---|---|
| eBPF 事件编号（内核态 ↔ 用户态） | `AppOpt-ebpf/src/main.rs:16-21` ↔ `ebpf_mode.rs:32-37`，单测断言一致（`ebpf_mode.rs:1093-1094`） | 新增事件类型同步三处（两侧常量 + 该单测） |
| 配置指令取值 | `config.rs:1315-1387` 的 `match` | 合并指令必须带「旧名可读 + 一条 `WRN`」用例 |
| 诊断字段 → 面板 | `web.rs:1203+` ↔ `web/index.html:4240-4321` | 删格 / 并格同步两侧，`test_web.mjs` 断言路径存在 |
| 时间片备份 / 恢复 | `rt.rs:373-454`、`rt.rs:659-674` | 恢复失败时备份必须仍在（D2 回归用例） |

## 5 真机冒烟与回归底线（每版一次）

1. 安装 → 启动 → 日志首屏出现扫描模式行（`ebpf` / `proc`）。
2. 绑定一个包 → 生效 → 回读一致；人为改掩码 → 出现「外部改写」分类。
3. `kill -9` → 重启 → 时间片与组目录状态正常恢复。
4. Web 面板：令牌可用、非法令牌被拒、诊断页 12 格有数据。
5. 息屏 → 恢复 → 行为符合 `relax` 预期。
6. 24 h 连续运行 → `WRN` / `ERR` 计数（目标 0，日志轮转除外）。

回归底线（3.0.0 已修项逐条复验不退）：RT 泄漏、`@` 指令注释剥离、单行块语法、屏态软链、外部改写分类、`kill -9` 孤儿、诊断线程排序、auto_assign 上限、超长线程名。

## 6 自证协议（4.0-β1-05 建立，验收前置）

- 一次 24 h 采集，`tools/collect.sh` 产出 JSON；`bench_compare.mjs` 为可选对比工具。
- 三个指标：**自身 CPU**、**RSS**、**WRN/ERR 计数**；辅助：`回读/轮`、组归属回读/分钟、单次持锁时长。
- 阈值（建基线后重定，现值沿用旧文档）：CPU ±0.2pp、RSS ±1 MB、`WRN` 必须 0、`回读/轮` ±15%；只看中位数。
- 用途：① 为 D1' 提供触发次数证据；② 为 4.0 / 5.0 性能判据提供基线。

## 7 真机矩阵（全部未验证，5.0-β4 补 `docs/ops.md`）

| 维度 | 取值 | 状态 |
|---|---|---|
| root 环境 | KSU / APatch / Magisk | 未验证 |
| cgroup 形态 | v1 / v1 + `v2_mode` / v2 | 未验证（v1 组内 CPU 全下线不迁移任务；v2 继承祖先） |
| 核数档 | 4 核无大核 / 6 核 / 8 核有大核 | 未验证（默认值档位见 5.0-β2-04） |
| ABI | `arm64-v8a`（发布）/ 其它 | 未验证 |

## 8 仓库级配置现状

| 文件 | 现状 | 计划 |
|---|---|---|
| `rust-toolchain.toml` | 无 | 4.0-β1-04（钉 stable；nightly 在 CI 显式安装并写明理由） |
| `rustfmt.toml` / `clippy.toml` / `.editorconfig` | 无 | 5.0-β1 随门禁一起加 |
| `Cargo.lock` | 已入库（`.gitignore` 仍忽略） | 4.0-β1-04 对齐 |
| `.github/workflows/ci.yml` | 只构建 + 产物核对 + 发布 | 5.0-β4-04 改为调用 `tools/check_all.sh`（仍不跑 test：云端 4 核 x86 与手机大小核拓扑不同） |
| `tools/` | `release.py`、`test_web.mjs`、`asopt2appopt.py`、`gen_consts.py` | 新增 `collect.sh`（4.0-β1-05）、`check_src.sh`（5.0-β1-04）、`check_all.sh`（5.0-β4-04） |

## 9 产物与交付约定

- 构建产物：`dist/AppOpt-<版本>-<ABI>[-<后缀>].zip`（`./build.sh -a all`，`-o` 可改输出目录）；发布包与 `modules_update/AppOpt.json` 由 `tools/release.py` 处理。
- 交付给用户时给出：**路径 + 大小 + sha256 + 安装 / 回滚说明**。
- 构建产物、缓存、大测试样本不进仓库。
- 设备侧会留下的文件（卸载清理依据）：`appopt.pid`、`appopt.log(.1)`、`.AppOpt.<cpuset>.lock`、`.AppOpt.rt.bak`、`web.token`、`AppOpt.json`、`AppOpt.autocache.conf`、`core_ctl.bak`、`keep_cores`、`/dev/cpuset/AppOpt/*`。
