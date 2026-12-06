use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::apply_affinity::{AffinityOutcome, ApplyReason, affinity_apply};
use crate::config::AppConfig;
use crate::cpuset::{CpuSet, SysGroup};
use crate::lifecycle::{LedgerNote, TaskIdentity};
use crate::rule_match::{comm_to_pkg, thread_affinity};

pub struct TaskEntry {
    pub pid: i32,
    pub pkg: String,
    /// 规则算出来的集合，原样保留。它可能被系统组裁小（见 `cpus`），
    /// 但恢复接管后要能回到这个值，所以不能只存裁剪后的结果
    pub want: CpuSet,
    /// 本轮实际写入的集合。正常情况下等于 `want`；cpuset 不可用时是
    /// `want ∩ 组生效集合`
    pub cpus: CpuSet,
    pub cpuset_dir: String,
    pub is_thread_rule: bool,
    /// `@unmatched=all` 兜出来的线程：只写掩码，不迁组
    pub unmatched: bool,
    /// 线程名。S7 判定角色、RT 匹配模式都要用，不再回读 /proc
    pub comm: String,
    /// 本进程是否成功把该线程写到过目标集合。为 false 时读回不一致是
    /// 「还没绑上」而不是「被外部改写」，不能记成漂移
    pub applied: bool,
    /// 线程所在的系统 cpuset 组。系统改组配置时会重置组内所有线程的亲和性，
    /// 只有接管到自己组里才不受影响
    pub group: SysGroup,
    /// 线程所在组的生效集合。`blocked` 只说明「规则目标」写不进去，
    /// S7 换簇时选的是另一个集合，必须拿这一份重新求交：真机上
    /// `/background(0-3)` 的线程被 S7 选中 p-core(4-6) 后写 EINVAL，
    /// 就是因为只看 `blocked` 看不到这个新目标越界。None = 组不限制
    pub group_eff: Option<CpuSet>,
    /// 目标集合与所在组的生效集合没有交集：写 cpuset 与 sched_setaffinity
    /// 都会被内核拒绝，继续尝试只会产生无效迁移
    pub blocked: bool,
    /// 当前目标由谁定：规则 / S7 落点 / 后台降档。
    /// 只在来源变化时打一行日志，用于回答「这个线程什么时候被降档了」
    pub source: PolicySource,
    /// 回读观测到的「组实际允许的上界」。
    ///
    /// 写 0-6、内核裁成 0-3 时记 (0-3, 时刻)：规划层拿它当 eff 的上界，
    /// 下一轮不再写一个注定被裁的集合，账本也不会记一个没生效的目标。
    /// 只在「真写过且回读比目标小」时落，读到一致即清——组放宽后自然恢复
    pub cap_hint: Option<(CpuSet, Instant)>,
    /// follow 档的防抖候选：上一轮读回的外部集合。连续两轮相同才并进目标，
    /// 单轮抖动不算（默认关，`@follow=on` 才写）
    pub follow: Option<CpuSet>,
}

/// `cap_hint` 的有效期。桶 `cpus` 变更通常在秒级，30 秒足够跨过一轮
/// 抖动窗口；再长会把「组已经放宽」的线程白白按小集合压半分钟
const CAP_HINT_TTL: Duration = Duration::from_secs(30);

/// 规划用的 eff：缓存值 ∩ 回读上界。
///
/// 两者各缺一角：缓存可能在桶刚变更的那几秒里偏宽，回读上界可能在组放宽
/// 后偏窄（有 TTL 兜底）。交集既不会写出被裁的目标，也不会在组放宽后
/// 一直停在小核上
fn plan_eff(eff: Option<String>, hint: Option<(CpuSet, Instant)>) -> Option<String> {
    let hint = hint
        .filter(|(c, at)| c.count() > 0 && at.elapsed() < CAP_HINT_TTL)
        .map(|(c, _)| c);
    let parsed = eff
        .as_deref()
        .map(|s| crate::cpuset::parse_cpu_ranges(s, None))
        .filter(|s| s.count() > 0);
    match (parsed, hint) {
        (Some(e), Some(h)) => {
            let mut inter = e;
            inter.and(&h);
            // 交集为空说明两个来源都对不上（组刚换桶）：用回读值，
            // 它至少是内核真实接受过的集合
            Some(if inter.count() == 0 { h } else { inter }.to_range_string())
        }
        (Some(e), None) => Some(e.to_range_string()),
        (None, Some(h)) => Some(h.to_range_string()),
        // 两边都没有才交给 fit_rule 判 Open，由它按「不猜」处理
        (None, None) => None,
    }
}

/// 把回读结果落到账本：写成功却与目标不一致时，`cpus` 记内核实际接受的
/// 集合，`cap_hint` 记其上界；回读一致就清上界（组已经放宽，没有理由继续
/// 把它压在小集合上）。
///
/// 只存规划值的话，一次「写 0-6 被裁成 0-3」会让账本永远停在 0-6：配额把
/// 它算成自由线程、算出 p 层可达，报出「p-core 偏空 57 点」，λ 又把这个
/// 不可达的容量算进 rho——一个错误喂给三条链路
fn apply_readback(e: &mut TaskEntry, target: &CpuSet, tid: i32) {
    let Some(cur) = CpuSet::get_affinity(tid) else {
        return;
    };
    if cur.count() == 0 {
        return;
    }
    if cur == *target {
        e.cap_hint = None;
        return;
    }
    if cur.subset_of(target) {
        e.cap_hint = Some((cur, Instant::now()));
    } else {
        // 跑到目标之外：不是组裁剪，是别人在写。上界不可外推，清掉
        e.cap_hint = None;
    }
    e.cpus = cur;
}

/// Own 组短路的定期复核周期（按周期同步轮次计）。
///
/// 32 轮 × 3-5 秒 ≈ 1.5-2.5 分钟：足够短，系统把线程挪出组后能在一两分钟内
/// 发现；也足够长，稳态下省掉绝大部分 `/proc/<tid>/cgroup` 打开。
/// Own 组由本模块自建，系统不会主动改组内线程，这是能短路的前提
const GROUP_RECHECK_ROUNDS: u64 = 32;

/// 是否需要补写组归属：只在「首次绑定 / 目标变更」、且线程确实不在
/// 目标组时做。稳态（`changed` 为假）与短路复用都不做，否则每轮一次
/// `/proc/<tid>/cgroup` 等于把 C08 省下的读取又还回去
fn need_verify_group(
    migrate: bool,
    dir: &str,
    changed: bool,
    reuse: bool,
    path: Option<&str>,
) -> bool {
    migrate && !dir.is_empty() && changed && !reuse && path.is_some_and(|p| !in_own_dir(p, dir))
}

/// 规则目录在 `cgroup` 里的层级相对路径（形如 `/AppOpt/6-7`）。
///
/// 必须相对：`group_effective*` 收的就是 `thread_cgroup` 这种相对路径，
/// 内部自己拼 `/dev/cpuset` 前缀。传绝对路径会拼成
/// `/dev/cpuset/dev/cpuset/AppOpt/6-7`，读不到就退回「组不限制」——
/// 短路分支里被组裁小的线程会因此按全集重写，被内核再收敛一次
fn own_dir_path(dir: &str) -> String {
    let base = crate::cpuset::base_cpuset();
    let name = base.rsplit('/').next().unwrap_or("AppOpt");
    if dir.is_empty() {
        format!("/{name}")
    } else {
        format!("/{name}/{dir}")
    }
}

/// 连续包络：把集合补成 `min..max`。组的 `cpus` 用它而不是精确并集，
/// 组名才可以是一段连续范围（`0-3,4-6` 这种目录名虽然合法，但难读、难核对）
fn envelope(set: &CpuSet) -> CpuSet {
    let mut env = CpuSet::new();
    let Some(lo) = (0..crate::cpuset::CPU_SETSIZE).find(|i| set.is_set(*i)) else {
        return env;
    };
    let hi = (0..crate::cpuset::CPU_SETSIZE)
        .rev()
        .find(|i| set.is_set(*i))
        .unwrap_or(lo);
    for c in lo..=hi {
        env.set(c);
    }
    env
}

/// 组目录 = **包络(规则 ∪ 降档 ∪ 本轮目标)**。
///
/// 组是长期容器，不是一次性决策：3.3.6 拿 `target.cpus` 当目录，前后台翻转
/// 就要把整包线程搬进搬出（真机一次翻转 200 个线程）。并上降档集合后，
/// 降档只改掩码、回前台也只改掩码，翻转零迁移。
/// 第三个集合是 λmod/S7 把目标推到包络外的兜底：越界时并进去，仍是一个组。
///
/// 返回 `(目录名, 是否因越界扩过)`，后者只用于播报。
fn dir_for_group(
    take_group: bool,
    rule: &CpuSet,
    floor: Option<&CpuSet>,
    target: &CpuSet,
    fallback: &str,
) -> (String, bool) {
    if !take_group {
        return (fallback.to_string(), false);
    }
    let mut base = *rule;
    if let Some(f) = floor {
        base.or(f);
    }
    let base_env = envelope(&base);
    let mut expanded = false;
    if target.count() > 0 && !target.subset_of(&base_env) {
        base.or(target);
        expanded = true;
    }
    let out = envelope(&base);
    if out.count() == 0 {
        (fallback.to_string(), false)
    } else {
        (out.to_range_string(), expanded)
    }
}

/// `@group=mask` 的承诺是「只写 sched_setaffinity」：它必须同时关掉迁组，
/// 不能只关组归属校验
fn migrates(group_own: bool, exempt: bool, take_group: bool) -> bool {
    group_own && !exempt && take_group
}

/// 是否该把线程迁进自己的组。pin 命中时无视 respect 的后台例外——
/// 那是「外部再写也不生效」的唯一手段
fn should_take_group(respect: bool, group: SysGroup, pinned: bool) -> bool {
    pinned || !(respect && group == SysGroup::Background)
}

/// pin 的目标必须与在线集合求交：规则写了 4-7，但这台机器 7 核下线时，
/// 组 `cpus` 写成 4-6 才能建得出来
fn pin_target(want: &CpuSet, online: Option<&CpuSet>) -> CpuSet {
    let mut n = *want;
    if let Some(on) = online {
        n.and(on);
    }
    n
}

/// 执行层该传什么目录。豁免包一律 `None`：`affinity_apply` 见到 `None`
/// 只写掩码、不碰 cpuset。传 `Some("")` 也不行——空串表示「迁到 base 组」，
/// 那仍然是在抢组归属
///
/// `task_apply` 与 `affinity_sync` 共用这一条判据：两处只要有一处口径不同，
/// 豁免包就会在周期同步里被迁进 AppOpt 组，与 LKT/Uperf 互相覆盖
fn cpuset_arg(exempt: bool, dir: &str) -> Option<&str> {
    (!exempt).then_some(dir)
}

/// 线程当前路径是否就在 `AppOpt/<dir>`。
///
/// `thread_cgroup` 返回的是层级相对路径（形如 `/AppOpt/6-7`），
/// `base_cpuset` 是绝对路径（形如 `/dev/cpuset/AppOpt`），只比最后一段
fn in_own_dir(path: &str, dir: &str) -> bool {
    let base = crate::cpuset::base_cpuset();
    let base = base.rsplit('/').next().unwrap_or("AppOpt");
    let p = path.trim_matches('/');
    if dir.is_empty() {
        p == base
    } else {
        p == format!("{}/{}", base, dir)
    }
}

/// 组名以本轮读到的 path 为准，读不到才退回缓存。
/// 反过来会在「系统刚把线程挪到另一个组」的那一轮里播报旧组名，
/// 与判定用的生效集合并列，读日志的人无法验证结论
fn resolve_group(path: Option<&str>, prev: Option<&TaskEntry>) -> SysGroup {
    path.map(crate::cpuset::classify_group)
        .or_else(|| prev.map(|old| old.group))
        .unwrap_or(SysGroup::Unknown)
}

/// 单条线程本轮的目标：能维持 S7 落点就维持，否则回到规则值。
///
/// 具体判据在 `policy::plan_entry`——那里是纯函数，这套判断错一次，
/// 日志里就会多出几百行 EINVAL 或几百次无效重绑，必须能脱离真机单测
use crate::policy::{Entry, PolicySource, plan};

/// S7 落点。带上完整线程身份：tid 会被内核复用，只凭号码判断会把
/// 上一条线程的落点套到刚创建的新线程上——新线程会被绑进一个更小的簇，
/// 而它从没参与过那次迁移的负载判断。
///
/// 身份判据统一走 `TaskIdentity::same_thread`，与生命周期账本、RT 所有权一致
#[derive(Clone, Copy)]
struct Landing {
    identity: crate::lifecycle::TaskIdentity,
    cpus: CpuSet,
}

/// 双模式共用进程缓存，eBPF 事件驱动增量维护，proc 模式触发全量重建
pub struct ProcCache {
    pub tasks: HashMap<i32, TaskEntry>,
    /// S7 接管落点：tid → 上次迁移成功写入的集合（附线程身份）。
    ///
    /// 必须单独存放，不能只记在 `TaskEntry` 里：proc 模式每 60 秒全量重建缓存，
    /// eBPF 模式配置变更也会 `clear()`，落点存在条目上会连同条目一起丢掉，
    /// 定期校验随后按规则原值重写，S7 的迁移活不过一个周期。
    /// 规则改小、组不再可达、线程退出时由 `landing_of` 与 `purge_*` 清掉。
    sched: HashMap<i32, Landing>,
    /// 周期同步轮次，只用于 Own 组短路的定期复核。由 `affinity_sync` 推进：
    /// 事件驱动路径不推进它，否则事件密集时复核周期会被压到几秒
    round: u64,
    /// 待落账的写入（B1b 写侧收敛）。热路径只入队，每轮结束时
    /// `flush_ledger` 一次性拿账本锁，不在每条线程上各进两次全局互斥。
    ///
    /// 不能在 `clear()` 里丢：清缓存是为了重建，账本记的是「我们动过谁」，
    /// 丢了就等于放弃释放那些线程
    pending: Vec<LedgerNote>,
    /// 上一轮看到的系统桶写入序号（`cgwatch::seq`）。
    ///
    /// 系统组线程的复用要跨轮判断「这期间桶有没有被写过」：序号变了说明
    /// 线程可能被搬进 cpus 完全相同的另一个桶，亲和性哨兵看不见这种搬家
    last_bucket_seq: u32,
}

/// 复用判据：不读 `/proc/<tid>/cgroup` 就沿用上一轮的组归属。
///
/// 系统组的线程也可以复用，前提是「自上次以来系统没写过任何桶」——
/// 被搬进 cpus 完全相同的另一个桶时亲和性哨兵看不见，只能靠桶写序号兜住。
/// 自建组不需要这个条件：系统不会把我们组里的线程搬走
fn can_reuse(
    applied: bool,
    group: SysGroup,
    round: u64,
    aff_same: bool,
    bucket_wrote: bool,
) -> bool {
    applied
        && !round.is_multiple_of(GROUP_RECHECK_ROUNDS)
        && aff_same
        && (group == SysGroup::Own || !bucket_wrote)
}

/// 同一线程两次迁组的最小间隔。远小于「前后台翻转」的间隔，
/// 正常使用不会触发；只在规则热改/名单抖动时起作用
const MIG_GAP: std::time::Duration = std::time::Duration::from_secs(5);

/// 迁组限流表。放全局而不是 `ProcCache` 里：两条落地路径（事件与周期）
/// 在不同位置持有 `&mut self`，方法调用会撞借用
static MIG: std::sync::Mutex<Option<HashMap<i32, (std::time::Instant, Option<TaskIdentity>)>>> =
    std::sync::Mutex::new(None);

/// 该线程是否在 5 秒内刚迁过组。调用即记账：不论这次迁组成功与否，
/// 都要等满 5 秒——组间迁移失败的 EINVAL 重试同样有成本。
///
/// 号复用后新线程不该继承这条限流：命中时验一次身份，不一致就作废。
/// 命中率极低，`/proc` 读取的代价只落在这条路径上
fn mig_recent(tid: i32) -> bool {
    // 身份读取（/proc/<tid>/stat）放在锁外：这条路径在周期同步里被逐条线程
    // 调用，读一次 /proc 十几微秒，持着 `MIG` 做等于让所有线程排队等 IO
    let now_id = crate::lifecycle::identity_of(tid);
    let now = std::time::Instant::now();
    let mut g = crate::lock_ignore_poison(&MIG);
    let map = g.get_or_insert_with(HashMap::new);
    if let Some(&(at, id)) = map.get(&tid) {
        // 身份当时读不到（None）就只剩时间判据
        let same = id.is_none_or(|id| now_id.is_some_and(|n| n.same_thread(&id)));
        if !same {
            map.remove(&tid);
        } else if now.duration_since(at) < MIG_GAP {
            return true;
        }
    }
    // 满表丢最旧的 1/4，不清空：清空等于把所有线程的限流同时解除
    crate::evict::make_room(map, 4096, |(at, _)| now.duration_since(*at) < MIG_GAP, |(at, _)| *at);
    map.insert(tid, (now, now_id));
    false
}

/// 一次 `task_apply` 的决策结果：目标、来源，以及 `commit` 需要的上下文。
///
/// 决策与写入之间只传这个结构体，`commit` 不再回头读缓存里「上一轮的样子」；
/// B1b 把账本写入挪出热路径时，改的是 `commit`，判断逻辑一行不用动
struct Planned {
    target: crate::policy::Target,
    /// S7 落点是否仍然有效；`None` 时调用方删掉落点（与拆分前一致）
    keep: Option<CpuSet>,
    take_group: bool,
    floor: Option<CpuSet>,
    group: SysGroup,
    group_eff: Option<CpuSet>,
    pinned: bool,
    exempt: bool,
    reuse: bool,
    /// 本轮读到的 cgroup 路径；短路时为 `None`
    path: Option<String>,
    /// 规划用的生效集合字符串（已过 `plan_eff`），只给跳过日志用
    eff: Option<String>,
    prev_applied: bool,
    prev_cpus: Option<CpuSet>,
    follow: Option<CpuSet>,
}

impl ProcCache {
    pub fn new() -> Self {
        Self {
            tasks: HashMap::new(),
            sched: HashMap::new(),
            round: 0,
            pending: Vec::new(),
            last_bucket_seq: 0,
        }
    }

    /// 只清线程条目，保留 S7 落点：全量重建后定期校验仍要按落点维持，
    /// 否则每 60 秒就会把动态迁移拉回规则值一次
    pub fn clear(&mut self) {
        // 重建之前先把排队的事实落下去：条目没了，账本仍要能释放
        self.flush_ledger();
        self.tasks.clear();
    }

    /// 把排队的账本写入一次落盘（B1b）。由每轮同步结束与事件路径提交后调用。
    pub fn flush_ledger(&mut self) {
        crate::lifecycle::note_batch(&mut self.pending);
    }

    pub fn task_del(&mut self, tid: i32) {
        self.tasks.remove(&tid);
        self.sched.remove(&tid);
        crate::diag::unbind_pkg(tid);
    }

    /// 线程确实退出了：缓存与账本一起清。
    ///
    /// 账本不能放进 `task_del`：「不再匹配规则」也走那条路，而那种线程还活着，
    /// 账必须留着，否则规则一删就没有依据把它还回原组
    pub fn task_gone(&mut self, tid: i32) {
        self.task_del(tid);
        crate::lifecycle::forget(tid);
    }

    /// S7 迁移成功。落点单独存，重建缓存后仍能维持
    pub fn note_sched(&mut self, tid: i32, cpus: CpuSet) {
        // 记下此刻的身份。读不到（线程正在退出）就不记：
        // 没有身份的落点宁可不要，也不要让它落到下一个复用这个号的线程上
        if let Some(identity) = crate::lifecycle::identity_of(tid) {
            self.sched.insert(tid, Landing { identity, cpus });
        }
    }

    /// 取落点，且必须是同一条线程的。tid 相同而 starttime 不同 = 号被复用，
    /// 旧落点直接作废
    fn landing_of(&self, tid: i32) -> Option<CpuSet> {
        let l = self.sched.get(&tid)?;
        let now = crate::lifecycle::identity_of(tid)?;
        now.same_thread(&l.identity).then_some(l.cpus)
    }

    /// 一次性把有效落点摊成快照。`affinity_sync` 的循环已经可变借用了
    /// `tasks`，里面不能再调 `&self` 方法；落点条目通常只有几条，扫一遍很便宜
    fn valid_landings(&self) -> HashMap<i32, CpuSet> {
        self.sched
            .keys()
            .filter_map(|&tid| self.landing_of(tid).map(|c| (tid, c)))
            .collect()
    }

    /// 关掉 S7 时清空全部落点，让线程按规则重新落地
    pub fn clear_sched(&mut self) {
        self.sched.clear();
    }

    /// 进程退出时清理其全部线程
    pub fn purge_pid(&mut self, pid: i32) {
        self.tasks.retain(|_, e| e.pid != pid);
        self.sched.retain(|tid, _| self.tasks.contains_key(tid));
        // 进程没了，账本里属于它的记录也一并作废：没有线程可还
        crate::lifecycle::forget_pid(pid);
    }

    /// 包规则变更时清理该包全部线程，返回被清理的 tid 供调用方同步内核表
    pub fn purge_pkg(&mut self, pkg: &str) -> Vec<i32> {
        let stale: Vec<i32> = self
            .tasks
            .iter()
            .filter(|(_, e)| e.pkg == pkg)
            .map(|(&tid, _)| tid)
            .collect();
        for tid in &stale {
            self.tasks.remove(tid);
            // 规则变了，按旧规则迁出来的落点不再有效
            self.sched.remove(tid);
        }
        stale
    }

    /// comm 匹配包名，线程名时回退主线程条目
    pub fn pkg_lookup_comm(&self, pid: i32, comm: &str, cfg: &AppConfig) -> Option<String> {
        comm_to_pkg(pid, comm, cfg).or_else(|| self.tasks.get(&pid).map(|e| e.pkg.clone()))
    }

    /// 计算并应用线程亲和性，保护已有线程规则绑定防止降级。
    ///
    /// 分三段：`observe_thread`（匹配前观测）→ `plan_for_thread`（只读缓存
    /// 与配置，算出目标）→ `commit`（目录、写入、账本、回读）。决策与写入
    /// 分开，B1b 把账本写入挪到主循环时只需要动 `commit`
    pub fn task_apply<F>(
        &mut self,
        tid: i32,
        pid: i32,
        pkg: &str,
        comm: &str,
        cfg: &AppConfig,
        apply_fn: F,
    ) -> bool
    where
        F: FnOnce(i32, &CpuSet, Option<&str>, bool, bool) -> AffinityOutcome,
    {
        // 需要线程名的消费方都在 `needs_comm` 里：线程规则、S7、RT、Auto Assign。
        // 只按 has_thread_rules 传，会让「只有包级规则但开了 Auto Assign」的包
        // 永远拿不到 comm，候选也就永远生成不出来
        let thread_name = if cfg.needs_comm(pkg) { comm } else { "" };
        Self::observe_thread(tid, pid, pkg, thread_name, cfg);
        let Some(mut result) = thread_affinity(pkg, thread_name, cfg) else {
            // 改名后不再命中任何规则：缓存里的名字仍要更新，否则 S7 角色和
            // RT 资格会一直按旧名字判定（`rt::reconcile` 用的就是缓存里的
            // comm）。这条路径返回 false，调用方不会再去调 `rt::note`，
            // 所以 RT 复核只能在这里补上
            self.refresh_comm(tid, pid, comm, cfg);
            return false;
        };
        // 只在新线程登记时说明「按哪条规则绑的」：稳态每轮都打等于刷屏
        if !self.tasks.contains_key(&tid) {
            crate::diag::note_rule_hit(
                pkg,
                thread_name,
                result.spec,
                result.hits,
                &result.cpus,
                result.hit_pattern,
            );
        }
        if !result.is_thread_rule && self.tasks.get(&tid).is_some_and(|old| old.is_thread_rule) {
            // 线程规则撤掉、落到包级兜底：亲和性不动，但名字得跟着更新。
            // 返回 true 之后调用方会按 `e.comm` 复核 RT，所以这里只改名字
            if let Some(e) = self.tasks.get_mut(&tid) {
                e.comm = comm.to_string();
            }
            return true;
        }
        let planned = self.plan_for_thread(tid, pid, pkg, comm, thread_name, cfg, &mut result);
        // 目标变了才重新计时：稳态复核不算一次迁移
        if matches!(planned.target.source, PolicySource::Lambda)
            && planned.prev_cpus.is_none_or(|c| c != planned.target.cpus)
        {
            crate::arbiter::note_applied(tid, std::time::Instant::now());
        }
        if planned.keep.is_none() {
            self.sched.remove(&tid);
        }
        let applied = self.commit(tid, pid, pkg, comm, cfg, &result, planned, apply_fn);
        // 事件路径不等下一轮同步：线程可能在两次同步之间退出，
        // 账本还没落就等于放弃释放它
        self.flush_ledger();
        applied
    }

    /// 规则匹配之前必须发生的事：线程标签与 Auto Assign 样本。
    ///
    /// 顺序不能挪：Auto Assign 要看到「当前没命中任何线程规则」的线程，
    /// 否则只能建议已配过的线程，等于没有建议。
    fn observe_thread(tid: i32, pid: i32, pkg: &str, thread_name: &str, cfg: &AppConfig) {
        // 只登记已经通过 pkg_owned 校验、且确实命中规则的包：日志里的每条
        // 样例都要能回答「这是谁的线程」，否则 `HWC release` 这种名字
        // 说它是游戏进程还是 surfaceflinger 的，全凭读者猜
        crate::diag::bind_pkg(tid, pkg, tid == pid);
        if cfg.auto_assign {
            // 后台样本不进建议：线程在后台挂满五分钟同样「活得久」，按总存活
            // 时长判定会把「一直没在跑」算成「高置信度」，采纳后连后台都绑
            // 大核，与前后台降档正好对打。判不出前后台时按前台算，宁可多建议
            let fg = !crate::background::app_background(pid).unwrap_or(false);
            crate::auto_assign::note(pkg, thread_name, tid, fg);
        }
    }

    /// 决策阶段：组上下文 → pin/follow → 降档 → λmod/RT 输入 → 裁决目标。
    ///
    /// 只读缓存与配置，不写内核、不记账；`result.cpus` 会被 pin/follow 就地
    /// 收窄（与拆分前一致：`want` 存的就是收窄后的规则值）。
    fn plan_for_thread(
        &mut self,
        tid: i32,
        pid: i32,
        pkg: &str,
        comm: &str,
        thread_name: &str,
        cfg: &AppConfig,
        result: &mut crate::rule_match::AffinityResult<'_>,
    ) -> Planned {
        // 组归属：系统随时可能把线程在 top-app / background 之间挪，沿用上
        // 一轮的缓存在「刚挪组」的那一轮会算出错误的有效集合。但线程已经在
        // 自己的 AppOpt 组里、规则也没变时，系统不会去动它（这正是接管组的
        // 意义），此时不必每轮再 open `/proc/<tid>/cgroup`。
        //
        // 定期复核兜住「组被外部删除、手动改过」这类意外：每
        // GROUP_RECHECK_ROUNDS 轮强制回读一次，其余轮次只对已接管线程短路
        let prev = self.tasks.get(&tid);
        // 短路必须带一个哨兵：`sched_getaffinity` 比 open `/proc/<tid>/cgroup`
        // 便宜一个数量级，但能发现「系统把线程挪去 background 并把亲和性
        // 收敛成 0-3」这种最危险的变化。少了它，reuse 期间会把后台线程
        // 当成还留在自己组里，走两步迁组硬拽回大核——等于绕过系统对后台的限制
        let reuse = prev.is_some_and(|p| {
            p.applied
                && p.group == SysGroup::Own
                && p.want == result.cpus
                && CpuSet::get_affinity(tid).is_some_and(|cur| cur == p.cpus)
        }) && !self.round.is_multiple_of(GROUP_RECHECK_ROUNDS);
        let path = if reuse {
            None
        } else {
            crate::cpuset::thread_cgroup_counted(tid)
        };
        // 组名必须跟这一轮的 path 走。沿用上一轮的缓存，会在「系统刚把线程
        // 从前台组挪到后台组」的那一轮里播报「在 top-app 组，4-6 不在该组内」，
        // 与实际生效集合自相矛盾，用户没法验证这句话
        let group = if reuse {
            SysGroup::Own
        } else {
            resolve_group(path.as_deref(), prev)
        };
        // 豁免包只写亲和性，不迁组：与其他管 cpuset 的模块共存
        let exempt = cfg.is_exempt(pkg);
        let migrate = cfg.topo.cpuset_enabled && !crate::apply_affinity::cpuset_paused() && !exempt; // 短路时组已知是 Own，生效集合按规则目录自己算，不再走 /proc
        // 显式接管：组 `cpus` = 窄化目标，外部再加核会被内核求交吃掉。
        // 与 `@exempt` 同时写时 exempt 优先（不迁组是用户的明确选择），但要留一句
        let pinned = cfg.pin_hit(pkg, comm);
        if pinned && exempt {
            crate::diag::note_pin_conflict(pkg, comm);
        }
        let mut follow_next: Option<CpuSet> = None;
        let mut followed = false;
        if pinned && !exempt {
            let online = crate::cpuset::online_cpus();
            let mut narrow = pin_target(&result.cpus, online.as_ref());
            // follow：外部集合连续两轮相同才并进目标，单轮抖动不算
            if cfg.follow
                && let Some(actual) = CpuSet::get_affinity(tid).filter(|a| a.count() > 0)
                && !actual.subset_of(&narrow)
            {
                if prev.and_then(|p| p.follow).as_ref() == Some(&actual) {
                    let mut merged = narrow;
                    merged.or(&actual);
                    if let Some(on) = crate::cpuset::online_cpus() {
                        merged.and(&on);
                    }
                    if merged.count() > 0 {
                        narrow = merged;
                        followed = true;
                    }
                } else {
                    follow_next = Some(actual);
                }
            }
            if narrow.count() > 0 {
                // 只改「规则要什么」；目录等到 target 出来再定，避免循环依赖
                result.cpus = narrow;
                crate::diag::note_pin(comm);
                if followed {
                    crate::diag::note_follow(comm);
                }
            }
        }
        // respect 下后台组不抢归属。规则要 0-6、系统把线程压在 /background(0-3)
        // 时，交集是 0-3；把它搬进 /AppOpt/0-3 只是换个地方待着，系统下一次
        // 改组又搬回来。真机日志里这是「补写组归属 157 次/分钟」的主来源
        // `@unmatched=all` 的线程没有归属诉求：迁组只会和系统反复对攻
        let take_group = should_take_group(cfg.sysgroup_respect, group, pinned) && !result.unmatched;
        // 规划读数与归因、重绑必须同源：都取本轮快照。3.3.2 里规划走 EFF_CACHE
        // 而证据走直读，两条路径落在不同瞬间，才会出现「日志自证组是 0-3，
        // 结论却说不是组的上限」
        // 「读组」必须读线程此刻所在的组，不能读本轮目标组：目标目录还没建，
        // 读它只会拿到 None，plan 会以为组不限制，裁小归因整块失效
        let eff = if reuse {
            prev.map(|p| crate::snap::of(&own_dir_path(&p.cpuset_dir)).eff_str())
                .flatten()
        } else {
            path.as_deref().map(|p| crate::snap::of(p).eff_str()).flatten()
        };
        let eff = plan_eff(eff, prev.and_then(|p| p.cap_hint));
        // 组生效集合留一份给 S7：它在 `decide` 里另选簇，不能只靠 `blocked`
        // （那是按规则目标算的）。空串解析成空集会让所有迁移被误判成越界，
        // 所以 count==0 一律当「组不限制」
        let group_eff = eff
            .as_deref()
            .map(|s| crate::cpuset::parse_cpu_ranges(s, None))
            .filter(|s| s.count() > 0);
        // 规则变了（同一条目却算出不同集合）就丢掉旧的 S7 落点：
        // 事件重放或重扫可能在 purge 之前撞上同一个 tid
        if prev.is_some_and(|old| old.want != result.cpus) {
            self.sched.remove(&tid);
        }
        // 前后台降档：只作用于没有显式线程规则的线程。用户写明的绑定优先于
        // 任何自动策略，这一点与 S7 让位同源
        // pin 的组是「规则集合」，装不下降档集合（4-6 里没有 0-3）。
        // 两者冲突时 pin 优先：屏蔽外部加核是用户显式打开的意图，
        // 后台省电让位，并留一行说明——否则用户看到 pin 线程跑小核会当成 bug
        let floor = if !pinned
            && crate::background::should_demote(
                cfg.foreground_demote,
                result.is_thread_rule,
                pid,
                group,
            )
        {
            crate::background::floor_of(&cfg.topo)
        } else {
            None
        };
        // `/background` 的小核是内核层面的上限，不是「偏好」：规则写的中核/
        // 大核在那里根本写不进去，plan 必须强降，不能因为交集为空就退回规则值
        let hard_floor = group == SysGroup::Background;
        // λmod 只是候选：裁决层会让位给降档、RT 与已有 S7 落点。
        // 采样或配额关掉，旧提示就不再代表当前负载；本包没开 λmod、或这条
        // 线程本来就不许迁（Critical/Latency/Unknown），也不该把 hint 递进
        // 裁决层——否则每秒每条线程都记一次「本包未开 / 角色」，
        // 面板上的否决统计会被这个常数淹没，真正越界的信号反而看不见
        let lambda_on = cfg.lambda.enabled(pkg);
        let movable = crate::roles::role_of(thread_name).movable();
        let hint = if cfg.pmu_observe && cfg.pmu_alloc && lambda_on && movable {
            crate::pmu_lambda::hint(tid)
        } else {
            None
        };
        // RT 查询要拿账本锁，只在真会采纳 λmod 时才查；默认闸门关闭时零成本
        // 逐包判定：per_app 模式下只有名单里的包才去查 RT 账本
        let rt = lambda_on && cfg.rt_active() && crate::lifecycle::rt_owned_raw(tid).is_some();
        let (target, keep) = plan(&Entry {
            rule: &result.cpus,
            landing: self.landing_of(tid),
            group,
            eff: eff.as_deref(),
            respect: cfg.sysgroup_respect,
            migrate,
            floor: floor.as_ref(),
            hard_floor,
            hint,
            lambda_apply: lambda_on,
            rt,
            movable,
            cooling_ok: crate::arbiter::cooling_ok(tid, std::time::Instant::now()),
            current: prev.map(|p| p.cpus),
            owned_lambda: prev.is_some_and(|p| matches!(p.source, PolicySource::Lambda)),
        });
        Planned {
            target,
            keep,
            take_group,
            floor,
            group,
            group_eff,
            pinned,
            exempt,
            reuse,
            path,
            eff,
            prev_applied: prev.is_some_and(|old| old.applied),
            prev_cpus: prev.map(|p| p.cpus),
            follow: follow_next,
        }
    }

    /// 写入阶段：目录、限流、落库、账本、回读。策略在上一阶段已经算完，
    /// 这里不再判断「该不该迁」以外的任何决定
    fn commit<F>(
        &mut self,
        tid: i32,
        pid: i32,
        pkg: &str,
        comm: &str,
        cfg: &AppConfig,
        result: &crate::rule_match::AffinityResult<'_>,
        p: Planned,
        apply_fn: F,
    ) -> bool
    where
        F: FnOnce(i32, &CpuSet, Option<&str>, bool, bool) -> AffinityOutcome,
    {
        let Planned {
            target,
            keep: _,
            take_group,
            floor,
            group,
            group_eff,
            pinned,
            exempt,
            reuse,
            path,
            eff,
            prev_applied,
            prev_cpus,
            follow: follow_next,
        } = p;
        // 目录跟最终目标走（plan 之后）：这是 F1 的核心
        let (dir, expanded) = dir_for_group(
            take_group,
            &result.cpus,
            floor.as_ref(),
            &target.cpus,
            &result.cpuset_dir,
        );
        if expanded {
            crate::diag::tag(
                "组",
                &format!(
                    "目标 {} 超出组包络，扩展到 {}（同一条规则共用，不会再新建目录）",
                    target.cpus.to_range_string(),
                    dir
                ),
            );
        }
        // 迁组限流：5 秒内只换一次组。命中时本轮整轮不写（掩码也不动），
        // 下一轮再来——目标留在 prev 里不会丢
        if !dir.is_empty() && dir != result.cpuset_dir && mig_recent(tid) {
            crate::diag::tag("限流", &format!("{} 5 秒内二次迁组，本轮推迟", comm));
            return true;
        }
        if let Some(eff) = &target.clipped {
            crate::diag::note_group_clip(group, &result.cpus, &target.cpus, eff);
        }
        // 规则没变、且确实写过：这次不是「首次绑定」而是「复核」。
        // 复核必须走校验语义，才能把「被外部改写」记成漂移而不是正常写入
        let recheck = prev_applied && prev_cpus.is_some_and(|c| c == target.cpus);
        // 组归属校验只在「首次绑定 / 目标变更」做：稳态每轮校验等于把
        // C08 省下的 open 又还回去。掩码对但组不对时，写一次组才不会
        // 在系统下一次状态变化时被收敛掉
        let changed = !prev_applied || prev_cpus.is_some_and(|c| c != target.cpus);
        let verify_group = need_verify_group(
            migrates(cfg.group_own, exempt, take_group),
            &dir,
            changed,
            reuse,
            path.as_deref(),
        );
        // 首次接管前先记住「原来在哪一组、什么亲和性」——写完就再也读不回来了。
        // 只在首次绑定读一次，稳态复核不付这个开销
        let original = if prev_applied {
            (None, CpuSet::default())
        } else {
            (path.clone(), CpuSet::get_affinity(tid).unwrap_or_default())
        };
        if target.blocked && !pinned {
            // 被组拦住时也要落一条缓存：`blocked` 让下一轮直接跳过重写，
            // 线程换组后再由 `resolve_group` 发现并重试。不落库等于每轮都重新
            // 读 /proc 找出同一个结论
            crate::diag::note_sysgroup_skip(tid, comm, group, &result.cpus, eff.as_deref());
            self.tasks.insert(
                tid,
                TaskEntry {
                    pid,
                    pkg: pkg.to_string(),
                    want: result.cpus,
                    cpus: target.cpus,
                    cpuset_dir: dir.clone(),
                    is_thread_rule: result.is_thread_rule,
                    unmatched: result.unmatched,
                    comm: comm.to_string(),
                    applied: false,
                    group,
                    group_eff,
                    blocked: true,
                    source: target.source,
                    cap_hint: None,
                    follow: follow_next,
                },
            );
            return true;
        }
        // 豁免包传 None：affinity_apply 见到 None 就只写掩码、不碰 cpuset。
        // 传空字符串不行——空字符串表示「迁到 AppOpt 基组」，那仍然是在抢组
        let outcome = apply_fn(
            tid,
            &target.cpus,
            cpuset_arg(exempt || !take_group || !cfg.group_own, &dir),
            recheck,
            verify_group,
        );
        if outcome == AffinityOutcome::Gone {
            self.tasks.remove(&tid);
            return false;
        }
        // 失败时不能把「之前绑上了」改成「没绑上」，否则下一轮又按首次绑定处理
        let applied = if outcome == AffinityOutcome::Set {
            true
        } else {
            prev_applied
        };
        // 账本只在真的接管成功时记：匹配到规则但没写进去不算，否则规则一删
        // 就会去释放一个我们从没动过的线程
        if outcome == AffinityOutcome::Set {
            if prev_applied {
                self.pending.push(LedgerNote::Applied {
                    tid,
                    applied: target.cpus,
                    dir: dir.clone(),
                });
            } else {
                self.pending.push(LedgerNote::Managed {
                    tid,
                    pkg: pkg.to_string(),
                    comm: comm.to_string(),
                    original,
                    applied: target.cpus,
                    dir: dir.clone(),
                });
            }
        }
        self.tasks.insert(
            tid,
            TaskEntry {
                pid,
                pkg: pkg.to_string(),
                want: result.cpus,
                cpus: target.cpus,
                cpuset_dir: dir,
                is_thread_rule: result.is_thread_rule,
                unmatched: result.unmatched,
                comm: comm.to_string(),
                applied,
                group,
                group_eff,
                blocked: false,
                source: target.source,
                cap_hint: None,
                follow: follow_next,
            },
        );
        // 真写过才回读：短路（本来就在目标上）不需要再读一次。
        // 回读比目标小说明组把目标裁了，账本必须记实际集合，否则
        // 「被裁过的目标」会被当作可达层喂给配额与 λ
        if changed && outcome == AffinityOutcome::Set {
            if let Some(e) = self.tasks.get_mut(&tid) {
                apply_readback(e, &target.cpus, tid);
            }
        }
        true
    }

    /// 线程改名但没命中任何规则：同步名字，并按新名字复核 RT。
    ///
    /// 亲和性刻意不动——名字变了不等于规则撤了，旧绑定在用户改规则之前
    /// 仍然有效。RT 不一样：资格是按线程名匹配的，名字变了必须重判，
    /// 否则会出现「配置已经不再涵盖这条线程，它还在按 SCHED_RR 跑」
    fn refresh_comm(&mut self, tid: i32, pid: i32, comm: &str, cfg: &AppConfig) {
        let Some(e) = self.tasks.get_mut(&tid) else {
            return;
        };
        if e.comm == comm {
            return;
        }
        e.comm = comm.to_string();
        let (pkg, cpus) = (e.pkg.clone(), e.cpus);
        // 没被提升过的线程不为改名多付一次 /proc 读
        if cfg.rt_active() && crate::lifecycle::rt_owned_raw(tid).is_some() {
            crate::rt::note(tid, pid, &pkg, comm, &cpus, cfg);
        }
    }

    /// 遍历 tasks 应用亲和性，返回 dead_tids 供 eBPF 调用方清理 APPLIED_MAP。
    /// 只有 ESRCH 才算退出，设置失败（EPERM/EINVAL）的线程保留在缓存里等下一轮
    ///
    /// 传入整个配置而不是几个散装布尔：豁免名单、降档开关都是按包/按线程
    /// 生效的，散装参数会让调用方各自组装一遍，迟早出现口径不一致
    /// 周期同步的轮次。只给诊断用：组归属回读次数要除以轮次才看得出
    /// 「是轮次变多」还是「每轮多读」（N13）。事件驱动路径不推进它
    pub fn round(&self) -> u64 {
        self.round
    }

    pub fn affinity_sync(&mut self, cfg: &AppConfig) -> Vec<i32> {
        // 一轮校验的唯一入口：组快照在这里换代，本轮所有判定共用同一瞬间
        crate::snap::begin_round();
        // 这一轮开始前到上一轮结束后，系统有没有写过桶。写过就不能对系统组
        // 线程走「按缓存复用组」的捷径：位图 `take()` 已清空，只有序号知道
        let bucket_wrote = crate::cgwatch::wrote_since(self.last_bucket_seq);
        let topo = &cfg.topo;
        let respect = cfg.sysgroup_respect;
        let mut dead_tids: Vec<i32> = Vec::new();
        let mut blocked_now = 0usize;
        // 组现场不再自己缓存：同组线程共用 `snap::of` 那一份，一轮内同组
        // 只读一次，且与判定、重绑、证据是同一个 tick 的同一份数据
        // 被挡线程集中在哪个组、该组可用哪几个核：交给总账解释「为什么一致 0」
        let mut blocked_hint: Option<(SysGroup, String)> = None;
        // 本轮结束时的状态分布，摘要要直接回答「此刻绑上没有」。
        // `ok` 是读回就一致、一次都没写的线程，`rebound` 是写过且内核接受的
        let total = self.tasks.len();
        let mut ok_now = 0usize;
        let mut rebind_now = 0usize;
        let mut fail_now = 0usize;
        // 处于「写进去也会被裁」暂停期的线程。它们此刻**不**在目标集合上，
        // 既不能算「一致」，也不是本轮写入失败——单列一档，账才平得起来
        let mut stuck_now = 0usize;
        let can_migrate = topo.cpuset_enabled && !crate::apply_affinity::cpuset_paused();
        // 轮次只在周期同步里推进：事件驱动路径每来一个事件都推进的话，
        // 「每 32 轮复核一次」会退化成每秒复核
        self.round = self.round.wrapping_add(1);
        let round = self.round;
        // 已退出的线程不会再有事件，落点留在这里只会慢慢堆积。
        // 每轮按在线条目裁剪一次，成本是一次哈希遍历
        self.sched.retain(|tid, _| self.tasks.contains_key(tid));
        // 落点连同身份一起取出来：tid 相同、starttime 不同说明号被复用，
        // 旧线程的落点不能继承。快照在循环外做，循环里已经可变借用了 tasks
        let landings = self.valid_landings();
        let mut stale: Vec<i32> = Vec::new();
        // 同进程多条线程只判一次前后台：`app_background` 要读 /proc
        let mut fg_cache: HashMap<i32, bool> = HashMap::new();
        for (tid, e) in self.tasks.iter_mut() {
            // 组归属每轮都重看，不只在「已被拦住」时看。应用切后台时系统会把
            // 线程从 top-app 搬进 background(0-3)，规则却仍要 4-6，交集为空。
            // 只在首次评估的话，线程一旦被判成「可绑」就再也不会重看，
            // 于是切后台后每轮都硬写一次——真机日志里 `+2599s` 之后
            // 每分钟 495 次 EINVAL、`挪簇 495` 就是这么来的。
            // 代价是每 60 秒每个受管线程读一次 /proc/<tid>/cgroup，
            // 相比几百次注定失败的 sched_setaffinity 便宜得多
            //
            // 目标集合也跟着重算：组把目标裁小时按交集绑，组放宽或接管恢复后
            // 再回到规则原值。只算一次的话，线程会在「裁剪值」上永久停住
            // 已接管、规则未变时不必回读 /proc：Own 组是模块自建的，
            // 系统不会改组内线程。每 GROUP_RECHECK_ROUNDS 轮强制回读一次，
            // 兜住组被外部删除或手动修改的情况
            // 与 task_apply 同一条判据：亲和性读回仍是上一轮的落点，才认为
            // 线程还在自己的组里。系统把它挪去别的组时一定会重置亲和性，
            // 这个哨兵能在同一轮发现，不必等 32 轮复核
            // 系统组的线程也能复用：组归属只在两种情况下会变——线程被系统
            // 搬桶（亲和性哨兵必败）或桶被写（序号变化）。前者同一轮可见，
            // 后者由 `bucket_wrote` 兜住；32 轮复核再兜一次事件漏报。
            // 不再为「还在系统桶里」每轮付一次 /proc/<tid>/cgroup + 全局锁
            let reuse = can_reuse(
                e.applied,
                e.group,
                round,
                CpuSet::get_affinity(*tid).is_some_and(|cur| cur == e.cpus),
                bucket_wrote,
            );
            crate::diag::note_reuse(reuse);
            let path = if reuse {
                None
            } else {
                crate::cpuset::thread_cgroup_counted(*tid)
            };
            // 复用时保留原组（含 `Unknown`）。写死 `Own` 会让「组读不到」的
            // 线程被当成自建组，`blocked`/`exempt` 判定直接失效
            let group = if reuse {
                e.group
            } else {
                path.as_deref()
                    .map(crate::cpuset::classify_group)
                    .unwrap_or(SysGroup::Unknown)
            };
            let eff = if reuse {
                // 用上一轮记下的生效集合：桶刚改 `cpus` 时 `bucket_wrote`
                // 已经让本轮不复用，能走到这里的都是桶没动过的稳态
                e.group_eff.as_ref().map(|c| c.to_range_string())
            } else {
                // 同组线程共用本轮快照：桶刚改 `cpus` 的那几秒，缓存旧值会让
                // 这一批线程一起写 0-6、一起被裁成 0-3
                path.as_deref().map(|p| crate::snap::of(p).eff_str()).flatten()
            };
            let eff = plan_eff(eff, e.cap_hint);
            // S7 换簇要按「真实可达」判，缓存值同样不能信
            e.group_eff = eff
                .as_deref()
                .map(|s| crate::cpuset::parse_cpu_ranges(s, None))
                .filter(|s| s.count() > 0);
            // 豁免包只写亲和性：迁组会跟 LKT/Uperf 这类同样管 cpuset 的模块
            // 抢归属，两边互相覆盖比谁都不管更糟
            let exempt = cfg.is_exempt(&e.pkg);
            let exempt_for_pin = exempt;
            let migrate = can_migrate && !exempt;
            // 与 task_apply 同一条判据；pin 命中时无视 respect 的后台例外
            let pinned = cfg.pin_hit(&e.pkg, &e.comm) && !exempt_for_pin;
            let take_group = should_take_group(cfg.sysgroup_respect, group, pinned) && !e.unmatched;
            // Auto Assign 的观察必须跟着周期同步走。`task_apply` 在 eBPF
            // 模式下只在「新线程 / 改名 / 被外部改写」时执行，名字稳定的
            // 线程一辈子只被观察一次，`fg_secs` 不增长，60 秒门槛永远到不了——
            // 表现为「开关打开了，但从来没有候选」
            if cfg.auto_assign && !e.comm.is_empty() {
                let fg = *fg_cache
                    .entry(e.pid)
                    .or_insert_with(|| !crate::background::app_background(e.pid).unwrap_or(false));
                crate::auto_assign::note(&e.pkg, &e.comm, *tid, fg);
            }
            // 降档只在用户显式打开时才算——`floor_of` 与 `is_background` 都在
            // 闸门里面调用，默认配置下这条路径零系统调用
            // 与 task_apply 同一条：pin 线程不降档（组装不下小核）
            let floor = if !pinned
                && crate::background::should_demote(
                    cfg.foreground_demote,
                    e.is_thread_rule,
                    e.pid,
                    group,
                )
            {
                crate::background::floor_of(topo)
            } else {
                None
            };
            let hard_floor = group == SysGroup::Background;
            // S7 接管过的线程按落点维持，不按规则原值重算：`want` 是规则集，
            // 直接拿它算会把刚迁到 4-7 的线程拉回 0-7，迁移白做
            // 采样或配额关掉时旧提示立即失效，与 task_apply 同一判据；
            // 未开 λmod 的包与不可迁角色不进裁决，理由同 task_apply
            let lambda_on = cfg.lambda.enabled(&e.pkg);
            let movable = crate::roles::role_of(&e.comm).movable();
            let hint = if cfg.pmu_observe && cfg.pmu_alloc && lambda_on && movable {
                crate::pmu_lambda::hint(*tid)
            } else {
                None
            };
            let rt = lambda_on && cfg.rt_active() && crate::lifecycle::rt_owned_raw(*tid).is_some();
            let (target, keep) = plan(&Entry {
                rule: &e.want,
                landing: landings.get(tid).copied(),
                group,
                eff: eff.as_deref(),
                respect,
                migrate,
                floor: floor.as_ref(),
                hard_floor,
                hint,
                lambda_apply: lambda_on,
                rt,
                movable,
                cooling_ok: crate::arbiter::cooling_ok(*tid, std::time::Instant::now()),
                current: Some(e.cpus),
                owned_lambda: matches!(e.source, PolicySource::Lambda),
            });
            if matches!(target.source, PolicySource::Lambda) && e.cpus != target.cpus {
                crate::arbiter::note_applied(*tid, std::time::Instant::now());
            }
            // 目录跟最终目标走：与 task_apply 同一条规则
            let (dir, expanded) =
                dir_for_group(take_group, &e.want, floor.as_ref(), &target.cpus, &e.cpuset_dir);
            if !dir.is_empty() && dir != e.cpuset_dir && mig_recent(*tid) {
                // 本轮跳过这一条：下一轮再迁，避免规则热改时整包同时换组
                continue;
            }
            if expanded {
                crate::diag::tag(
                    "组",
                    &format!(
                        "目标 {} 超出组包络，扩展到 {}（同一条规则共用，不会再新建目录）",
                        target.cpus.to_range_string(),
                        dir
                    ),
                );
            }
            e.cpuset_dir = dir.clone();
            if keep.is_none() && landings.contains_key(tid) {
                // 落点已不可达（切后台、组收紧、规则改小）：接管作废
                stale.push(*tid);
            }
            // 「首次绑定 / 目标变更」才需要校验组归属；稳态校验等于白读一次
            let changed = !e.applied || e.cpus != target.cpus;
            // 来源变化单独播报：这是回答「这个线程什么时候被降档了、
            // 什么时候恢复的」的唯一线索，写入次数本身看不出来
            let proposal = target.proposal();
            if e.applied && e.source != proposal.source {
                let label = if e.comm.is_empty() {
                    e.pkg.as_str()
                } else {
                    e.comm.as_str()
                };
                crate::diag::note_target_shift(
                    label,
                    e.source.label(),
                    proposal.source.label(),
                    &proposal.cpus.to_range_string(),
                    proposal.reason,
                );
            }
            e.source = proposal.source;
            e.group = group;
            e.cpus = target.cpus;
            e.blocked = target.blocked;
            if e.blocked && !pinned {
                blocked_now += 1;
                if blocked_hint.is_none() {
                    blocked_hint = Some((group, eff.clone().unwrap_or_default()));
                }
                continue;
            }
            // 还没绑上过的线程走首次绑定语义，只有绑定过的才做「被改写」判定
            let reason = if e.applied {
                ApplyReason::Sync
            } else {
                ApplyReason::Rule
            };
            // 首次绑定前留一份原始状态。`reuse` 要求 `applied` 为真，
            // 与这里互斥，所以 !applied 时 `path` 是这一轮真实读到的组
            let original = if e.applied {
                (None, CpuSet::default())
            } else {
                (path.clone(), CpuSet::get_affinity(*tid).unwrap_or_default())
            };
            // 掩码对但组不对时补写一次组归属。短路复用组时不必校验：
            // 那一轮的组本来就记着 Own
            let verify_group = need_verify_group(
                migrates(cfg.group_own, exempt, take_group),
                &dir,
                changed,
                reuse,
                path.as_deref(),
            );
            // 只有「读回与期望不一致」才会真写，写入次数就是被外部改写的线程数
            let was_applied = e.applied;
            let (outcome, wrote) = affinity_apply(
                *tid,
                &e.cpus,
                // 豁免包必须与 task_apply 同口径传 None：这里过去无条件传
                // Some，导致「只写亲和性」的承诺在周期同步里被推翻——线程
                // 会被迁进 AppOpt 组，与 LKT/Uperf 互相覆盖
                cpuset_arg(exempt || !take_group || !cfg.group_own, &dir),
                topo,
                reason,
                &e.comm,
                verify_group,
            );
            if wrote {
                e.applied = true;
                rebind_now += 1;
            }
            // 只在真写过之后回读：稳态线程本来就在目标上，再读一次等于把
            // 「已一致」短路省下的 syscall 又还回去，一轮几百条就是几百次
            if wrote && outcome == AffinityOutcome::Set {
                apply_readback(e, &target.cpus, *tid);
            }
            // 接管成功才记账。失败时保留旧账：线程还在我们组里，只是这一轮
            // 没写成，规则一删仍然要能还回去。
            // 只有写成功（或首次登记）才动账本：稳态每轮都加锁是白费
            if outcome == AffinityOutcome::Set && (wrote || !was_applied) {
                if was_applied {
                    self.pending.push(LedgerNote::Applied {
                        tid: *tid,
                        applied: e.cpus,
                        dir: e.cpuset_dir.clone(),
                    });
                } else {
                    self.pending.push(LedgerNote::Managed {
                        tid: *tid,
                        pkg: e.pkg.clone(),
                        comm: e.comm.clone(),
                        original,
                        applied: e.cpus,
                        dir: e.cpuset_dir.clone(),
                    });
                }
            }
            match outcome {
                AffinityOutcome::Set => {
                    if !wrote {
                        ok_now += 1;
                    }
                }
                // 暂停期内没动手：线程此刻在别处，不能借「没写」混进一致
                AffinityOutcome::Stuck => stuck_now += 1,
                AffinityOutcome::Failed(_) => fail_now += 1,
                // Gone 的线程本轮退出，不计入任何一档，总数里也已经被移除
                AffinityOutcome::Gone => {}
            }
            // 线程已退出与设置失败要分开：前者清缓存，后者保留等下一轮
            if outcome == AffinityOutcome::Gone {
                e.applied = false;
                dead_tids.push(*tid);
            }
        }
        // 记下这一轮结束时的序号：本轮期间到达的桶写入算下一轮的「写过」，
        // 那一轮本来也会因为事件被提前叫醒而重跑
        self.last_bucket_seq = crate::cgwatch::seq();
        // 先落账再清死号：反过来会把已回收线程的笔记重新插回去
        self.flush_ledger();
        for tid in &dead_tids {
            self.task_gone(*tid);
        }
        // 落点已不可达的记录在循环外删：循环里 `tasks` 是可变的，
        // 同一轮再借 `sched` 会冲突
        for tid in stale {
            self.sched.remove(&tid);
        }
        if blocked_now > 0 {
            crate::diag::note_sysgroup_batch(blocked_now as u64, blocked_hint);
        }
        crate::diag::note_sync_tally(total, ok_now, rebind_now, fail_now, blocked_now, stuck_now);
        dead_tids
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set_of(spec: &str) -> CpuSet {
        crate::cpuset::parse_cpu_ranges(spec, None)
    }

    /// 系统组复用必须被桶写拦住；自建组不受影响；复核轮一律不复用
    #[test]
    fn reuse_extends_to_system_groups_only_without_bucket_writes() {
        let r = 1u64;
        assert!(can_reuse(true, SysGroup::Foreground, r, true, false));
        assert!(!can_reuse(true, SysGroup::Foreground, r, true, true));
        // 自建组不受桶写影响
        assert!(can_reuse(true, SysGroup::Own, r, true, true));
        // 亲和性变了就不能复用
        assert!(!can_reuse(true, SysGroup::Own, r, false, false));
        // 没应用过、复核轮都不能复用
        assert!(!can_reuse(false, SysGroup::Own, r, true, false));
        let recheck = GROUP_RECHECK_ROUNDS * 3;
        assert!(!can_reuse(true, SysGroup::Own, recheck, true, false));
    }

    /// 回读上界必须参与规划：写 0-6 被裁成 0-3 后，下一轮不能还按 0-6 规划。
    /// 这是「被裁剪归零、但配额偏空 57 点」那条链路的断点
    #[test]
    fn cap_hint_bounds_plan_eff() {
        let now = Instant::now();
        let hint = Some((set_of("0-3"), now));
        // 缓存还是旧值 0-7：取交得到 0-3
        assert_eq!(
            plan_eff(Some("0-7".to_string()), hint).as_deref(),
            Some("0-3")
        );
        // 读不到 eff 时用上界，不能再当「组不限制」
        assert_eq!(plan_eff(None, hint).as_deref(), Some("0-3"));
        // 没有上界就保持原值，交给 fit_rule
        assert_eq!(
            plan_eff(Some("0-7".to_string()), None).as_deref(),
            Some("0-7")
        );
        // 上界过期后不再压着小集合，否则组放宽了线程永远回不来
        let stale = Some((set_of("0-3"), now - CAP_HINT_TTL - Duration::from_secs(1)));
        assert_eq!(
            plan_eff(Some("0-7".to_string()), stale).as_deref(),
            Some("0-7")
        );
        // 交集为空（组刚换桶）退回上界，而不是让 fit_rule 判成 Open
        assert_eq!(
            plan_eff(Some("4-7".to_string()), Some((set_of("0-3"), now))).as_deref(),
            Some("0-3")
        );
    }

    /// 自有组路径必须是 cgroup 相对形式：`group_effective*` 内部会拼
    /// `/dev/cpuset` 前缀，传绝对路径就变成 `/dev/cpuset/dev/cpuset/...`，
    /// 读不到 → 判成「组不限制」→ 按全集重写，再被内核收敛一次
    /// U6：pin 命中必须无视 respect 的后台例外
    #[test]
    fn pin_forces_group_ownership() {
        assert!(!should_take_group(true, SysGroup::Background, false));
        assert!(should_take_group(true, SysGroup::Background, true));
        assert!(should_take_group(true, SysGroup::Own, false));
    }

    /// U7：pin 的目标必须与在线集合求交，离线核不能进组名
    #[test]
    fn pin_target_is_narrowed_and_online() {
        let want = crate::cpuset::parse_cpu_ranges("4-7", None);
        let online = crate::cpuset::parse_cpu_ranges("4-6", None);
        assert_eq!(pin_target(&want, Some(&online)).to_range_string(), "4-6");
        assert_eq!(pin_target(&want, None).to_range_string(), "4-7");
        let online = crate::cpuset::parse_cpu_ranges("0-6", None);
        let want = crate::cpuset::parse_cpu_ranges("0-6", None);
        assert_eq!(pin_target(&want, Some(&online)).to_range_string(), "0-6");
    }

    /// G1：组目录 = 包络(规则 ∪ 降档)。`4-6` 规则 + `0-3` 降档 → `0-6`，
    /// 降档只改掩码，回前台也只改掩码，前后台翻转零迁移
    #[test]
    fn dir_is_envelope_of_rule_and_floor() {
        let rule = set_of("4-6");
        let floor = set_of("0-3");
        let target = set_of("0-3");
        let (dir, expanded) = dir_for_group(true, &rule, Some(&floor), &target, "4-6");
        assert_eq!(dir, "0-6", "包络必须覆盖降档集合");
        assert!(!expanded, "目标在包络内，不算越界");

        // 不接管就保留原目录（豁免 / respect 后台 / mask）
        let (dir, _) = dir_for_group(false, &rule, Some(&floor), &target, "4-6");
        assert_eq!(dir, "4-6");

        // 规则本身就是 0-3、没有降档：仍按规则建组
        let (dir, _) = dir_for_group(true, &floor, None, &floor, "x");
        assert_eq!(dir, "0-3");
    }

    /// G1：λmod/S7 把目标推到包络外时并进去，而不是新建一条「扩组」路径
    #[test]
    fn dir_expands_for_out_of_envelope_target() {
        let rule = set_of("4-6");
        let target = set_of("7");
        let (dir, expanded) = dir_for_group(true, &rule, None, &target, "4-6");
        assert_eq!(dir, "4-7", "越界目标要并进包络");
        assert!(expanded, "越界必须能被播报出来");
        // 空目标不建空组名
        let empty = crate::cpuset::parse_cpu_ranges("", None);
        let (dir, _) = dir_for_group(true, &empty, None, &empty, "4-6");
        assert_eq!(dir, "4-6");
    }

    /// pin 优先：组只按规则建，降档不参与。`4-6` 组里放不放得下 `0-3`
    /// 是个物理问题，不是偏好问题，所以 floor 必须在上游就被丢掉
    #[test]
    fn pin_group_ignores_floor() {
        let rule = set_of("4-6");
        let (dir, expanded) = dir_for_group(true, &rule, None, &rule, "x");
        assert_eq!(dir, "4-6", "pin 的组必须等于规则集合");
        assert!(!expanded);
    }

    /// G1：同一规则下，降档前后的目录必须一致——否则每次翻转都要整包迁移
    #[test]
    fn demote_flip_does_not_migrate() {
        let rule = set_of("0-6");
        let floor = set_of("0-3");
        let down = set_of("0-3");
        let up = set_of("0-6");
        let (a, _) = dir_for_group(true, &rule, Some(&floor), &down, "x");
        let (b, _) = dir_for_group(true, &rule, Some(&floor), &up, "x");
        assert_eq!(a, b, "降档/恢复必须落在同一个组：{a} vs {b}");
        assert_eq!(a, "0-6");
    }

    /// F1 对齐：`@group=mask` 承诺只写 sched_setaffinity，必须不迁组
    #[test]
    fn mask_does_not_migrate() {
        assert!(migrates(true, false, true));
        assert!(!migrates(false, false, true), "@group=mask 不能迁组");
        assert!(!migrates(true, true, true), "豁免不迁组");
        assert!(!migrates(true, false, false), "respect 后台不迁组");
    }

    /// F2：takeover 只决定「迁不迁」，不决定「迁到哪」。后台 floor 必须
    /// 压过规则集合，否则 binder 被搬到大核组，与降档目标打架
    #[test]
    fn takeover_keeps_background_floor() {
        let rule = set_of("0-7");
        let floor = set_of("0-3");
        let (target, _) = plan(&Entry {
            rule: &rule,
            landing: None,
            group: SysGroup::Background,
            eff: Some("0-3"),
            respect: false,
            migrate: true,
            floor: Some(&floor),
            hard_floor: true,
            hint: None,
            lambda_apply: false,
            rt: false,
            movable: false,
            cooling_ok: true,
            current: None,
            owned_lambda: false,
        });
        assert_eq!(target.cpus.to_range_string(), "0-3", "后台 floor 必须生效");
        // 组仍然按「规则 ∪ 降档」建，不跟着 floor 缩成 0-3：缩了就在 4-6 里装不下
        let (dir, _) = dir_for_group(true, &rule, Some(&floor), &target.cpus, "0-7");
        assert_eq!(dir, "0-7");
    }

    #[test]
    fn own_dir_path_is_cgroup_relative() {
        let name = crate::cpuset::base_cpuset()
            .rsplit('/')
            .next()
            .unwrap_or("AppOpt")
            .to_string();
        assert_eq!(own_dir_path("6-7"), format!("/{name}/6-7"));
        assert_eq!(own_dir_path(""), format!("/{name}"));
        let p = own_dir_path("6-7");
        assert!(!p.starts_with("/dev"), "不能是绝对路径：{p}");
        assert_eq!(format!("/dev/cpuset{p}"), format!("/dev/cpuset/{name}/6-7"));
    }

    /// 豁免包在执行层一律不传目录。`task_apply` 与 `affinity_sync` 共用
    /// 这一条判据——两处只要有一处传 `Some`，周期同步就会把线程迁进
    /// AppOpt 组，与 LKT/Uperf 抢归属
    #[test]
    fn exempt_never_passes_cpuset_dir() {
        assert_eq!(cpuset_arg(true, "6-7"), None);
        assert_eq!(cpuset_arg(false, "6-7"), Some("6-7"));
        assert_eq!(cpuset_arg(false, ""), Some(""));
    }

    /// 组归属校验只在「首次 / 目标变更且真的不在目标组」时发生：
    /// 稳态每轮校验会把 C08 省下的 open 还回去，漏判则接管不彻底
    #[test]
    fn verify_group_only_on_first_or_target_change() {
        // 已在目标组：不需要补
        assert!(!need_verify_group(
            true,
            "6-7",
            true,
            false,
            Some("/AppOpt/6-7")
        ));
        // 掩码对、但在系统组：要补
        assert!(need_verify_group(
            true,
            "6-7",
            true,
            false,
            Some("/top-app")
        ));
        // 在自己的组但目录不对（规则改了集合）：要补
        assert!(need_verify_group(
            true,
            "6-7",
            true,
            false,
            Some("/AppOpt/0-3")
        ));
        // 稳态 / 短路复用 / cpuset 暂停 / 无目录 / 读不到 cgroup：一律不补
        assert!(!need_verify_group(
            true,
            "6-7",
            false,
            false,
            Some("/top-app")
        ));
        assert!(!need_verify_group(
            true,
            "6-7",
            true,
            true,
            Some("/top-app")
        ));
        assert!(!need_verify_group(
            false,
            "6-7",
            true,
            false,
            Some("/top-app")
        ));
        assert!(!need_verify_group(true, "", true, false, Some("/top-app")));
        assert!(!need_verify_group(true, "6-7", true, false, None));
    }

    /// 已接管且规则未变时不该再读 `/proc/<tid>/cgroup`：沙箱里当前线程
    /// 不在 AppOpt 组，一旦回读，group 就会从 Own 变成 Unknown，断言能抓住
    #[test]
    fn own_group_is_reused_between_recheck_rounds() {
        let tid = std::process::id() as i32;
        let cur = CpuSet::get_affinity(tid).expect("读当前线程亲和性");
        let mut cache = ProcCache::new();
        cache.tasks.insert(
            tid,
            TaskEntry {
                pid: tid,
                pkg: "com.test.own".into(),
                want: cur,
                cpus: cur,
                cpuset_dir: "own-test".into(),
                is_thread_rule: false,
                unmatched: false,
                comm: "own-test".into(),
                applied: true,
                group: SysGroup::Own,
                group_eff: None,
                blocked: false,
                source: PolicySource::UserRule,
                cap_hint: None,
                follow: None,
            },
        );
        // 目标就是当前亲和性：affinity_apply 会短路，不会真的改测试线程
        cache.affinity_sync(&crate::config::AppConfig::empty());
        assert_eq!(
            cache.tasks.get(&tid).map(|e| e.group),
            Some(SysGroup::Own),
            "未到复核轮次必须复用组归属，不回读 cgroup"
        );

        // 推到复核轮次：32 % 32 == 0，必须回读。沙箱里当前线程在
        // `/user.slice/...`（Other），不会再被认成 Own
        cache.round = GROUP_RECHECK_ROUNDS - 1;
        cache.affinity_sync(&crate::config::AppConfig::empty());
        assert_ne!(
            cache.tasks.get(&tid).map(|e| e.group),
            Some(SysGroup::Own),
            "到复核轮次必须回读真实组归属"
        );
    }

    /// base 组名取自 `-b` 参数最后一段，`/dev/cpuset/AppOpt` 与 `/AppOpt`
    /// 必须认成同一个组，否则每次都会误判成「不在自己的组里」
    #[test]
    fn own_dir_matches_relative_cgroup_path() {
        assert!(in_own_dir("/AppOpt/6-7", "6-7"));
        assert!(!in_own_dir("/AppOpt/0-7", "6-7"));
        assert!(!in_own_dir("/top-app", "6-7"));
        assert!(in_own_dir("/AppOpt", ""));
        assert!(in_own_dir("AppOpt/6-7", "6-7"));
    }

    /// proc 模式每 60 秒全量重建缓存，eBPF 模式配置变更也会 `clear()`。
    /// 落点若只记在条目里，重建一次就被规则值覆盖，S7 的迁移活不过一个周期
    #[test]
    fn sched_landing_survives_cache_rebuild() {
        let mut cache = ProcCache::new();
        let tid = unsafe { libc::syscall(libc::SYS_gettid) as i32 };
        cache.note_sched(tid, set_of("4-7"));
        cache.clear();
        assert_eq!(cache.landing_of(tid), Some(set_of("4-7")));
        // 线程退出后不再保留
        cache.task_del(tid);
        assert!(cache.sched.is_empty());
    }

    /// 同一个号换了一条线程：落点必须作废。只按 tid 索引的话，新线程会
    /// 直接继承上一条线程的迁移结果，被绑进一个更小的簇
    #[test]
    fn reused_tid_does_not_inherit_landing() {
        let mut cache = ProcCache::new();
        let tid = unsafe { libc::syscall(libc::SYS_gettid) as i32 };
        cache.note_sched(tid, set_of("4-7"));
        assert_eq!(cache.landing_of(tid), Some(set_of("4-7")));
        // 把记录改成「上一条线程」的身份，模拟号被复用
        if let Some(l) = cache.sched.get_mut(&tid) {
            l.identity.start_time = 1;
        }
        assert_eq!(cache.landing_of(tid), None);
    }

    /// 组名必须跟本轮读到的 path 走。沿用上一轮缓存会在「系统刚把线程从
    /// 前台挪到后台」的那一轮里报出「在 top-app 组，4-6 不在该组内」，
    /// 而判定其实用的是后台组的 0-3——日志自相矛盾，用户无从验证
    #[test]
    fn group_name_follows_current_path() {
        let old = TaskEntry {
            pid: 1,
            pkg: "com.x".into(),
            want: set_of("4-6"),
            cpus: set_of("4-6"),
            cpuset_dir: "4-6".into(),
            is_thread_rule: false,
            unmatched: false,
            comm: "T".into(),
            applied: true,
            group: SysGroup::TopApp,
            group_eff: None,
            blocked: false,
            source: PolicySource::UserRule,
            cap_hint: None,
            follow: None,
        };
        assert_eq!(
            resolve_group(Some("/background"), Some(&old)),
            SysGroup::Background
        );
        assert_eq!(
            resolve_group(Some("/top-app"), Some(&old)),
            SysGroup::TopApp
        );
        // 读不到 path 才退回缓存
        assert_eq!(resolve_group(None, Some(&old)), SysGroup::TopApp);
        assert_eq!(resolve_group(None, None), SysGroup::Unknown);
    }

    /// 改名后不命中任何规则时，缓存里的名字必须跟着更新。
    /// 不更新的话 `rt::reconcile` 会拿旧名字重算 RT 资格，结论永远是
    /// 「仍然符合」——eBPF 模式没有周期性全量扫描，这条旧名字能留到进程退出
    #[test]
    fn rename_updates_cached_comm_without_touching_affinity() {
        let mut c = ProcCache::new();
        let cpus = set_of("4-6");
        c.tasks.insert(
            4242,
            TaskEntry {
                pid: 100,
                pkg: "com.x".into(),
                want: cpus,
                cpus,
                cpuset_dir: "4-6".into(),
                is_thread_rule: true,
                unmatched: false,
                comm: "RenderThread".into(),
                applied: true,
                group: SysGroup::Own,
                group_eff: None,
                blocked: false,
                source: PolicySource::UserRule,
                cap_hint: None,
                follow: None,
            },
        );

        let cfg = AppConfig::empty();
        c.refresh_comm(4242, 100, "Worker", &cfg);
        let e = &c.tasks[&4242];
        assert_eq!(e.comm, "Worker", "名字必须换成新的");
        assert_eq!(e.cpus, cpus, "亲和性不动：改名不等于规则撤了");
        assert!(e.applied && e.is_thread_rule, "接管状态与规则来源不变");

        // 同名再调是幂等的
        c.refresh_comm(4242, 100, "Worker", &cfg);
        assert_eq!(c.tasks[&4242].comm, "Worker");

        // 缓存里没有的 tid 不建条目
        c.refresh_comm(9999, 100, "Ghost", &cfg);
        assert!(!c.tasks.contains_key(&9999));
    }

    #[test]
    fn flush_ledger_drains_queue() {
        let mut c = ProcCache::new();
        c.pending.push(LedgerNote::Applied {
            tid: 2_100_000_778,
            applied: CpuSet::default(),
            dir: "/AppOpt".into(),
        });
        c.flush_ledger();
        assert!(c.pending.is_empty());
    }
}
