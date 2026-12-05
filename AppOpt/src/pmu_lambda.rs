//! λmod —— 基于拉格朗日乘子的绑核目标求解。
//!
//! 模型照搬 Aether_OptExt `src/lagrange.rs`（base `31a23c4`）：层 k 的容量
//! `rho_k` = 该层核数 / 总核数；线程 i 对层 k 的代价 `π_ik = λ_k · sens_ik`，
//! `sens = 1 + (insn_share · c_llc) / L2_k / (REF_MISS / REF_L2_KB)`；
//! 落层概率 `softmax(-π/T)`；每轮 `λ_k = max(0, λ_k + γ·η·(s_k - ρ_k))`，
//! γ 由拥塞度量（分配分布变化率 + 线程数变化率）经 EWMA 阻尼给出。
//!
//! ## 与上游的差异（只有三处，都是本仓库架构决定的）
//!
//! 1. **不自己开 perf fd**：样本由 `pmu.rs` 统一采集，本模块只消费 `Sample`。
//!    上游每线程 4 个 fd + 免 fd 预筛选 + fd 预算 + 空闲回收，那套逻辑在
//!    `pmu.rs` 里已经有一份，再搬一套等于每线程双份 fd。
//! 2. **不执行**：`policy::plan_entry` / `sched::decide` / `apply_affinity`
//!    一行都不读本模块。`tier_target` / `pick_tier` 按上游原样保留，等
//!    方案 16.4 的验收门槛过了再接。
//! 3. **`REF_MISS` 重标为 0.01**：上游 `c_llc` 是 LLC miss **率**（miss/访问），
//!    本仓库只有 `PERF_COUNT_HW_CACHE_MISSES / 指令数`，量级低一个数量级。
//!    公式不变，只换常数——否则 `sens` 恒 ≈1，大 L2 偏好整个失效。
//!
//! 另外保留两处上游没有的处理：层集合变化时重建 λ（热插拔后旧 λ 对应另一套
//! 约束）；相同核集的三档合并成一层（单层设备的 e/p/hp 全等，留三份会让 λ
//! 在三个同集层上互打）。
//!
//! 上游踩过的坑这里都继承：π 只保留随层变化的项（λ·sens），常数项因 softmax
//! 平移不变而零影响、却会无反馈漂移；`s` 按线程数占比而非指令量加权；λ 更新
//! 必须带 γ 阻尼，否则误差 26 时单步 Δλ≈21、两小时不收敛；`w = exp(-pi_lse)`
//! 的负号不能漏（漏了会 inf/NaN）；`tier_target` 的 min_cpus 只能向更高层并入，
//! 最高层不强扩（2 核性能簇扩到 6 核等于放弃绑定）。

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::arbiter::Hint;

use crate::cpuset::{CPU_SETSIZE, CpuSet, CpuTopology, cpu_capacity, online_cpus};
use crate::lock_ignore_poison;
use crate::pmu::Sample;

// ---- 代价模型常数（与上游 `lagrange.rs` 一致）----

const ETA_TIER: f64 = 0.1;
/// Λ 的归一化基准。上游取 0.05（LLC miss 率口径），本仓库口径见模块注释
const REF_MISS: f64 = 0.01;
const REF_L2_KB: f64 = 1024.0;
const TEMP: f64 = 0.1;
const FLOAT_EPS: f64 = 1e-12;
/// 单核 L2 未知时的估值
const DEFAULT_L2_KB: f64 = 512.0;
/// 最高频层的 L2 估值：上游只分两档，顶层给大值让 sens 形成正确偏好
const TOP_L2_KB: f64 = 1024.0;

// ---- 拥塞感知阻尼（抑制 λ 振荡）----
const CONGESTION_BETA: f64 = 1.0;
const V_FR_EWMA: f64 = 0.3;
const DZ_EWMA: f64 = 0.3;
const CONE_EWMA: f64 = 0.4;
const CONE_SCALE_MIN: f64 = 0.15;
const CONE_SCALE_MAX: f64 = 1.00;
const DZ_WEIGHT: f64 = 5.0;
/// 线程数变化在 dz 中的权重
const DN_WEIGHT: f64 = 1.0;

// ---- 本仓库自己的展示参数 ----
/// 面板与日志展示的线程数
const MAX_PICKS: usize = 8;
/// 参与求解的活跃样本下限。低于此数时 λ 冻结：真机上前台一退，PMU 只剩
/// 几十条系统线程（surfaceflinger / binder），它们的分布不代表受管负载，
/// 拿它推配额会把唯一的 hp 核分配到 24%、误差顶到 88%，前台一回来又跳回 2%
///
/// 原来定 64，真机日志（beta42，8 核 4+3+1）60 个窗口里 56 个判「样本不足」：
/// 这台设备受管线程有计数增量的常态是 30-50 条，64 几乎只在大型游戏满载时
/// 才够到，λ 长期停在 1.00/1.00/1.00、一次都没迭代。放到 32 后每层仍有约
/// 十条，配合 `SAMPLE_DROP`（骤降三成即冻结）与 3 窗滞回，单窗口噪声不会
/// 直接变成一次改绑核
const MIN_SAMPLES: usize = 32;
/// 相对上一窗口的骤降比例。样本掉到三成以下按「换了一个负载场景」处理，
/// 此时旧 λ 对应的是另一批线程，继续迭代等于用前台的解去套后台
const SAMPLE_DROP: f64 = 0.3;

// ---- 分配占比的时间平滑与步长整形 ----
/// 每窗口吸收的新样本比例，时间常数约 8 个窗口（40-80 秒）。
///
/// 上游把单窗口的 `s` 直接当梯度用，在离线回放里成立——那里线程集固定。
/// 真机上相邻窗口的线程集一直在换（新进程启动、线程退出、PMU 采样窗口
/// 错位），softmax 在 TEMP=0.1 下又极尖锐，同一批负载换个线程集就能把
/// `s` 从 26/26/48 翻到 0/0/100。误差方向每窗翻转，净推进为 0：
/// 实测 7 小时、118 轮，λ 只在 0.95-1.08 之间摆动，一次都没收敛。
///
/// 取 0.12 而不是 0.2：0.2 时交替窗口的稳态 EMA 仍有 ±8.9% 的摆动，
/// 刚好在 8% 采纳线两侧擦来擦去；0.12 压到 ±5.1%，线内
const SHARE_EMA: f64 = 0.12;
/// 步长增益随相对误差增长：10% 时 1.7，50% 时 2.8，200% 起封顶 3.0。
/// 冷启动那种 300% 误差不该等几十轮才挪一步；收敛点附近增益回到 1，
/// 不会在线上猛冲
const GAIN_REL_REF: f64 = 0.1;
const GAIN_MAX: f64 = 3.0;
/// 单步 λ 增量上限。`share` 对 λ 的最敏感处（p≈0.5）导数约 2.5/单位 λ，
/// 0.08 对应份额变化 0.2，不会越过目标；再大就是过冲振荡
const MAX_STEP: f64 = 0.08;
/// 份额差的饱和点。步长按 `raw·C/(C+|raw|)` 整形：小误差时系数≈1，
/// 精度不丢；大误差时步长趋近 C 而不是同比放大
const STEP_SAT: f64 = 0.35;
/// 相对误差死区。低于它不再推进该层：收敛线是 8%，这里留 1.5% 余量，
/// 只是不让已经对齐的层继续磨——λ 在 rho 附近来回蹭同样是一次都没收敛
const ERR_DEAD: f64 = 0.015;
/// 连续收敛多少轮才允许采纳。擦线一个窗口就改绑核，抖动一次就全退回来，
/// 而每次改绑都是一次丢缓存。3 轮 ≈ 15-30 秒，代价可接受
const ADOPT_STABLE: u32 = 3;

/// 一层核的静态属性。层序：e_core → p_core → hp_core（低性能在前）
#[derive(Clone, Debug)]
pub struct TierInfo {
    pub cpus: CpuSet,
    pub l2_kb: f64,
    /// 该层占总核数的比例，作为 λ 的容量约束
    pub rho: f64,
}

/// 跨周期的拥塞度量。signal 越大 → cone 越小 → γ 越小
#[derive(Default)]
struct Congestion {
    /// 权重的相对变化率 EWMA
    v_fr: f64,
    /// 约束量与线程数的变化 EWMA
    dz: f64,
    /// 拥塞缩放因子 EWMA
    cone: f64,
    /// 上轮的层分配分布，用于算 v_fr
    prev_tier: Vec<f64>,
    n: usize,
    init: bool,
}

/// 求解器。上游用 Atomic + DashMap 支持并行采样；这里样本是整窗一次给出、
/// 单线程消费，所以用普通可变状态，公式与迭代顺序一字不改
struct Lambda {
    tiers: Vec<TierInfo>,
    /// 每层的容量乘子
    lambda: Vec<f64>,
    gamma: f64,
    /// 累计推进轮数（展示用）
    rounds: u64,
    /// 上一窗口的活跃样本数。用于识别「样本骤降」，见 `SAMPLE_DROP`
    last_n: usize,
    /// 分配占比的 EMA。驱动 λ 与收敛判定的是它，不是单窗口快照
    share_ema: Vec<f64>,
    /// EMA 是否已用实测值起算。首窗直接照抄，不从 0 爬——从 0 起步会让
    /// 头几轮误差只有半量，λ 白推一段
    ema_init: bool,
    /// 连续满足收敛线的轮数，用于采纳滞回
    stable: u32,
    congestion: Congestion,
}

/// 一条线程的指纹。对应上游 `NodeData`：(c_llc, m_mem, insn_share)
#[derive(Clone)]
struct Feat {
    tid: i32,
    comm: String,
    c_llc: f64,
    m_mem: f64,
    insn_share: f64,
    /// 落层已被策略固定时，这是它实际所在的层号（见 `tier_of`）。
    /// 固定线程按该层直接占一份份额，不参与 softmax
    fixed: Option<usize>,
}

/// 线程的生效核集合完整落在哪一层。跨层的集合返回 `None`——那种情况下
/// λ 确实还有层间选择权（规则允许 6-7 就横跨 p / hp 两层），不该算固定。
///
/// 这一条判据同时覆盖了三类「不由 λ 决定」的线程：显式规则只准一层
/// （`RenderThread=6-7`）、后台降档只给小核、包级规则恰好只写一层。
fn tier_of(cpus: &CpuSet, tiers: &[TierInfo]) -> Option<usize> {
    if cpus.count() == 0 {
        return None;
    }
    tiers.iter().position(|t| cpus.subset_of(&t.cpus))
}

#[derive(Clone, Debug, Default)]
pub struct LambdaPlan {
    /// 状态：「未启用」/「层数不足」/「样本不足」/「全被固定」/「收敛中」/「已收敛」
    pub state: &'static str,
    pub tiers: Vec<TierInfo>,
    pub lambda: Vec<f64>,
    /// 模型给出的分配占比，与 `rho` 同量纲
    pub share: Vec<f64>,
    /// capacity 加权占比。与 `pmu_allocator` 的 want 同口径，
    /// 两者不一致是正常的：λmod 按核数均分，capacity 加权更偏性能核
    pub cap_share: Vec<f64>,
    /// max |share - rho| / rho
    pub err: f64,
    /// 当前学习率缩放（拥塞阻尼）
    pub gamma: f64,
    /// 累计推进轮数
    pub rounds: u64,
    /// 连续满足收敛线的轮数。未达 `ADOPT_STABLE` 时不给采纳
    pub stable: u32,
    pub threads: usize,
    /// 其中落层已被规则/降档固定的线程数。它们按实际所在层直接计入份额，
    /// 不参与 λ 的梯度——这一项是让读者理解「为什么 40 个线程只调了 32 个」
    pub fixed: usize,
    /// (线程名, tid, 建议层, 该层概率)，按概率降序
    pub picks: Vec<(String, i32, usize, f64)>,
}

impl LambdaPlan {
    /// 日志一行。不为「好看」省略误差：这个数就是收敛与否的唯一判据
    pub fn log_text(&self) -> String {
        if self.tiers.is_empty() {
            return self.state.to_string();
        }
        let lam = self
            .lambda
            .iter()
            .map(|v| format!("{v:.2}"))
            .collect::<Vec<_>>()
            .join("/");
        let sh = self
            .share
            .iter()
            .map(|v| format!("{:.0}", v * 100.0))
            .collect::<Vec<_>>()
            .join("/");
        let rho = self
            .tiers
            .iter()
            .map(|t| format!("{:.0}", t.rho * 100.0))
            .collect::<Vec<_>>()
            .join("/");
        // 容量为 0 的层没有任何线程能落到：写出来，读者才不会去追那个缺口
        let unreachable: Vec<String> = self
            .tiers
            .iter()
            .enumerate()
            .filter(|(_, t)| t.rho <= 0.0)
            .map(|(i, _)| format!("第{}层", i + 1))
            .collect();
        // 冻结窗口的分布不可信（39 条系统线程也能算出 0/0/100%）。
        // 样本不足时连误差也不报：分母是这一窗的样本，样本不够时
        // 算出来的 596% 只是噪声——真机日志里满屏「误差 596.4% ｜ 样本不足」，
        // 读者第一反应是「模块算错了」，却无从判断。
        //
        // 「全被固定」同理学不得：那 100%/161% 是「所有线程都被规则或降档
        // 按在一个层上」，不是模型算错。报「—」并让状态说话，否则每一行都像
        // 算法崩了
        let frozen = self.state == "样本不足" || self.state == "全被固定";
        let unreach_note = if unreachable.is_empty() {
            String::new()
        } else {
            format!("（{} 不可达）", unreachable.join("、"))
        };
        let assign = if frozen || self.share.is_empty() {
            format!("分配 — → 容量 {rho}%{unreach_note}")
        } else {
            // 标「平滑」：这是 5 窗 EMA，不是单窗口快照。读者拿它跟
            // 同一行的受管线程数对不上时，得知道对不上是设计如此
            format!("分配 {sh}%（平滑） → 容量 {rho}%{unreach_note}")
        };
        // 空窗口同样没有误差：`share` 为空表示这一窗没有任何样本，留着上一窗
        // 的数字会和「无活跃线程」并排出现，读者只能理解成模型崩了
        let err_text = if frozen || self.share.is_empty() {
            "—".to_string()
        } else {
            format!("{:.1}%", self.err * 100.0)
        };
        // 「收敛中」不只是学习进度：误差高于采纳线时这条线程根本不会被
        // λmod 改绑核。日志里 7 小时全是「收敛中 + λmod 0」时，读者会以为
        // 执行开关没生效——把这句话写出来
        let note = match self.state {
            // 压到线内但连续轮数不够：这时最容易误读成「明明收敛了为什么不动」
            "收敛中" if self.err <= crate::arbiter::CONVERGED_ERR => format!(
                "（已进采纳线，需连续稳定 {}/{ADOPT_STABLE} 轮才改绑核）",
                self.stable
            ),
            "收敛中" => format!(
                "（误差高于采纳线 {:.0}%，本轮未改绑核）",
                crate::arbiter::CONVERGED_ERR * 100.0
            ),
            "已收敛" => "（可被采纳）".to_string(),
            _ => String::new(),
        };
        // 固定线程不参与 λ：显式规则只准一层、后台降档只给小核，它们的落层
        // 是策略定的。不写出来，读者会拿「40 线程」去对这个只按 32 条算的
        // 份额，怎么算都对不上
        let threads = if self.fixed > 0 {
            format!("{} 线程（固定 {}）", self.threads, self.fixed)
        } else {
            format!("{} 线程", self.threads)
        };
        format!(
            "{} 层 ｜ λ {} ｜ {threads} ｜ {assign} ｜ 误差 {err_text} ｜ γ {:.2} ｜ {}{note}",
            self.tiers.len(),
            lam,
            self.gamma,
            self.state
        )
    }
}

static LAMBDA: Mutex<Option<Lambda>> = Mutex::new(None);
static PLAN: Mutex<Option<LambdaPlan>> = Mutex::new(None);
/// tid → 该线程的建议层。面板只展示前 8 条，裁决层要查全部线程
static HINTS: Mutex<Option<HashMap<i32, Hint>>> = Mutex::new(None);
/// 每轮重新采样用的 salt，使时间平均收敛到 probs
static SALT: AtomicU64 = AtomicU64::new(0);

/// 关闭 PMU 或配额时清空：留着旧 λ 会在下次启用时从过期状态起步
pub fn clear() {
    *lock_ignore_poison(&LAMBDA) = None;
    *lock_ignore_poison(&PLAN) = None;
    *lock_ignore_poison(&HINTS) = None;
}

pub fn snapshot() -> Option<LambdaPlan> {
    lock_ignore_poison(&PLAN).clone()
}

/// 本窗口没有可用样本：撤掉建议，但**不丢已经学到的 λ**。
///
/// 调用方原先是直接 `clear()`。5 秒窗口里一次采样空档（线程刚退出、短暂
/// 空闲、息屏前最后一轮）就会把 λ 打回 1.0/1.00/1.00，日志里表现为「误差
/// 刚降到 60% 又跳回 400%」，学习永远走不完。`update` 内部对空样本的处理
/// 本来就写着「保持上一窗口的 λ 不动」，只是被调用方提前 clear 掉了。
///
/// 只清 HINTS：它描述的是上一窗口的线程分布，拿去改绑核就是按过期数据搬
/// 线程。λ 与轮次保留，下个有样本的窗口接着迭代。
pub fn pause_window() {
    *lock_ignore_poison(&HINTS) = None;
    let mut guard = lock_ignore_poison(&PLAN);
    if let Some(p) = guard.as_mut() {
        p.state = "无活跃线程";
        // 份额与候选都是上一窗口的，留着会让面板显示「分配 40/40/20」而
        // 这一窗口一条样本都没有
        p.share.clear();
        p.picks.clear();
        p.threads = 0;
        p.fixed = 0;
        // 误差描述的是「这一窗的观测份额 vs 容量」，样本清空了它也必须清：
        // 只清份额不清误差，面板就会显示「0 线程 ｜ 误差 10.1%」
        p.err = 0.0;
    }
}

/// 本窗口是否应当冻结 λ。两条独立触发：
///
/// 1. 绝对下限：样本数本身不足以摊到三层；
/// 2. 相对骤降：样本掉到上一窗口的三成以下，说明前台退到后台、换了一批
///    线程，旧 λ 对应的是另一个场景。只冻结一个窗口——下一窗口若持平，
///    说明这就是新的稳态，继续迭代是对的
fn too_small(n: usize, prev_n: usize) -> bool {
    n < MIN_SAMPLES || (prev_n >= MIN_SAMPLES && (n as f64) < prev_n as f64 * SAMPLE_DROP)
}

/// 某条线程的建议层。无建议、或层数不足、或已清空时返回 None
pub fn hint(tid: i32) -> Option<Hint> {
    lock_ignore_poison(&HINTS)
        .as_ref()
        .and_then(|m| m.get(&tid).copied())
}

/// 每个 PMU 窗口调用一次。`samples` 必须是截断前的全量。
///
/// `pinned` 是「落层已经不由 λ 决定」的线程 → 它本轮生效的核集合。命中的
/// 线程按实际所在层直接占位，不进入 softmax 份额：
///
/// - 显式线程规则只准一层（`RenderThread=6-7`），后台降档只给小核，这些
///   线程的选择权在用户/系统手里。按概率把它们摊进 s，等于让 λ 去追一个
///   它根本推不动的分布——误差长期挂在高位，日志显示「未收敛」，实际是
///   模型在给别人的决定记账。
/// - 固定线程**仍占容量**：它们确实占了那些核，s 里必须计入，否则自由线程
///   会以为自己能用到整层。
pub fn update(samples: &[Sample], topo: &CpuTopology, pinned: &HashMap<i32, CpuSet>) {
    let mut tiers = build_tiers(topo);
    // 容量只在「有线程能落到」的层上归一：hp 没有规则可达时，它那 12% 是
    // 结构性缺口。模型把 s 的 30% 记到一个永远到不了的层上，误差就永远
    // 收不下来（真机 36 个窗口只收敛 3 次，其余全是 200% 级），
    // 而只要「未收敛」，裁决就不会采纳 λ 的建议
    apply_reach(&mut tiers, pinned);
    if tiers.len() < 2 {
        // 单层设备没有「分配到哪一层」可言。不要硬凑一个解出来
        *lock_ignore_poison(&LAMBDA) = None;
        *lock_ignore_poison(&HINTS) = None;
        *lock_ignore_poison(&PLAN) = Some(LambdaPlan {
            state: if tiers.is_empty() {
                "不可用"
            } else {
                "层数不足"
            },
            tiers,
            ..Default::default()
        });
        return;
    }

    let mut guard = lock_ignore_poison(&LAMBDA);
    if guard.as_ref().is_none_or(|l| !same_tiers(&l.tiers, &tiers)) {
        *guard = Some(Lambda {
            lambda: vec![1.0; tiers.len()],
            gamma: 1.0,
            rounds: 0,
            last_n: 0,
            share_ema: Vec::new(),
            ema_init: false,
            stable: 0,
            congestion: Congestion {
                cone: 1.0,
                ..Default::default()
            },
            tiers: tiers.clone(),
        });
    }
    let Some(lm) = guard.as_mut() else {
        return;
    };
    if samples.is_empty() {
        // 没有活跃线程：s 全 0，继续迭代会把 λ 推到 0（所有层都「空闲」），
        // 下次一有线程就全部涌向 L2 最大的层。保持上一窗口的 λ 不动，
        // 同时撤掉上一窗口的建议——它已经不对应当前线程集
        pause_window();
        return;
    }

    let feats = features(samples, &lm.tiers, pinned);
    if feats.is_empty() {
        // 全是空闲线程：与「没有活跃线程」同一处理，保持 λ 不动
        pause_window();
        return;
    }
    let n = feats.len();
    let fixed = feats.iter().filter(|f| f.fixed.is_some()).count();
    if fixed == n {
        // 一条线程都没有选择权：λ 推什么都不会改变 s（s 全是固定占用）。
        // 继续迭代只会让 λ 空转并制造「误差 20% 却永远不动」的日志，
        // 所以冻结，但保留已学到的 λ 供下次有自由线程时接着用
        let occ = lm.occupancy(&feats);
        // 误差照实算：固定线程把容量占成什么样，是系统决定的现实。
        // 报 0 会让人以为「分配很平衡」，而真机上常见的是全被压在小核
        let err = lm.rel_err(&occ);
        let plan = LambdaPlan {
            state: "全被固定",
            tiers: lm.tiers.clone(),
            lambda: lm.lambda.clone(),
            share: occ,
            cap_share: cap_share(&lm.tiers),
            err,
            gamma: lm.gamma,
            rounds: lm.rounds,
            stable: 0,
            threads: n,
            fixed: n,
            picks: Vec::new(),
        };
        // 滞回归零：下一窗口若出现自由线程，要从 0 重新攒。
        // `last_n` 也要跟上，否则下次骤降判据拿旧值比，会误判成「换场景」
        lm.stable = 0;
        lm.ema_init = false;
        lm.last_n = n;
        drop(guard);
        *lock_ignore_poison(&HINTS) = None;
        *lock_ignore_poison(&PLAN) = Some(plan);
        return;
    }
    let (_assign, s) = lm.solve(&feats);

    // 小样本保护：前台退到后台不是「负载变小」，是「换了一批线程」。
    // 39 条系统线程里 surfaceflinger/binder 占大半，它们的分布会把唯一的
    // hp 核推到 24%、误差顶到 88%，再在前台回来时跳回 2%——这个结论对
    // 受管应用没有任何意义，继续拿它推 λ 只会污染下一次真实窗口的起点
    let prev_n = lm.last_n;
    let small = too_small(n, prev_n);
    lm.last_n = n;
    if small {
        // 换了一批线程：旧 EMA 描述的是前台，留着会把后台窗口也往
        // 前台的份额上拉。下个窗口从实测重新起算，滞回也清零
        lm.ema_init = false;
        lm.stable = 0;
        let err = lm.rel_err(&s);
        let plan = LambdaPlan {
            state: "样本不足",
            tiers: lm.tiers.clone(),
            lambda: lm.lambda.clone(),
            share: s,
            cap_share: cap_share(&lm.tiers),
            err,
            gamma: lm.gamma,
            rounds: lm.rounds,
            stable: lm.stable,
            threads: n,
            fixed,
            picks: Vec::new(),
        };
        drop(guard);
        // 冻结期间不给建议：hint 来自旧 λ，拿去裁决只会刷出假的「超出规则集合」
        *lock_ignore_poison(&HINTS) = None;
        *lock_ignore_poison(&PLAN) = Some(plan);
        return;
    }

    let err = lm.advance(&s, n);
    // 平滑后的份额才是「模型此刻认为的分配」，也是判定收敛的那一份。
    // 报瞬时值会出现「分配 0/0/100 却已收敛」这种自相矛盾的日志
    let share = lm.share_ema.clone();
    // 滞回没满时 hint 顶一个大误差：裁决层只做 `<= CONVERGED_ERR` 比较，
    // 这样不用给 arbiter 加状态机，也不会被「刚好擦线一个窗口」骗到
    let adopt = err <= crate::arbiter::CONVERGED_ERR && lm.stable >= ADOPT_STABLE;
    let hint_err = if adopt { err } else { f64::MAX };

    // 最终 λ 下的每线程建议。展示用 argmax：pick_tier 每轮重采样会让同一
    // 线程在两轮之间跳层，面板上看着像统计坏了（上游只在真正绑核时才需要采样）
    //
    // 固定线程不给建议：它们的落层由规则/降档决定，给了也一定被裁决层否决
    // （超出规则集合 / 已降档）。真发出去只会把 veto 计数灌满，让「本该采纳
    // 却因为越界被挡」这类真正的冲突信号淹没在这个常数里
    let lambdas = lm.lambda.clone();
    let mut hints: HashMap<i32, Hint> = HashMap::with_capacity(feats.len());
    let mut picks: Vec<(String, i32, usize, f64)> = feats
        .iter()
        .filter(|f| f.fixed.is_none())
        .map(|f| {
            let (_w, probs, _best) = lm.thread_w(&lambdas, f.c_llc, f.m_mem, f.insn_share);
            let (best, p) = argmax(&probs);
            // 裁决层要按 tid 查全部线程，面板只展示概率最高的几条
            hints.insert(
                f.tid,
                Hint {
                    cpus: lm.tiers[best].cpus,
                    err: hint_err,
                },
            );
            (f.comm.clone(), f.tid, best, p)
        })
        .collect();
    picks.sort_by(|a, b| b.3.partial_cmp(&a.3).unwrap_or(std::cmp::Ordering::Equal));
    picks.truncate(MAX_PICKS);

    let plan = LambdaPlan {
        state: if adopt { "已收敛" } else { "收敛中" },
        tiers: lm.tiers.clone(),
        lambda: lm.lambda.clone(),
        share,
        cap_share: cap_share(&lm.tiers),
        err,
        gamma: lm.gamma,
        rounds: lm.rounds,
        stable: lm.stable,
        threads: feats.len(),
        fixed,
        picks,
    };
    drop(guard);
    *lock_ignore_poison(&HINTS) = Some(hints);
    *lock_ignore_poison(&PLAN) = Some(plan);
}

impl Lambda {
    fn m(&self) -> usize {
        self.tiers.len()
    }

    /// 各层的容量配额 = 该层核数占总核数的比例
    fn capacity(&self, r: usize) -> f64 {
        self.tiers.get(r).map(|t| t.rho).unwrap_or(0.0)
    }

    fn eta(&self, _r: usize) -> f64 {
        ETA_TIER
    }

    /// 分配占比与容量的最大相对误差。收敛判定、日志与面板共用这一个式子，
    /// 小样本冻结时也要靠它展示「此刻偏了多少」，所以单独抽出来
    fn rel_err(&self, s: &[f64]) -> f64 {
        // 不可达层（rho=0）不参与：它的分母只能是 FLOAT_EPS，hp 上
        // 5.4e-4 的占用会被放大成 5.4e8（5.36×10¹⁰%），误差永远高于
        // 采纳线，λ 学到的值一次也采纳不了。容量已经是 0 的层，
        // 讨论「偏了多少」没有意义
        self.tiers
            .iter()
            .zip(s)
            .filter(|(t, _)| t.rho > 0.0)
            .fold(0.0f64, |acc, (t, &v)| {
                let cap = t.rho;
                acc.max((v - cap).abs() / cap)
            })
    }

    /// 迭代一次 λ。上游原式 `λ = max(0, λ + γ·η·(s-rho))` 线性无界，这里在
    /// 三处整形：
    ///
    /// 1. 增益随相对误差增长（`gain`）：核数少的层同样一个份额偏差意味着
    ///    更大的相对偏差，本来就需要更大的推力；
    /// 2. 份额差经 `STEP_SAT` 饱和：小误差仍保线性精度，大误差不再同比放大；
    /// 3. 单步增量封顶 `MAX_STEP`，并让相对误差进 `ERR_DEAD` 的层停手——
    ///    已经对齐的层继续磨，只会让 λ 在 rho 附近空转
    fn step_lambdas(&mut self, s: &[f64]) {
        let gamma = self.gamma;
        for (r, &sv) in s.iter().enumerate().take(self.m()) {
            let cap = self.capacity(r);
            // 不可达层没有容量，推它只会让 λ 空转
            if cap <= 0.0 {
                continue;
            }
            let raw = sv - cap;
            let rel = raw.abs() / cap.max(FLOAT_EPS);
            if rel <= ERR_DEAD {
                continue;
            }
            let shaped = raw * STEP_SAT / (STEP_SAT + raw.abs());
            let step = (gamma * self.eta(r) * gain(rel) * shaped).clamp(-MAX_STEP, MAX_STEP);
            self.lambda[r] = (self.lambda[r] + step).max(0.0);
        }
    }

    /// 把实测份额并入 EMA，返回平滑后的份额。首窗（或场景切换后 `ema_init`
    /// 被清）直接照抄实测值：从 0 爬升会让头几轮误差只有半量，λ 白推一段
    fn smooth_share(&mut self, s: &[f64]) -> Vec<f64> {
        if !self.ema_init || self.share_ema.len() != s.len() {
            self.share_ema = s.to_vec();
            self.ema_init = true;
        } else {
            for (e, &v) in self.share_ema.iter_mut().zip(s) {
                *e += SHARE_EMA * (v - *e);
            }
        }
        self.share_ema.clone()
    }

    /// 单线程：各层权重与最优层
    fn thread_w(
        &self,
        lambdas: &[f64],
        c_llc: f64,
        m_mem: f64,
        insn_share: f64,
    ) -> (f64, Vec<f64>, usize) {
        let k = self.tiers.len();
        let mut pi = Vec::with_capacity(k);
        // π 只保留「随层变化」的项。λ[0] + λ[1]·c_llc + λ[2]·m_mem 对所有层是
        // 同一个常数，而 softmax 具有平移不变性 —— 它们对层选择零影响，却因
        // 约束量 s 与层分配解耦而无反馈地单调漂移（实测 λ[1] 1h23min 从 0.002
        // 涨到 0.663 且无回落）。只有 λ[kk]·sens_kk 因 cap_kb 随层变化而真正驱动分配。
        let _ = m_mem;
        for (kk, t) in self.tiers.iter().enumerate() {
            let cap_kb = t.l2_kb.max(64.0);
            let pressure = (insn_share * c_llc) / cap_kb;
            let ref_pressure = REF_MISS / REF_L2_KB;
            let sens = (1.0 + pressure / ref_pressure).max(1.0);
            pi.push(lambdas[kk] * sens);
        }
        let min_pi = pi.iter().cloned().fold(f64::MAX, f64::min);
        let t_safe = TEMP.max(1e-6);
        let mut probs = Vec::with_capacity(k);
        let mut exp_sum = 0.0;
        // 可达层的权重和单独算：不可达层（rho=0）概率直接置 0，再按可达层
        // 归一回。只按总权重归一的话，hp 一层拿到的 28% 会被摊进执行——
        // 那一层没有规则可达，线程一到就绑不上（N14）
        let mut reach_sum = 0.0;
        let mut best_k = 0usize;
        let mut best_p = -1.0f64;
        for (kk, &p) in pi.iter().enumerate() {
            let e = (-(p - min_pi) / t_safe).exp();
            exp_sum += e;
            let reachable = self.tiers[kk].rho > 0.0;
            let ew = if reachable { e } else { 0.0 };
            reach_sum += ew;
            probs.push(ew);
            if reachable && e > best_p {
                best_p = e;
                best_k = kk;
            }
        }
        if reach_sum > 0.0 {
            for p in probs.iter_mut() {
                *p /= reach_sum;
            }
        } else {
            // 全部层都不可达（拓扑刚变、rho 还没算）：退回均匀，至少不会
            // 把某个线程塞进概率 0 的层里
            let share = 1.0 / k.max(1) as f64;
            for p in probs.iter_mut() {
                *p = share;
            }
        }
        // free energy：LSE 形式为 -T·ln(Σexp(-π/T))，其负值即 log-sum-exp 下界。
        // 权重取 w = exp(-pi_lse) —— 负号不可省：漏掉会写成 exp(+pi_lse)，
        // π 为大正数时指数爆炸，s[0]=Σw 发散并正反馈到 λ，最终 inf/NaN。
        let pi_lse = min_pi - t_safe * exp_sum.ln();
        let w = (-pi_lse).exp();
        (w, probs, best_k)
    }

    /// 全网求解：返回 (每 tid 的落层, 各约束累积量)
    /// 累积量按概率软累加 —— 与时间平均一致，硬取 argmax 表达不了 75/25
    fn solve(&self, feats: &[Feat]) -> (Vec<(i32, usize)>, Vec<f64>) {
        let m = self.m();
        let lambdas = self.lambda.clone();
        let salt = SALT
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_mul(0x2545F4914F6CDD1D);

        let mut s = vec![0.0f64; m];
        let mut assign = Vec::with_capacity(feats.len());
        for f in feats {
            // 固定线程：按实际所在层直接占一份，不参与 softmax。
            // 份额的分母仍是全部线程数，所以 s 与 rho 依旧同量纲
            if let Some(kk) = f.fixed {
                s[kk] += 1.0;
                continue;
            }
            let (_w, probs, _best) = self.thread_w(&lambdas, f.c_llc, f.m_mem, f.insn_share);
            // s[kk] 是各层的「线程数占比」，与 rho[k] 同量纲。
            // 它不能按指令量加权 —— cap 定义为核心数比例，按线程数配平才可收敛
            for (slot, &p) in s.iter_mut().zip(&probs) {
                *slot += p;
            }
            assign.push((f.tid, pick_tier(f.tid, &probs, salt)));
        }

        // 归一化为占比，消去线程数带来的线性增长（否则 s 随 N 线性增长，
        // 误差恒为正、λ 只能单调上升）
        let n = feats.len().max(1) as f64;
        for slot in s.iter_mut() {
            *slot /= n;
        }
        (assign, s)
    }

    /// 只算固定线程的占用分布。全部线程都被固定时，这就是模型能给出的
    /// 全部信息——面板上仍要显示「它们都占了哪些层」
    fn occupancy(&self, feats: &[Feat]) -> Vec<f64> {
        let mut s = vec![0.0f64; self.m()];
        for f in feats.iter().filter_map(|f| f.fixed) {
            if f < s.len() {
                s[f] += 1.0;
            }
        }
        let n = feats.len().max(1) as f64;
        s.iter_mut().for_each(|v| *v /= n);
        s
    }

    /// 用 solve 的累积量推进 λ 与 gamma，返回最大相对误差。
    ///
    /// 分工要分清：**误差与 λ 推进吃平滑份额**（方向要稳），**拥堵度量吃
    /// 瞬时份额**（系统真的在剧烈变化时才该压学习率）。反过来会让阻尼
    /// 跟着采样噪声走，把学习率长期压在 0.2 上
    fn advance(&mut self, s_raw: &[f64], n_threads: usize) -> f64 {
        let s = self.smooth_share(s_raw);
        let max_rel = self.rel_err(&s);

        // 拥塞感知阻尼：系统变化剧烈时压低学习率。
        // 缺失时 γ 峰值达 8（误差 26 时单步 Δλ≈21）→ 必然过冲，
        // 表现为 λ 在约束间反复拉扯、长时间不收敛。
        let gamma = {
            let cg = &mut self.congestion;
            // v_fr：相邻窗口分配分布的相对变化率，用瞬时值
            let v_fr = if cg.prev_tier.len() == self.tiers.len() {
                let mut sq = 0.0f64;
                for (&a, &b) in s_raw.iter().zip(&cg.prev_tier) {
                    let avg = ((a + b) / 2.0).max(FLOAT_EPS);
                    let d = a - b;
                    sq += d * d / avg;
                }
                sq.sqrt()
            } else {
                0.0
            };
            cg.prev_tier = s_raw.to_vec();
            // dz：约束量变化 + 线程数变化率
            let dn = if cg.init && cg.n > 0 {
                (n_threads as f64 - cg.n as f64).abs() / cg.n as f64
            } else {
                0.0
            };
            let dz = if cg.init { v_fr + DN_WEIGHT * dn } else { 0.0 };
            cg.n = n_threads;
            cg.init = true;

            cg.v_fr = (1.0 - V_FR_EWMA) * cg.v_fr + V_FR_EWMA * v_fr;
            cg.dz = (1.0 - DZ_EWMA) * cg.dz + DZ_EWMA * dz;

            let signal = cg.v_fr.max(cg.dz * DZ_WEIGHT);
            let cone_base =
                (1.0 / (1.0 + CONGESTION_BETA * signal)).clamp(CONE_SCALE_MIN, CONE_SCALE_MAX);
            cg.cone = (1.0 - CONE_EWMA) * cg.cone + CONE_EWMA * cone_base;

            // cone ≤ 1 起阻尼作用；boost 提供有限加速；总上限 2.0 防过冲
            let boost = 1.0 + max_rel.min(1.0);
            (cg.cone * boost).clamp(0.05, 2.0)
        };

        self.step_lambdas(&s);
        self.gamma = gamma;
        self.rounds = self.rounds.saturating_add(1);
        // 采纳滞回：擦线一个窗口就改绑核，抖一次就全退回来，而每次改绑
        // 都是一次丢缓存。连续 `ADOPT_STABLE` 轮在线内才算稳定收敛
        if max_rel <= crate::arbiter::CONVERGED_ERR {
            self.stable = self.stable.saturating_add(1);
        } else {
            self.stable = 0;
        }
        max_rel
    }

    /// 层 → 绑核目标。
    /// 防护：按在线核裁剪；核数不足 min_cpus 时并入更高层（不越过目标层向上扩）
    #[allow(dead_code)]
    fn tier_target(&self, tier: usize, topo: &CpuTopology, min_cpus: usize) -> CpuSet {
        let online = online_cpus().unwrap_or(topo.present_cpus);
        let mut out = self.tiers.get(tier).map(|t| t.cpus).unwrap_or_default();
        out.and(&online);
        // 仅当存在更高层可并入时才做 min_cpus 扩容。
        // 最高性能层通常只有 2 核（如 2+2+4 的 6-7、6+2 的 6-7），若强扩到
        // min_cpus 会并成全核，等于放弃绑定；且该层是性能核，2 核本身合理。
        let is_top = tier + 1 >= self.tiers.len();
        if !is_top {
            let mut idx = tier;
            while out.count() < min_cpus && idx + 1 < self.tiers.len() {
                idx += 1;
                let mut up = self.tiers[idx].cpus;
                up.and(&online);
                out.or(&up);
            }
            if out.count() < min_cpus {
                out.or(&online);
            }
        }
        out.and(&online);
        out
    }
}

/// 按 probs 随机选层（Monte Carlo）。
/// 硬 argmax 只能整层选一个，无法表达 rho=0.75/0.25 这类中间分布，
/// 会导致 λ 在两极间过冲震荡；按概率采样则时间平均等于 probs，可收敛。
/// 用 tid + salt 派生的 splitmix 序列，避免引入额外随机数依赖。
#[allow(dead_code)]
fn pick_tier(tid: i32, probs: &[f64], salt: u64) -> usize {
    if probs.is_empty() {
        return 0;
    }
    let mut x = (tid as u64)
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        .wrapping_add(salt);
    x ^= x >> 30;
    x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^= x >> 31;
    let r = (x >> 11) as f64 / ((1u64 << 53) as f64);
    let mut acc = 0.0;
    for (i, p) in probs.iter().enumerate() {
        acc += p;
        if r < acc {
            return i;
        }
    }
    probs.len() - 1
}

/// 相对误差 → 步长增益。对数增长，避免核数少的层（rho 0.12）因为
/// 「同样的份额偏差 = 8 倍相对误差」而拿到 8 倍步长
fn gain(rel: f64) -> f64 {
    (1.0 + (rel / GAIN_REL_REF).ln_1p()).min(GAIN_MAX)
}

fn argmax(probs: &[f64]) -> (usize, f64) {
    probs.iter().enumerate().fold(
        (0usize, -1.0f64),
        |(bi, bp), (i, &v)| {
            if v > bp { (i, v) } else { (bi, bp) }
        },
    )
}

/// 层集合完全一致才复用旧 λ。热插拔/换设备后层数或边界会变，
/// 旧 λ 对应的是另一套约束，接着用等于从一个错误的起点开始
fn same_tiers(a: &[TierInfo], b: &[TierInfo]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.cpus == y.cpus)
}

/// 按实测拓扑构造层。在线核裁剪后为空的层直接丢掉（整层热下线），
/// 相同核集只留一份（单层设备的 e/p/hp 三档全等，留三份会让 λ 互相对打）
/// 把「没有任何线程目标覆盖到的层」的容量置零，其余层按核数重新归一。
///
/// 与 `pmu_allocator::reach_of` 同一判据，只是这里按层集合直接判交集，
/// 不依赖层数组的顺序（`build_tiers` 会按在线情况合并、去重）。
fn apply_reach(tiers: &mut [TierInfo], targets: &HashMap<i32, CpuSet>) {
    if targets.is_empty() || tiers.len() < 2 {
        return;
    }
    let reach: Vec<bool> = tiers
        .iter()
        .map(|t| {
            targets.values().any(|x| {
                let mut inter = *x;
                inter.and(&t.cpus);
                inter.count() > 0
            })
        })
        .collect();
    if !reach.iter().any(|r| *r) {
        // 还没扫到任何目标：保持旧的核数占比，不要把容量清零
        return;
    }
    let total: f64 = tiers
        .iter()
        .zip(&reach)
        .filter(|(_, r)| **r)
        .map(|(t, _)| t.cpus.count() as f64)
        .sum();
    if total <= 0.0 {
        return;
    }
    for (t, r) in tiers.iter_mut().zip(&reach) {
        t.rho = if *r { t.cpus.count() as f64 / total } else { 0.0 };
    }
}

fn build_tiers(topo: &CpuTopology) -> Vec<TierInfo> {
    let online = online_cpus().unwrap_or(topo.present_cpus);
    let src: Vec<CpuSet> = if topo.all_tiers.is_empty() {
        vec![topo.e_core, topo.p_core, topo.hp_core]
    } else {
        topo.all_tiers.clone()
    };
    let mut raw: Vec<CpuSet> = Vec::new();
    for set in &src {
        let mut c = *set;
        c.and(&online);
        if c.count() == 0 || raw.contains(&c) {
            continue;
        }
        raw.push(c);
    }
    if raw.len() < 2 {
        // 单层设备：L2 不再分档，直接给默认值，保持 rho=1
        return raw
            .into_iter()
            .map(|cpus| TierInfo {
                rho: 1.0,
                l2_kb: DEFAULT_L2_KB,
                cpus,
            })
            .collect();
    }
    let total: f64 = raw.iter().map(|c| c.count() as f64).sum();
    if total <= 0.0 {
        return Vec::new();
    }
    let last = raw.len() - 1;
    raw.into_iter()
        .enumerate()
        .map(|(i, cpus)| TierInfo {
            // 上游只分两档：顶层 1024，其余 512。层数已经过在线裁剪与合并，
            // 用裁剪后的下标判顶层，避免顶层整层下线时没人拿到大 L2
            l2_kb: if i == last { TOP_L2_KB } else { DEFAULT_L2_KB },
            rho: cpus.count() as f64 / total,
            cpus,
        })
        .collect()
}

/// 层内最大单核 capacity。同层同构，取最大即可代表这一层
fn tier_cap(set: &CpuSet) -> u64 {
    let mut best = 0u64;
    for cpu in 0..CPU_SETSIZE {
        if set.is_set(cpu) {
            let c = cpu_capacity(cpu);
            if c > best {
                best = c;
            }
        }
    }
    best
}

fn cap_share(tiers: &[TierInfo]) -> Vec<f64> {
    let caps: Vec<f64> = tiers
        .iter()
        .map(|t| (t.cpus.count() as f64) * tier_cap(&t.cpus).max(1) as f64)
        .collect();
    let sum: f64 = caps.iter().sum();
    if sum <= 0.0 {
        return vec![0.0; tiers.len()];
    }
    caps.into_iter().map(|c| c / sum).collect()
}

/// 每条线程的指纹，字段与上游 `Handles::sample` 同口径：
/// `c_llc` = 每指令 cache miss 数（上游为 LLC miss 率），`m_mem` = miss 率 × CPI。
///
/// 软件计时模式下 `inst` 恒为 0，用 CPU 时间占比替 insn_share；两者都没有时
/// 均分——均分等于「这轮看不出谁更重」，比全部算成 0 好（0 会让 sens 项失效）
///
/// `pinned` 决定的 `fixed` 只影响该线程在 `solve` 里怎么记账，不影响其它
/// 线程的 `insn_share`：份额分母始终是全部活跃线程，固定线程吃掉的容量
/// 照样从总容量里扣，不能因为它们「不算模型结果」就把它们从分母里抹掉
fn features(samples: &[Sample], tiers: &[TierInfo], pinned: &HashMap<i32, CpuSet>) -> Vec<Feat> {
    let total_inst: u64 = samples.iter().map(|s| s.inst).sum();
    let total_ns: u64 = samples.iter().filter_map(|s| s.cpu_ns).sum();
    // 整轮没有指令增量的线程不参与分配：上游在 `sample_tids` 里就用
    // `/proc/{tid}/stat` 的 tick 增量把它们筛掉了（903 个持句柄线程里只有
    // 56 个有增量）。按「均分」算进来会让空闲线程也占一份配额，把重线程
    // 挤到小核去
    let active: Vec<&Sample> = samples
        .iter()
        .filter(|s| s.inst > 0 || s.cpu_ns.unwrap_or(0) > 0)
        .collect();
    let n = active.len().max(1) as f64;
    active
        .into_iter()
        .map(|s| {
            let insn_share = if total_inst > 0 {
                s.inst as f64 / total_inst as f64
            } else if total_ns > 0 {
                s.cpu_ns.unwrap_or(0) as f64 / total_ns as f64
            } else {
                1.0 / n
            };
            // 设备不提供 cache-misses 时用参考值：sens 项退化成只随指令份额
            // 变化，仍然是「重线程更倾向大 L2 层」，只是少了访存强度的区分
            let c_llc = match s.misses {
                Some(m) if s.inst > 0 => (m as f64 / s.inst as f64).clamp(0.001, 1.0),
                _ => REF_MISS,
            };
            let cpi = if s.inst > 0 {
                (s.cycles as f64 / s.inst as f64).max(0.1)
            } else {
                1.0
            };
            Feat {
                tid: s.tid,
                comm: s.comm.clone(),
                c_llc,
                m_mem: (c_llc * cpi).max(0.001),
                insn_share,
                fixed: pinned.get(&s.tid).and_then(|c| tier_of(c, tiers)),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 碰全局 LAMBDA/PLAN/HINTS 的用例必须串行：cargo test 默认并行，
    /// 两个 update 交错会把对方的快照读成自己的
    static GLOBAL_GUARD: Mutex<()> = Mutex::new(());

    fn globals() -> std::sync::MutexGuard<'static, ()> {
        GLOBAL_GUARD.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn tier(cpus: &[usize], l2: f64, rho: f64) -> TierInfo {
        let mut s = CpuSet::new();
        for &c in cpus {
            s.set(c);
        }
        TierInfo {
            cpus: s,
            l2_kb: l2,
            rho,
        }
    }

    fn set(cpus: &[usize]) -> CpuSet {
        let mut s = CpuSet::new();
        for &c in cpus {
            s.set(c);
        }
        s
    }

    /// 固定判定只看「集合是否完整落在某一层」：跨层说明它在层间还有选择权
    #[test]
    fn tier_of_requires_single_layer() {
        let tiers = vec![tier(&[0, 1], 512.0, 0.5), tier(&[2, 3], 1024.0, 0.5)];
        assert_eq!(tier_of(&set(&[0, 1]), &tiers), Some(0));
        assert_eq!(tier_of(&set(&[1]), &tiers), Some(0), "层内子集也算固定");
        assert_eq!(tier_of(&set(&[2, 3]), &tiers), Some(1));
        assert_eq!(tier_of(&set(&[1, 2]), &tiers), None, "跨层仍有层间选择权");
        assert_eq!(tier_of(&set(&[]), &tiers), None, "没有目标集合不算固定");
    }

    /// 固定线程按实际所在层直接占一份：s 里必须有它，否则自由线程
    /// 会以为自己能用整层容量，λ 追到的是一个不存在的份额
    #[test]
    fn fixed_threads_occupy_their_tier() {
        let lm = solver(vec![tier(&[0, 1], 512.0, 0.5), tier(&[2, 3], 512.0, 0.5)]);
        // 4 条线程，2 条固定在小核层
        let feats: Vec<Feat> = (0..4)
            .map(|i| Feat {
                tid: 100 + i,
                comm: "w".into(),
                c_llc: 0.02,
                m_mem: 0.04,
                insn_share: 0.25,
                fixed: (i < 2).then_some(0),
            })
            .collect();
        let (_assign, s) = lm.solve(&feats);
        // 固定占用 2/4 = 0.5，正好等于层 0 的容量；剩下两条自由线程按
        // softmax 各摊一半，所以 s[0] = 0.5 + 0.25
        assert!((s[0] - 0.75).abs() < 1e-9, "s={s:?}");
        assert!((s[1] - 0.25).abs() < 1e-9, "s={s:?}");
        assert!((s.iter().sum::<f64>() - 1.0).abs() < 1e-9);

        // occupancy 只统计固定部分
        let occ = lm.occupancy(&feats);
        assert!((occ[0] - 0.5).abs() < 1e-9, "occ={occ:?}");
        assert_eq!(occ[1], 0.0);
    }

    fn solver(tiers: Vec<TierInfo>) -> Lambda {
        Lambda {
            lambda: vec![1.0; tiers.len()],
            gamma: 1.0,
            rounds: 0,
            last_n: 0,
            share_ema: Vec::new(),
            ema_init: false,
            stable: 0,
            congestion: Congestion {
                cone: 1.0,
                ..Default::default()
            },
            tiers,
        }
    }

    fn share_of(lm: &Lambda, feats: &[Feat]) -> Vec<f64> {
        let mut share = vec![0.0; lm.m()];
        for f in feats {
            let (_w, probs, _b) = lm.thread_w(&lm.lambda, f.c_llc, f.m_mem, f.insn_share);
            for k in 0..lm.m() {
                share[k] += probs[k];
            }
        }
        share.iter_mut().for_each(|v| *v /= feats.len() as f64);
        share
    }

    fn feat(insn_share: f64, miss: f64) -> Feat {
        Feat {
            tid: 1,
            comm: "T".into(),
            c_llc: miss,
            m_mem: miss * 2.0,
            insn_share,
            fixed: None,
        }
    }

    /// 概率归一化；λ 相同的两层、相同 sens 时应当各占一半
    #[test]
    fn probs_are_normalised() {
        let lm = solver(vec![tier(&[0, 1], 256.0, 0.5), tier(&[2, 3], 256.0, 0.5)]);
        let (_w, p, _b) = lm.thread_w(&lm.lambda, 0.05, 0.1, 0.1);
        assert!((p.iter().sum::<f64>() - 1.0).abs() < 1e-9);
        assert!((p[0] - 0.5).abs() < 1e-9, "同价同容量应各半：{p:?}");
    }

    /// λ 涨一层，该层概率必须降：这是对偶上升能起作用的唯一前提
    #[test]
    fn higher_lambda_lowers_probability() {
        let mut lm = solver(vec![tier(&[0, 1], 256.0, 0.5), tier(&[2, 3], 256.0, 0.5)]);
        lm.lambda[1] = 4.0;
        let (_w, p, _b) = lm.thread_w(&lm.lambda, 0.05, 0.1, 0.1);
        assert!(p[1] < p[0], "λ 大的层概率必须更低：{p:?}");
    }

    /// L2 更大的层对同一线程更便宜：sens 小 → π 小 → 概率高。
    /// 这条要是反了，重线程会被赶到小核去
    #[test]
    fn bigger_l2_attracts_load() {
        let lm = solver(vec![tier(&[0, 1], 256.0, 0.5), tier(&[2, 3], 1024.0, 0.5)]);
        let (_w, p, _b) = lm.thread_w(&lm.lambda, 0.1, 0.1, 0.2);
        assert!(p[1] > p[0], "大 L2 层应更受偏好：{p:?}");
    }

    /// 迭代方向：初始 λ 全 1 时，容量大的一层会先被挤爆（s > rho），
    /// λ 随之上升，最终把分配压回 rho 附近
    #[test]
    fn iteration_pushes_share_back_to_capacity() {
        let mut lm = solver(vec![
            tier(&[0, 1], 512.0, 0.25),
            tier(&[2, 3, 4, 5, 6, 7], 1024.0, 0.75),
        ]);
        let feats = vec![feat(0.1, 0.05); 10];
        for _ in 0..400 {
            let share = share_of(&lm, &feats);
            lm.advance(&share, feats.len());
        }
        let share = share_of(&lm, &feats);
        for (k, t) in lm.tiers.iter().enumerate() {
            assert!(
                (share[k] - t.rho).abs() < 0.05,
                "第 {k} 层应回到 rho={:.2}，实得 {:.3}（λ={:?}）",
                t.rho,
                share[k],
                lm.lambda
            );
        }
    }

    /// 首窗直接照抄实测：从 0 爬升会让头几轮误差只有半量，λ 白推一段
    #[test]
    fn ema_starts_from_first_window() {
        let mut lm = solver(vec![tier(&[0, 1], 256.0, 0.5), tier(&[2, 3], 256.0, 0.5)]);
        assert_eq!(lm.smooth_share(&[0.7, 0.3]), vec![0.7, 0.3]);
        let s2 = lm.smooth_share(&[0.9, 0.1]);
        assert!(
            (s2[0] - 0.724).abs() < 1e-9,
            "第二窗起按 SHARE_EMA 吸收：{s2:?}"
        );
    }

    /// 不可达层（rho=0）不能参与相对误差：真机上 hp 只要有一点点占用，
    /// 分母 1e-12 就会把误差放大到 5.4×10⁸（5.36×10¹⁰%），λ 永远「未收敛」、
    /// 一次也采纳不了。容量为 0 的层讨论「偏了多少」没有意义
    #[test]
    fn unreachable_tier_does_not_inflate_error() {
        let lm = solver(vec![
            tier(&[0, 1], 256.0, 0.57),
            tier(&[2, 3], 256.0, 0.43),
            tier(&[7], 256.0, 0.0),
        ]);
        // hp 上有微量占用（系统把桶放开到 0-7 时）
        let s = vec![0.5, 0.4995, 0.0005];
        let err = lm.rel_err(&s);
        assert!(err < 0.2, "不可达层不应放大误差，实得 {err}");
        // 可达层的偏差仍然要报出来
        let s2 = vec![0.2, 0.8, 0.0];
        assert!(lm.rel_err(&s2) > 0.8, "可达层偏差不能被漏掉");
    }

    /// 真机上的交替模式：两个窗口轮流占满不同簇，瞬时误差 +80%/-80% 翻转。
    /// 旧式线性推进的净位移为 0（7 小时 λ 只在 0.95-1.08 摆动），平滑后
    /// 应停在两窗均值并真正收敛
    #[test]
    fn ema_filters_alternating_windows() {
        let mut lm = solver(vec![tier(&[0, 1], 256.0, 0.5), tier(&[2, 3], 256.0, 0.5)]);
        for i in 0..40 {
            let s = if i % 2 == 0 {
                vec![0.9, 0.1]
            } else {
                vec![0.1, 0.9]
            };
            assert!(lm.rel_err(&s) > 0.7, "瞬时误差确实在两极");
            lm.advance(&s, 400);
        }
        let e = lm.share_ema.clone();
        assert!((e[0] - 0.5).abs() < 0.06, "EMA 应停在中点：{e:?}");
        assert!(
            lm.rel_err(&e) <= crate::arbiter::CONVERGED_ERR,
            "平滑后误差应进采纳线：{}",
            lm.rel_err(&e)
        );
        assert!(
            lm.stable >= ADOPT_STABLE,
            "连续收敛后应可采纳，实得 stable={}",
            lm.stable
        );
    }

    /// 滞回：抖一窗就清零，连续 `ADOPT_STABLE` 轮才放行。否则改绑一次、
    /// 退回来一次，每条线程每次都是一次丢缓存
    #[test]
    fn adoption_needs_consecutive_converged_rounds() {
        let mut lm = solver(vec![tier(&[0, 1], 256.0, 0.5), tier(&[2, 3], 256.0, 0.5)]);
        // 首窗恰好等于容量：误差 0，开始计稳定轮数
        assert_eq!(lm.advance(&[0.5, 0.5], 20), 0.0);
        assert_eq!(lm.stable, 1);
        // 抖一下立即清零，前面的轮数不作数
        lm.advance(&[0.9, 0.1], 20);
        assert_eq!(lm.stable, 0, "抖动必须清零");
        // 之后连续稳定，EMA 追上后重新累计
        let mut rounds = 0;
        while lm.stable < ADOPT_STABLE {
            lm.advance(&[0.5, 0.5], 20);
            rounds += 1;
            assert!(rounds < 40, "应在有限轮内达门槛");
        }
        assert_eq!(lm.stable, ADOPT_STABLE);
    }

    /// 增益随相对误差增长，但封顶：核数少的层不该拿到 8 倍步长
    #[test]
    fn gain_grows_with_error_but_capped() {
        assert!((gain(0.0) - 1.0).abs() < 1e-9);
        assert!(gain(0.1) > 1.5 && gain(0.1) < 2.0, "{}", gain(0.1));
        assert!(gain(0.5) > gain(0.1));
        assert!((gain(5.0) - GAIN_MAX).abs() < 1e-9, "大误差必须封顶");
    }

    /// 单步增量封顶：份额差再大也不越过 `MAX_STEP`，冷启动不会一步推飞
    #[test]
    fn step_is_capped() {
        let mut lm = solver(vec![tier(&[0, 1], 256.0, 0.5), tier(&[2, 3], 256.0, 0.5)]);
        lm.gamma = 2.0; // 最坏情况：boost 拉满
        let before = lm.lambda[0];
        lm.step_lambdas(&[0.99, 0.01]);
        let d = lm.lambda[0] - before;
        assert!(d <= MAX_STEP + 1e-9, "单步必须封顶，实得 {d}");
        assert!(d > 0.05, "方向不能丢，实得 {d}");
    }

    /// 死区：相对误差 1.5% 以内不再推 λ，已经在收敛线内的层不该空转
    #[test]
    fn dead_band_holds_lambda() {
        let mut lm = solver(vec![tier(&[0, 1], 256.0, 0.5), tier(&[2, 3], 256.0, 0.5)]);
        let before = lm.lambda.clone();
        lm.step_lambdas(&[0.505, 0.495]); // 相对误差 1%
        assert_eq!(lm.lambda, before, "死区内 λ 不应变化");
        lm.step_lambdas(&[0.6, 0.4]); // 20%
        assert!(lm.lambda[0] > before[0], "出死区必须推进");
    }

    /// 闭环：三层、hp 只占 12%，λ 要把分配压回窄层。这是原算法走不动的
    /// 场景——窄层需要 λ 涨到几倍，旧式每轮 0.004 的步长永远到不了
    #[test]
    fn closed_loop_reaches_narrow_tier() {
        let mut lm = solver(vec![
            tier(&[0, 1], 512.0, 0.5),
            tier(&[2, 3, 4], 512.0, 0.375),
            tier(&[5], 1024.0, 0.125),
        ]);
        let mk = |tid0: i32| -> Vec<Feat> {
            (0..240)
                .map(|i| Feat {
                    tid: tid0 + i,
                    comm: "w".into(),
                    c_llc: 0.02 + (i % 7) as f64 * 0.001,
                    m_mem: 0.04,
                    insn_share: 1.0 / 240.0,
                    fixed: None,
                })
                .collect()
        };
        // 两个线程集交替：结构与负载相同、tid 不同，对应真机上「窗口换批
        // 线程但负载没变」。真正的换场景由 `too_small` 拦，不走这条路
        let a = mk(1000);
        let b = mk(9000);
        for i in 0..600 {
            let f = if i % 2 == 0 { &a } else { &b };
            let s = share_of(&lm, f);
            lm.advance(&s, f.len());
        }
        let e = lm.share_ema.clone();
        assert!(
            lm.rel_err(&e) < 0.08,
            "交替线程集下应压到容量附近：share={e:?} λ={:?}",
            lm.lambda
        );
        assert!(lm.stable >= ADOPT_STABLE, "稳定后应可采纳");
    }

    /// 日志行必须能说清「为什么没采纳」。擦线未满与远离采纳线是两种原因，
    /// 混成一句会让排查的人以为执行开关没生效
    #[test]
    fn log_text_explains_why_not_adopted() {
        let mut p = LambdaPlan {
            state: "收敛中",
            tiers: vec![tier(&[0, 1], 512.0, 0.5), tier(&[2, 3], 512.0, 0.5)],
            lambda: vec![1.0, 1.0],
            share: vec![0.52, 0.48],
            err: 0.04,
            stable: 1,
            threads: 300,
            ..Default::default()
        };
        let s = p.log_text();
        assert!(s.contains("平滑"), "{s}");
        assert!(s.contains("连续稳定 1/3"), "{s}");
        p.err = 0.3;
        p.stable = 0;
        let s = p.log_text();
        assert!(s.contains("高于采纳线"), "{s}");
        p.state = "已收敛";
        p.err = 0.04;
        assert!(p.log_text().contains("可被采纳"));
    }

    /// 拥塞阻尼必须真的起作用：分配分布连续剧变时 γ 要降到 1 以下，
    /// 否则就是上游那个「误差 26 单步 Δλ≈21」的过冲老路
    #[test]
    fn congestion_damps_gamma() {
        let mut lm = solver(vec![
            tier(&[0, 1], 512.0, 0.25),
            tier(&[2, 3, 4, 5], 1024.0, 0.75),
        ]);
        // 交替两极分布：v_fr 很大
        for i in 0..8 {
            let s = if i % 2 == 0 {
                vec![0.9, 0.1]
            } else {
                vec![0.1, 0.9]
            };
            lm.advance(&s, 20);
        }
        assert!(lm.gamma < 1.0, "剧变时 γ 应被压低，实得 {}", lm.gamma);
    }

    /// 分布稳定时 γ 应回到 1 附近，不能一直压着不收敛
    #[test]
    fn steady_state_restores_gamma() {
        let mut lm = solver(vec![
            tier(&[0, 1], 512.0, 0.25),
            tier(&[2, 3, 4, 5], 1024.0, 0.75),
        ]);
        for _ in 0..40 {
            lm.advance(&[0.25, 0.75], 20);
        }
        assert!(lm.gamma > 0.9, "稳定后 γ 应恢复，实得 {}", lm.gamma);
    }

    /// 按概率采样的长期分布必须等于 probs，否则执行时分配会系统性偏斜
    #[test]
    fn pick_tier_follows_probabilities() {
        let probs = [0.75, 0.25];
        let mut hit = [0usize; 2];
        let salt = 0x1234_5678_9ABC_DEF0u64;
        for tid in 0..4000 {
            hit[pick_tier(tid, &probs, salt.wrapping_add(tid as u64))] += 1;
        }
        let p0 = hit[0] as f64 / 4000.0;
        assert!((p0 - 0.75).abs() < 0.03, "采样分布应逼近 probs：{p0}");
    }

    /// 层数不足时不给解：单层设备上「分配到哪层」没有意义
    #[test]
    fn single_tier_has_no_plan() {
        let mut topo = CpuTopology::empty();
        topo.all_tiers = vec![{
            let mut s = CpuSet::new();
            s.set(0);
            s
        }];
        let tiers = build_tiers(&topo);
        assert_eq!(tiers.len(), 1);
    }

    /// 三档完全相同时（单层设备）合并成一层，否则 λ 会在三个同集层上互打
    #[test]
    fn identical_tiers_collapse() {
        let mut all = CpuSet::new();
        all.set(0);
        all.set(1);
        let mut topo = CpuTopology::empty();
        topo.e_core = all;
        topo.p_core = all;
        topo.hp_core = all;
        let tiers = build_tiers(&topo);
        assert_eq!(tiers.len(), 1, "同集合的三档必须合并");
        assert!((tiers[0].rho - 1.0).abs() < 1e-9);
    }

    /// 容量占比就是核数占比：2 小 + 6 大 → 25% / 75%
    #[test]
    fn rho_follows_core_count() {
        let mut a = CpuSet::new();
        a.set(0);
        a.set(1);
        let mut b = CpuSet::new();
        for c in 2..8 {
            b.set(c);
        }
        let mut topo = CpuTopology::empty();
        topo.all_tiers = vec![a, b];
        let tiers = build_tiers(&topo);
        // `build_tiers` 会按在线核裁剪：4 核沙箱里 2+6 会变成 2+2，
        // 只判层数就断言 rho 必然失败。裁剪后核数与构造一致才断言
        if tiers.len() != 2 || tiers[0].cpus.count() != 2 || tiers[1].cpus.count() != 6 {
            return; // 容器里在线核不够，跳过
        }
        assert!((tiers[0].rho - 0.25).abs() < 1e-9, "{:?}", tiers);
        assert!((tiers[1].rho - 0.75).abs() < 1e-9);
    }

    /// 顶层 L2 给大值、其余同值：sens 才能对高性能层形成偏好
    #[test]
    fn top_tier_gets_larger_l2() {
        let mut a = CpuSet::new();
        for c in 0..4 {
            a.set(c);
        }
        let mut b = CpuSet::new();
        for c in 4..6 {
            b.set(c);
        }
        let mut topo = CpuTopology::empty();
        topo.all_tiers = vec![a, b];
        let tiers = build_tiers(&topo);
        if tiers.len() != 2 {
            return;
        }
        assert_eq!(tiers[0].l2_kb, DEFAULT_L2_KB);
        assert_eq!(tiers[1].l2_kb, TOP_L2_KB);
    }

    /// 没开 cache 事件时不能把 miss 当 0：那会让 sens 恒为 1，
    /// 大 L2 层完全失去偏好
    #[test]
    fn missing_cache_event_uses_reference_rate() {
        let s = Sample {
            tid: 1,
            pkg: "com.a".into(),
            comm: "T".into(),
            inst: 100,
            cycles: 200,
            misses: None,
            cpu_ns: None,
            window_ms: 5_000,
            cpu: None,
        };
        let f = features(&[s], &[], &HashMap::new());
        assert!((f[0].c_llc - REF_MISS).abs() < 1e-9);
        assert!((f[0].insn_share - 1.0).abs() < 1e-9, "单线程占全部指令");
        assert!((f[0].m_mem - REF_MISS * 2.0).abs() < 1e-9, "CPI=2");
    }

    /// min_cpus 扩容只能向更高层并入；最高层不强扩（强扩等于放弃绑定）
    #[test]
    fn tier_target_merges_upward_but_not_top() {
        let mut a = CpuSet::new();
        a.set(0);
        let mut b = CpuSet::new();
        b.set(1);
        b.set(2);
        let topo = {
            let mut t = CpuTopology::empty();
            t.all_tiers = vec![a, b];
            t.present_cpus = {
                let mut all = CpuSet::new();
                all.set(0);
                all.set(1);
                all.set(2);
                all
            };
            t
        };
        let tiers = build_tiers(&topo);
        if tiers.len() != 2 {
            return;
        }
        let lm = solver(tiers);
        // 底层只有 1 核，要求 2 核 → 并入上一层
        let t0 = lm.tier_target(0, &topo, 2);
        assert_eq!(t0.count(), 3, "小层应并入上一层直到够数");
        // 顶层保持原样，不被扩到全核
        let t1 = lm.tier_target(1, &topo, 2);
        assert_eq!(t1.count(), 2, "最高层不参与 min_cpus 扩容");
    }

    /// 真机上的两组数字：前台在时 400-900，退到后台剩 39。
    /// 门槛从 64 降到 32 后，39 条本身够用，冻结只由「骤降」触发
    #[test]
    fn small_windows_are_detected() {
        // 绝对下限
        assert!(too_small(MIN_SAMPLES - 1, 0), "低于门槛必须冻结");
        assert!(too_small(20, 20), "20 条持续也冻结");
        assert!(!too_small(39, 0), "39 条已够门槛");
        // 骤降：900 → 39 是前台退出，不是「负载变小」
        assert!(too_small(39, 900), "掉到 4% 必须冻结");
        assert!(too_small(63, 900), "63 条够门槛，但从 900 骤降仍冻结");
        assert!(too_small(157, 848), "掉到 18% 按换场景处理");
        // 持平与回升都不能冻
        assert!(!too_small(900, 900), "持平应继续迭代");
        assert!(!too_small(462, 159), "样本回升应继续迭代");
        assert!(!too_small(200, 500), "掉到 40% 仍算同一场景");
    }

    /// 冻结只发生一个窗口：量级持平后必须恢复迭代，否则 λ 会永远停在旧值
    #[test]
    fn small_window_freezes_only_one_round() {
        let mut prev = 900usize;
        let mut n = 20usize;
        assert!(too_small(n, prev), "900 → 20 是前台退出");
        prev = n; // 第二窗口同样 20 条
        assert!(too_small(n, prev), "20 条低于绝对下限，继续冻结");
        // 前台回来
        n = 320;
        assert!(!too_small(n, prev), "样本回升后必须恢复");
    }

    /// 整条路径：样本低于门槛的窗口必须报「样本不足」且不递 hint，
    /// 否则裁决层会拿旧 λ 生成一批假的「超出规则集合」
    #[test]
    fn tiny_window_publishes_sample_shortage() {
        let _g = globals();
        clear();
        let mut topo = CpuTopology::empty();
        topo.all_tiers = vec![
            {
                let mut s = CpuSet::new();
                for c in 0..4 {
                    s.set(c);
                }
                s
            },
            {
                let mut s = CpuSet::new();
                for c in 4..7 {
                    s.set(c);
                }
                s
            },
            {
                let mut s = CpuSet::new();
                s.set(7);
                s
            },
        ];
        if build_tiers(&topo).len() < 2 {
            return; // 容器里读不到在线核时退化，跳过
        }
        // 门槛下一条：39 条（旧门槛 64 会冻结）现在够用，所以这里必须取
        // MIN_SAMPLES 以下，否则测的就不是「样本不足」这条路径了
        let n = MIN_SAMPLES - 1;
        let samples: Vec<Sample> = (0..n)
            .map(|i| Sample {
                tid: 1000 + i as i32,
                pkg: "com.a".into(),
                comm: "surfaceflinger".into(),
                inst: 100,
                cycles: 200,
                misses: Some(1),
                cpu_ns: None,
                window_ms: 5_000,
                cpu: None,
            })
            .collect();
        update(&samples, &topo, &HashMap::new());
        let plan = snapshot().expect("应发布计划");
        assert_eq!(plan.state, "样本不足");
        assert_eq!(plan.threads, n);
        assert!(plan.picks.is_empty(), "冻结时不给建议");
        assert!(hint(1000).is_none(), "hint 必须清空");
        clear();
    }

    /// 全部线程都被规则/降档固定：λ 无处可推，必须冻结而不是空转
    ///
    /// 旧行为下这些线程按 softmax 摊进份额，s 永远追不上 rho（固定线程不
    /// 服从概率），日志长期停在「收敛中 + 误差 20%」，看起来像模型失灵
    #[test]
    fn all_fixed_threads_freeze_lambda() {
        let _g = globals();
        clear();
        let mut topo = CpuTopology::empty();
        topo.all_tiers = vec![
            tier_set(&[0, 1, 2, 3]),
            tier_set(&[4, 5, 6]),
            tier_set(&[7]),
        ];
        let tiers = build_tiers(&topo);
        if tiers.len() < 2 {
            return; // 容器里读不到在线核时退化，跳过
        }
        let before = vec![0.52, 1.07, 1.44];
        let mut lm = solver(tiers.clone());
        lm.lambda = before.clone();
        lm.rounds = 4;
        *lock_ignore_poison(&LAMBDA) = Some(lm);
        *lock_ignore_poison(&PLAN) = Some(LambdaPlan {
            state: "收敛中",
            tiers: tiers.clone(),
            threads: 0,
            ..Default::default()
        });

        let n = 12;
        let samples: Vec<Sample> = (0..n)
            .map(|i| Sample {
                tid: 2_000_000 + i as i32,
                pkg: "com.a".into(),
                comm: "RenderThread".into(),
                inst: 100,
                cycles: 200,
                misses: Some(1),
                cpu_ns: None,
                window_ms: 5_000,
                cpu: None,
            })
            .collect();
        // 全部固定在小核层：这就是「规则只准一层」的极端情形
        let pinned: HashMap<i32, CpuSet> =
            samples.iter().map(|s| (s.tid, tiers[0].cpus)).collect();

        update(&samples, &topo, &pinned);

        let plan = snapshot().expect("应发布计划");
        assert_eq!(plan.state, "全被固定");
        assert_eq!(plan.fixed, n);
        assert_eq!(plan.threads, n);
        assert!(plan.picks.is_empty(), "没有自由线程就没有建议");
        assert!(
            plan.log_text().contains("固定 12"),
            "日志要写清固定了几条：{}",
            plan.log_text()
        );
        {
            let lam = lock_ignore_poison(&LAMBDA);
            let kept = lam.as_ref().expect("λ 不能丢");
            assert_eq!(kept.lambda, before, "没有自由线程时 λ 必须原地不动");
            assert_eq!(kept.rounds, 4, "不该记成推进了一轮");
        }
        assert!(hint(2_000_000).is_none(), "固定线程不发建议");
        clear();
    }

    /// 部分固定时日志要标出固定条数，否则「40 线程」与只按 32 条算的
    /// 份额永远对不上，读者会以为统计坏了
    #[test]
    fn plan_text_reports_fixed_count() {
        let plan = LambdaPlan {
            state: "收敛中",
            tiers: vec![tier(&[0, 1], 512.0, 0.5), tier(&[2, 3], 512.0, 0.5)],
            lambda: vec![1.0, 1.0],
            share: vec![0.5, 0.5],
            err: 0.2,
            gamma: 1.0,
            threads: 40,
            fixed: 8,
            ..Default::default()
        };
        let line = plan.log_text();
        assert!(line.contains("40 线程（固定 8）"), "{line}");
        // 没有固定线程时不加括号，避免给常态日志添噪音
        let plain = LambdaPlan {
            fixed: 0,
            ..plan.clone()
        };
        assert!(plain.log_text().contains("40 线程 ｜"), "{}", plain.log_text());
    }

    /// 全被固定时不报分配与误差：那两个数只反映「被规则按住了多少核」，
    /// 写出来会被读成模型算错（真机日志里是「分配 100/0/0% ｜ 误差 100%」）
    #[test]
    fn all_fixed_hides_share_and_error() {
        let plan = LambdaPlan {
            state: "全被固定",
            tiers: vec![tier(&[0, 1], 512.0, 0.5), tier(&[2, 3], 512.0, 0.5)],
            lambda: vec![1.0, 1.0],
            share: vec![1.0, 0.0],
            err: 1.0,
            gamma: 1.0,
            threads: 40,
            fixed: 40,
            ..Default::default()
        };
        let line = plan.log_text();
        assert!(line.contains("分配 —"), "{line}");
        assert!(line.contains("误差 —"), "{line}");
        assert!(!line.contains("100.0%"), "{line}");
    }

    /// 门槛卡在 MIN_SAMPLES 上，且骤降仍然冻结
    #[test]
    fn sample_floor_admits_typical_window() {
        assert!(too_small(MIN_SAMPLES - 1, 0), "门槛下一条必须冻结");
        assert!(!too_small(MIN_SAMPLES, 0));
        assert!(!too_small(39, 0), "39 条是真机常态，不该再永久冻结");
        // 35 条本身够门槛，但从 120 骤降（不足三成）：仍按换场景处理
        assert!(too_small(35, 120));
    }

    /// 空窗口只撤建议，不重置学习成果：λ 与轮次必须原样留着
    #[test]
    fn empty_window_keeps_learned_lambda() {
        let _g = globals();
        clear();
        let mut topo = CpuTopology::empty();
        topo.all_tiers = vec![
            tier_set(&[0, 1, 2, 3]),
            tier_set(&[4, 5, 6]),
            tier_set(&[7]),
        ];
        if build_tiers(&topo).len() < 2 {
            return; // 容器里读不到在线核时退化，跳过
        }
        let tiers = build_tiers(&topo);
        let mut lm = solver(tiers.clone());
        lm.lambda = vec![0.72, 1.31, 0.94];
        lm.rounds = 9;
        lm.stable = 2;
        *lock_ignore_poison(&LAMBDA) = Some(lm);
        *lock_ignore_poison(&PLAN) = Some(LambdaPlan {
            state: "收敛中",
            tiers: tiers.clone(),
            lambda: vec![0.72, 1.31, 0.94],
            share: vec![0.4, 0.4, 0.2],
            err: 0.3,
            threads: 40,
            ..Default::default()
        });
        *lock_ignore_poison(&HINTS) = Some(HashMap::new());

        update(&[], &topo, &HashMap::new());

        // guard 必须在 `clear()` 之前释放：std Mutex 不可重入，同一个线程
        // 二次加锁会直接挂住（第一次跑测试就是这么卡了十几分钟）
        {
            let lam = lock_ignore_poison(&LAMBDA);
            let kept = lam.as_ref().expect("λ 不能被空窗口清掉");
            assert_eq!(kept.lambda, vec![0.72, 1.31, 0.94], "学到的 λ 必须保留");
            assert_eq!(kept.rounds, 9, "轮次跟着 λ 一起保留");
        }
        assert!(lock_ignore_poison(&HINTS).is_none(), "过期建议必须撤掉");
        let p = snapshot().expect("计划保留，供面板说明状态");
        assert_eq!(p.state, "无活跃线程");
        assert!(p.share.is_empty(), "不展示上一窗口的份额");
        assert_eq!(p.threads, 0);
        assert_eq!(p.err, 0.0, "空窗口不能留着上一窗的误差");
        let line = p.log_text();
        assert!(
            line.contains("误差 —"),
            "0 线程时误差必须显示 —，实际：{line}"
        );
        clear();
    }

    /// 日志要能直接回答「这一窗口到底几条线程」，否则门槛是否合适无从判断
    #[test]
    fn log_text_reports_sample_count() {
        let p = LambdaPlan {
            state: "收敛中",
            tiers: vec![tier(&[0, 1], 512.0, 0.5), tier(&[2, 3], 512.0, 0.5)],
            lambda: vec![1.0, 1.0],
            share: vec![0.5, 0.5],
            err: 0.3,
            threads: 37,
            ..Default::default()
        };
        assert!(p.log_text().contains("37 线程"), "{}", p.log_text());
    }

    /// 真机常态窗口（40 条活跃线程）连续推进，λ 必须真的动起来并进入采纳线。
    /// 这是「λmod 为什么不落地」的回归：门槛过高、空窗口重置、滞回不足，
    /// 任何一环坏掉都会退回「λ 恒 1.0、误差不降」
    #[test]
    fn typical_windows_converge() {
        let _g = globals();
        clear();
        let mut topo = CpuTopology::empty();
        topo.all_tiers = vec![
            tier_set(&[0, 1, 2, 3]),
            tier_set(&[4, 5, 6]),
            tier_set(&[7]),
        ];
        if build_tiers(&topo).len() < 2 {
            return; // 容器里读不到在线核时退化，跳过
        }
        let samples: Vec<Sample> = (0..40)
            .map(|i| Sample {
                tid: 3000 + i,
                pkg: "com.game".into(),
                comm: format!("w{i}"),
                inst: 1_000,
                cycles: 3_000,
                misses: Some(20),
                cpu_ns: None,
                window_ms: 5_000,
                cpu: None,
            })
            .collect();
        update(&samples, &topo, &HashMap::new());
        let first = snapshot().expect("首窗应发布计划").err;
        let mut best = first;
        for _ in 0..60 {
            update(&samples, &topo, &HashMap::new());
            best = best.min(snapshot().expect("计划").err);
        }
        assert!(
            best <= crate::arbiter::CONVERGED_ERR,
            "40 条连续 60 窗仍未进采纳线：最好 {:.1}%，首窗 {:.1}%",
            best * 100.0,
            first * 100.0
        );
        let p = snapshot().unwrap();
        assert!(
            p.lambda.iter().any(|&v| (v - 1.0).abs() > 0.02),
            "λ 必须真的被推动：{:?}",
            p.lambda
        );
        clear();
    }

    /// 容量为 0 的层不能分到概率：分到了就会被 pick_tier 选中，
    /// 而那一层没有规则可达，线程一到就绑不上（N14）
    #[test]
    fn unreachable_tier_gets_no_probability() {
        let lm = solver(vec![
            tier(&[0, 1], 256.0, 0.57),
            tier(&[2, 3], 256.0, 0.43),
            tier(&[7], 256.0, 0.0),
        ]);
        let (_w, probs, best) = lm.thread_w(&[1.0, 1.0, 1.0], 1.0, 1.0, 1.0);
        assert_eq!(probs[2], 0.0, "rho=0 的层概率必须为 0：{probs:?}");
        assert!(
            (probs.iter().sum::<f64>() - 1.0).abs() < 1e-9,
            "可达层要重新归一：{probs:?}"
        );
        assert!(best < 2, "最优层不能落在不可达层：{best}");
    }

    /// 全不可达时退回均匀，不能把概率全清零后除以 0
    #[test]
    fn all_unreachable_falls_back_to_uniform() {
        let lm = solver(vec![
            tier(&[0, 1], 256.0, 0.0),
            tier(&[2, 3], 256.0, 0.0),
        ]);
        let (_w, probs, _best) = lm.thread_w(&[1.0, 1.0], 1.0, 1.0, 1.0);
        assert!((probs[0] - 0.5).abs() < 1e-9, "{probs:?}");
        assert!((probs[1] - 0.5).abs() < 1e-9, "{probs:?}");
    }

    fn tier_set(cpus: &[usize]) -> CpuSet {
        let mut s = CpuSet::new();
        for &c in cpus {
            s.set(c);
        }
        s
    }
}
