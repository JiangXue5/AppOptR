//! S7 负载感知分配：采样、判定与受限让位。
//!
//! 设计见 `docs/S7_负载感知调度策略设计.md`。三档模式：
//!
//! - `off`（默认）：`tick` 立即返回，不读 `/proc/stat`、不产生系统调用。
//! - `shadow`：照常采样与判定，只把「本可迁移」记进计数与环形缓冲，不改亲和性，
//!   也**不产出** `Move`——决策层就把它截断，不依赖执行层再拦一次。
//! - `on`：返回候选 `Move`，但状态只在 `settle` 收到 `AffinityOutcome::Set`
//!   之后才提交，失败不会伪造 `moved` 与落点。
//!
//! 边界：只在规则给出的允许集合**内部**换簇，不扩大集合；只动 `Worker` / `Background`；
//! 不写 cpuset 目录；采样依附主循环，不新增线程。

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::apply_affinity::AffinityOutcome;
use crate::cache::ProcCache;
use crate::config::{AppConfig, SchedMode};
use crate::cpuset::{CpuSet, CpuTopology};
use crate::diag;
use crate::lock_ignore_poison;
use crate::policy::PolicySource;
use crate::roles::{Role, role_of};
use crate::rule_match::thread_affinity;

/// 采样周期。与 eBPF 主循环的 `recv_timeout(1s)` 同源
const SAMPLE_PERIOD: Duration = Duration::from_secs(1);
/// 同一方向连续确认次数，抑制单次采样抖动
const CONFIRM_TICKS: u8 = 3;
/// 线程进入候选池后的最小观察时间。刚创建的线程还在冷启动，
/// 立刻迁移只会把它的初始化代码从缓存里赶走
const MIN_DWELL: Duration = Duration::from_secs(5);
/// 同一线程两次迁移之间的冷却
const COOLDOWN: Duration = Duration::from_secs(10);
/// 目标簇相对基准的负载差门槛，千分比（15 个百分点）
const LOAD_GAP: i32 = 150;
/// 单轮迁移上限。每秒最多迁一个：跨簇迁移必然丢缓存，
/// 一次迁两个会让整帧的调度抖动叠加
const MAX_MOVES: usize = 1;
/// 单轮最多检查的线程数，超出部分由游标轮转覆盖
const MAX_PROBE: usize = 64;
/// 连续多少轮「全部因允许集合不足而跳过」后开始降频
const IDLE_ROUNDS: u32 = 5;
/// 降频后的判定间隔。规则只覆盖单簇时，每秒 64 次 /proc 读取换来的
/// 结论永远是「无事可做」，这份开销本身就是掉帧来源之一
const IDLE_GAP: Duration = Duration::from_secs(8);
/// 持续空转到这个轮数就不再是「可能马上有活」，而是「规则根本不支持换簇」。
/// 8 秒一次、每次 64 个线程，挂在游戏里一局下来仍是几万次 /proc 读取，
/// 换来的只是一行重复的「允许集合不足」
const DEAD_ROUNDS: u32 = 30;
/// 空转档的判定间隔
const DEAD_GAP: Duration = Duration::from_secs(30);
/// 活跃判定最多读取的进程数，避免一次 tick 打爆 /proc
const MAX_ACTIVE_PIDS: usize = 8;
/// 决策环形缓冲保留条数
const RING_CAP: usize = 8;
/// 目标集合最小核数。1 核簇（常见于单超大核机型）也允许进入，
/// 但配额单独收紧：单核簇最多放 1 个被迁线程
const MIN_TARGET_CORES: usize = 1;
/// 反悔冷却：刚从某簇迁出，60 秒内不再迁回去。1 核目标簇负载会被
/// 单个线程瞬间打满，没有这道闸就会出现 p ↔ hp 每 10 秒来回跳
const REVERSE_COOLDOWN: Duration = Duration::from_secs(90);
/// 单线程迁移预算窗口
const MOVE_WINDOW: Duration = Duration::from_secs(180);

/// 按角色分级的防抖参数。
///
/// 同一套时间门槛套在所有线程上是「宁可少动」的懒办法：Worker 的活是
/// 「哪里空去哪里」，等 10 秒它的活已经干完了；Background 的活能拖，
/// 多等一会儿反而少搬一次。分级只调这三项——三轮确认与 90 秒反悔冷却
/// 是所有角色共用的事实（负载会飘、单核簇会被一个线程打满），不跟着变
#[derive(Clone, Copy)]
struct Jitter {
    /// 进入候选池后的最小观察时间
    dwell: Duration,
    /// 两次迁移之间的冷却
    cooldown: Duration,
    /// 窗口内允许的迁移次数，超过即冻结
    budget: u8,
}

/// Worker：保持既有节奏。这是唯一有真机数据支撑的一组，不要随手改
const WORKER_JITTER: Jitter = Jitter {
    dwell: MIN_DWELL,
    cooldown: COOLDOWN,
    budget: 3,
};

/// Background：更难被搬动。它多跑一会儿小核没有代价，但每搬一次都要
/// 丢一次缓存，还要和前台线程抢一次 P 核
const BACKGROUND_JITTER: Jitter = Jitter {
    dwell: Duration::from_secs(10),
    cooldown: Duration::from_secs(15),
    budget: 2,
};

fn jitter_of(role: Role) -> Jitter {
    match role {
        Role::Background => BACKGROUND_JITTER,
        // 只有 Worker/Background 会走到判定，其余按 Worker 兜底不影响结果
        _ => WORKER_JITTER,
    }
}

/// 跳过原因下标，供 Web 与摘要读取
pub const SKIP_ALLOW: usize = 0;
pub const SKIP_ROLE: usize = 1;
pub const SKIP_LOAD: usize = 2;
pub const SKIP_DWELL: usize = 3;
pub const SKIP_COOLDOWN: usize = 4;
pub const SKIP_QUOTA: usize = 5;
/// 采样本身拿不到（`/proc/stat` 读失败、计数器回绕）：与「负载不达标」分开，
/// 前者该降频，后者是正常判定结果
pub const SKIP_SAMPLE: usize = 6;
/// 被所在组裁小、或已被 λmod 接管：落点由 `policy::plan` 决定，
/// S7 再迁一次就是两个策略互相踩
pub const SKIP_GROUP: usize = 7;
/// 后台降档优先。与上一项分开计数：降档是「已经有人管了」，不是
/// 「S7 被拦」，混在一起会让人误以为判据有问题
pub const SKIP_DEMOTE: usize = 8;
pub const SKIP_LABELS: [&str; 9] = [
    "允许集合不足两层",
    "线程角色不可迁移",
    "目标没有明显更空",
    "驻留时间不足",
    "冷却中",
    "目标簇配额已满",
    "负载采样不可用",
    "组限制/λmod 优先",
    "后台降档优先",
];

const CLUSTER_NAME: [&str; 3] = ["e-core", "p-core", "hp-core"];

/// 单核累计时间，单位 jiffies
#[derive(Clone, Copy, Default)]
struct CpuStat {
    busy: u64,
    total: u64,
}

#[derive(Clone, Copy, Default)]
struct ClusterTimes {
    busy: u64,
    total: u64,
}

/// 线程的 S7 视角状态
struct ThreadState {
    /// 上次判定的落点，`None` 表示从未迁移
    cur: Option<u8>,
    /// 是否由 `on` 模式真正写入过亲和性。只有真写过才允许判定「被规则重扫拉回」
    own: bool,
    /// 上次写入的集合，用于识别外部改写
    applied: CpuSet,
    /// 连续同向确认次数
    streak: u8,
    /// 这串确认指向的目标簇。目标在两轮之间变了说明负载还在飘，
    /// 必须重新计数——否则 p→hp→p 交替三次也会被当成「连续三次同向」
    streak_target: Option<u8>,
    last_move: Option<Instant>,
    /// 最小驻留起点
    first_seen: Instant,
    /// 上一次迁移的出发簇，用于拦住立刻迁回去
    last_from: Option<u8>,
    /// 迁移预算窗口起点与窗口内次数
    window: Instant,
    window_moves: u8,
    /// 当前角色的窗口预算。角色随线程改名可能变，每次判定都刷新
    budget: u8,
    /// 抖动过多被冻结：不再迁移，直到线程退出或规则重扫
    frozen: bool,
}

impl ThreadState {
    fn new(now: Instant) -> Self {
        Self {
            cur: None,
            own: false,
            applied: CpuSet::new(),
            streak: 0,
            streak_target: None,
            last_move: None,
            first_seen: now,
            last_from: None,
            window: now,
            window_moves: 0,
            budget: WORKER_JITTER.budget,
            frozen: false,
        }
    }

    /// 清零连续确认。凡是「这次判断不作数」的路径都要连目标一起清，
    /// 只清计数会把上一次的目标留在 streak_target 里，下一轮换目标时看不出变化
    fn clear_streak(&mut self) {
        self.streak = 0;
        self.streak_target = None;
    }

    fn reset(&mut self) {
        self.cur = None;
        self.own = false;
        self.applied = CpuSet::new();
        self.clear_streak();
        self.last_move = None;
        self.last_from = None;
        self.window = Instant::now();
        self.window_moves = 0;
        self.budget = WORKER_JITTER.budget;
        self.frozen = false;
    }

    /// 提交一次「线程确实换了簇」。真实写入与 shadow 虚拟落点共用这一处。
    ///
    /// 早先 shadow 只更新 `cur` 与 `last_move`，漏了 `last_from` 与窗口预算：
    /// 于是影子模式下反悔冷却永远不生效、线程永远不冻结，`would` 会把
    /// p ↔ hp 的来回计成两次正常迁移。用户拿它判断「开 S7 会迁多少次」时
    /// 得到的是偏高的数——这比不开 shadow 更容易误导。
    fn commit_move(&mut self, target: u8, now: Instant) -> Committed {
        let from = self.cur;
        self.last_from = from;
        self.cur = Some(target);
        self.last_move = Some(now);
        self.clear_streak();
        if self.window.elapsed() > MOVE_WINDOW {
            self.window = now;
            self.window_moves = 0;
        }
        self.window_moves = self.window_moves.saturating_add(1);
        let froze = self.window_moves >= self.budget && !self.frozen;
        if froze {
            self.frozen = true;
        }
        Committed { from, froze }
    }
}

/// `commit_move` 的返回。`from` 仅供日志，`froze` 让调用方决定是否写冻结行
struct Committed {
    from: Option<u8>,
    froze: bool,
}

/// 待提交的迁移。`tick` 只产出不执行，避免与缓存借用纠缠。
/// 目标簇与线程名一起带上，`settle` 提交状态时不必回读缓存
#[derive(Clone)]
pub struct Move {
    pub tid: i32,
    /// 目标簇下标，成功提交后写入 `ThreadState::cur`
    pub target: u8,
    pub cpus: CpuSet,
    /// 仅用于日志与环形缓冲
    pub comm: String,
}

/// 单个线程的判定结果。把「算」与「记」分开：`judge` 只碰线程状态，
/// 统计与产出由调用方处理，避免同时借用 `self.threads` 与 `self.skip`
enum Action {
    /// 本轮什么都不做（已是最优、或在等确认）
    Nothing,
    /// 因某个原因跳过，下标见 `SKIP_LABELS`
    Skip(usize),
    /// 刚迁出又要迁回去，被反悔冷却拦住
    Bounce,
    /// shadow：记录但不执行
    Shadow {
        target: u8,
        base: i32,
        target_load: i32,
    },
    Move {
        target: u8,
        cpus: CpuSet,
    },
}

/// 目标簇在 `placed` 已满时不再接收。单核簇只放一个，
/// 多核簇放宽到两倍核数：Worker 与渲染线程抢同一个核才是掉帧的常见原因
fn quota(target: u8, topo: &CpuTopology) -> u16 {
    let cores = cluster_cores(target as usize, topo);
    if cores <= 1 { 1 } else { (cores * 2) as u16 }
}

#[allow(clippy::too_many_arguments)]
fn judge(
    st: &mut ThreadState,
    home: &crate::rule_match::AffinityResult,
    allow: &[bool; 3],
    load: [i32; 3],
    base: i32,
    topo: &CpuTopology,
    now: Instant,
    placed: &[u16; 3],
    mode: SchedMode,
    group_eff: Option<&CpuSet>,
    role: Role,
) -> Action {
    let j = jitter_of(role);
    // 预算随角色走：线程改名后从 Worker 变 Background 时，下一次提交就该
    // 按更紧的预算算，否则改名不能收敛抖动
    st.budget = j.budget;
    if base < 0 {
        return Action::Skip(SKIP_SAMPLE);
    }
    let Some(target) = pick_target(&load, allow, st.cur, placed, topo) else {
        // 有可用的簇但都被配额占满：这跟「目标没有明显更空」不是一回事，
        // 混在一个计数里会让人以为负载判据太严
        let any = (1..3).any(|i| allow[i] && load[i] >= 0);
        return Action::Skip(if any { SKIP_QUOTA } else { SKIP_LOAD });
    };
    if Some(target) == st.cur {
        st.clear_streak();
        return Action::Skip(SKIP_LOAD);
    }
    if base - load[target as usize] < LOAD_GAP {
        st.clear_streak();
        return Action::Skip(SKIP_LOAD);
    }
    if !target_ok(target, &load, allow, &home.cpus, topo) {
        st.clear_streak();
        return Action::Skip(SKIP_LOAD);
    }
    if st.first_seen.elapsed() < j.dwell {
        return Action::Skip(SKIP_DWELL);
    }
    if st
        .last_move
        .is_some_and(|t| now.duration_since(t) < j.cooldown)
    {
        return Action::Skip(SKIP_COOLDOWN);
    }
    // 反悔冷却比普通冷却长：刚离开的簇不能马上回去
    if st.last_from == Some(target)
        && st
            .last_move
            .is_some_and(|t| now.duration_since(t) < REVERSE_COOLDOWN)
    {
        st.clear_streak();
        return Action::Bounce;
    }
    if placed[target as usize] >= quota(target, topo) {
        return Action::Skip(SKIP_QUOTA);
    }
    let Some(cpus) = target_cpus(target, &home.cpus, topo) else {
        st.clear_streak();
        return Action::Skip(SKIP_LOAD);
    };
    // 目标簇必须完整落在所属组的生效集合内。`entry.blocked` 是按「规则目标」
    // 算的，S7 这里换成了另一个集合：/background(0-3) 的线程被选中 p-core(4-6)、
    // 或 /top-app/other(0-6) 被选中 hp-core(7)，写下去都是 EINVAL。
    // 只取交集不行——那等于把小簇改大/改小，回读会判 Stray 再算一次失败。
    //
    // 这一检查要放在「三次确认」之前：已经知道写进去会被拒，就不该让它先
    // 攒满三轮再报组限制——那样每秒都在重复一次注定失败的判定，
    // 日志里还会表现为「在等确认」而不是「被组挡住」
    if let Some(ge) = group_eff
        && !cpus.subset_of(ge)
    {
        st.clear_streak();
        return Action::Skip(SKIP_GROUP);
    }

    // 三次确认必须指向同一个簇。目标一变就重新计数：真机上 1 秒一轮，
    // 负载在 p 与 hp 之间来回飘时，旧实现照样累到 3 就迁，等于没有确认
    if st.streak_target != Some(target) {
        st.streak = 0;
        st.streak_target = Some(target);
    }
    st.streak = st.streak.saturating_add(1);
    if st.streak < CONFIRM_TICKS {
        return Action::Nothing;
    }
    st.clear_streak();
    if mode == SchedMode::On {
        Action::Move { target, cpus }
    } else {
        Action::Shadow {
            target,
            base,
            target_load: load[target as usize],
        }
    }
}

/// 供 Web 与日志读取的只读快照
#[derive(Clone, Default)]
pub struct SchedSnapshot {
    /// 0=off 1=shadow 2=on
    pub mode: u8,
    pub state: &'static str,
    pub ticks: u64,
    /// 累计探测过的线程次（每轮最多 MAX_PROBE 个），用来判断判定是否真的在跑
    pub probed: u64,
    /// shadow 下「本可迁移」累计次数
    pub would: u64,
    /// on 下真实提交成功的次数
    pub moved: u64,
    /// 系统调用失败（EPERM/EINVAL 等），不计入 moved
    pub failed: u64,
    /// 因角色、目标簇核数等约束被拒的线程次
    pub blocked: u64,
    /// 各跳过原因计数，下标见 `SKIP_LABELS`
    pub skip: [u64; 9],
    /// 角色表认不出的线程名 top 5（名字, 探测次数）。日志据此提示该补哪条命名
    pub unknown: Vec<(String, u32)>,
    /// 被反悔冷却拦住的次数
    pub bounced: u64,
    /// 抖动过多被冻结的线程数
    pub frozen: u64,
    /// 三簇负载千分比，-1 为不可用
    pub load: [i32; 3],
    pub last: String,
}

/// 全局快照，由主循环低频更新，Web 侧直接读
pub static SCHED_SNAPSHOT: Mutex<Option<SchedSnapshot>> = Mutex::new(None);

pub struct SchedState {
    mode: SchedMode,
    ticks: u64,
    probed: u64,
    would: u64,
    moved: u64,
    failed: u64,
    blocked: u64,
    skip: [u64; 9],
    bounced: u64,
    frozen: u64,
    threads: HashMap<i32, ThreadState>,
    /// 角色未知的线程名 → 探测次数。上限 256 条：真机上线程名可能上千，
    /// 不封顶会让一个跑了几小时的后台进程把这张表撑成内存泄漏
    unknown: HashMap<String, u32>,
    /// 上一轮每簇累计时间，用于差分
    prev: Option<[ClusterTimes; 3]>,
    /// 上一轮簇负载
    load: [i32; 3],
    /// pid -> utime+stime，用于活跃判定
    active: HashMap<i32, u64>,
    ring: VecDeque<String>,
    /// 连续「全部跳过、零迁移」的轮数，用于判断判定是否在白跑
    idle_rounds: u32,
    /// 最近的降频是因为采样不可用（而不是规则单簇），状态文案据此区分
    idle_sample: bool,
    /// 上一次真正做判定的时刻，降频时用
    last_decide: Option<Instant>,
    /// 轮转游标，保证线程数超过 MAX_PROBE 时仍能全覆盖
    cursor: usize,
    /// 活跃判定的轮转游标：被管理 pid 超过 MAX_ACTIVE_PIDS 时
    /// 固定取前 N 个会让高位 pid 永远不参与判定
    active_cursor: usize,
    state: &'static str,
}

impl Default for SchedState {
    fn default() -> Self {
        Self::new()
    }
}

impl SchedState {
    pub fn new() -> Self {
        Self {
            mode: SchedMode::Off,
            ticks: 0,
            probed: 0,
            idle_rounds: 0,
            idle_sample: false,
            last_decide: None,
            would: 0,
            moved: 0,
            failed: 0,
            blocked: 0,
            skip: [0; 9],
            bounced: 0,
            frozen: 0,
            threads: HashMap::new(),
            unknown: HashMap::new(),
            prev: None,
            load: [-1; 3],
            active: HashMap::new(),
            ring: VecDeque::new(),
            cursor: 0,
            active_cursor: 0,
            state: "off",
        }
    }

    /// 模式切换时清空状态：`on -> off` 必须让已迁移线程重新按规则落地，
    /// 否则线程停在上次的落点，回滚不彻底。
    ///
    /// 返回是否真的切换了模式：调用方据此决定要不要丢弃缓存里的 S7 落点。
    /// 模式没变时不能清状态——主循环每秒都会调一次，清了等于每秒重置 S7
    pub fn set_mode(&mut self, mode: SchedMode) -> bool {
        if self.mode == mode {
            return false;
        }
        self.mode = mode;
        self.threads.clear();
        self.prev = None;
        self.load = [-1; 3];
        self.active.clear();
        self.state = match mode {
            SchedMode::Off => "off",
            _ => "采样预热",
        };
        true
    }

    /// 配置热更新后清掉空转降频，让新规则下一轮就参与判定。
    ///
    /// 不能复用 `set_mode`：改的通常只是规则，模式仍是 `on`，它会直接返回，
    /// `idle_rounds` 与 `last_decide` 原样保留——新规则最坏要等 30 秒
    /// （休眠档间隔）才被看见。这里只清节奏，不动线程状态：落点、冷却、
    /// 冻结都还有效，重建整套 S7 状态反而会让刚稳定的线程重新抖动
    pub fn note_config_change(&mut self) {
        self.idle_rounds = 0;
        self.last_decide = None;
    }

    /// 息屏暂停判定：丢掉采样基准，线程状态（落点、冷却、冻结）保留。
    ///
    /// 不清基准的话，亮屏首轮会拿「息屏那段几乎没有负载」的平均值做裁决，
    /// 刚稳定下来的线程会被判成「该回小核」，等于每次息屏都抖一次。
    /// 不清线程状态则相反：落点与冷却仍然有效，亮屏后不必重新学习
    pub fn pause(&mut self) {
        self.prev = None;
        self.load = [-1; 3];
        self.idle_rounds = 0;
        self.last_decide = None;
        if self.mode != SchedMode::Off {
            self.state = "息屏暂停";
        }
    }

    /// 亮屏恢复：与 `pause` 清同一批基准，状态回到采样预热
    pub fn resume(&mut self) {
        self.prev = None;
        self.load = [-1; 3];
        self.idle_rounds = 0;
        self.last_decide = None;
        if self.mode != SchedMode::Off {
            self.state = "采样预热";
        }
    }

    /// 主循环每轮调用。off 模式零开销直接返回。
    pub fn tick(&mut self, cfg: &AppConfig, cache: &ProcCache) -> Vec<Move> {
        if self.mode == SchedMode::Off {
            self.state = "off";
            return Vec::new();
        }
        // 单簇或降级拓扑下没有换簇的余地，明确「不适用」而不是假装工作
        if cfg.sched_scope.levels < 2 {
            self.state = "不适用";
            return Vec::new();
        }
        // 规则全是单簇时，没有任何线程的允许集合横跨簇，S7 的采样结论
        // 永远是「无可让位」——真机上 576 次探测/分钟换 0 次迁移就是这么来的。
        // 这跟「降频」不是一回事：降频还在烧 1/8 的开销，这里一分都不该烧。
        // 状态直接说清楚，用户才知道该改规则，而不是等它「醒过来」
        if cfg.sched_scope.rules == 0 {
            self.state = "规则无跨簇";
            return Vec::new();
        }
        if cache.tasks.is_empty() {
            self.state = "等待被管理进程";
            self.prev = None;
            self.idle_rounds = 0;
            return Vec::new();
        }
        // 规则只覆盖单簇时，每轮 64 次 /proc 读取的结论都是「无事可做」。
        // 连续几轮如此就降频，情况一变（规则改成跨簇、或出现可让位线程）
        // idle_rounds 会清零并立刻恢复每秒判定
        if self.should_idle(Instant::now()) {
            self.state = match (self.idle_rounds >= DEAD_ROUNDS, self.idle_sample) {
                (true, false) => "规则单簇，判定已休眠",
                (false, false) => "规则单簇，判定已降频",
                (true, true) => "负载采样不可用，判定已休眠",
                (false, true) => "负载采样不可用，判定已降频",
            };
            return Vec::new();
        }

        let Some(cur) = read_cluster_times(&cfg.topo) else {
            self.state = "采样预热";
            return Vec::new();
        };
        let Some(prev) = self.prev.replace(cur) else {
            self.state = "采样预热";
            return Vec::new();
        };

        let load = diff_load(&prev, &cur);
        if !self.any_active(cache) {
            self.state = "无活跃进程";
            self.load = load;
            return Vec::new();
        }
        self.state = "运行中";
        let before_allow = self.skip[SKIP_ALLOW];
        let before_sample = self.skip[SKIP_SAMPLE];
        let probed_now = cache.tasks.len().min(MAX_PROBE) as u64;
        let moves = self.tick_at(cfg, cache, load, Instant::now());
        self.last_decide = Some(Instant::now());
        // 两类「白跑」要一起算：规则本身单簇，与采样根本拿不到。只看前者时，
        // `/proc/stat` 长期读不出来（格式异常、计数器回绕）的设备会一直按
        // 每秒一轮空转，永远不会进降频档
        let allow_skip = self.skip[SKIP_ALLOW].saturating_sub(before_allow);
        let sample_skip = self.skip[SKIP_SAMPLE].saturating_sub(before_sample);
        self.note_round(probed_now, allow_skip + sample_skip, !moves.is_empty());
        moves
    }

    /// 一轮判定后更新「白跑」计数。只有「探到了线程、一个都没迁、
    /// 且跳过原因全是允许集合不足」才算白跑；负载不达标属于正常判定
    fn note_round(&mut self, probed_now: u64, skipped_idle: u64, moved: bool) {
        if probed_now > 0 && !moved && skipped_idle >= probed_now {
            self.idle_rounds = self.idle_rounds.saturating_add(1);
            // 采样不可用优先归因：它比「规则单簇」更需要用户处理
            self.idle_sample = self.skip[SKIP_SAMPLE] > 0;
        } else {
            self.idle_rounds = 0;
            self.idle_sample = false;
        }
    }

    /// 是否该跳过本轮采样。降频只影响采样频率，不影响判定结果
    fn should_idle(&self, now: Instant) -> bool {
        let gap = if self.idle_rounds >= DEAD_ROUNDS {
            DEAD_GAP
        } else {
            IDLE_GAP
        };
        self.idle_rounds >= IDLE_ROUNDS
            && self
                .last_decide
                .is_some_and(|t| now.duration_since(t) < gap)
    }

    /// 用给定负载推进一轮判定。测试直接调用，生产由 `tick` 采样后转发。
    pub fn tick_at(
        &mut self,
        cfg: &AppConfig,
        cache: &ProcCache,
        load: [i32; 3],
        now: Instant,
    ) -> Vec<Move> {
        self.ticks += 1;
        self.probed = self
            .probed
            .saturating_add(cache.tasks.len().min(MAX_PROBE) as u64);
        self.load = load;
        self.decide(cfg, cache, load, now)
    }

    /// 迁移执行结果回填。只有真正写入成功才提交落点、`own` 与 `moved`；
    /// 失败时保留旧状态并进入冷却，避免每秒重试同一个必然失败的调用。
    ///
    /// `applied` 是回读到的实际集合。内核合法裁剪（cpuset 生效集合、核下线）
    /// 时它比 `m.cpus` 小，必须按它记账：否则下一轮 `entry.cpus != st.applied`
    /// 会被当成「规则重扫」把状态清掉，线程在两个集合之间来回迁
    pub fn settle(&mut self, m: &Move, outcome: AffinityOutcome, applied: Option<CpuSet>) {
        self.settle_at(m, outcome, applied, Instant::now());
    }

    /// 同上，时间由调用方给。测试要复现「同一条负载轨迹」时，
    /// 提交时刻必须与判定时刻同源，否则冷却窗口会按真实时钟走动，
    /// 两条路径的差异就成了测试夹具的噪声而不是被测逻辑
    pub fn settle_at(
        &mut self,
        m: &Move,
        outcome: AffinityOutcome,
        applied: Option<CpuSet>,
        now: Instant,
    ) {
        match outcome {
            AffinityOutcome::Set => {
                let actual = applied.unwrap_or(m.cpus);
                let mut from = None;
                let mut freeze = false;
                if let Some(st) = self.threads.get_mut(&m.tid) {
                    let c = st.commit_move(m.target, now);
                    from = c.from;
                    freeze = c.froze;
                    st.own = true;
                    st.applied = actual;
                }
                self.moved += 1;
                // `from` 为 None = 这条线程此前跨簇、没有固定落点，不是采样失败。
                // 早先这里打 -1，前半句说「规则集合」、后半句给 -1‰，读日志的人
                // 只会以为负载没读到（真机上每行都是这样）
                let from_load = from
                    .map(|c| format!("{}‰", self.load[c as usize]))
                    .unwrap_or_else(|| "—".to_string());
                let mut line = format!(
                    "S7: {}({}) {} → {}（{} → {}‰）",
                    m.comm,
                    m.tid,
                    from.map(cluster_label).unwrap_or("规则集合"),
                    cluster_label(m.target),
                    from_load,
                    self.load[m.target as usize]
                );
                // 回读比目标小时把实际集合写进同一行：读者看到「迁到了大核」
                // 却又发现线程只在小核上跑，会以为日志在骗人
                if actual != m.cpus {
                    line.push_str(&format!(
                        "，回读只有 {}（cpuset 或离线核裁剪）",
                        actual.to_range_string()
                    ));
                }
                // 与失败行同走一个出口：S7 的三类行（迁移/冻结/失败）在日志里
                // 落在同一列，grep ' 事件 ' 就能连贯看到一次换簇的完整经过
                diag::tag("事件", &line);
                self.push_ring(line.clone());
                diag::note_sched(line);
                if freeze {
                    self.frozen += 1;
                    // 预算按角色给，日志也要按角色说：写死 3 次会让后台线程
                    // 在「2 次就冻结」时看到一句对不上的话
                    let budget = self.threads.get(&m.tid).map_or(0, |st| st.budget);
                    let f = format!(
                        "S7: {}({}) {} 秒内迁移 {} 次，已冻结（继续换簇只会放大抖动）",
                        m.comm,
                        m.tid,
                        MOVE_WINDOW.as_secs(),
                        budget
                    );
                    diag::tag("事件", &f);
                    self.push_ring(f.clone());
                    diag::note_sched(f);
                }
            }
            AffinityOutcome::Gone => {
                // 线程已退出：连状态一起清掉，避免 tid 复用时继承旧落点
                self.threads.remove(&m.tid);
            }
            // S7 只走 `apply_and_verify` + `Sched`，暂停期只对 `Sync` 生效，
            // 这里理论上到不了。真到了也不能提交落点：线程并不在目标上
            AffinityOutcome::Stuck => {}
            AffinityOutcome::Failed(kind) => {
                self.failed += 1;
                if let Some(st) = self.threads.get_mut(&m.tid) {
                    st.last_move = Some(now);
                }
                let line = format!(
                    "S7: {}({}) 迁移到 {} 失败（{}），保持原亲和性（详见同一时刻的绑核失败行）",
                    m.comm,
                    m.tid,
                    cluster_label(m.target),
                    kind.label()
                );
                diag::note_sched_failure(line);
            }
        }
    }

    fn push_ring(&mut self, line: String) {
        if self.ring.len() >= RING_CAP {
            self.ring.pop_front();
        }
        self.ring.push_back(line);
    }

    /// 记一条「角色表认不出」的线程名。只在 `Unknown` 上调用：
    /// Critical/Latency 是认出来的，不需要补命名
    fn note_unknown(&mut self, comm: &str) {
        if self.unknown.len() >= 256 && !self.unknown.contains_key(comm) {
            return;
        }
        *self.unknown.entry(comm.to_string()).or_insert(0) += 1;
    }

    pub fn snapshot(&self) -> SchedSnapshot {
        let mut unknown: Vec<(String, u32)> =
            self.unknown.iter().map(|(k, v)| (k.clone(), *v)).collect();
        // 次数多的在前，同次数按名字排：日志每次顺序一致才能 diff
        unknown.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        unknown.truncate(5);
        SchedSnapshot {
            mode: self.mode as u8,
            state: self.state,
            ticks: self.ticks,
            probed: self.probed,
            would: self.would,
            moved: self.moved,
            failed: self.failed,
            blocked: self.blocked,
            skip: self.skip,
            bounced: self.bounced,
            frozen: self.frozen,
            load: self.load,
            unknown,
            last: self.ring.back().cloned().unwrap_or_default(),
        }
    }

    pub fn publish(&self) {
        *lock_ignore_poison(&SCHED_SNAPSHOT) = Some(self.snapshot());
    }

    fn decide(
        &mut self,
        cfg: &AppConfig,
        cache: &ProcCache,
        load: [i32; 3],
        now: Instant,
    ) -> Vec<Move> {
        let mut tids: Vec<i32> = cache.tasks.keys().copied().collect();
        if tids.is_empty() {
            return Vec::new();
        }
        // HashMap 顺序不稳定，排序后游标才能保证公平轮转
        tids.sort_unstable();
        let total = tids.len();
        let start = self.cursor % total;
        self.cursor = (start + MAX_PROBE) % total;

        // 每个簇当前放了几个被迁线程。配额与核数挂钩：单核簇只放 1 个，
        // 其余簇放到 2 倍核数。没有这道闸，多个 Worker 挤进超大核会直接拖慢渲染
        let mut placed = [0u16; 3];
        for st in self.threads.values() {
            if let Some(c) = st.cur {
                placed[c as usize] = placed[c as usize].saturating_add(1);
            }
        }
        let mode = self.mode;

        let mut out = Vec::new();
        for k in 0..total.min(MAX_PROBE) {
            if out.len() >= MAX_MOVES {
                break;
            }
            let tid = tids[(start + k) % total];
            let Some(entry) = cache.tasks.get(&tid) else {
                continue;
            };
            // 豁免包不参与 S7：迁移会改写掩码与组归属，等于覆盖另一个模块
            // 正在做的管理。方案 14.2 的边界
            if cfg.is_exempt(&entry.pkg) {
                continue;
            }
            // 被组拦住、或已被 λmod 接管：落点由 `policy::plan` 决定
            // （优先级：降档 > S7 落点 > λmod 层 > 规则值），S7 再迁一次
            // 就会把刚定好的线程拽走
            if entry.blocked || matches!(entry.source, PolicySource::Lambda) {
                self.skip[SKIP_GROUP] += 1;
                continue;
            }
            // 后台降档单独计数：这类线程确实有人管，不属于「S7 被拦」。
            // 与上一项混在一起时，日志里 38% 的跳过看着像判据失效
            if crate::background::should_demote(
                cfg.foreground_demote,
                entry.is_thread_rule,
                entry.pid,
                entry.group,
            ) {
                self.skip[SKIP_DEMOTE] += 1;
                continue;
            }

            // 允许集合必须按规则重算：entry.cpus 已被上次迁移改写成目标簇，
            // 用它算「与几个簇相交」只会得到 1，线程被误判成非跨簇
            let name = if cfg.has_thread_rules.contains(&entry.pkg) {
                entry.comm.as_str()
            } else {
                ""
            };
            let Some(home) = thread_affinity(&entry.pkg, name, cfg) else {
                continue;
            };
            let allow = cluster_mask(&home.cpus, &cfg.topo);
            if allow.iter().filter(|x| **x).count() < 2 {
                self.skip[SKIP_ALLOW] += 1;
                continue;
            }

            let role = role_of(&entry.comm);
            if !role.movable() {
                // 名字没进角色表的线程单独记账：日志里「角色不可迁移 2000」
                // 看不出该补哪条命名，把真实 comm 采回来才有得改
                if role == Role::Unknown {
                    self.note_unknown(&entry.comm);
                }
                self.blocked += 1;
                self.skip[SKIP_ROLE] += 1;
                continue;
            }

            let action = {
                let st = self
                    .threads
                    .entry(tid)
                    .or_insert_with(|| ThreadState::new(now));
                // 只有真写过才能用「缓存里的集合与上次写入不一致」判定被规则重扫拉回
                if st.own && entry.cpus != st.applied {
                    st.reset();
                }
                if st.frozen {
                    Action::Nothing
                } else {
                    let base = if st.own {
                        st.cur.map(|c| load[c as usize]).unwrap_or(-1)
                    } else if let Some(c) = current_cluster(&entry.cpus, &cfg.topo) {
                        // 线程已经落在单簇上（规则只给一簇、或上次被绑定）：
                        // 拿它所在的簇做基准，「值不值得迁」比的是它现在的处境，
                        // 而不是被核数加权平均抹平后的一个数
                        load[c as usize]
                    } else {
                        weighted_avg(&load, &allow, &cfg.topo)
                    };
                    judge(
                        st,
                        &home,
                        &allow,
                        load,
                        base,
                        &cfg.topo,
                        now,
                        &placed,
                        mode,
                        entry.group_eff.as_ref(),
                        role,
                    )
                }
            };

            match action {
                Action::Nothing => {}
                Action::Skip(why) => {
                    self.skip[why] += 1;
                    if why == SKIP_ROLE {
                        self.blocked += 1;
                    }
                }
                Action::Bounce => self.bounced += 1,
                Action::Shadow {
                    target,
                    base,
                    target_load,
                } => {
                    self.would += 1;
                    // 落点、反悔来源、窗口预算全走与真实迁移同一个函数：
                    // 影子模式的意义是「开 S7 会怎样」，少了这几项就不是预言而是另一个人
                    let froze = self
                        .threads
                        .get_mut(&tid)
                        .map(|st| st.commit_move(target, now).froze)
                        .unwrap_or(false);
                    // 影子迁移同样占配额。真迁移会在下一轮的 `placed` 里体现，
                    // 这里不占的话，同一轮里多个线程都会被判到同一簇
                    placed[target as usize] = placed[target as usize].saturating_add(1);
                    let line = format!(
                        "S7(影子): {}({}) 允许集合 → {}（负载 {}‰ → {}‰）",
                        entry.comm, tid, CLUSTER_NAME[target as usize], base, target_load
                    );
                    self.push_ring(line.clone());
                    diag::note_sched(line);
                    if froze {
                        self.frozen += 1;
                        let budget = self.threads.get(&tid).map_or(0, |st| st.budget);
                        let f = format!(
                            "S7(影子): {}({}) {} 秒内本会迁移 {} 次，已达上限（真开 S7 后该线程会被冻结）",
                            entry.comm,
                            tid,
                            MOVE_WINDOW.as_secs(),
                            budget
                        );
                        self.push_ring(f.clone());
                        diag::note_sched(f);
                    }
                }
                Action::Move { target, cpus } => {
                    // shadow 只把候选记进 would / 环形缓冲，绝不产出 Move；
                    // on 只产出候选，状态等 settle 确认后再提交
                    if let Some(st) = self.threads.get_mut(&tid) {
                        st.clear_streak();
                    }
                    placed[target as usize] = placed[target as usize].saturating_add(1);
                    out.push(Move {
                        tid,
                        target,
                        cpus,
                        comm: entry.comm.clone(),
                    });
                }
            }
        }

        // 缓存里已消失的线程不再保留状态。无条件清理而不是「超过阈值才清」：
        // 残留状态会被复用的 tid 继承，导致新线程带着旧的落点与冷却时间
        self.threads.retain(|tid, _| cache.tasks.contains_key(tid));
        out
    }

    /// 有 pid 的 utime+stime 增长才算活跃。无活跃进程时不做决策：
    /// 后台挂着不动的游戏没有迁移收益，只会白白产生系统调用
    fn any_active(&mut self, cache: &ProcCache) -> bool {
        let mut pids: Vec<i32> = cache.tasks.values().map(|e| e.pid).collect();
        pids.sort_unstable();
        pids.dedup();
        let total = pids.len();
        if total == 0 {
            self.active.clear();
            return false;
        }
        // 超过上限时轮转取样，避免高位 pid 永远轮不到
        let (start, next) = rotate_start(total, self.active_cursor, MAX_ACTIVE_PIDS);
        self.active_cursor = next;

        // 保留未被本轮检查的 pid 的上次值，否则它们下次被抽到时没有基准
        let mut next_active = std::mem::take(&mut self.active);
        next_active.retain(|pid, _| pids.binary_search(pid).is_ok());
        let mut active = false;
        for k in 0..total.min(MAX_ACTIVE_PIDS) {
            let pid = pids[(start + k) % total];
            let Some(t) = pid_ticks(pid) else { continue };
            if next_active.get(&pid).is_some_and(|prev| t > *prev) {
                active = true;
            }
            next_active.insert(pid, t);
        }
        self.active = next_active;
        active
    }
}

/// 取样窗口：返回本轮起始下标与下一轮游标。pid 数超过 `MAX_ACTIVE_PIDS` 时
/// 按窗口平移，保证所有 pid 在若干轮内都被检查到；增删 pid 只会改变取模基数，
/// 不会把游标重置回 0
fn rotate_start(total: usize, cursor: usize, max: usize) -> (usize, usize) {
    let start = cursor % total;
    (start, (start + max) % total)
}

/// 读取 `/proc/stat` 每个在线核的累计时间。汇总行 `cpu ` 的序号为空，自然被跳过。
fn parse_stat(content: &str) -> Vec<(usize, CpuStat)> {
    let mut out = Vec::new();
    for line in content.lines() {
        let Some(rest) = line.strip_prefix("cpu") else {
            continue;
        };
        let Some((idx, rest)) = rest.split_once(' ') else {
            continue;
        };
        let Ok(idx) = idx.parse::<usize>() else {
            continue;
        };
        let mut it = rest
            .split_whitespace()
            .map(|v| v.parse::<u64>().unwrap_or(0));
        let user = it.next().unwrap_or(0);
        let nice = it.next().unwrap_or(0);
        let system = it.next().unwrap_or(0);
        let idle = it.next().unwrap_or(0);
        let iowait = it.next().unwrap_or(0);
        let irq = it.next().unwrap_or(0);
        let softirq = it.next().unwrap_or(0);
        let steal = it.next().unwrap_or(0);
        // guest/guest_nice 已包含在 user/nice 中，不重复计入
        let busy = user + nice + system + irq + softirq + steal;
        let total = busy + idle + iowait;
        out.push((idx, CpuStat { busy, total }));
    }
    out
}

fn read_cluster_times(topo: &CpuTopology) -> Option<[ClusterTimes; 3]> {
    let content = fs::read_to_string("/proc/stat").ok()?;
    let stats = parse_stat(&content);
    if stats.is_empty() {
        return None;
    }
    Some(cluster_times(&stats, topo))
}

fn cluster_times(stats: &[(usize, CpuStat)], topo: &CpuTopology) -> [ClusterTimes; 3] {
    let mut out = [ClusterTimes::default(); 3];
    let sets = [topo.e_core, topo.p_core, topo.hp_core];
    for (cpu, st) in stats {
        for (i, set) in sets.iter().enumerate() {
            if set.is_set(*cpu) {
                out[i].busy += st.busy;
                out[i].total += st.total;
            }
        }
    }
    out
}

/// 千分比差分。计数回绕、离核或 Δtotal 为 0 一律记 -1（不可用），
/// 绝不把缺失值当 0 参与排序
fn diff_load(prev: &[ClusterTimes; 3], cur: &[ClusterTimes; 3]) -> [i32; 3] {
    let mut out = [-1i32; 3];
    for i in 0..3 {
        if cur[i].busy < prev[i].busy || cur[i].total < prev[i].total {
            continue;
        }
        let db = cur[i].busy - prev[i].busy;
        let dt = cur[i].total - prev[i].total;
        if dt == 0 || db > dt {
            continue;
        }
        out[i] = (db * 1000 / dt) as i32;
    }
    out
}

/// 集合只覆盖一个簇时返回该簇下标。规则写 4-7（p+hp）这类跨簇集合返回
/// None：线程此刻在哪一簇由内核决定，替它假设会把基准算错
fn current_cluster(cpus: &CpuSet, topo: &CpuTopology) -> Option<u8> {
    let m = cluster_mask(cpus, topo);
    let hit: Vec<usize> = (0..3).filter(|i| m[*i]).collect();
    (hit.len() == 1).then(|| hit[0] as u8)
}

fn cluster_mask(cpus: &CpuSet, topo: &CpuTopology) -> [bool; 3] {
    let mut m = [false; 3];
    for (i, set) in [topo.e_core, topo.p_core, topo.hp_core].iter().enumerate() {
        m[i] = set.count() > 0
            && cpus
                .bits
                .iter()
                .zip(set.bits.iter())
                .any(|(a, b)| a & b != 0);
    }
    m
}

fn cluster_cores(i: usize, topo: &CpuTopology) -> usize {
    match i {
        0 => topo.e_core.count(),
        1 => topo.p_core.count(),
        _ => topo.hp_core.count(),
    }
}

/// 未迁移时用在线核数加权平均衡量线程处境：
/// 规则 `p-core,hp-core` 让线程在 4 个核上浮动，拿单一簇当基准会失真
fn weighted_avg(load: &[i32; 3], allow: &[bool; 3], topo: &CpuTopology) -> i32 {
    let mut sb = 0i64;
    let mut sc = 0i64;
    for i in 0..3 {
        if !allow[i] || load[i] < 0 {
            continue;
        }
        let c = cluster_cores(i, topo) as i64;
        if c == 0 {
            continue;
        }
        sb += load[i] as i64 * c;
        sc += c;
    }
    if sc == 0 { -1 } else { (sb / sc) as i32 }
}

/// 负载最低的可用簇。当前簇已是最低时保持不动，避免同负载下来回跳。
///
/// 两个簇都允许时会**上下都考虑**：线程在 hp、p 更空，就退回 p 给渲染腾出
/// 超大核；反过来 p 空、线程在 hp 也不会被拉下来。方向由负载决定，
/// 不按「只能往上」预设——那是 e-core 的历史约束，不是 p 与 hp 之间的约束
fn pick_target(
    load: &[i32; 3],
    allow: &[bool; 3],
    cur: Option<u8>,
    placed: &[u16; 3],
    topo: &CpuTopology,
) -> Option<u8> {
    let mut best: Option<(i32, u8)> = None;
    // 只在小核之上的两层里挑。e-core 是最低层，迁进去没有收益，
    // 若先按全表选出 e-core 再被 target_ok 否决，整个线程这轮就白跑了
    for i in 1..3 {
        if !allow[i] || load[i] < 0 {
            continue;
        }
        // 已满配额的簇不再接收。以前是「挑出最低 → 被 quota 拦 → 整轮跳过」，
        // 多 Worker 场景下 hp 一满，所有线程都卡在这里，而 p 明明还空着
        if placed[i] >= quota(i as u8, topo) && cur != Some(i as u8) {
            continue;
        }
        match best {
            Some((b, _)) if load[i] >= b => {}
            _ => best = Some((load[i], i as u8)),
        }
    }
    let (min, idx) = best?;
    if let Some(c) = cur
        && allow[c as usize]
        && load[c as usize] == min
    {
        return Some(c);
    }
    Some(idx)
}

/// P1 硬约束：目标必须落在允许集合内、至少两个核、且只能是 p-core / hp-core。
/// 不允许往下迁（e-core 已经是兜底，再降没有收益），也不允许钉死单核超大核。
fn target_ok(
    target: u8,
    load: &[i32; 3],
    allow: &[bool; 3],
    allowed_cpus: &CpuSet,
    topo: &CpuTopology,
) -> bool {
    let t = target as usize;
    if t == 0 || !allow[t] || load[t] < 0 {
        return false;
    }
    let mut set = match t {
        1 => topo.p_core,
        _ => topo.hp_core,
    };
    set.and(allowed_cpus);
    set.count() >= MIN_TARGET_CORES
}

/// 目标簇与规则允许集合的交集。绝不能直接用簇全集，否则会越过规则给出的范围
fn target_cpus(target: u8, allowed: &CpuSet, topo: &CpuTopology) -> Option<CpuSet> {
    let mut set = match target {
        0 => topo.e_core,
        1 => topo.p_core,
        _ => topo.hp_core,
    };
    set.and(allowed);
    (set.count() > 0).then_some(set)
}

fn cluster_label(i: u8) -> &'static str {
    CLUSTER_NAME.get(i as usize).copied().unwrap_or("?")
}

/// 读 `/proc/<pid>/stat` 的 utime+stime。comm 可含空格与括号，从最后一个 `)` 之后解析。
fn pid_ticks(pid: i32) -> Option<u64> {
    let s = fs::read_to_string(format!("/proc/{}/stat", pid)).ok()?;
    let rest = &s[s.rfind(')')? + 1..];
    let mut it = rest.split_whitespace();
    // 第一个 token 是 state（字段 3），utime 是字段 14，即再取第 12 个
    let utime = it.nth(11)?.parse::<u64>().ok()?;
    let stime = it.next()?.parse::<u64>().ok()?;
    Some(utime + stime)
}

/// 采样周期常量对外暴露，供主循环决定 tick 频率
pub const fn sample_period() -> Duration {
    SAMPLE_PERIOD
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 规则只覆盖单簇时，S7 每秒仍在扫 64 个线程。连续几轮全跳过必须降频，
    /// 否则「开了 S7 就掉帧」里有一部分就是 S7 自己在读 /proc
    /// 规则热更新必须立刻把 S7 从降频/休眠里叫醒，否则新规则最坏等 30 秒
    #[test]
    fn config_change_wakes_idle_scheduler() {
        let mut st = SchedState::new();
        st.set_mode(SchedMode::On);
        let t0 = Instant::now();
        st.idle_rounds = DEAD_ROUNDS;
        st.last_decide = Some(t0);
        assert!(st.should_idle(t0 + Duration::from_secs(1)));
        st.note_config_change();
        assert!(!st.should_idle(t0 + Duration::from_secs(1)));
        assert_eq!(st.idle_rounds, 0);
        assert!(st.last_decide.is_none());
    }

    /// 一条跨簇规则都没有时，S7 不该再去 /proc 采样：结论注定是「无可让位」。
    /// 修复前真机是 576 次探测/分钟、0 次迁移，还占着「判定已降频」的挡位
    #[test]
    fn no_cross_cluster_rule_skips_sampling_entirely() {
        let mut cfg = cfg_with("nocross", "com.test.game=p-core\n");
        cfg.sched_scope = SchedScope {
            levels: 3,
            rules: 0,
            pkgs: 0,
        };
        let mut cpus = CpuSet::new();
        cpus.set(4);
        cpus.set(5);
        let cache = cache_with("com.test.game", "UnityMain", cpus);
        let mut st = SchedState::new();
        st.set_mode(SchedMode::On);
        assert!(st.tick(&cfg, &cache).is_empty());
        assert_eq!(st.state, "规则无跨簇");
        assert_eq!(st.probed, 0, "不得读任何线程");
    }

    #[test]
    fn idle_rounds_throttle_single_cluster_rules() {
        let mut st = SchedState::new();
        let t0 = Instant::now();
        // 5 轮：探到 64 个、全部因允许集合跳过、零迁移
        for _ in 0..IDLE_ROUNDS {
            st.note_round(64, 64, false);
        }
        st.last_decide = Some(t0);
        assert!(st.should_idle(t0 + Duration::from_secs(1)), "应进入降频");
        // 降频间隔过后要放行一轮，保留自愈能力
        assert!(!st.should_idle(t0 + IDLE_GAP + Duration::from_secs(1)));

        // 只要出现一次真实迁移，立刻恢复每秒判定
        st.note_round(64, 0, true);
        assert_eq!(st.idle_rounds, 0);
        assert!(!st.should_idle(t0 + Duration::from_secs(1)));

        // 负载不达标不是「白跑」：那是策略在正常工作，不该降频
        st.note_round(64, 0, false);
        assert_eq!(st.idle_rounds, 0);
    }
    use crate::config::SchedScope;

    fn topo() -> CpuTopology {
        let mut e = CpuSet::new();
        for i in 0..4 {
            e.set(i);
        }
        let mut p = CpuSet::new();
        for i in 4..7 {
            p.set(i);
        }
        let mut h = CpuSet::new();
        h.set(7);
        let mut all = CpuSet::new();
        for i in 0..8 {
            all.set(i);
        }
        CpuTopology {
            present_cpus: all,
            present_str: "0-7".into(),
            mems_str: "0".into(),
            cpuset_enabled: false,
            e_core: e,
            p_core: p,
            hp_core: h,
            all_tiers: vec![e, p, h],
            topo_source: "capacity",
            topo_degraded: false,
        }
    }

    fn cfg_with(name: &str, conf: &str) -> AppConfig {
        let p = format!("/tmp/appopt_sched_{}.conf", name);
        std::fs::write(&p, conf).unwrap();
        let t = topo();
        let mut m = -1i64;
        let mut cfg = crate::config::load_config(&p, &t, &mut m).unwrap();
        cfg.topo = t;
        cfg.sched_scope = SchedScope {
            levels: 3,
            rules: 1,
            pkgs: 1,
        };
        cfg
    }

    fn task(pkg: &str, comm: &str, cpus: CpuSet) -> crate::cache::TaskEntry {
        crate::cache::TaskEntry {
            pid: 100,
            pkg: pkg.to_string(),
            want: cpus,
            cpus,
            cpuset_dir: String::new(),
            is_thread_rule: false,
            unmatched: false,
            comm: comm.to_string(),
            applied: true,
            group: crate::cpuset::SysGroup::Unknown,
            group_eff: None,
            blocked: false,
            source: crate::policy::PolicySource::UserRule,
            cap_hint: None,
            follow: None,
        }
    }

    fn cache_with(pkg: &str, comm: &str, cpus: CpuSet) -> ProcCache {
        let mut c = ProcCache::new();
        c.tasks.insert(1001, task(pkg, comm, cpus));
        c
    }

    /// 预置 `first_seen` 到过去，绕开 2s 最小驻留，让判定当轮就能成型
    fn state_for(cache: &ProcCache, mode: SchedMode) -> SchedState {
        let mut st = SchedState::new();
        st.set_mode(mode);
        let now = Instant::now();
        for &tid in cache.tasks.keys() {
            st.threads.insert(
                tid,
                ThreadState {
                    first_seen: now - Duration::from_secs(5),
                    ..ThreadState::new(now)
                },
            );
        }
        st
    }

    /// p-core + hp-core 的允许集合，负载让 hp 明显更低
    fn span_cache(name: &str) -> (AppConfig, ProcCache) {
        let cfg = cfg_with(name, "com.test.game=p-core,hp-core\n");
        let t = topo();
        let mut cpus = CpuSet::new();
        cpus.or(&t.p_core);
        cpus.or(&t.hp_core);
        let cache = cache_with("com.test.game", "Thread-7", cpus);
        (cfg, cache)
    }

    #[test]
    fn parse_stat_skips_summary_and_keeps_online() {
        let s = "cpu  100 0 100 800 0 0 0 0 0 0\ncpu0 10 0 10 80 0 0 0 0 0 0\ncpu1 20 0 20 160 0 0 0 0 0 0\nintr 1\n";
        let rows = parse_stat(s);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].0, 0);
        assert_eq!(rows[0].1.busy, 20);
        assert_eq!(rows[0].1.total, 100);
    }

    #[test]
    fn diff_load_reports_thousandths() {
        let prev = [ClusterTimes {
            busy: 100,
            total: 1000,
        }; 3];
        let cur = [ClusterTimes {
            busy: 200,
            total: 1200,
        }; 3];
        // Δbusy=100 Δtotal=200 → 500‰
        assert_eq!(diff_load(&prev, &cur), [500, 500, 500]);
    }

    #[test]
    fn diff_load_zero_total_is_unavailable() {
        let prev = [ClusterTimes {
            busy: 100,
            total: 1000,
        }; 3];
        let cur = [ClusterTimes {
            busy: 100,
            total: 1000,
        }; 3];
        assert_eq!(diff_load(&prev, &cur), [-1, -1, -1]);
    }

    #[test]
    fn diff_load_wraparound_is_unavailable() {
        let prev = [ClusterTimes {
            busy: 900,
            total: 1000,
        }; 3];
        let cur = [ClusterTimes {
            busy: 10,
            total: 50,
        }; 3];
        assert_eq!(diff_load(&prev, &cur), [-1, -1, -1]);
    }

    #[test]
    fn pick_target_ignores_unavailable_and_prefers_idle() {
        let allow = [true, true, true];
        assert_eq!(
            pick_target(&[500, 200, 300], &allow, None, &[0; 3], &topo()),
            Some(1)
        );
        assert_eq!(
            pick_target(&[-1, 400, 300], &allow, None, &[0; 3], &topo()),
            Some(2)
        );
        assert_eq!(
            pick_target(&[-1, -1, -1], &allow, None, &[0; 3], &topo()),
            None
        );
    }

    /// 更空的簇配额已满时，退到次优簇而不是整轮跳过。
    /// 单核 hp 只放 1 个：多 Worker 场景里 hp 一满，p 还空着
    #[test]
    fn pick_target_falls_back_when_best_is_full() {
        let t = topo();
        let allow = [false, true, true];
        // hp 更空（100）但已满 1 个，p 还有位置
        assert_eq!(
            pick_target(&[-1, 200, 100], &allow, None, &[0, 0, 1], &t),
            Some(1)
        );
        // 两簇都满：没有候选，由调用方记 SKIP_QUOTA
        assert_eq!(
            pick_target(&[-1, 200, 100], &allow, None, &[0, 6, 1], &t),
            None
        );
        // 自己就在满额的那一簇：允许留下，不能把已在里面的线程赶走
        assert_eq!(
            pick_target(&[-1, 300, 100], &allow, Some(2), &[0, 0, 1], &t),
            Some(2)
        );
    }

    /// hp→p 是合法方向：线程在超大核、p 更空时退回 p，给渲染腾地方
    #[test]
    fn pick_target_moves_down_from_hp_to_p() {
        let t = topo();
        let allow = [false, true, true];
        assert_eq!(
            pick_target(&[-1, 120, 400], &allow, Some(2), &[0, 0, 0], &t),
            Some(1)
        );
    }

    /// 基准只在线程确实落在单簇时用它，跨簇规则不能替内核假设位置
    #[test]
    fn current_cluster_requires_single_cluster() {
        let t = topo();
        assert_eq!(current_cluster(&t.p_core, &t), Some(1));
        assert_eq!(current_cluster(&t.hp_core, &t), Some(2));
        let mut both = t.p_core;
        both.or(&t.hp_core);
        assert_eq!(current_cluster(&both, &t), None);
    }

    #[test]
    fn pick_target_keeps_current_when_tied() {
        let allow = [false, true, true];
        // 当前在 hp，与 p 同负载时保持不动
        assert_eq!(
            pick_target(&[-1, 300, 300], &allow, Some(2), &[0; 3], &topo()),
            Some(2)
        );
    }

    #[test]
    fn weighted_avg_counts_cores() {
        let allow = [false, true, true];
        // p 有 3 核负载 400，hp 有 1 核负载 800 → (1200+800)/4 = 500
        assert_eq!(weighted_avg(&[-1, 400, 800], &allow, &topo()), 500);
        assert_eq!(weighted_avg(&[-1, -1, -1], &allow, &topo()), -1);
    }

    #[test]
    fn target_rejects_e_core_and_empty_intersection() {
        let t = topo();
        let allow = [true, true, true];
        let load = [100, 300, 200];
        // e-core 已经是最低层，再往下没有收益
        assert!(!target_ok(0, &load, &allow, &t.present_cpus, &t));
        // hp 单核允许进入，靠负载反馈自限
        assert!(target_ok(2, &load, &allow, &t.present_cpus, &t));
        assert!(target_ok(1, &load, &allow, &t.present_cpus, &t));
        // 交集为空
        let empty = CpuSet::new();
        assert!(!target_ok(1, &load, &allow, &empty, &t));
    }

    #[test]
    fn target_cpus_never_exceeds_allow_set() {
        let t = topo();
        let mut allowed = CpuSet::new();
        allowed.set(5);
        let got = target_cpus(1, &allowed, &t).unwrap();
        assert_eq!(got.count(), 1);
        assert!(got.is_set(5));
        assert_eq!(target_cpus(2, &allowed, &t), None);
    }

    #[test]
    fn judge_needs_three_confirms() {
        let cfg = cfg_with("judge", "com.test.game=p-core,hp-core\n");
        let t = topo();
        let mut cpus = CpuSet::new();
        cpus.or(&t.p_core);
        cpus.or(&t.hp_core);
        let cache = cache_with("com.test.game", "Thread-7", cpus);

        let mut st = SchedState::new();
        st.set_mode(SchedMode::On);
        let now = Instant::now();
        // 起始时刻设为过去，绕开 2s 最小驻留
        st.threads.insert(
            1001,
            ThreadState {
                first_seen: now - Duration::from_secs(5),
                ..ThreadState::new(now)
            },
        );
        let load = [-1, 600, 200];
        assert!(st.tick_at(&cfg, &cache, load, now).is_empty());
        assert!(st.tick_at(&cfg, &cache, load, now).is_empty());
        let mv = st.tick_at(&cfg, &cache, load, now);
        assert_eq!(mv.len(), 1);
        assert_eq!(mv[0].cpus.to_range_string(), "7");
    }

    /// 目标簇必须完整落在所属组的生效集合内。真机上 `/background(0-3)` 的线程
    /// 被选中 p-core(4-6) 后写 EINVAL，就是因为这里只看 `blocked`（按规则目标算），
    /// 换了新目标却没重新求交
    #[test]
    fn group_effective_blocks_out_of_range_target() {
        let (cfg, mut cache) = span_cache("grp_range");
        let t = topo();
        // 线程在 background 组，生效集合只有小核
        cache.tasks.get_mut(&1001).unwrap().group_eff = Some(t.e_core);
        let mut st = state_for(&cache, SchedMode::On);
        let now = Instant::now();
        // hp 负载最低，模型本来会把它迁到 7
        for _ in 0..4 {
            assert!(
                st.tick_at(&cfg, &cache, [-1, 600, 100], now).is_empty(),
                "0-3 组不能迁到 7"
            );
        }
        assert_eq!(st.moved, 0);
        assert!(st.skip[SKIP_GROUP] > 0, "应计入组限制而不是负载判据");
    }

    /// 组允许时不能误拦：生效集合覆盖目标簇就该照常迁
    #[test]
    fn group_effective_allows_in_range_target() {
        let (cfg, mut cache) = span_cache("grp_ok");
        let t = topo();
        cache.tasks.get_mut(&1001).unwrap().group_eff = Some(t.present_cpus);
        let mut st = state_for(&cache, SchedMode::On);
        let now = Instant::now();
        for _ in 0..3 {
            st.tick_at(&cfg, &cache, [-1, 600, 100], now);
        }
        assert_eq!(st.skip[SKIP_GROUP], 0, "组允许时不该记组限制");
    }

    #[test]
    fn shadow_counts_would_once() {
        let cfg = cfg_with("shadow", "com.test.game=p-core,hp-core\n");
        let t = topo();
        let mut cpus = CpuSet::new();
        cpus.or(&t.p_core);
        cpus.or(&t.hp_core);
        let cache = cache_with("com.test.game", "Thread-7", cpus);

        let mut st = SchedState::new();
        st.set_mode(SchedMode::Shadow);
        let now = Instant::now();
        st.threads.insert(
            1001,
            ThreadState {
                first_seen: now - Duration::from_secs(5),
                ..ThreadState::new(now)
            },
        );
        let load = [-1, 600, 300];
        for _ in 0..6 {
            st.tick_at(&cfg, &cache, load, now);
        }
        // shadow 不产生 Move，但 would 只累计一次
        assert_eq!(st.would, 1);
        assert_eq!(st.moved, 0);
    }

    /// 核心隔离断言：shadow 无论跑多少轮都不能产出可执行迁移，
    /// 也不能把自己标记成「写过亲和性」
    #[test]
    fn shadow_never_yields_moves() {
        let (cfg, cache) = span_cache("shadow_moves");
        let mut st = state_for(&cache, SchedMode::Shadow);
        let mut moves = 0;
        for _ in 0..12 {
            moves += st
                .tick_at(&cfg, &cache, [-1, 600, 300], Instant::now())
                .len();
        }
        assert_eq!(moves, 0, "shadow 不得产出任何 Move");
        assert_eq!(st.would, 1);
        assert_eq!(st.moved, 0);
        let th = st.threads.get(&1001).unwrap();
        assert!(!th.own, "shadow 不能把线程标记为已迁移");
        assert_eq!(th.applied.count(), 0, "shadow 不能记录写入过的集合");
    }

    /// on 模式照旧产出候选，但状态要等回填成功才提交
    #[test]
    fn on_mode_only_commits_after_confirmation() {
        let (cfg, cache) = span_cache("on_confirm");
        let mut st = state_for(&cache, SchedMode::On);
        let now = Instant::now();
        assert!(st.tick_at(&cfg, &cache, [-1, 600, 200], now).is_empty());
        assert!(st.tick_at(&cfg, &cache, [-1, 600, 200], now).is_empty());
        let mv = st.tick_at(&cfg, &cache, [-1, 600, 200], now);
        assert_eq!(mv.len(), 1);
        assert_eq!(mv[0].cpus.to_range_string(), "7");
        // 尚未回填：moved 与落点都还是旧的
        assert_eq!(st.moved, 0);
        assert!(!st.threads[&1001].own);
        assert_eq!(st.threads[&1001].cur, None);

        st.settle(&mv[0], AffinityOutcome::Set, None);
        assert_eq!(st.moved, 1);
        let th = &st.threads[&1001];
        assert!(th.own);
        assert_eq!(th.cur, Some(2));
        assert_eq!(th.applied.to_range_string(), "7");
    }

    /// 合法裁剪：内核只接受了目标的子集时，落点按子集记。
    /// 若仍按目标记，下一轮会判成「缓存与上次写入不一致」并清空状态，
    /// 线程在两个集合之间来回迁
    #[test]
    fn settle_records_trimmed_actual() {
        let (_, cache) = span_cache("trimmed");
        let mut st = state_for(&cache, SchedMode::On);
        let mut target = CpuSet::new();
        target.set(6);
        target.set(7);
        let m = Move {
            tid: 1001,
            target: 2,
            cpus: target,
            comm: "Thread-7".into(),
        };
        let mut actual = CpuSet::new();
        actual.set(7);
        st.settle(&m, AffinityOutcome::Set, Some(actual));

        assert_eq!(st.moved, 1);
        assert_eq!(st.threads[&1001].applied, actual, "按回读到的集合记账");
        assert_eq!(st.threads[&1001].cur, Some(2));
    }

    /// EPERM/EINVAL 这类失败不能伪装成迁移成功
    #[test]
    fn failed_move_keeps_old_state_and_counts_failure() {
        let (cfg, cache) = span_cache("move_failed");
        let mut st = state_for(&cache, SchedMode::On);
        let now = Instant::now();
        st.tick_at(&cfg, &cache, [-1, 600, 200], now);
        st.tick_at(&cfg, &cache, [-1, 600, 200], now);
        let mv = st.tick_at(&cfg, &cache, [-1, 600, 200], now);
        assert_eq!(mv.len(), 1);

        st.settle(
            &mv[0],
            AffinityOutcome::Failed(crate::apply_affinity::ApplyErrorKind::Other),
            None,
        );
        assert_eq!(st.moved, 0, "失败不能计入 moved");
        assert_eq!(st.failed, 1);
        let th = &st.threads[&1001];
        assert!(!th.own);
        assert_eq!(th.cur, None, "失败必须保留旧落点");
        // 冷却生效：下一轮不会立刻重试同一个注定失败的调用
        assert!(th.last_move.is_some());
    }

    #[test]
    fn gone_thread_is_forgotten_not_counted() {
        let (cfg, cache) = span_cache("move_gone");
        let mut st = state_for(&cache, SchedMode::On);
        let now = Instant::now();
        st.tick_at(&cfg, &cache, [-1, 600, 200], now);
        st.tick_at(&cfg, &cache, [-1, 600, 200], now);
        let mv = st.tick_at(&cfg, &cache, [-1, 600, 200], now);
        assert_eq!(mv.len(), 1);

        st.settle(&mv[0], AffinityOutcome::Gone, None);
        assert_eq!(st.moved, 0);
        assert!(!st.threads.contains_key(&1001));
    }

    /// 起一个真实线程并命名，用于验证「决策没有落到系统调用上」
    fn spawn_named(name: &str) -> (std::thread::JoinHandle<()>, i32) {
        let (tx, rx) = std::sync::mpsc::channel();
        let name = name.to_string();
        let handle = std::thread::spawn(move || {
            let c_name = std::ffi::CString::new(name).unwrap();
            unsafe {
                libc::pthread_setname_np(libc::pthread_self(), c_name.as_ptr());
            }
            let tid = unsafe { libc::syscall(libc::SYS_gettid) as i32 };
            tx.send(tid).unwrap();
            std::thread::park();
        });
        let tid = rx.recv().expect("线程未启动");
        (handle, tid)
    }

    /// 端到端：影子模式跑满 12 轮后，真实线程的亲和性必须一字未改
    #[test]
    fn shadow_never_touches_real_affinity() {
        let (handle, tid) = spawn_named("Thread-7");
        let t = topo();
        // 假拓扑的三档是 0-3 / 4-6 / 7，这条要真把 4-7 写进内核。
        // 4 核的 CI runner 上这些核不存在（EINVAL），写入都做不到，
        // 断言「写完之后没被 shadow 改掉」就没有意义——直接跳过。
        // 判定逻辑由 tick / would 那几条纯计算用例覆盖，不靠这条
        if CpuSet::get_affinity(tid).is_none_or(|eff| eff.count() < 8) {
            handle.thread().unpark();
            handle.join().unwrap();
            return;
        }
        let mut allowed = CpuSet::new();
        allowed.or(&t.p_core);
        allowed.or(&t.hp_core);
        assert_eq!(
            crate::apply_affinity::affinity_apply(
                tid,
                &allowed,
                None,
                &t,
                crate::apply_affinity::ApplyReason::Rule,
                "Thread-7",
                false,
            )
            .0,
            AffinityOutcome::Set
        );

        let cfg = cfg_with("shadow_real", "com.test.game=p-core,hp-core\n");
        let mut cache = ProcCache::new();
        cache.tasks.insert(
            tid,
            crate::cache::TaskEntry {
                pid: 100,
                pkg: "com.test.game".to_string(),
                want: allowed,
                cpus: allowed,
                cpuset_dir: String::new(),
                is_thread_rule: false,
                unmatched: false,
                comm: "Thread-7".to_string(),
                applied: true,
                group: crate::cpuset::SysGroup::Unknown,
                group_eff: None,
                blocked: false,
                source: crate::policy::PolicySource::UserRule,
                cap_hint: None,
                follow: None,
            },
        );
        let mut st = state_for(&cache, SchedMode::Shadow);
        for _ in 0..12 {
            assert!(
                st.tick_at(&cfg, &cache, [-1, 600, 100], Instant::now())
                    .is_empty()
            );
        }
        // 判定确实成型（否则这条断言没有意义）
        assert_eq!(st.would, 1);
        // 但内核里的亲和性必须还是 p-core ∪ hp-core
        assert_eq!(CpuSet::get_affinity(tid).expect("读取亲和性失败"), allowed);

        handle.thread().unpark();
        handle.join().unwrap();
    }

    /// 超过 MAX_ACTIVE_PIDS 时所有 pid 都必须轮到
    #[test]
    fn active_pid_rotation_covers_all() {
        let total = 20;
        let mut cursor = 0;
        let mut seen = vec![false; total];
        for _ in 0..total.div_ceil(MAX_ACTIVE_PIDS) {
            let (start, next) = rotate_start(total, cursor, MAX_ACTIVE_PIDS);
            for k in 0..MAX_ACTIVE_PIDS {
                seen[(start + k) % total] = true;
            }
            cursor = next;
        }
        assert!(seen.iter().all(|v| *v), "存在永远轮不到的 pid");
    }

    #[test]
    fn rotation_survives_pid_count_change() {
        // 进程数变化只改变取模基数，游标不会退回 0 造成重复取样
        assert_eq!(rotate_start(10, 8, 8), (8, 6));
        assert_eq!(rotate_start(5, 9, 3), (4, 2));
        assert_eq!(rotate_start(12, 6, 8), (6, 2));
    }

    #[test]
    fn rule_rescan_resets_state() {
        let cfg = cfg_with("rescan", "com.test.game=p-core,hp-core\n");
        let t = topo();
        let mut cpus = CpuSet::new();
        cpus.or(&t.p_core);
        cpus.or(&t.hp_core);
        let mut cache = cache_with("com.test.game", "Thread-7", cpus);

        let mut st = SchedState::new();
        st.set_mode(SchedMode::On);
        let now = Instant::now();
        st.threads.insert(
            1001,
            ThreadState {
                cur: Some(2),
                own: true,
                applied: {
                    let mut s = CpuSet::new();
                    s.set(7);
                    s
                },
                streak: 0,
                last_move: Some(now),
                first_seen: now - Duration::from_secs(5),
                ..ThreadState::new(now)
            },
        );
        // 模拟规则重扫：缓存里的集合被改回允许集合
        cache.tasks.get_mut(&1001).unwrap().cpus = cpus;
        st.tick_at(&cfg, &cache, [-1, 600, 200], now);
        let state = st.threads.get(&1001).unwrap();
        assert!(!state.own);
        assert_eq!(state.cur, None);
    }

    /// 刚从 hp 迁回 p，20 秒后又想回 hp：反悔冷却必须拦住，
    /// 否则单核簇会被单个线程反复打满又放空
    #[test]
    fn reverse_move_is_bounced() {
        let (cfg, cache) = span_cache("bounce");
        let mut st = state_for(&cache, SchedMode::On);
        let now = Instant::now();
        {
            let th = st.threads.get_mut(&1001).unwrap();
            th.own = true;
            th.cur = Some(1);
            th.last_from = Some(2);
            th.last_move = Some(now - Duration::from_secs(20));
            // 缓存里的集合必须与 applied 一致，否则会被当成规则重扫而清空状态
            th.applied = cache.tasks[&1001].cpus;
        }
        let mv = st.tick_at(&cfg, &cache, [-1, 600, 100], now);
        assert!(mv.is_empty(), "反悔冷却内不得迁回");
        assert_eq!(st.bounced, 1);
    }

    /// shadow 必须与 on 在同一条负载轨迹上得出同一组结论。
    ///
    /// 早先 shadow 只更新 `cur` 与 `last_move`，`last_from` 与窗口预算都不记：
    /// 反悔冷却在影子里形同不存在，p → hp → p 的来回会被数成两次正常迁移。
    /// 用户拿 `would` 判断「开 S7 会迁几次」时，拿到的是偏高的数
    #[test]
    fn shadow_agrees_with_on_on_the_same_trace() {
        // 两份独立的缓存：on 那边要把真实落点同步回去，混用会被 shadow 看见
        let (cfg, mut cache_on) = span_cache("shadow_trace_on");
        let (_, cache_sh) = span_cache("shadow_trace_sh");
        let mut on = state_for(&cache_on, SchedMode::On);
        let mut shadow = state_for(&cache_sh, SchedMode::Shadow);
        // 两条路径从同一处境出发：先落在 hp，`last_from` 才有意义。
        // 从「从未迁移」开始的话，第一次迁移的出发簇是空的，反悔路径走不到
        for st in [&mut on, &mut shadow] {
            let th = st.threads.get_mut(&1001).unwrap();
            th.own = true;
            th.cur = Some(2);
            th.applied = cache_on.tasks[&1001].cpus;
        }
        let t0 = Instant::now();
        // 前 60 秒 p 更空（迁下去），之后反转成 hp 更空（想迁回来 = 反悔方向）
        for i in 0..240u64 {
            let now = t0 + Duration::from_secs(i);
            let load = if i < 60 {
                [-1, 100, 600]
            } else {
                [-1, 600, 100]
            };
            if let Some(m) = on.tick_at(&cfg, &cache_on, load, now).first() {
                on.settle_at(m, AffinityOutcome::Set, None, now);
                // 与 main.rs 同口径：把内核接受的集合写回缓存，
                // 否则下一轮会被判成「规则重扫」把状态清空，每秒都迁一次
                if let Some(e) = cache_on.tasks.get_mut(&1001) {
                    e.cpus = m.cpus;
                }
            }
            shadow.tick_at(&cfg, &cache_sh, load, now);
        }
        assert!(on.moved >= 2, "轨迹本身要能迁两次，断言才有意义");
        assert!(on.bounced >= 1, "反悔方向必须被拦过，否则没测到目标");
        assert_eq!(shadow.would, on.moved, "影子候选数必须等于真实迁移数");
        assert_eq!(shadow.bounced, on.bounced, "反悔拦截次数必须一致");
        assert_eq!(shadow.frozen, on.frozen, "冻结判定必须一致");
    }

    /// 影子迁移也要占配额：不占的话同一轮里多个线程都会被判进同一簇，
    /// 而真开 S7 时第二个线程会被 quota 挡住
    #[test]
    fn shadow_moves_consume_cluster_quota() {
        let cfg = cfg_with("shadow_quota", "com.test.game=p-core,hp-core\n");
        let t = topo();
        let mut cpus = CpuSet::new();
        cpus.or(&t.p_core);
        cpus.or(&t.hp_core);
        let mut cache = cache_with("com.test.game", "Thread-7", cpus);
        cache.tasks.insert(
            1002,
            crate::cache::TaskEntry {
                pid: 100,
                pkg: "com.test.game".into(),
                want: cpus,
                cpus,
                cpuset_dir: String::new(),
                is_thread_rule: false,
                unmatched: false,
                comm: "Thread-8".into(),
                applied: true,
                group: crate::cpuset::SysGroup::Unknown,
                group_eff: None,
                blocked: false,
                source: crate::policy::PolicySource::UserRule,
                cap_hint: None,
                follow: None,
            },
        );
        let mut st = state_for(&cache, SchedMode::Shadow);
        let now = Instant::now();
        for _ in 0..4 {
            for th in st.threads.values_mut() {
                th.first_seen = now - Duration::from_secs(5);
            }
            let _ = st.tick_at(&cfg, &cache, [-1, 600, 50], now);
        }
        // hp 只有 1 核：影子迁走一个之后，第二个必须退到 p，而不是也去 hp
        let landed: Vec<Option<u8>> = (1001..=1002)
            .map(|tid| st.threads.get(&tid).and_then(|t| t.cur))
            .collect();
        assert_eq!(
            landed.iter().filter(|c| **c == Some(2)).count(),
            1,
            "hp 配额为 1，影子模式也不能挤进两个：{:?}",
            landed
        );
    }

    /// 三次确认必须指向同一个簇：负载在 p 与 hp 之间交替时，
    /// 旧实现照样在第三轮凑满计数并迁移，三次确认形同虚设。
    /// 直接调 `judge`，把 `base` 固定住，避免 `decide` 的加权平均干扰判定
    #[test]
    fn confirm_streak_restarts_when_target_flips() {
        let t = topo();
        let mut allowed = CpuSet::new();
        allowed.or(&t.p_core);
        allowed.or(&t.hp_core);
        let home = crate::rule_match::AffinityResult {
            cpus: allowed,
            cpuset_dir: String::new(),
            is_thread_rule: true,
            unmatched: false,
            spec: crate::config::MatchSpecificity::Exact,
            hits: 1,
            hit_pattern: None,
        };
        let allow = [false, true, true];
        let placed = [0u16; 3];
        let now = Instant::now();
        let mut th = ThreadState::new(now - Duration::from_secs(10));

        // hp 最空 → 候选 hp，计 1
        assert!(matches!(
            judge(
                &mut th,
                &home,
                &allow,
                [-1, 600, 100],
                600,
                &t,
                now,
                &placed,
                SchedMode::On,
                None,
                Role::Worker
            ),
            Action::Nothing
        ));
        assert_eq!((th.streak, th.streak_target), (1, Some(2)));

        // p 最空 → 换了目标：计数必须从 1 重来，而不是累到 2
        assert!(matches!(
            judge(
                &mut th,
                &home,
                &allow,
                [-1, 100, 600],
                600,
                &t,
                now,
                &placed,
                SchedMode::On,
                None,
                Role::Worker
            ),
            Action::Nothing
        ));
        assert_eq!(th.streak, 1, "目标变了不能继续累加");
        assert_eq!(th.streak_target, Some(1));
    }

    /// 后台线程要比 Worker 难搬：同样的负载轨迹，Worker 过了 5 秒就能走，
    /// 后台必须等满 10 秒，窗口预算也从 3 降到 2。
    ///
    /// 只断言「参数表不同」没有意义——要证明 judge 真的按角色取了不同的表
    #[test]
    fn background_waits_longer_than_worker() {
        let t = topo();
        let mut allowed = CpuSet::new();
        allowed.or(&t.p_core);
        allowed.or(&t.hp_core);
        let home = crate::rule_match::AffinityResult {
            cpus: allowed,
            cpuset_dir: String::new(),
            is_thread_rule: true,
            unmatched: false,
            spec: crate::config::MatchSpecificity::Exact,
            hits: 1,
            hit_pattern: None,
        };
        let allow = [false, true, true];
        let placed = [0u16; 3];
        let now = Instant::now();
        // 进池 7 秒：Worker 已过 5 秒驻留，后台还差 3 秒
        let mut worker = ThreadState::new(now - Duration::from_secs(7));
        let mut back = ThreadState::new(now - Duration::from_secs(7));

        let w = judge(
            &mut worker,
            &home,
            &allow,
            [-1, 600, 100],
            600,
            &t,
            now,
            &placed,
            SchedMode::On,
            None,
            Role::Worker,
        );
        assert!(
            matches!(w, Action::Nothing),
            "Worker 过驻留就该进入确认计数"
        );

        let b = judge(
            &mut back,
            &home,
            &allow,
            [-1, 600, 100],
            600,
            &t,
            now,
            &placed,
            SchedMode::On,
            None,
            Role::Background,
        );
        assert!(
            matches!(b, Action::Skip(SKIP_DWELL)),
            "后台线程 7 秒还不够，应报驻留不足"
        );
        assert_eq!(back.budget, BACKGROUND_JITTER.budget, "预算要按角色刷新");
    }

    /// 采样不可用（`/proc/stat` 读不出）也要计入空转降频：
    /// 旧实现只看「允许集合不足」，这类设备会一直每秒空转
    #[test]
    fn sample_failure_counts_toward_idle_backoff() {
        let mut st = SchedState::new();
        // 让 note_round 看到本轮跳过全部来自采样不可用
        st.skip[SKIP_SAMPLE] = MAX_PROBE as u64;
        for _ in 0..IDLE_ROUNDS {
            st.note_round(MAX_PROBE as u64, MAX_PROBE as u64, false);
        }
        assert!(st.idle_rounds >= IDLE_ROUNDS);
        assert!(
            st.idle_sample,
            "降频原因要能被区分，状态文案才不是「规则单簇」"
        );

        // 恢复正常判定后立刻清零
        st.skip[SKIP_SAMPLE] = 0;
        st.note_round(MAX_PROBE as u64, 0, false);
        assert_eq!(st.idle_rounds, 0);
        assert!(!st.idle_sample);
    }

    /// 跳过原因的标签与计数槽必须一一对应（Web 按标签下标取数）
    #[test]
    fn skip_labels_match_counter_slots() {
        assert_eq!(SKIP_LABELS.len(), SchedState::new().skip.len());
    }

    /// 同一目标连续三轮才真正提交迁移
    #[test]
    fn confirm_streak_needs_three_rounds_on_same_target() {
        let (cfg, cache) = span_cache("streak_same");
        let mut st = state_for(&cache, SchedMode::On);
        let now = Instant::now();
        let load = [-1, 600, 100];
        assert!(st.tick_at(&cfg, &cache, load, now).is_empty());
        assert!(st.tick_at(&cfg, &cache, load, now).is_empty());
        let mv = st.tick_at(&cfg, &cache, load, now);
        assert_eq!(mv.len(), 1, "第三轮应产出一次迁移");
        assert_eq!(mv[0].target, 2);
        assert_eq!(st.threads[&1001].streak, 0, "提交后计数归零");
    }

    /// 预算窗口内迁移三次即冻结，且不再产出 Move
    #[test]
    fn repeated_moves_freeze_the_thread() {
        let (cfg, cache) = span_cache("freeze");
        let mut st = state_for(&cache, SchedMode::On);
        let now = Instant::now();
        for target in [2u8, 1, 2] {
            st.threads.get_mut(&1001).unwrap().streak = CONFIRM_TICKS - 1;
            let m = Move {
                tid: 1001,
                target,
                cpus: CpuSet::new(),
                comm: "Thread-7".into(),
            };
            st.settle(&m, AffinityOutcome::Set, None);
        }
        assert_eq!(st.frozen, 1);
        assert!(st.threads[&1001].frozen);
        assert!(
            st.tick_at(&cfg, &cache, [-1, 900, 10], now).is_empty(),
            "冻结后不得继续迁移"
        );
    }

    /// 端到端：真机上最常见的那类线程（Java 线程池命名）在包级 all 规则下
    /// 应该真的被 S7 迁到 p-core。改动前三件事各自都对，但没有一条线程
    /// 走得到判定，这个用例锁的是「候选池真的非空」
    #[test]
    fn pool_worker_in_cross_cluster_rule_moves() {
        let cfg = cfg_with("pool", "com.test.game=e-core,p-core\n");
        let t = topo();
        let mut cpus = t.e_core;
        cpus.or(&t.p_core);
        let cache = cache_with("com.test.game", "pool-3-thread-1", cpus);
        let mut st = state_for(&cache, SchedMode::On);
        let now = Instant::now();
        st.threads.get_mut(&1001).unwrap().first_seen = now - Duration::from_secs(5);
        let mut moved = Vec::new();
        for _ in 0..4 {
            moved = st.tick_at(&cfg, &cache, [452, 126, 80], now);
            if !moved.is_empty() {
                break;
            }
        }
        assert_eq!(moved.len(), 1, "线程池线程应被迁出");
        assert_eq!(moved[0].cpus.to_range_string(), "4-6");
        assert_eq!(st.skip[SKIP_ROLE], 0, "pool-* 不该再算角色不可迁");
    }

    /// 认不出的名字要落在快照里，供日志提示「该补哪条命名」。
    /// 系统线程（Signal Catcher）不该被扩表误收成 Worker
    #[test]
    fn unknown_comm_is_sampled_for_diagnostics() {
        let cfg = cfg_with("unknown", "com.test.game=e-core,p-core\n");
        let t = topo();
        let mut cpus = t.e_core;
        cpus.or(&t.p_core);
        let cache = cache_with("com.test.game", "Signal Catcher", cpus);
        let mut st = state_for(&cache, SchedMode::On);
        let now = Instant::now();
        for _ in 0..3 {
            let _ = st.tick_at(&cfg, &cache, [452, 126, 80], now);
        }
        let snap = st.snapshot();
        assert!(
            snap.unknown.iter().any(|(n, _)| n == "Signal Catcher"),
            "未识别线程名没有被采样：{:?}",
            snap.unknown
        );
        assert!(st.skip[SKIP_ROLE] > 0);
    }

    /// 单核簇配额为 1：hp 已被占住时，第二个线程退到 p，绝不挤进同一核。
    /// 旧行为是整轮跳过——线程干等，而 p 明明空着
    #[test]
    fn full_single_core_cluster_sends_thread_to_p() {
        let cfg = cfg_with("quota", "com.test.game=p-core,hp-core\n");
        let t = topo();
        let mut cpus = CpuSet::new();
        cpus.or(&t.p_core);
        cpus.or(&t.hp_core);
        let mut cache = cache_with("com.test.game", "Thread-7", cpus);
        cache.tasks.insert(
            1002,
            crate::cache::TaskEntry {
                pid: 100,
                pkg: "com.test.game".into(),
                want: cpus,
                cpus,
                cpuset_dir: String::new(),
                is_thread_rule: false,
                unmatched: false,
                comm: "Thread-8".into(),
                applied: true,
                group: crate::cpuset::SysGroup::Unknown,
                group_eff: None,
                blocked: false,
                source: crate::policy::PolicySource::UserRule,
                cap_hint: None,
                follow: None,
            },
        );
        let mut st = state_for(&cache, SchedMode::On);
        let now = Instant::now();
        {
            let th = st.threads.get_mut(&1002).unwrap();
            th.cur = Some(2);
            th.own = true;
            // applied 必须与缓存一致，否则会被判成「外部改写」而整条重置，
            // 占位随之消失，配额断言就成了假通过
            th.applied = cpus;
        }
        for _ in 0..4 {
            for th in st.threads.values_mut() {
                th.first_seen = now - Duration::from_secs(5);
            }
            let _ = st.tick_at(&cfg, &cache, [-1, 50, 700], now);
        }
        // 关键断言：hp 配额为 1 已被 1002 占住，1001 绝不能挤进去。
        // 至于它最终落在 p 还是保持原样，取决于负载差是否够 LOAD_GAP，
        // 那是判据的事，配额只负责「不许超额」
        assert_ne!(st.threads[&1001].cur, Some(2), "hp 满额时不得挤入");
        assert_eq!(st.threads[&1002].cur, Some(2));
    }

    /// 两个候选簇都满额才记 SKIP_QUOTA：这才是「配额拦住了」，
    /// 与「目标没有明显更空」必须分开，否则日志读不出瓶颈
    #[test]
    fn quota_skip_only_when_every_cluster_is_full() {
        let cfg = cfg_with("quota2", "com.test.game=p-core,hp-core\n");
        let t = topo();
        let mut cpus = CpuSet::new();
        cpus.or(&t.p_core);
        cpus.or(&t.hp_core);
        let cache = cache_with("com.test.game", "Thread-7", cpus);
        let mut st = state_for(&cache, SchedMode::On);
        let now = Instant::now();
        {
            let th = st.threads.get_mut(&1001).unwrap();
            th.first_seen = now - Duration::from_secs(5);
        }
        // 先用 6 个线程把 p 占满，再把 hp 也占满
        for tid in 2000..2008 {
            st.threads.insert(
                tid,
                ThreadState {
                    cur: Some(if tid < 2006 { 1 } else { 2 }),
                    own: true,
                    first_seen: now - Duration::from_secs(5),
                    ..ThreadState::new(now)
                },
            );
        }
        for _ in 0..4 {
            for th in st.threads.values_mut() {
                th.first_seen = now - Duration::from_secs(5);
            }
            let _ = st.tick_at(&cfg, &cache, [-1, 700, 50], now);
        }
        assert!(st.skip[SKIP_QUOTA] >= 1, "两簇都满时应记配额跳过");
        assert_eq!(st.threads[&1001].cur, None, "没有位置时不应强行迁移");
    }

    #[test]
    fn critical_thread_is_blocked() {
        let cfg = cfg_with("critical", "com.test.game=p-core,hp-core\n");
        let t = topo();
        let mut cpus = CpuSet::new();
        cpus.or(&t.p_core);
        cpus.or(&t.hp_core);
        let cache = cache_with("com.test.game", "RenderThread", cpus);

        let mut st = SchedState::new();
        st.set_mode(SchedMode::On);
        let now = Instant::now();
        for _ in 0..4 {
            st.tick_at(&cfg, &cache, [-1, 600, 200], now);
        }
        assert_eq!(st.moved, 0);
        assert!(st.blocked >= 1);
    }
}
