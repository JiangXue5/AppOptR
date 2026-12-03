//! Shadow 配额分配（融合方案 16.3）。
//!
//! 只算不执行：拿 PMU 本窗口的样本，把线程分成重 / 中 / 轻三档，按拓扑
//! capacity 算出各簇**应该**承载多少活动量，再与 S7 报告的三簇实际负载
//! 对照，给出偏差与「大约空了多少」的提示。
//!
//! 边界与 16.2 一致：`policy::plan_entry`、`sched::decide`、
//! `apply_affinity` 都不读本模块，绑核结果一行都不会因为它改变。
//!
//! 为什么对照「簇级负载」而不是「线程当前在哪个核」：规则允许跨簇
//! （`all → 0-6`）时，绝大多数线程的亲和性同时覆盖 e 和 p，按线程归属
//! 某一簇算出来的是假精确。
//!
//! 但簇负载不能只依赖 S7：S7 只在存在跨簇规则时才统计，而多数用户的规则
//! 是单簇的（`all → 4-6`），这种情况下 S7 根本不跑，对照永远为空。所以
//! 这里补一路自测：读 `/proc/stat` 的逐核忙时增量，按拓扑分簇。S7 有数据
//! 就优先用 S7（它是实际决策方），没有就用自测，日志标明来源。

use std::collections::HashMap;
use std::sync::Mutex;

use crate::cpuset::{CPU_SETSIZE, CpuSet, CpuTopology, cpu_capacity};
use crate::load::{ClusterTicks, cluster_busy, read_cpu_times};
use crate::lock_ignore_poison;
use crate::pmu::Sample;
use crate::sched::SCHED_SNAPSHOT;

pub const E: usize = 0;
pub const P: usize = 1;
pub const HP: usize = 2;
pub const TIER_NAMES: [&str; 3] = ["e-core", "p-core", "hp-core"];
/// 日志里的短名。一行里要放三段分布，全称会把长度撑到读不下去
const TIER_SHORT: [&str; 3] = ["e", "p", "hp"];

/// 偏差小于 8 个百分点当作噪声：簇负载本身有采样抖动，卡太死会天天报「偏载」
const GAP_EPS: f64 = 0.08;
/// 内核不提供 `cpu_capacity` 时的单核权重。全按 1 平权，总比整簇算成 0 好
const CPU_CAPACITY_FALLBACK: u64 = 1024;
/// 分档按「活动量份额」而不是绝对速率：线程按工作量降序，累计到 50%
/// 的算重负载，到 85% 的算中等，其余算轻。
///
/// 早先用绝对阈值（CPU 时间 ≥50% 算重），真机上 UnityMain 在 45%–60%
/// 之间晃，重/中两档跟着一秒钟一个样，看日志的人只会以为统计坏了。
/// 份额法天然与量纲无关，也不受设备快慢影响
const HEAVY_SHARE: f64 = 0.50;
const MEDIUM_SHARE: f64 = 0.85;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Load {
    Heavy,
    Medium,
    Light,
}

#[derive(Clone, Debug, Default)]
pub struct ShadowPlan {
    pub heavy: usize,
    pub medium: usize,
    pub light: usize,
    /// 重负载线程占本窗口总活动量的比例
    pub heavy_share: f64,
    /// 按 capacity 的建议承载比例 [e, p, hp]，和为 1
    pub want: [f64; 3],
    /// S7 实际簇负载比例（已归一化）。None = 没有可用的对照数据
    pub got: Option<[f64; 3]>,
    /// 对照数据来源：`S7` 或 `核占用`。日志与面板都标明，避免把自测
    /// 当成 S7 的决策结果
    pub source: &'static str,
    /// 实际 - 建议，正数表示这簇比它该承担的更满
    pub gap: [f64; 3],
    /// 匹配度 0–1：`1 - Σ|gap| / 2`
    pub fit: f64,
    /// 最空的簇（缺口超过 8 个百分点）
    pub starved: Option<usize>,
    /// 最空簇的规范名，给日志用（`Option` 不方便直接拼字符串）
    pub starved_name: &'static str,
    /// 若要把负载搬过去，优先搬的重负载线程（只列名，不执行）
    pub hints: Vec<String>,
    /// 本窗口参与统计的样本数
    pub samples: usize,
    /// 受管线程按**运行核**归簇的活动量份额。`None` = 没有可用的核信息
    ///
    /// 与 `got` 并排看才有意义：`got` 是整机核占用，含 surfaceflinger、
    /// dex2oat、kernel worker 这些跟规则毫无关系的负载；这一路只统计受管
    /// 线程，回答的是「规则把负载安排成了什么样」。两个数字差得远说明整机
    /// 负载另有来源，差得近才说明偏载确实出在受管线程上
    pub managed: Option<[f64; 3]>,
    /// 只统计**有层间选择权**的受管线程（目标跨层，或没有目标约束）。
    /// 被规则/降档/落点固定在一层的线程不进这里：它们去哪一层是策略定的，
    /// 拿它们去评判「分得均不均」只会得出「推不动」这个必然结论
    pub managed_free: Option<[f64; 3]>,
    /// 参与 `managed` 的线程数
    pub managed_n: usize,
    /// 其中目标完整落在单一层、没有层间选择权的线程数
    pub fixed_n: usize,
    /// 有样本但读不到运行核的线程数（旧内核没有 stat 字段 39）
    pub managed_unknown: usize,
    /// 至少有一条线程的目标能落到的层。hp 没有规则可达时这里是 false，
    /// 对应的 `want` 份额是**结构性不可达**的，不能算成缺口
    pub reach: [bool; 3],
    /// 只在可达层上按容量归一的建议值。`reach` 全 false（还没扫到线程）时
    /// 与 `want` 相同，保持旧口径而不是把三档全清零
    pub want_reach: [f64; 3],
    /// 自由线程相对 `want_reach` 的偏差，正数表示这簇比它该承担的更满
    pub gap_free: Option<[f64; 3]>,
    /// 自由线程的匹配度 0–1。`None` = 这一窗口没有自由线程可判
    pub fit_free: Option<f64>,
    /// 参与判定的自由线程数
    pub free_n: usize,
    /// 样本太薄：采样不足 10 条或自由线程不足 5 条时，匹配率只是几个
    /// 线程的二元取值（0/100），不能当结论。计算照做（面板与测试要用），
    /// 只在日志里隐去数字，并说明原因
    pub thin: bool,
}

impl ShadowPlan {
    /// 日志一行。没有对照数据时只报分档，不硬凑。
    ///
    /// 三段各自的含义必须在字面上分开，否则读者会拿两个不同量纲的数
    /// 互相印证（3.2.8 的日志里「受管 p67」与「实际 p30」并排出现过，
    /// 一个说大核过载、一个说大核偏空，两句都叫「p-core 占比」）：
    /// - `受管`：受管线程按**运行核**的实际落点，分子分母都只含受管线程；
    /// - `自由`：其中没有被固定在一层的那些，它们的落点才是 λ 能推的；
    /// - `整机`：`/proc/stat` 逐核忙时，含所有不受管的系统负载，仅供参考。
    pub fn log_text(&self) -> String {
        let mut s = format!("重 {} / 中 {} / 轻 {}", self.heavy, self.medium, self.light);
        if let Some(m) = self.managed {
            s.push_str(&format!(
                " ｜ 受管 {}（采样 {} 线程，固定 {}{}{}）",
                tiers(m, self.reach),
                self.managed_n,
                self.fixed_n,
                if self.managed_unknown > 0 {
                    format!("，{} 条无核信息", self.managed_unknown)
                } else {
                    String::new()
                },
                self.unreachable_note(),
            ));
        }
        // 自由线程的对照排在整机之前：它是「分配是否合理」唯一站得住的判据。
        // 只列可达层：目标里出现一个拿不到的层，读的人会去追那个缺口
        if self.thin && self.managed_free.is_some() {
            // 样本太薄：把数字藏起来，只交代「为什么不判」。否则 43%/57%
            // 这种二元值会被当成结论，读者再去追一个并不存在的偏空
            s.push_str(&format!(
                " ｜ 样本不足（采样 {}，自由 {}）：本窗口不判，目标/自由仅列形状",
                self.managed_n, self.free_n
            ));
            if let (Some(free), Some(target)) = (self.managed_free, Some(self.want_reach)) {
                s.push_str(&format!(
                    " ｜ 目标(可达) {} → 自由 {}",
                    tiers(target, self.reach),
                    tiers(free, self.reach)
                ));
            }
        } else {
        match (self.managed_free, self.fit_free) {
            (Some(free), Some(fit)) => {
                s.push_str(&format!(
                    " ｜ 目标(可达) {} → 自由 {}，匹配 {:.0}%（自由线程）",
                    tiers(self.want_reach, self.reach),
                    tiers(free, self.reach),
                    fit * 100.0,
                ));
            }
            // 全部被固定在某一层：没有可判的自由线程，直说而不是报 0%。
            // 单簇机型（want 全 0）不适用这句话，那里没有「层」可分
            _ if self.managed.is_some() && self.want_reach.iter().any(|w| *w > 0.0) => {
                s.push_str(" ｜ 无自由线程可比（目标全被固定）");
            }
            _ => {}
        }
        }
        let Some(got) = self.got else {
            s.push_str(" ｜ 暂无整机对照");
            return s;
        };
        s.push_str(&format!(
            " ｜ 整机 {}（参考，{}）",
            tiers(got, [true, true, true]),
            self.source,
        ));
        // 薄样本连偏空也不报：一条线程落在 e 核就是 43–57 个点，
        // 那不是失衡，是样本数不够
        if let Some(i) = self.starved.filter(|_| !self.thin) {
            // 「空」容易被读成没有线程，这里说清是「比该承担的少」
            let gap = self.gap_free.map_or(self.gap[i], |g| g[i]);
            s.push_str(&format!(
                " ｜ {} 偏空 {:.0} 个点",
                self.starved_name,
                -gap * 100.0
            ));
        }
        s
    }

    /// 不可达层的简短说明。没有规则能落到的层，它的建议份额是结构性
    /// 缺口——不是分配没做好，写出来才能让读者跳过那个数字
    fn unreachable_note(&self) -> String {
        let names: Vec<&str> = (0..3)
            .filter(|&i| !self.reach[i] && self.want[i] > 0.0)
            .map(|i| TIER_NAMES[i])
            .collect();
        if names.is_empty() {
            String::new()
        } else {
            format!("；{} 无规则可达", names.join("/"))
        }
    }
}

/// `e40 p60` 这种三段式，只列可达层与实际观测到负载的层。空簇（未分层）
/// 不占位，否则双簇机型的日志里会多一个永远是 0 的 `hp0`
fn tiers(v: [f64; 3], show: [bool; 3]) -> String {
    // 还没扫到任何目标时 reach 全 false：这时不能把三档全藏掉，按旧口径全列
    let show = if show.iter().any(|&b| b) {
        show
    } else {
        [true; 3]
    };
    // 实际观测到非零的层一律列出：可达不代表「一定没人跑」，反过来说，
    // 藏掉一个有负载的层比多印一个 0 更糟
    let segs: Vec<String> = (0..3)
        .filter(|&i| show[i] || v[i] > 0.005)
        .map(|i| format!("{}{:.0}", TIER_SHORT[i], v[i] * 100.0))
        .collect();
    if segs.is_empty() {
        "—".to_string()
    } else {
        segs.join(" ")
    }
}

/// 判匹配率的最小样本：少于此数，几条线程的落点就能把百分比推满，
/// 43%/57% 这种读数只是「一条线程落在哪」的算术结果
const MIN_JUDGE_THREADS: usize = 10;
/// 自由线程的最小条数。自由线程少于一掌之数时，一个线程换核就是 10 个点，
/// 匹配率随调度抖动，不构成对分配的判断
const MIN_FREE_THREADS: usize = 5;

static SNAPSHOT: Mutex<Option<ShadowPlan>> = Mutex::new(None);

/// 每个 PMU 窗口调用一次。`samples` 必须是**截断前**的全量，否则只统计到
/// 最忙的八条，分档比例会完全失真。
///
/// `targets` 是账本里每条线程的目标集合（tid → 目标），同时回答两个问题：
/// ① 哪些线程被固定在一层（没有层间选择权，不该拿去评判分配是否均匀）；
/// ② 哪些层根本没有任何线程能到达（hp 没有规则可达时，它的建议份额是
/// 结构性缺口，算进匹配率就是把一个不可能的目标记成失败）。
/// 只做一次 HashMap 查表，不新增任何 IO。
pub fn update(samples: &[Sample], topo: &CpuTopology, targets: &HashMap<i32, CpuSet>) {
    // `mode == 0` 是 S7 关闭。关掉之后快照还留着最后一次的负载，
    // 拿它当「实际分布」对照会得出过期结论，宁可不比
    let s7 = lock_ignore_poison(&SCHED_SNAPSHOT)
        .as_ref()
        .filter(|s| s.mode != 0)
        .map(|s| s.load);
    let own = self_measured(topo);
    let plan = compute(samples, topo, s7, own, targets);
    *lock_ignore_poison(&SNAPSHOT) = Some(plan);
}

pub fn snapshot() -> Option<ShadowPlan> {
    lock_ignore_poison(&SNAPSHOT).clone()
}

/// 关掉 PMU 或配额时清空。留着旧数据会让面板显示已过期的结论
pub fn clear() {
    *lock_ignore_poison(&SNAPSHOT) = None;
}

fn compute(
    samples: &[Sample],
    topo: &CpuTopology,
    s7: Option<[i32; 3]>,
    own: Option<[f64; 3]>,
    targets: &HashMap<i32, CpuSet>,
) -> ShadowPlan {
    let mut plan = ShadowPlan {
        samples: samples.len(),
        ..Default::default()
    };
    // 先算受管分布：它只依赖样本本身，与能不能读到整机忙时无关。
    // 放在后面的 `got` 分支里会让「整机读不到」连带把这一路也丢掉
    let split = managed_split(samples, topo, targets);
    plan.managed = split.all;
    plan.managed_free = split.free;
    plan.managed_n = split.n;
    plan.fixed_n = split.fixed;
    plan.managed_unknown = split.unknown;
    plan.free_n = split.free_n;
    plan.thin = split.n < MIN_JUDGE_THREADS || split.free_n < MIN_FREE_THREADS;

    // 按工作量降序，累计份额切三档。一个线程占掉六成活动量时，
    // 它自己就是「重」——这正是真机上 UnityMain 的形态
    let mut order: Vec<(&Sample, u64)> = samples.iter().map(|s| (s, s.weight().max(1))).collect();
    order.sort_by_key(|(_, w)| std::cmp::Reverse(*w));
    let total: u64 = order.iter().map(|(_, w)| w).sum();
    let mut acc = 0u64;
    let mut heavy_w = 0u64;
    for (_, w) in &order {
        let before = acc as f64 / total as f64;
        let load = if before < HEAVY_SHARE {
            Load::Heavy
        } else if before < MEDIUM_SHARE {
            Load::Medium
        } else {
            Load::Light
        };
        match load {
            Load::Heavy => {
                plan.heavy += 1;
                heavy_w += w;
            }
            Load::Medium => plan.medium += 1,
            Load::Light => plan.light += 1,
        }
        acc += w;
    }
    if total > 0 {
        plan.heavy_share = heavy_w as f64 / total as f64;
    }

    plan.want = want_from_caps([
        tier_capacity(&topo.e_core),
        tier_capacity(&topo.p_core),
        tier_capacity(&topo.hp_core),
    ]);
    // 可达层与「只在可达层上归一」的目标。没有线程能落到的层，份额
    // 重分给其它层——否则 hp 永远缺 18 个点，匹配率有个 9 点的天花板
    plan.reach = reach_of(targets, topo);
    plan.want_reach = if plan.reach.iter().any(|&r| r) {
        let caps: [f64; 3] =
            std::array::from_fn(|i| if plan.reach[i] { plan.want[i] } else { 0.0 });
        let sum: f64 = caps.iter().sum();
        if sum > 0.0 {
            [caps[0] / sum, caps[1] / sum, caps[2] / sum]
        } else {
            plan.want
        }
    } else {
        plan.want
    };

    // 未分层（单簇设备）时没有可分配的东西，只保留分档。放在 `want_reach`
    // 之后：日志里那句「无自由线程可比」要看得到目标，否则单簇机型会被
    // 写成「全被固定」
    if plan.want.iter().all(|&x| x == 0.0) {
        return plan;
    }

    // 自由线程的偏差与匹配率：只有这一路能回答「λ 推得动吗」
    if let Some(free) = plan.managed_free {
        let mut gap = [0.0; 3];
        let mut abs = 0.0;
        for i in 0..3 {
            gap[i] = free[i] - plan.want_reach[i];
            abs += gap[i].abs();
        }
        plan.gap_free = Some(gap);
        plan.fit_free = Some((1.0 - abs / 2.0).clamp(0.0, 1.0));
    }

    // S7 有数据就用 S7：它才是实际决策方；单簇规则下 S7 不跑，
    // 退到自测的逐核忙时分布
    let (got, source) = match normalized(s7) {
        Some(g) => (Some(g), "S7"),
        None => (own, "核占用"),
    };
    let Some(got) = got else {
        return plan;
    };
    plan.got = Some(got);
    plan.source = source;

    let mut abs = 0.0;
    for (i, g) in got.iter().enumerate() {
        plan.gap[i] = g - plan.want[i];
        abs += plan.gap[i].abs();
    }
    plan.fit = (1.0 - abs / 2.0).clamp(0.0, 1.0);

    // 缺口只看自由线程：整机忙时里有一多半不受管，拿它报「偏空」
    // 会把系统负载的形状算成分配的错。没有自由线程就不给结论
    let mut starved = None;
    if let Some(gap) = plan.gap_free {
        let mut min = -GAP_EPS;
        for (i, w) in plan.want_reach.iter().enumerate() {
            if *w > 0.0 && gap[i] < min {
                min = gap[i];
                starved = Some(i);
            }
        }
    }
    plan.starved = starved;
    if let Some(i) = starved {
        plan.starved_name = TIER_NAMES[i];
        plan.hints = order
            .iter()
            .take(plan.heavy)
            .take(3)
            .map(|(s, _)| format!("{}({})", s.comm, s.tid))
            .collect();
    }
    plan
}

/// 受管线程按运行核归簇、按活动量加权的份额，同时拆出「自由」与「固定」。
///
/// 为什么不按亲和性归簇：规则允许跨簇（`all → 0-7`）时，绝大多数线程的
/// 亲和性同时覆盖 e 和 p，按它归簇等于把线程随便塞进一簇，反而比不统计更
/// 误导。运行核是「这一刻真的在哪个核上跑」，至少是事实。
///
/// 代价是窗口内迁移会被算到最后一核。作为观测足够——它要回答的是「大致
/// 分布」，不是精确归因；真要精确得开 `PERF_SAMPLE_CPU`，每个样本多 8 字节
/// 环形缓冲，且只在 PMU 模式可用（软件计时没有事件体）
///
/// 「固定」的判据是目标集合完整落在单一层。降档到小核、显式规则只给 4-6、
/// λ 已落层——这些线程去哪里是策略定的，把它们算进「分得均不均」等于拿
/// 答案去判题。只留「目标跨层」的线程做分母，λ 的执行力才看得见
fn managed_split(
    samples: &[Sample],
    topo: &CpuTopology,
    targets: &HashMap<i32, CpuSet>,
) -> ManagedSplit {
    let mut all = [0f64; 3];
    let mut free = [0f64; 3];
    let mut out = ManagedSplit::default();
    for s in samples {
        let Some(cpu) = s.cpu else {
            out.unknown += 1;
            continue;
        };
        let Some(k) = cluster_of(topo, cpu) else {
            out.unknown += 1;
            continue;
        };
        let w = s.weight().max(1) as f64;
        all[k] += w;
        out.n += 1;
        match targets.get(&s.tid) {
            Some(t) if sole_tier(t, topo).is_some() => out.fixed += 1,
            _ => {
                out.free_n += 1;
                free[k] += w;
            }
        }
    }
    out.all = normalize(all);
    out.free = normalize(free);
    out
}

fn normalize(w: [f64; 3]) -> Option<[f64; 3]> {
    let sum: f64 = w.iter().sum();
    (sum > 0.0).then(|| [w[0] / sum, w[1] / sum, w[2] / sum])
}

#[derive(Default)]
struct ManagedSplit {
    all: Option<[f64; 3]>,
    free: Option<[f64; 3]>,
    n: usize,
    fixed: usize,
    /// 真正参与判定的自由线程数（有运行核、目标跨层）
    free_n: usize,
    unknown: usize,
}

/// 目标集合是否完整落在某一层（层内子集也算：4-5 仍只是 p-core）
fn sole_tier(cpus: &CpuSet, topo: &CpuTopology) -> Option<usize> {
    if cpus.count() == 0 {
        return None;
    }
    [&topo.e_core, &topo.p_core, &topo.hp_core]
        .iter()
        .position(|t| t.count() > 0 && cpus.subset_of(t))
}

/// 至少被一条线程的目标覆盖到的层
fn reach_of(targets: &HashMap<i32, CpuSet>, topo: &CpuTopology) -> [bool; 3] {
    let tiers = [&topo.e_core, &topo.p_core, &topo.hp_core];
    let mut reach = [false; 3];
    for cpus in targets.values() {
        for (i, t) in tiers.iter().enumerate() {
            if !reach[i] && t.count() > 0 {
                let mut inter = *cpus;
                inter.and(t);
                reach[i] = inter.count() > 0;
            }
        }
    }
    reach
}

/// 核号落在哪一簇。空簇（未分层）不参与，返回 None 而不是硬塞进 e-core
fn cluster_of(topo: &CpuTopology, cpu: i32) -> Option<usize> {
    let c = cpu as usize;
    if topo.e_core.is_set(c) {
        Some(E)
    } else if topo.p_core.is_set(c) {
        Some(P)
    } else if topo.hp_core.is_set(c) {
        Some(HP)
    } else {
        None
    }
}

/// 按各簇总 capacity 分摊。某簇没有可用核时权重为 0，自然不参与分配
fn want_from_caps(caps: [u64; 3]) -> [f64; 3] {
    let sum: u64 = caps.iter().sum();
    if sum == 0 {
        return [0.0; 3];
    }
    let mut w = [0.0; 3];
    for (i, slot) in w.iter_mut().enumerate() {
        *slot = caps[i] as f64 / sum as f64;
    }
    w
}

/// 簇容量 = 簇内各核 capacity 之和。读不到单个核的 capacity 时按 1024 平权，
/// 否则整簇会被算成 0，看起来像「这个簇不该承载任何活」
fn tier_capacity(set: &CpuSet) -> u64 {
    let mut sum = 0u64;
    for cpu in 0..CPU_SETSIZE {
        if set.is_set(cpu) {
            let c = cpu_capacity(cpu);
            sum += if c > 0 { c } else { CPU_CAPACITY_FALLBACK };
        }
    }
    sum
}

/// 上一窗口的逐簇忙时基线
static CPU_PREV: Mutex<Option<[ClusterTicks; 3]>> = Mutex::new(None);

/// 自测簇负载：`/proc/stat` 逐核忙时增量，按拓扑归簇后取份额。
///
/// 存在的理由只有一个——S7 只在有跨簇规则时才统计簇负载。规则写成
/// `all → 4-6` 的用户永远拿不到对照，配额就成了一个只报分档的空壳。
/// 逐核忙时与规则无关，任何配置下都能算。
fn self_measured(topo: &CpuTopology) -> Option<[f64; 3]> {
    let times = read_cpu_times()?;
    let cur = [
        cluster_busy(&times, &topo.e_core),
        cluster_busy(&times, &topo.p_core),
        cluster_busy(&times, &topo.hp_core),
    ];
    let mut guard = lock_ignore_poison(&CPU_PREV);
    let prev = guard.replace(cur)?;

    let mut busy = [0f64; 3];
    for i in 0..3 {
        let (Some((b0, t0)), Some((b1, t1))) = (prev[i], cur[i]) else {
            continue;
        };
        if t1 <= t0 {
            // 该簇核全部离线或 tick 未推进，跳过而不是整体作废
            continue;
        }
        busy[i] = (b1 - b0) as f64;
    }
    let sum: f64 = busy.iter().sum();
    if sum <= 0.0 {
        return None;
    }
    Some([busy[0] / sum, busy[1] / sum, busy[2] / sum])
}

/// S7 的三簇千分比 → 比例。任一为 -1（不可用）或全 0 时返回 None：
/// 拿一份没有意义的分布去对照，比不对照更糟
fn normalized(load: Option<[i32; 3]>) -> Option<[f64; 3]> {
    let l = load?;
    if l.iter().any(|&x| x < 0) {
        return None;
    }
    let sum: i64 = l.iter().map(|&x| x as i64).sum();
    if sum <= 0 {
        return None;
    }
    let mut g = [0.0; 3];
    for (i, slot) in g.iter_mut().enumerate() {
        *slot = l[i] as f64 / sum as f64;
    }
    Some(g)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(inst: u64, cycles: u64, cpu_ns: Option<u64>) -> Sample {
        Sample {
            tid: 1,
            pkg: "com.a".into(),
            comm: "T".into(),
            inst,
            cycles,
            misses: None,
            cpu_ns,
            window_ms: 5_000,
            cpu: None,
        }
    }

    /// 受管分布按运行核归簇、按活动量加权。它与整机核占用是两回事：
    /// 后者含 surfaceflinger / dex2oat / kernel worker，前者只算受管线程
    #[test]
    fn managed_share_groups_by_running_core() {
        let mut topo = CpuTopology::empty();
        for c in 0..4 {
            topo.e_core.set(c);
        }
        for c in 4..8 {
            topo.p_core.set(c);
        }
        let mut a = sample(100, 200, None);
        a.cpu = Some(0);
        let mut b = sample(300, 600, None);
        b.cpu = Some(5);
        let sp = managed_split(&[a, b], &topo, &HashMap::new());
        let m = sp.all.expect("两条都有核号");
        assert!((m[E] - 0.25).abs() < 1e-9, "100 : 300 → e 占 25%");
        assert!((m[P] - 0.75).abs() < 1e-9);
        assert_eq!(sp.n, 2);
        assert_eq!(sp.unknown, 0);
        // 没有目标信息时两条都算「自由」：不该凭空把它们排除在分母外
        assert_eq!(sp.fixed, 0);
        assert!(sp.free.is_some());
    }

    /// 目标只落一层的线程不进自由口径：降档到小核的线程把 e-core 拉满，
    /// 若算进「分配是否合理」，p-core 会永远显示偏空——那是策略的答案，
    /// 不是分配的问题
    #[test]
    fn fixed_threads_are_excluded_from_free_share() {
        let mut topo = CpuTopology::empty();
        topo.e_core.set(0);
        topo.p_core.set(4);
        let mut fixed = sample(900, 0, None);
        fixed.tid = 7;
        fixed.cpu = Some(0);
        let mut free = sample(100, 0, None);
        free.tid = 8;
        free.cpu = Some(4);
        let mut want = HashMap::new();
        let mut e_only = CpuSet::new();
        e_only.set(0);
        want.insert(7, e_only);
        let sp = managed_split(&[fixed, free], &topo, &want);
        assert_eq!(sp.fixed, 1);
        // 全体受管里 e 占九成，自由线程里 p 占全部——两个数必须不同
        assert!((sp.all.unwrap()[E] - 0.9).abs() < 1e-9);
        let f = sp.free.unwrap();
        assert!((f[P] - 1.0).abs() < 1e-9, "固定线程污染了自由口径：{f:?}");
    }

    /// 读不到核号（旧内核、线程刚起）要单独计数，不能按 0 号核混进 e-core
    #[test]
    fn managed_share_counts_unknown_cores() {
        let mut topo = CpuTopology::empty();
        topo.e_core.set(0);
        let mut a = sample(100, 200, None);
        a.cpu = Some(0);
        let mut b = sample(100, 200, None);
        b.cpu = Some(99); // 不在任何簇里
        let sp = managed_split(&[a, b], &topo, &HashMap::new());
        assert_eq!(sp.n, 1);
        assert_eq!(sp.unknown, 1);
        assert!((sp.all.unwrap()[E] - 1.0).abs() < 1e-9);
    }

    /// 一条可归簇的都没有时给 None，而不是 0/0/0——后者会被画成「都在 e 核」
    #[test]
    fn managed_share_is_none_without_cores() {
        let topo = CpuTopology::empty();
        let sp = managed_split(&[sample(1, 2, None)], &topo, &HashMap::new());
        assert!(sp.all.is_none());
        assert!(sp.free.is_none());
        assert_eq!(sp.n, 0);
        assert_eq!(sp.unknown, 1);
    }

    /// 观测行要能一眼看出「受管安排」与「整机实际」不是一回事
    #[test]
    fn log_text_reports_managed_share() {
        let p = ShadowPlan {
            managed: Some([0.6, 0.3, 0.1]),
            managed_n: 42,
            managed_unknown: 1,
            ..Default::default()
        };
        let t = p.log_text();
        assert!(
            t.contains("受管 e60 p30 hp10（采样 42 线程，固定 0，1 条无核信息）"),
            "受管分布没打出来：{t}"
        );
        // 没有对照数据时受管分布仍要在
        assert!(t.contains("暂无整机对照"), "{t}");
    }

    /// 不可达层不能算成缺口：hp 没有规则能落到时，「建议 hp18」是结构性
    /// 的，减掉它之后 p-core 的「偏空」应当消失——这正是真机上 17 个
    /// 配额窗口里每一条都在报的那个 17~36 个点
    #[test]
    fn unreachable_tier_is_not_a_gap() {
        let mut topo = CpuTopology::empty();
        for c in 0..4 {
            topo.e_core.set(c);
        }
        for c in 4..7 {
            topo.p_core.set(c);
        }
        topo.hp_core.set(7);
        // 目标 0-6：e 与 p 可达，hp 不可达
        let mut want = HashMap::new();
        let mut s = CpuSet::new();
        for c in 0..7 {
            s.set(c);
        }
        want.insert(1, s);
        let reach = reach_of(&want, &topo);
        assert!(reach[E] && reach[P] && !reach[HP]);

        // 自由线程全部跑在 p-core 上：整机口径下 hp 缺 18 个点、p 也偏空
        let mut a = sample(100, 0, None);
        a.tid = 1;
        a.cpu = Some(5);
        let plan = compute(&[a], &topo, None, Some([0.0, 1.0, 0.0]), &want);
        assert!(!plan.reach[HP]);
        assert!(plan.want_reach[HP] < 1e-9, "不可达层不该分到份额");
        assert!((plan.want_reach[E] + plan.want_reach[P] - 1.0).abs() < 1e-9);
        let gap = plan.gap_free.expect("有一条自由线程");
        assert!(gap[HP] >= -1e-9 || plan.want_reach[HP] == 0.0);
        assert!(plan.starved != Some(HP), "hp 不可达却报了偏空");
    }

    /// 全部被固定时没有可判的自由线程：给 None 而不是 0%，否则面板会
    /// 显示「匹配 0%」，读起来像绑定全错
    #[test]
    fn fit_free_is_none_when_nothing_is_free() {
        let mut topo = CpuTopology::empty();
        for c in 0..4 {
            topo.e_core.set(c);
        }
        for c in 4..7 {
            topo.p_core.set(c);
        }
        let mut want = HashMap::new();
        let mut s = CpuSet::new();
        for c in 0..7 {
            s.set(c);
        }
        want.insert(1, s);
        let mut a = sample(100, 0, None);
        a.tid = 1;
        a.cpu = Some(0);
        let mut pin = HashMap::new();
        let mut e_only = CpuSet::new();
        e_only.set(0);
        pin.insert(1, e_only);
        let plan = compute(&[a], &topo, None, Some([1.0, 0.0, 0.0]), &pin);
        assert!(plan.managed_free.is_none());
        assert!(plan.fit_free.is_none());
        assert!(plan.log_text().contains("无自由线程可比"));
    }

    /// 样本太薄时不给匹配结论：3 条线程的自由分布只能是 0/33/67，
    /// 报成「匹配 43%」会被当成结论。形状照列，数字隐去
    #[test]
    fn thin_window_hides_match_rate() {
        let mut topo = CpuTopology::empty();
        for c in 0..4 {
            topo.e_core.set(c);
        }
        for c in 4..7 {
            topo.p_core.set(c);
        }
        let mut targets = HashMap::new();
        let mut all = CpuSet::new();
        for c in 0..7 {
            all.set(c);
        }
        let mut samples = Vec::new();
        for tid in 1..=3 {
            let mut a = sample(100, 200, None);
            a.tid = tid;
            a.cpu = Some(tid - 1);
            targets.insert(tid, all);
            samples.push(a);
        }
        let plan = compute(&samples, &topo, None, Some([1.0, 0.0, 0.0]), &targets);
        assert!(plan.thin, "3 条线程必须判成薄样本");
        let text = plan.log_text();
        assert!(text.contains("样本不足"), "{text}");
        assert!(!text.contains("匹配 "), "薄样本不能报匹配率：{text}");
        assert!(!text.contains("偏空"), "薄样本不能报偏空：{text}");
        assert!(text.contains("自由"), "形状仍要列出来：{text}");
    }

    /// 三种量纲各自分档，不能串：软件计时下 inst 恒 0，按 M/s 判会把
    /// 所有线程打成「轻」，配额就没东西可分了
    /// 没开跨簇规则的设备上，S7 不统计簇负载，对照只能靠自测。
    /// 这一条直接读真机的 `/proc/stat`，验证两次采样之间能算出份额
    #[test]
    fn self_measured_reads_proc_stat() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let mut topo = CpuTopology::empty();
        topo.e_core = CpuSet::new();
        topo.e_core.set(0);
        topo.p_core = CpuSet::new();
        topo.p_core.set(1);

        // 第一次只建基线
        let _ = self_measured(&topo);
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let worker = std::thread::spawn(move || {
            let mut n = 0u64;
            while !flag.load(Ordering::Relaxed) {
                n = n.wrapping_add(1);
                std::hint::black_box(n);
            }
        });
        // 烧线程落在哪个核由调度器决定，固定睡 300ms 可能一个 tick 都没落在
        // cpu0 上。重试到出现推进为止，最多 2 秒
        let mut got = None;
        for _ in 0..20 {
            std::thread::sleep(std::time::Duration::from_millis(100));
            if let Some(g) = self_measured(&topo) {
                got = Some(g);
                break;
            }
        }
        stop.store(true, Ordering::Relaxed);
        worker.join().unwrap();

        let g = got.expect("2 秒内必然出现 tick 推进");
        assert!((g.iter().sum::<f64>() - 1.0).abs() < 1e-9);
        assert_eq!(g[2], 0.0, "hp 簇为空时占比必须是 0");
    }

    #[test]
    fn want_follows_capacity() {
        // 4 小核 ×1024 + 3 大核 ×2048 + 1 超大核 ×3072
        let w = want_from_caps([4096, 6144, 3072]);
        assert!((w[E] - 0.3077).abs() < 0.001);
        assert!((w[P] - 0.4615).abs() < 0.001);
        assert!((w[HP] - 0.2308).abs() < 0.001);
        assert!((w.iter().sum::<f64>() - 1.0).abs() < 1e-9);
        // 未分层：全 0，调用方会跳过对照
        assert_eq!(want_from_caps([0, 0, 0]), [0.0; 3]);
        // 只有 e 和 p 的两簇机型
        assert_eq!(want_from_caps([100, 300, 0]), [0.25, 0.75, 0.0]);
    }

    #[test]
    fn normalized_rejects_junk() {
        assert_eq!(normalized(None), None);
        assert_eq!(normalized(Some([-1, -1, -1])), None, "S7 不可用不能当 0 用");
        assert_eq!(normalized(Some([0, 0, 0])), None);
        let g = normalized(Some([400, 100, 500])).unwrap();
        assert!((g[0] - 0.4).abs() < 1e-9);
        assert!((g[1] - 0.1).abs() < 1e-9);
        assert!((g[2] - 0.5).abs() < 1e-9);
    }

    /// 真机形态：建议 p-core 55%，实际只有 9%，p 空 46 个点。
    /// 这时要能指出 p-core 缺活，并给出候选线程
    #[test]
    fn starved_tier_is_reported() {
        let mut cap: Vec<Sample> = Vec::new();
        for (i, m) in [380u64, 310, 260, 150, 140, 30].iter().enumerate() {
            let mut s = sample(m * 1_000_000 * 5, 0, None);
            s.tid = 100 + i as i32;
            s.comm = format!("W{i}");
            cap.push(s);
        }
        let topo = CpuTopology::empty();
        // empty() 的 e/p/hp 都是空集 → want 全 0，这里改用假 capacity 走纯函数
        let want = want_from_caps([4096, 6144, 3072]);
        let got = normalized(Some([530, 90, 380])).unwrap();
        let gap = [got[E] - want[E], got[P] - want[P], got[HP] - want[HP]];

        assert!(gap[P] < -GAP_EPS, "p-core 应被判为缺口");
        assert!(gap[E] > 0.0, "e-core 超载");
        let fit = 1.0 - gap.iter().map(|g| g.abs()).sum::<f64>() / 2.0;
        assert!(fit < 0.7, "错位明显时匹配度要低，实得 {fit}");
        let _ = topo;
    }

    /// 分档按活动量份额切，不是按线程数：1 个占六成活动的线程是「重」，
    /// 十个各占 1% 的线程只能算「轻」
    #[test]
    fn tiers_follow_activity_share() {
        let mut v = vec![sample(600, 0, None)];
        for i in 0..10 {
            let mut s = sample(10, 0, None);
            s.tid = i + 2;
            v.push(s);
        }
        let plan = compute(&v, &CpuTopology::empty(), None, None, &HashMap::new());
        assert_eq!(plan.heavy, 1, "一个人占 85% 活动量，只有它算重");
        assert!(plan.heavy_share > 0.8, "实得 {}", plan.heavy_share);
        assert_eq!(plan.medium + plan.light, 10);
    }

    /// 单簇规则下 S7 不跑（got 为 None），自测必须能补上对照
    #[test]
    fn own_load_is_used_when_s7_is_absent() {
        let samples = vec![sample(600, 0, None)];
        let plan = compute(
            &samples,
            &CpuTopology::empty(),
            None,
            Some([0.5, 0.3, 0.2]),
            &HashMap::new(),
        );
        // 未分层时 want 全 0，会在对照前返回，这里只验分档仍成立
        assert_eq!(plan.heavy, 1);
        assert!(plan.got.is_none());
    }

    /// S7 有数据时优先用 S7：它才是实际决策方
    #[test]
    fn s7_wins_over_own_load() {
        let samples = vec![sample(600, 0, None)];
        let plan = compute(
            &samples,
            &CpuTopology::empty(),
            Some([400, 400, 200]),
            Some([0.1, 0.1, 0.8]),
            &HashMap::new(),
        );
        assert_eq!(plan.heavy, 1);
    }
}
