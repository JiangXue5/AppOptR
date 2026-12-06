//! 运行期诊断：把「绑了没绑上」「S7 为什么不动」「是不是在掉帧」变成可读日志。
//!
//! 三层信息，按开销从低到高：
//!
//! - **计数**：每次亲和性写入的结果与 errno 分桶，只是几个原子加。
//! - **事件环**：最近若干条失败 / 回弹 / 冻结，供 Web 与日志摘要读取。
//! - **线程表与卡顿采样**：由主循环低频刷新，读 `/proc/<tid>/schedstat`，
//!   只统计 Critical 线程，用来判断「S7 迁移之后渲染线程是不是在等 CPU」。
//!
//! 设计上不做采样线程、不写文件：诊断依附主循环，关掉 S7 后除计数外零开销。

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::apply_affinity::ApplyReason;
use crate::cache::ProcCache;
use crate::cpuset::{CpuSet, SysGroup};
use crate::diag_fmt::{
    Drift, RewriteHit, SyncTally, classify_clip, combo_list, contra_line, delta_desc,
    empty_state_hint, errno_hint, sample_tag, tally_line,
};
use crate::lock_ignore_poison;
use crate::roles::{Role, role_of};
use crate::sched::{SKIP_ALLOW, SKIP_LABELS, SKIP_ROLE, SchedSnapshot};
use crate::verdict::{self, Kind, VerdictCtx};

/// 事件环上限。比 S7 的 8 条更宽一点，够看清一次抖动的前后因果
const EVENT_CAP: usize = 12;
/// 失败样本上限。事件环只有 12 条，几轮周期摘要就能把失败明细挤掉；
/// 面板要能回答「哪条线程、想绑哪、为什么被拒」，必须单独留一份
const FAIL_CAP: usize = 12;
/// 失败明细的保鲜期。面板要回答「现在有没有问题」：两小时前的一次
/// EINVAL、线程早退了，还挂在首页「需注意」里只会让人以为一直在坏。
/// 日志里仍保留全量，这里只管输出前过滤
pub const FAIL_TTL: Duration = Duration::from_secs(600);
/// 失败日志最小间隔，避免一个必然失败的线程每秒刷屏
const FAIL_LOG_GAP: Duration = Duration::from_secs(5);
/// 同一线程的同一 errno 单独节流。「线程在后台组、目标在大核」是持续状态，
/// 每 5 秒重复一遍只会把真正有用的行挤掉
const FAIL_LOG_GAP_TID: Duration = Duration::from_secs(60);
/// 周期摘要间隔
pub const SUMMARY_GAP: Duration = Duration::from_secs(60);
/// 卡顿信号阈值：Critical 线程单次就绪等待均值超过它才上报
const JANK_WARN_MS: f64 = 4.0;
/// 卡顿日志最小间隔
const JANK_LOG_GAP: Duration = Duration::from_secs(30);
/// 线程表最多保留的条目，避免 Web 一次拉太多
const THREAD_CAP: usize = 160;
/// 同一线程一个周期内被改写多少次才判为「持续对抗」
const CONTRA_HITS: u32 = 3;
/// 对抗行最多列几个线程
const CONTRA_CAP: usize = 3;
/// cpuset 失败后打印完整上下文的间隔
const CPUSET_DETAIL_GAP: Duration = Duration::from_secs(300);

static START: OnceLock<Instant> = OnceLock::new();

/// 进程启动至今的秒数。静态 musl 下 localtime 依赖 TZ/tzdata，Android 上会静默
/// 退化成 UTC，反而误导；相对时间零依赖，且能精确看出「两次失败隔了多久」
pub fn uptime() -> f64 {
    START.get_or_init(Instant::now).elapsed().as_secs_f64()
}

/// 带分类标签的日志出口。标签固定两个汉字，紧跟在时间戳后面，同一类事实
/// 永远落在同一列上：
///
/// ```text
/// [+34.9s] 改写  HWC release(12588)[sgame] 4-6 → 4-7 …
/// [+60.5s] 周期  受管 201 ｜ 一致 201 ｜ 改写 2 …
/// ```
///
/// 这样 `grep ' 改写 '` 就是「谁动过我的线程」，`grep ' 失败 '` 就是「真正
/// 的绑定错误」，不必逐行读叙述。标签集合是封闭的：
/// `启动 环境 配置 规则 策略 组件 就绪`（启动块）+ `改写 裁剪 已迁组 失败 周期 事件 警告`（运行块）
pub fn tag(tag: &str, line: &str) {
    // 薄封装：147 处调用点一行不改就拿到级别能力；格式仍是
    // `[+Xs] INF <两字标签> <正文>`，老 grep 全部继续命中
    crate::log::emit(crate::log::Level::Info, tag, line)
}

/// 线程在日志里的唯一写法：`comm(tid)[pkg]`。
///
/// 这里原来有三处各拼一遍（`note_widen_residual` / `note_sysgroup_skip` /
/// `note_group_retarget`），主线程口径还不一致——面板写「主线程」，日志写 `comm`。
/// 统一成一个纯函数后，改写法只需改这里，且能脱机单测。
///
/// `comm` 为空（内核没给名字）退化成 `tid N`；`pkg` 为空不追加方括号。
pub(crate) fn thread_label(tid: i32, comm: &str, pkg: Option<&str>) -> String {
    let pkg = pkg.unwrap_or("");
    match (comm.is_empty(), pkg.is_empty()) {
        (true, _) => format!("tid {tid}"),
        (false, true) => format!("{comm}({tid})"),
        (false, false) => format!("{comm}({tid})[{pkg}]"),
    }
}

/// 组件级信息行（eBPF / Web / RT / inotify）。做成宏是为了不重新排格式串的
/// 参数——这些 `println!` 全是带占位符的，逐条手改最容易把顺序改错
#[macro_export]
macro_rules! diag_say {
    ($($arg:tt)*) => { $crate::diag::tag("组件", &format!($($arg)*)) };
}

/// 组件级警告/失败行。原来走 stderr 的那些 `eprintln!` 都属于这一类：
/// 它们不带时间戳时，日志里分不清是启动时还是运行中发生的
#[macro_export]
macro_rules! diag_warn {
    ($($arg:tt)*) => { $crate::diag::tag("警告", &format!($($arg)*)) };
}

/// 一次亲和性写入的累计计数
#[derive(Clone, Default)]
pub struct AffinityStats {
    pub calls: u64,
    /// 内核真的接受了新的集合
    pub writes: u64,
    /// 读回已经一致，短路返回
    pub noop: u64,
    /// 线程已退出
    pub gone: u64,
    pub failed: u64,
    pub eperm: u64,
    pub einval: u64,
    pub enosys: u64,
    pub other: u64,
    /// cpuset 目录写入失败次数（此时仅靠 sched_setaffinity）
    pub cpuset_fail: u64,
    /// 写 cpuset 时线程已退出（ESRCH）。这是竞态不是故障，单独计数，
    /// 不能混进 cpuset_fail 的摘要里
    pub cpuset_gone: u64,
    /// 校验时读回是期望的子集：被 cpuset 的 effective_cpus 裁掉
    pub clip: u64,
    /// 校验时读回是期望的超集：被整体重置（热插拔、别的组件写回了全核）
    pub reset: u64,
    /// 校验时读回与期望互不包含：被挪到了另一个簇
    pub shifted: u64,
    /// 外部 boost 的成对特征：先加核（⊂ 反），1.5 秒内又复位成组 cpus
    pub boost: u64,
    /// 单次加核且落到 4-7 及更宽：SchedBoost 的典型形态
    pub boost_suspect: u64,
    /// 组不限制、读回却是超集：外部加核
    pub external_widen: u64,
    /// 组不限制、读回与目标互不包含：外部挪核
    pub external_narrow: u64,
    /// 真正按 pin 目标下发的次数（不是线程数：同一线程每轮复核会累加）
    pub pin_writes: u64,
    /// follow 把外部集合并进目标的次数
    pub follow_merges: u64,
    /// 写入成功后回读仍不一致：cpuset 把它裁掉了，重绑不会生效
    pub ineffective: u64,
    /// 见 `Counters::clip_group`：三态之和等于 `ineffective`
    pub clip_group: u64,
    pub clip_other: u64,
    pub clip_unknown: u64,
    /// 写完两次连读给出两个不同掩码：外部组件与模块同时写，
    /// 单列一档。它既不是组裁，也不该落退避
    pub ineffective_race: u64,
    /// 系统改桶 `cpus` 后把组内线程设成新集合的累计次数。与 `reset` 分开：
    /// 面板上单列一格，才能和日志里的「桶重设 N」逐分钟对账
    pub bucket_reset: u64,
    /// 写前读到子集、本轮已经写宽成功的累计次数。它 ≤ `clip`，
    /// 面板上单列一格就能一眼看出「大部分自愈」这件事
    pub widen_heal: u64,
    /// 「组允许完整目标、回读却是窄集」的累计次数（上一轮写窄的残留）。
    /// 与 `widen_heal` 分开：它不是「写前不一致」的治愈，混在一起就会
    /// 出现「已写宽 1474 > 写前不一致 860」这种子集大于全集
    pub widen_residual: u64,
    /// 校验时读回空集（线程刚创建 / 正在迁组 / 已退出）。不是裁剪，
    /// 单列以免 `subset_of` 对空集恒真把它算进裁剪
    pub empty: u64,
    /// 回读不一致但组读不到（线程刚退出、组正在改写）。与 `ineffective`
    /// 分开：这一档不下结论，也不落退避
    pub group_unknown: u64,
    /// 因上述原因被跳过重绑的次数
    pub stuck_skip: u64,
    /// 写入返回 EINVAL 后按线程当前所在组重算并写成功的次数。
    /// 与 `failed` 互斥：这些线程最终是绑上的，只是规划时的目标已经过期
    pub retarget: u64,
    /// 线程被系统放在后台组、规则目标不在该组内而主动跳过的次数
    pub sysgroup_skip: u64,
    /// 目标集合与线程所在组的生效集合没有交集：内核必然拒绝，
    /// 计成「挪簇」会让人以为线程被搬了几百次，实际是几百次失败
    pub unreachable: u64,
    /// 按原因拆分
    pub rule: u64,
    pub sync: u64,
    pub sched: u64,
}

impl AffinityStats {
    pub fn errno_line(&self) -> String {
        let mut parts = Vec::new();
        for (n, v) in [
            ("EPERM", self.eperm),
            ("EINVAL", self.einval),
            ("ENOSYS", self.enosys),
            ("其他", self.other),
        ] {
            if v > 0 {
                parts.push(format!("{} {}", n, v));
            }
        }
        if parts.is_empty() {
            "无".to_string()
        } else {
            parts.join(" / ")
        }
    }
}

/// 本周期计数：只记「发生了什么、几次」，摘要用完即清零。
/// 与去重集合、样本分开，是为了加新的播报维度时不必再往一个大结构里堆字段
#[derive(Default)]
struct Counters {
    fail: u64,
    rewrite: u64,
    cpuset: u64,
    /// cpuset 写入时线程已退出（ESRCH）。这是竞态，不计失败；但完全不报
    /// 会让「写失败 0」与真实现场对不上（写入其实发生了、只是线程没了）
    cpuset_gone: u64,
    cap: u64,
    /// 回读不一致但组读不到的次数。单列的理由：这些线程既不是「被裁」，
    /// 也不是「被改写」，把它们记进任何一边都会让那个数字失去意义
    group_unknown: u64,
    sysgroup: u64,
    unreachable: u64,
    ineffective: u64,
    /// 系统桶 `cpus` 真变更次数，以及其中「发生在我方写该桶后 1 秒内」的次数。
    /// 前者是 H1/H2 的分母，后者是分子；没有这组数，任何「对攻」结论都是猜
    bucket_events: u64,
    bucket_near: u64,
    /// 「被裁剪」三态：组上限裁窄 / 其它写入方 / 组集合读不到。三者之和
    /// 必须等于 `ineffective`；首页只在第三态报警（N20）
    clip_group: u64,
    clip_other: u64,
    clip_unknown: u64,
    /// 写完连读两次不一致（外部抢写）的次数
    race: u64,
    boost: u64,
    boost_suspect: u64,
    external_widen: u64,
    external_narrow: u64,
    /// 写前读到子集、本轮已经写宽成功的次数。它是「写前不一致」的其中：
    /// 只报前者会让读者以为这一分钟有 N 条没绑上，其实大部分当场就补了
    widen_heal: u64,
    /// 组允许完整目标、回读却是子集（上一轮写窄的残留或外部写入）：
    /// 本轮按目标重写成功。内核没有裁，记进「被裁剪」会误导
    rewiden: u64,
    /// 系统改桶 `cpus` 后把组内线程设成新集合的次数。与「外部改写」分开：
    /// 前者下一轮写回就恢复，后者才要查写入方
    bucket_reset: u64,
    stuck: u64,
    /// EINVAL 后按组重算并写成功的次数。单列：它不是失败，也不该混进
    /// 「改写」（那是外部动的手），混了就看不出「规划过期」这件事发生过
    retarget: u64,
    /// 掩码已对、但线程不在自己的 cpuset 组里，补写组归属的次数。
    /// 与 `rewrite` 分开统计：补组不是「被系统改回去」，混在一起会让人以为
    /// 系统在反复冲掉绑定
    group_fix: u64,
    /// 绑核主路径读 `/proc/<tid>/cgroup` 的次数。用来回答「一轮到底回读几次
    /// 组归属」——某轮受管 200、回读 3，说明短路生效；回读 200 才说明
    /// PID 级缓存可能有价值。只统计不改变行为
    group_read: u64,
    /// 本窗口打印过几条规则命中明细，仅用于限流
    rule_hits: u64,
    /// 命中明细之外、被「同包同规则只报一次」压掉的次数。周期行里报总账，
    /// 否则读者看到命中明细从几百条掉到几条，会以为扫描漏了线程
    rule_hit_repeat: u64,
    /// 漂移分类计数：裁剪 / 重置 / 挪簇
    kinds: [u64; 3],
    /// 读回空集的次数，见 `Stats::empty`
    empty: u64,
}

/// 已经解释过一次的东西。这些集合跨周期保留，用来压掉重复播报
#[derive(Default)]
struct Seen {
    /// 已经说明过的系统组（后台组 / 其他组）
    sysgroup: HashSet<SysGroup>,
    /// 已经说明过「目标被组集合裁小」的组
    clip: HashSet<SysGroup>,
    /// 已经解释过「为什么少了核」的期望集合。裁剪会在几百个线程上重复出现，
    /// 原因却只有一个；按集合去重，避免把唯一有价值的解释刷掉
    clip_why: HashSet<String>,
    /// 已经解释过「多出来的核是谁写的」的读回集合。跨周期保留：
    /// `4-7` 这种超集只会有一两种来源，重复解释等于每 60 秒说一遍同样的话
    reset_why: HashSet<String>,
    /// 已经解释过「补写组归属」的线程名。按线程名去重：同名的游戏主线程
    /// 每局都会重建，按 tid 去重等于每局说一遍
    group_fix: HashSet<String>,
    /// 本窗口是否已经打过「同批线程不再逐条列出」的省略提示。
    /// 跟着 `counters.group_fix` 一起按窗口清零，否则一局之后永远不再提示
    group_fix_capped: bool,
    /// 已经说明过「按哪条规则绑的」的 `包:线程名`。一场游戏里同名线程会成批
    /// 出现（Thread-1…Thread-40），按名字去重才能既说清规则又不刷屏
    rule_hit: HashSet<String>,
    /// 已按「包 + 规则档位 + pattern」说过的命中。线程名每次都是新的
    /// （thread_sp_db_44/45/46），按线程名去重根本挡不住；真正的重复是
    /// 「同一个包的同一条规则」，按它去重才能一批只留一条
    rule_hit_rule: HashSet<String>,
    /// 本窗口是否已打过「其余规则命中不再列出」
    rule_hit_capped: bool,
    /// 本周期逐条打了几条「外部写入」。厂商 HAL 一次能把整批线程拉回去，
    /// 十五条一模一样的行除了变长没有信息量，明细在「改写明细」里
    reset_lines: u8,
    /// 本窗口打过几条「目标来源变化」，用于限流
    target_shift: u64,
    /// 本窗口是否已打过「其余目标变化不再列出」
    target_shift_capped: bool,
    /// 已经说明过「按当前组重算」的 `线程名@目标→实际` 组合。
    /// 同一条线程换组后会再次命中，那时结论确实变了
    retarget: HashSet<String>,
}

/// 本周期样本：给摘要的明细行用，用完即清零。
/// 计数与样本分开存：计数回答「几次」，样本回答「哪种、谁」
#[derive(Default)]
struct Samples {
    /// 「期望→实际」组合的精确计数：(种类, "a→b") → 次数。
    /// 种类 0 子集 / 1 超集 / 2 互不包含，与 `DriftKind` 对齐——只用
    /// 「是否超集」二分时，挪簇会被算进子集那张表，明细之和就比表头多
    combo: HashMap<(u8, String), u32>,
    /// 被系统改桶 `cpus` 后重设的次数（超集的一种）。与「外部改写」
    /// 分开：前者是内核行为，写回一次就恢复，不该算成故障
    bucket_combo: HashMap<(u8, String), u32>,
    /// 同一线程本周期被反复改写：tid → 汇总（含改名前的 comm）
    reset_hits: HashMap<i32, RewriteHit>,
    /// 被系统改动最多的线程名，只给前三个，不带 tid
    cap_top: HashMap<String, u32>,
    /// 组上限来自哪个组：path → (次数, 计数那一刻的生效集合)
    cap_groups: HashMap<String, (u32, Option<String>)>,
    /// 目标与所在组无交集的次数与首个样例
    unreachable: Option<(String, i32, String, String)>,
    /// 写后回读仍不一致的样本
    ineffective: Vec<Drift>,
    /// 回读不一致、但组读不到的样本（comm, tid, 期望, 读回）
    group_unknown: Option<(String, i32, String, String)>,
}

/// 一条线程最近一次绑核失败。统计数只能回答「失败几次」，用户真正要的是
/// 「哪条线程、想绑到哪、为什么被拒」——尤其是 EINVAL，光看数字无法判断是
/// 规则写错了还是线程被系统组困住了
#[derive(Clone)]
struct FailSample {
    tid: i32,
    comm: String,
    /// 期望的掩码，已格式化成 `4-6` 这种区间
    want: String,
    errno: i32,
    /// 组限制的具体说明（仅 EINVAL 且能读到 cgroup 时非空）
    note: String,
    at: Instant,
}

/// 给面板用的失败样本：`Instant` 换成「多少秒前」，前端不必处理时钟
#[derive(Clone)]
pub struct FailView {
    pub tid: i32,
    pub comm: String,
    pub want: String,
    pub errno: i32,
    pub note: String,
    pub age: u64,
}

struct Sink {
    stats: AffinityStats,
    events: VecDeque<String>,
    /// 最近失败明细，按 (tid, errno) 去重，最新的在队尾
    fails: VecDeque<FailSample>,
    last_fail_log: Option<(i32, Instant)>,
    /// 「重绑放弃」的播报时刻，per-tid 每分钟最多一条。这条路径正常时
    /// 一小时也不出现一次，出现就值得看；但对异常机型可能每轮都撞上，
    /// 不限流会把日志刷满
    retarget_giveup: HashMap<i32, Instant>,
    /// 每条线程各自的最近一次失败播报，避免持续失败刷屏
    fail_tid: HashMap<(i32, i32), Instant>,
    /// 无交集线程首次出现的时刻：同一线程连续 3 分钟还在才升级成 WRN
    unreach_since: HashMap<i32, Instant>,
    last_jank_log: Instant,
    /// 本周期计数与样本，两者都不跨周期
    counters: Counters,
    samples: Samples,
    /// 跨周期的去重集合
    seen: Seen,
    /// 上一次 cpuset 完整上下文的打印时刻
    last_detail: Option<Instant>,
    /// 上一次看到的在线 CPU 集合，用于识别热插拔
    last_online: Option<String>,
    /// 上一次 S7 快照，摘要里做差得到本周期增量
    last_snap: Option<SchedSnapshot>,
    /// 「规则只覆盖一个簇」这条说明已经给过：它是静态结论，
    /// 每 60 秒重复一遍只会把真正变化的行挤掉
    allow_hint_shown: bool,
    /// 上一轮校验结束时各状态的线程数。用户最想知道的是「此刻绑上没有」，
    /// 只报「本周期重绑 17 个」会让人以为一直没绑上
    tally: Option<SyncTally>,
    /// 最近一轮被组限制的线程集中在哪个组、该组可用哪几个核
    blocked_note: Option<(SysGroup, String)>,
    /// 自启动以来是否成功接管过线程。用来区分「游戏还没开」与「进程退出了」，
    /// 两者的处理动作相反
    ever_bound: bool,
    /// 「此刻没有受管线程」这条已经连续打了几个周期。游戏没开时它一字不变，
    /// 每 60 秒重复一次要连说十几遍，把真正变化的行挤出视野
    empty_repeat: u32,
    /// 上一次打过的空转文案。文案变化（比如首次接管过又全部退出）要立刻打
    last_empty: Option<&'static str>,
    /// tid → (所属包, 是否进程主线程)。线程名常常和包名毫无关系
    /// （`HWC release`、`dns-work-0`），只印线程名时用户无法判断模块有没有
    /// 管到规则外的进程；主线程的 comm 会被内核截到 15 字节，日志里
    /// `cent.tmgp.sgame` 这种残名需要标注，否则读者以为是另一个进程
    thread_pkg: HashMap<i32, (String, bool)>,
}

static SINK: Mutex<Option<Sink>> = Mutex::new(None);
static INIT: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// 当前线程是否正持有 `SINK`。用来给「锁内不许做 IO」加 debug 断言：
    /// 这类问题不会崩，只会让所有线程的日志一起排队，靠 review 守不住
    static IN_SINK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// 本线程此刻是否持有全局日志锁。只给 `debug_assert` 用，release 不查询
pub(crate) fn sink_held() -> bool {
    IN_SINK.with(|c| c.get())
}

/// `SINK` 的守卫。除互斥外还负责置/清「正在持锁」标记
struct SinkGuard(std::sync::MutexGuard<'static, Option<Sink>>);

impl std::ops::Deref for SinkGuard {
    type Target = Option<Sink>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for SinkGuard {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Drop for SinkGuard {
    fn drop(&mut self) {
        IN_SINK.with(|c| c.set(false));
    }
}
/// 最近一轮同步的分布。`Sink.tally` 会被周期摘要取走用于打印，
/// 这份副本留给 Web 诊断与退出对照，不会被消费
static LAST_TALLY: Mutex<Option<SyncTally>> = Mutex::new(None);

fn sink() -> SinkGuard {
    let mut guard = lock_ignore_poison(&SINK);
    IN_SINK.with(|c| c.set(true));
    let now = Instant::now();
    guard.get_or_insert_with(|| Sink {
        stats: AffinityStats::default(),
        events: VecDeque::new(),
        fails: VecDeque::new(),
        last_fail_log: None,
        retarget_giveup: HashMap::new(),
        fail_tid: HashMap::new(),
        unreach_since: HashMap::new(),
        last_jank_log: now,
        counters: Counters::default(),
        samples: Samples::default(),
        seen: Seen::default(),
        last_detail: None,
        last_online: None,
        last_snap: None,
        allow_hint_shown: false,
        tally: None,
        blocked_note: None,
        ever_bound: false,
        empty_repeat: 0,
        last_empty: None,
        thread_pkg: HashMap::new(),
    });
    SinkGuard(guard)
}

/// 启动块收尾：告诉读者「下面开始是运行日志」，并给出标签含义。
/// 放在启动块最后一行，而不是夹在规则表中间——原来的位置在真机上被
/// 当成「又一条配置信息」，没人看出它是在解释整份日志的读法
pub fn announce() {
    if INIT.swap(true, Ordering::AcqRel) {
        return;
    }
    // 尽早占位，后面所有时间戳都以这里为零点
    let _ = uptime();
    tag(
        "就绪",
        "运行中。格式 [+秒] 标签 内容；运行期标签：改写(外部改了亲和性) \
         裁剪(被组裁小) 已迁组(规则与所在组无交集，本轮已按目标迁组) 失败(写不进去) 重绑(目标过期，已按当前组改写) \
         命中(按哪条规则绑的) 周期(每 60 秒一行汇总) 事件(S7) 目标(策略来源变化) \
         PMU(采样观察) 配额(PMU Shadow 配额对照)",
    );
}

/// 记录 tid 属于哪个包。只在接管线程时写一次，后续漂移样例直接查表。
///
/// 不查表的代价是每条样例多读一次 `/proc/<tid>/cmdline`，而样例每分钟
/// 只有几条——真正的理由是线程名和包名的对应关系在这里最可靠：
/// 接管时已经完成 `pkg_owned` 校验，不会把规则外的进程记进来
pub fn bind_pkg(tid: i32, pkg: &str, is_main: bool) {
    let mut guard = sink();
    let Some(s) = guard.as_mut() else { return };
    if s.thread_pkg.len() >= 8192 {
        // 线程退出后条目不会自己消失，超过上限整表清空重来。
        // 代价是清空后极少数样例的包名显示为空，远好过无界增长
        s.thread_pkg.clear();
    }
    s.thread_pkg.insert(tid, (pkg.to_string(), is_main));
}

/// 线程退出：条目跟着走，避免长期运行时表只增不减
pub fn unbind_pkg(tid: i32) {
    let mut guard = sink();
    if let Some(s) = guard.as_mut() {
        s.thread_pkg.remove(&tid);
    }
}

/// 记录一次写入结果。`wrote` 为 true 表示内核真的接受了新集合
pub fn note(reason: ApplyReason, outcome: &crate::apply_affinity::AffinityOutcome, wrote: bool) {
    let mut guard = sink();
    let Some(s) = guard.as_mut() else { return };
    s.stats.calls += 1;
    match reason {
        ApplyReason::Rule => s.stats.rule += 1,
        ApplyReason::Sync => {
            s.stats.sync += 1;
            if wrote {
                s.counters.rewrite += 1;
            }
        }
        ApplyReason::Sched => s.stats.sched += 1,
    }
    if wrote {
        s.stats.writes += 1;
    }
    match outcome {
        crate::apply_affinity::AffinityOutcome::Set => {
            if !wrote {
                s.stats.noop += 1;
            }
        }
        crate::apply_affinity::AffinityOutcome::Gone => s.stats.gone += 1,
        // 暂停期内主动不写：既不是 noop（线程确实不在目标上），
        // 也不是失败（根本没过 syscall）。它由 `note_stuck` 单独计数
        crate::apply_affinity::AffinityOutcome::Stuck => {}
        crate::apply_affinity::AffinityOutcome::Failed(_) => {}
    }
}

/// 失败明细。同一条线程 5 秒内只打一次，避免必然失败的调用刷屏；
/// errno 不同则各打一次，能看到「一会儿 EINVAL 一会儿 EPERM」这种混合原因
pub fn note_failure(tid: i32, comm: &str, want: &CpuSet, errno: i32) {
    let hint = errno_hint(errno);
    // EINVAL 时调用方已经作废了该组的生效集合缓存。这句话必须出现在日志里：
    // 否则读者以为要手动改规则，实际下一轮就会按新值重算
    let hint = if errno == libc::EINVAL {
        format!("{hint}（已作废该组生效集合缓存，下一轮重算后再试）")
    } else {
        hint
    };
    let line = if comm.is_empty() {
        format!(
            "绑核失败: tid {} → {}（{}）",
            tid,
            want.to_range_string(),
            hint
        )
    } else {
        format!(
            "绑核失败: {}({}) → {}（{}）",
            comm,
            tid,
            want.to_range_string(),
            hint
        )
    };

    let mut guard = sink();
    let Some(s) = guard.as_mut() else { return };
    s.stats.failed += 1;
    s.counters.fail += 1;
    match errno {
        libc::EPERM | libc::EACCES => s.stats.eperm += 1,
        libc::EINVAL => s.stats.einval += 1,
        libc::ENOSYS => s.stats.enosys += 1,
        _ => s.stats.other += 1,
    }
    // 明细面板的数据源。放在节流之前：面板要的是「最近发生了哪些失败」，
    // 和日志打不打这条无关
    let why = s.note_fail(tid, comm, want, errno);
    push_event(s, line.clone());

    // 两层节流：全局 5 秒一条防大面积刷屏；同一线程同一 errno 60 秒一条，
    // 因为「线程被系统固定在后台组」不会因为多写一次日志就改变
    let now = Instant::now();
    let global_due = s
        .last_fail_log
        .is_none_or(|(_, at)| now.duration_since(at) >= FAIL_LOG_GAP);
    let tid_due = s
        .fail_tid
        .get(&(tid, errno))
        .is_none_or(|at| now.duration_since(*at) >= FAIL_LOG_GAP_TID);
    if !(global_due && tid_due) {
        return;
    }
    tag("失败", &line);
    s.last_fail_log = Some((errno, now));
    s.fail_tid.insert((tid, errno), now);
    if s.fail_tid.len() > 256 {
        s.fail_tid
            .retain(|_, at| now.duration_since(*at) < FAIL_LOG_GAP_TID);
    }
    // EINVAL 里最常见的一类不是权限，而是线程所在组的生效集合与目标无交集。
    // 只报「目标集合非法」等于没说，必须把线程被固定在哪一组写出来。
    // why 在记录样本时已经算过，这里直接复用，避免再次读 /proc
    if !why.is_empty() {
        push_event(s, why.clone());
        // 「无交集」多数在下一轮就自愈（我方按目标迁组），不该当故障刷 WRN。
        // 同一线程连续 3 分钟还撞上，才值得升成警告
        let first = *s.unreach_since.entry(tid).or_insert(now);
        if unreach_warn_after(now.duration_since(first)) {
            crate::log::emit(crate::log::Level::Warn, "已迁组", &why);
        } else {
            tag("已迁组", &why);
        }
        if s.unreach_since.len() > 512 {
            s.unreach_since
                .retain(|_, at| now.duration_since(*at) < Duration::from_secs(180));
        }
    }
}

impl Sink {
    /// 保鲜期内的失败样本数。按线程+errno 去重（与 `note_fail` 同口径），
    /// 因此它回答的是「现在有几条线程还在报错」，不是历史失败总量
    fn fail_fresh(&self, now: Instant) -> usize {
        self.fails
            .iter()
            .filter(|f| now.duration_since(f.at) < FAIL_TTL)
            .count()
    }

    /// 更新失败明细，返回该线程现存的组限制说明（仅 EINVAL 且能读到 cgroup 时非空）。
    ///
    /// 同一 (tid, errno) 只留一条并刷新时间：线程被系统组困住时每一轮都会失败，
    /// 不去重会把 12 条额度全占满，反而看不到别的线程失败。
    /// 去重路径不重读 /proc，高频失败时开销与一次计数相当
    fn note_fail(&mut self, tid: i32, comm: &str, want: &CpuSet, errno: i32) -> String {
        let now = Instant::now();
        if let Some(f) = self
            .fails
            .iter_mut()
            .find(|f| f.tid == tid && f.errno == errno)
        {
            f.at = now;
            f.comm = comm.to_string();
            f.want = want.to_range_string();
            return f.note.clone();
        }
        let note = if errno == libc::EINVAL {
            unreachable_note(tid, want).unwrap_or_default()
        } else {
            String::new()
        };
        self.fails.push_back(FailSample {
            tid,
            comm: comm.to_string(),
            want: want.to_range_string(),
            errno,
            note: note.clone(),
            at: now,
        });
        while self.fails.len() > FAIL_CAP {
            self.fails.pop_front();
        }
        note
    }
}

/// 谁在限制：自家组还是系统组。把自家缺陷写成「系统分组限制」会让用户
/// 去改规则，方向就错了
fn limit_owner(path: &str) -> &'static str {
    if crate::cpuset::classify_group(path) == SysGroup::Own {
        "属本模块自建组与目标不一致（应为缺陷，请附日志反馈）"
    } else {
        "属系统分组限制"
    }
}

/// 线程「绑不上」的系统侧原因：所在 cgroup 的生效集合与目标没有交集时，
/// 内核会同时拒绝 cgroup 迁移与 sched_setaffinity，改规则之外没有别的出路
fn unreachable_note(tid: i32, want: &CpuSet) -> Option<String> {
    let path = crate::cpuset::thread_cgroup(tid)?;
    let eff = crate::cpuset::group_effective(&path)?;
    let eff_set = crate::cpuset::parse_cpu_ranges(&eff, None);
    if eff_set.count() == 0 {
        return None;
    }
    let mut inter = *want;
    inter.and(&eff_set);
    if inter.count() > 0 {
        return None;
    }
    let group = crate::cpuset::classify_group(&path);
    Some(format!(
        "原因: 线程在 {}({})，与目标 {} 无交集，{}；要绑到大核必须先把线程迁出该组",
        path,
        eff,
        want.to_range_string(),
        limit_owner(&path)
    ))
    .map(|s| format!("{}（{}）", s, group.label()))
}

/// cpuset 目录写入失败。真相是「绑核还有 sched_setaffinity 兜底」，
/// 但如果设备上 cpuset 只读又叠加应用自己改亲和性，就会表现为绑不住。
/// 首次失败（以及每 5 分钟）打一次完整现场：只报 errno 说不清是目录没建成、
/// 父级 cpus 为空，还是线程原本就在别的 cpuset 里
pub fn note_cpuset_failure(tid: i32, dir: &str, fail: crate::apply_affinity::CpusetFail) {
    let mut guard = sink();
    let Some(s) = guard.as_mut() else { return };
    // 线程在两次写之间退出是竞态，不是 cpuset 故障。计进失败会让每分钟的摘要
    // 冒出一批「仍在重试」，把真正的失败盖掉，现场也可能抓在一个已死线程上
    if fail.errno() == Some(libc::ESRCH) {
        // 进程累计（面板/退出对账看这个）与窗口累计（摘要看这个）各记一份：
        // 只有进程累计的话，摘要每轮都报同一个总数，读者分不清「这一分钟还在发生」
        s.stats.cpuset_gone += 1;
        s.counters.cpuset_gone += 1;
        return;
    }
    s.stats.cpuset_fail += 1;
    s.counters.cpuset += 1;
    let line = match fail.errno() {
        Some(e) => format!(
            "cpuset: 写入 {}/tasks 失败（{}；{}），本次只靠绑核",
            dir,
            errno_hint(e),
            fail.label()
        ),
        None => format!(
            "cpuset: 写入 {}/tasks 失败（{}），本次只靠绑核",
            dir,
            fail.label()
        ),
    };
    push_event(s, line.clone());
    // 这类失败通常是持续性的，只在首次与每 60 秒摘要里出现
    if s.stats.cpuset_fail == 1 {
        tag("失败", &line);
    }
    let due = s
        .last_detail
        .is_none_or(|at| at.elapsed() >= CPUSET_DETAIL_GAP);
    if due {
        s.last_detail = Some(Instant::now());
        let detail = cpuset_detail(dir, tid);
        for l in detail {
            push_event(s, l.clone());
            tag("失败", &l);
        }
    }
}

/// 读一次 cpuset 现场。这些文件都很小，只在失败时读，开销可以忽略
fn cpuset_detail(dir: &str, tid: i32) -> Vec<String> {
    let base = crate::cpuset::base_cpuset();
    let target = if dir.is_empty() {
        base.clone()
    } else {
        format!("{}/{}", base, dir)
    };
    let read = |p: &str| {
        fs::read_to_string(p)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "-".to_string())
    };
    // 与组判定共用 effective_at：读不到导出值时按父链求交自算。
    // 只读导出文件会让这一格在部分内核上恒为 `-`，而它恰好是判断
    // 「内核为什么不接受」的唯一依据
    let eff = |p: &str| crate::cpuset::effective_at(p).unwrap_or_else(|| "-".to_string());
    let root = format!(
        "根[/dev/cpuset] cpus={} mems={}",
        read("/dev/cpuset/cpus"),
        read("/dev/cpuset/mems")
    );
    // 线程已退出时 /proc/<tid>/cgroup 读不到。此时不能再拿 `-` 当路径去求父链交集：
    // 那会取到根组的 0-7，端出一份「与目标有交集」的假现场
    let Some(group_path) = crate::cpuset::thread_cgroup(tid) else {
        return vec![
            format!(
                "cpuset 现场: 目标[{}] cpus={} mems={} effective={}",
                target,
                read(&format!("{}/cpus", target)),
                read(&format!("{}/mems", target)),
                eff(&target),
            ),
            format!(
                "cpuset 现场: 父[{}] cpus={} mems={} effective={}",
                base,
                read(&format!("{}/cpus", base)),
                read(&format!("{}/mems", base)),
                eff(&base),
            ),
            format!(
                "cpuset 现场: 线程 {} 已退出（读不到 /proc/{}/cgroup），无可达性可判；{}",
                tid, tid, root
            ),
        ];
    };
    let group_eff = crate::cpuset::group_effective(&group_path).unwrap_or_else(|| "-".to_string());
    let group = crate::cpuset::classify_group(&group_path);
    let target_cpus = read(&format!("{}/cpus", target));
    let reachable = if group_eff == "-" || target_cpus == "-" {
        "可达性未知（读不到生效集合）"
    } else {
        let mut inter = crate::cpuset::parse_cpu_ranges(&target_cpus, None);
        inter.and(&crate::cpuset::parse_cpu_ranges(&group_eff, None));
        if inter.count() == 0 {
            "与目标无交集，内核必然拒绝"
        } else {
            "与目标有交集"
        }
    };
    vec![
        format!(
            "cpuset 现场: 目标[{}] cpus={} mems={} effective={}",
            target,
            target_cpus,
            read(&format!("{}/mems", target)),
            eff(&target),
        ),
        format!(
            "cpuset 现场: 父[{}] cpus={} mems={} effective={}",
            base,
            read(&format!("{}/cpus", base)),
            read(&format!("{}/mems", base)),
            eff(&base),
        ),
        format!(
            "cpuset 现场: 线程 {} 所在组 {}({}，{}) {}；{}",
            tid,
            group_path,
            group_eff,
            group.label(),
            reachable,
            root,
        ),
    ]
}

/// cpuset 连续失败触发熔断。继续每秒重试既改变不了结果，又会在失败路径上
/// 反复进内核（open/write），反而加重本已紧张的调度
pub fn note_cpuset_tripped(
    err: Option<i32>,
    fails: u32,
    pause: Duration,
    scope: &str,
) {
    let line = format!(
        "cpuset: {scope}连续 {} 次写入失败（{}），暂停 {} 秒不再尝试；绑定完全交给 sched_setaffinity",
        fails,
        err.map(errno_hint)
            .unwrap_or_else(|| "目录未建成".to_string()),
        pause.as_secs()
    );
    tag("失败", &line);
    let mut guard = sink();
    if let Some(s) = guard.as_mut() {
        push_event(s, line);
    }
}

/// 目标集合与线程所在 cgroup 的生效集合是否完全无交集。
/// 无交集时内核在 `cpuset_can_attach` 与 `sched_setaffinity` 两处都返回
/// EINVAL，写多少次都不会生效，唯一的出路是改规则或把线程迁出该组
fn unreachable_group(tid: i32, want: &CpuSet) -> bool {
    let Some(path) = crate::cpuset::thread_cgroup(tid) else {
        return false;
    };
    let Some(eff) = crate::cpuset::group_effective(&path) else {
        return false;
    };
    let eff_set = crate::cpuset::parse_cpu_ranges(&eff, None);
    if eff_set.count() == 0 {
        return false;
    }
    let mut inter = *want;
    inter.and(&eff_set);
    inter.count() == 0
}

/// 回读不一致时的三种归因。第三种是这版新增的：既不是「组只能给这么多」，
/// 也不是「写了也白写」，而是「这一刻读不到组」——结论不该落在线程身上。
///
/// 为什么必须分开：规划层拿到 `None` 时按「组不限制」写全集（保守，正确），
/// 归因层再把同一个 `None` 判成「被组裁小」，于是同一份信息缺失在两层里
/// 变成了两个相反的结论，线程白背一次 30 秒退避
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CapVerdict {
    /// 读回正好是「期望 ∩ 组上限」。随附组路径与**计数那一刻**的生效
    /// 集合：打印时组可能已经被系统改宽/改窄，两个时刻的读数并排放
    /// 才能读（N12：曾经打印时重读，印出「342 次（该组可用 0-7）」）
    Cap {
        path: String,
        eff: Option<String>,
    },
    /// 组读到了，但读回不是组上限能解释的（离线核、外部写入）。
    /// 随附判定现场的副本：写后处理器要拿它归因，**不许再读一次组**
    /// （N18：判定与打印各读一次，才会出现「组 cpus=0-3」却说「不是组上限」）
    NotCap { ctx: Option<VerdictCtx> },
    /// 组归属或生效集合读不到：线程刚退出、/proc 竞态、组正在改写
    Unknown,
}

/// 纯判定：读回是不是「期望在所在组里能拿到的最大值」。
///
/// 这不是「被裁」：系统把线程放进 /foreground，该组 `cpus` 只到 0-5，
/// 规则要 4-6，内核求交只能给 4-5。**判据必须是「期望∩组上限」而不是
/// 「读回==组上限」**——线程的亲和性是规则与组的交集，组自己是 0-5、
/// 线程拿到的是 4-5，直接比 0-5 永远不相等，2.5.5 第一版就栽在这里
///
/// 判定只吃 `GroupSnap`：同样一份快照也供规划与重绑使用，不再各自读组。
/// `Empty`（组与目标完全不相交）按 `NotCap` 处理——回读是别的集合，
/// 不是「组把它裁到这么多」，不能记成组上限替配置冲突背锅
fn classify_cap(snap: &crate::snap::GroupSnap, expect: &CpuSet, actual: &CpuSet) -> CapVerdict {
    match verdict::classify(expect, actual, snap.allowed().as_ref()).0 {
        Kind::Cap => CapVerdict::Cap {
            path: String::new(),
            eff: snap.eff.clone(),
        },
        Kind::Unknown => CapVerdict::Unknown,
        // Empty 也算「不是组上限」：组与目标不相交时回读是别的集合，
        // 记成组上限等于替配置冲突背锅（历史行为，保持不变）
        _ => CapVerdict::NotCap { ctx: None },
    }
}

/// 带上下文的判定：取本轮快照，再做三态归类。
///
/// 归因只在周期复核、且只在 `Trimmed` 时调用。用快照而不是临时直读，
/// 是因为这一轮里规划、写前、写后、重绑已经各读过一次组——再读一次就
/// 又会拿到第 N 个瞬间的世界（3.3.2 的「组写着 0-3 却说不是组上限」）
fn cap_verdict(tid: i32, expect: &CpuSet, actual: &CpuSet) -> CapVerdict {
    let Some(path) = crate::cpuset::thread_cgroup(tid) else {
        return CapVerdict::Unknown;
    };
    let snap = crate::snap::of(&path);
    let ctx = VerdictCtx {
        tid,
        start_time: None,
        path: path.clone(),
        cpus: snap.cpus.clone(),
        eff: snap.eff.clone(),
        exported: snap.exported,
        tick: snap.tick,
    };
    match classify_cap(&snap, expect, actual) {
        CapVerdict::Cap { eff, .. } => CapVerdict::Cap { path, eff },
        // 判定现场随结果一起带出：写后归因直接用，不再二次读组
        CapVerdict::NotCap { .. } => CapVerdict::NotCap { ctx: Some(ctx) },
        CapVerdict::Unknown => CapVerdict::Unknown,
    }
}

/// 一行的排版：次数配「计数那一刻」的组集合，只有现值不同时才并列。
/// 分开成纯函数是为了能单测——这里过去是打印时现读，印出过「342 次
/// （该组可用 0-7）」，而计数时组其实是 0-5（N12）
fn cap_group_line(path: &str, n: u32, eff_at: Option<&str>, now: &str) -> String {
    match eff_at {
        Some(e) if e != now => format!("{} {} 次（计数时 {}，现在 {}）", path, n, e, now),
        Some(e) => format!("{} {} 次（该组可用 {}）", path, n, e),
        None => format!("{} {} 次（计数时读不到，现在 {}）", path, n, now),
    }
}

/// 「组上限」的统一记账：写入前校验（`note_drift`）与写后回读（`note_group_cap`）
/// 是同一件事的两端，必须进同一本账，否则周期行里的次数会随走到哪条路径而变
fn count_cap(s: &mut Sink, comm: &str, path: &str, eff: Option<String>) {
    s.counters.cap += 1;
    *s.samples.cap_top.entry(comm.to_string()).or_insert(0) += 1;
    // 次数与「那一刻该组可用什么」一起存：打印时再读一次，就是 N12 那种
    // 把两个时刻拼成一句话的错
    let slot = s
        .samples
        .cap_groups
        .entry(path.to_string())
        .or_insert((0, None));
    slot.0 += 1;
    if slot.1.is_none() {
        slot.1 = eff;
    }
}

/// 写入成功、回读却是「目标 ∩ 所在组上限」。这不是「写了也白写」：
/// 系统刚把线程放进一个更窄的组，下一轮按新组规划就会对齐。调用方据此
/// 不落 STUCK 退避——退避会让线程在半分钟里彻底脱离策略，而那半分钟里
/// 它其实只要按新组写一次就够了。
///
/// 返回 `Unknown` 表示组读不到（线程刚退出、组正在改写）。这时同样不能
/// 退避，但也不能记成「裁剪」——把它记进组未知，下一轮照常校验。
pub fn note_group_cap(tid: i32, comm: &str, expect: &CpuSet, actual: &CpuSet) -> CapVerdict {
    match cap_verdict(tid, expect, actual) {
        CapVerdict::Cap { path, eff } => {
            let mut guard = sink();
            if let Some(s) = guard.as_mut() {
                count_cap(s, comm, &path, eff.clone());
            }
            CapVerdict::Cap { path, eff }
        }
        CapVerdict::Unknown => {
            let mut guard = sink();
            if let Some(s) = guard.as_mut() {
                s.stats.group_unknown += 1;
                s.counters.group_unknown += 1;
                if s.samples.group_unknown.is_none() {
                    s.samples.group_unknown = Some((
                        comm.to_string(),
                        tid,
                        expect.to_range_string(),
                        actual.to_range_string(),
                    ));
                }
            }
            CapVerdict::Unknown
        }
        CapVerdict::NotCap { ctx } => CapVerdict::NotCap { ctx },
    }
}

/// 线程当前所在组的 cpus 是否正好等于回读。用来区分「内核按桶重设」
/// 与「外部组件写宽」：前者下一轮写回即恢复，后者要查写入方
fn group_is_ceiling(tid: i32, actual: &CpuSet) -> bool {
    let Some(path) = crate::cpuset::thread_cgroup(tid) else {
        return false;
    };
    let snap = crate::snap::of(&path);
    // 优先比组自己的 `cpus`：桶重设的定义就是「掩码被直接设成新的组集合」，
    // 拿父链求交的 eff 比会在祖先更宽时漏判
    let raw = snap.cpus.as_deref().or(snap.eff.as_deref());
    let Some(raw) = raw else { return false };
    let set = crate::cpuset::parse_cpu_ranges(raw, None);
    set.count() > 0 && set == *actual
}

/// 写前读到子集（严格：`Clip` 且未被组上限/桶重设吃掉）、本轮写宽成功。
/// 只加「其中已写宽」这一个数，不改分类：
/// `kinds[0]` 仍然是「写前不一致」的总数，两个数并排才读得出「大部分自愈」
pub fn note_widen_done() {
    let mut guard = sink();
    let Some(s) = guard.as_mut() else { return };
    s.counters.widen_heal += 1;
    s.stats.widen_heal += 1;
}

/// 组允许完整目标，回读却是子集：那是上一轮写窄的残留（或别人写的），
/// 本轮已按目标重写成功。单列一档，避免把「我们自己留下的旧值」算成故障
pub fn note_widen_residual(tid: i32, comm: &str, want: &CpuSet, before: &CpuSet) {
    let mut guard = sink();
    let Some(s) = guard.as_mut() else { return };
    s.counters.rewiden += 1;
    s.stats.widen_residual += 1;
    let key = format!("{}>{}", tid, want.to_range_string());
    if !s.seen.retarget.insert(key) {
        return;
    }
    let name = thread_label(tid, comm, None);
    let line = format!(
        "{} 读到 {} → 已写宽到 {}（组允许完整目标，旧值是上一轮写窄留下的）",
        name,
        before.to_range_string(),
        want.to_range_string()
    );
    emit_line(s, "写宽", line);
}

/// 校验时读回与期望不一致：记录分类与现场样本。
/// 分类比数字有用——「实际是期望的子集」和「实际变回全核」是两种完全不同的故障
/// 返回值 = 是否计入 `kinds[0]`（「写前不一致」）。四条早退都不算：
/// 调用方据此决定「本轮已写宽」能不能记，否则 `其中已写宽` 会大于总数
/// boost 成对判据：1.5 秒内、读到组 cpus、且集合与上次不同
fn boost_paired(elapsed: Duration, is_group: bool, changed: bool) -> bool {
    elapsed <= Duration::from_millis(1500) && is_group && changed
}

/// 加核是否落到 4-7 及更宽
fn is_boost_suspect(actual: &CpuSet) -> bool {
    let mut big = CpuSet::new();
    for cpu in 4..=7 {
        big.set(cpu);
    }
    big.count() > 0 && big.subset_of(actual)
}

/// 外部 boost 的成对状态：tid → (首次加核时刻, 加核后的集合)。
/// 判据是「先加核、1.5 秒内又复位成组 cpus」，两条合起来才是 boost 特征；
/// 单纯一次加核只能算疑似
static BOOST: std::sync::Mutex<
    Option<std::collections::HashMap<i32, (Instant, CpuSet)>>,
> = std::sync::Mutex::new(None);

pub fn note_drift(tid: i32, comm: &str, expect: &CpuSet, actual: &CpuSet) -> bool {
    // 读回空集不是「被裁小」。`subset_of` 对空集恒真，不拦这一条就会被
    // 归进 Clip，还会配一句「内核没有理由自己收窄」——空掩码通常出现在线程
    // 刚 fork、正被 attach 到 cpuset 组、或正在退出的过渡态，内核并没收窄
    if actual.count() == 0 {
        if let Some(s) = sink().as_mut() {
            s.stats.empty += 1;
            s.counters.empty += 1;
        }
        return false;
    }
    let kind = if actual.subset_of(expect) {
        DriftKind::Clip
    } else if expect.subset_of(actual) {
        DriftKind::Reset
    } else {
        DriftKind::Shifted
    };
    // 判定要读 /proc 与 cgroup，放在持锁之前。只有「互不包含」才可能
    // 是「目标与所在组无交集」，另外两类本身就在同一个组里，不可能不可达
    let unreachable = kind == DriftKind::Shifted && unreachable_group(tid, expect);
    // 读回正好是所在组的天花板：这是系统组的稳态，不是这一轮的异常。
    // 单独成一类，否则每分钟几百条「裁剪」会把真正被改写的线程埋掉
    // 三态必须完整保留：`Unknown` 是「那一刻读不到组」，不是「组不限制」。
    // 以前只取 `.path()`，`Unknown` 和 `NotCap` 就合并成 `None`，一次读失败
    // 直接落进裁剪，面板把一个 /proc 竞态当成了故障
    let capped = if kind == DriftKind::Clip {
        cap_verdict(tid, expect, actual)
    } else {
        CapVerdict::NotCap { ctx: None }
    };
    // 超集还有个常见来源：系统改桶 `cpus` 后，内核把组内线程的掩码直接
    // 设成新集合。此时「实际 == 组 cpus」是内核行为，不是外部组件在抢，
    // 下一轮写回就恢复——单列一档，否则 114 次「重置」会被读成绑定被冲掉
    let bucket_reset = kind == DriftKind::Reset && group_is_ceiling(tid, actual);
    let mut guard = sink();
    let Some(s) = guard.as_mut() else { return false };
    if unreachable {
        s.stats.unreachable += 1;
        s.counters.unreachable += 1;
        if s.samples.unreachable.is_none() {
            s.samples.unreachable = Some((
                comm.to_string(),
                tid,
                expect.to_range_string(),
                read_thread_cpuset(tid),
            ));
        }
        return false;
    }
    match capped {
        CapVerdict::Cap { path, eff } => {
            count_cap(s, comm, &path, eff);
            return false;
        }
        CapVerdict::Unknown => {
            // 组归属或生效集合那一刻读不到：不下结论、不落退避，也不能
            // 算进「被裁剪」——读失败不是线程的问题，下一轮照常校验
            s.stats.group_unknown += 1;
            s.counters.group_unknown += 1;
            if s.samples.group_unknown.is_none() {
                s.samples.group_unknown = Some((
                    comm.to_string(),
                    tid,
                    expect.to_range_string(),
                    actual.to_range_string(),
                ));
            }
            return false;
        }
        CapVerdict::NotCap { .. } => {}
    }
    if bucket_reset {
        s.counters.bucket_reset += 1;
        s.stats.bucket_reset += 1;
        *s.samples
            .bucket_combo
            .entry((1u8, format!("{}→{}", expect.to_range_string(), actual.to_range_string())))
            .or_insert(0) += 1;
        return false;
    }
    // 返回值只代表「这次计入了写前不一致」：Reset / Shifted 也走完流程，
    // 但它们不进 clip。以前一并返回 true，写宽成功后又加「已写宽」，
    // 分子就会超过分母——真机 189 > 179 的差正好等于「重置 10」
    let counted_as_pre = matches!(kind, DriftKind::Clip);
    match kind {
        DriftKind::Clip => {
            s.stats.clip += 1;
            s.counters.kinds[0] += 1;
        }
        DriftKind::Reset => {
            s.stats.reset += 1;
            s.counters.kinds[1] += 1;
            // 到这里说明：组不限制（NotCap）、也不是桶重设，读回却是超集——
            // 只可能是外部把我们没要的核加回来了
            s.stats.external_widen += 1;
            s.counters.external_widen += 1;
            // 读到组自己的 cpus 才算「复位」：那是 SchedBoost 收尾的典型动作
            let path = read_thread_cpuset(tid);
            let group_set = crate::snap::of(&path)
                .cpus
                .map(|c| crate::cpuset::parse_cpu_ranges(&c, None))
                .filter(|c| c.count() > 0);
            let is_group = group_set.as_ref().is_some_and(|g| *g == *actual);
            let now = Instant::now();
            let paired = {
                let mut bg = BOOST.lock().unwrap_or_else(|e| e.into_inner());
                let m = bg.get_or_insert_with(std::collections::HashMap::new);
                let paired = match m.get(&tid) {
                    Some((at, prev)) => boost_paired(
                        now.duration_since(*at),
                        is_group,
                        *prev != *actual,
                    ),
                    None => false,
                };
                if paired {
                    m.remove(&tid);
                } else {
                    m.insert(tid, (now, actual.clone()));
                }
                if m.len() > 2048 {
                    m.retain(|_, (at, _)| now.duration_since(*at) < Duration::from_secs(60));
                }
                paired
            };
            if paired {
                s.stats.boost += 1;
                s.counters.boost += 1;
            }
            // 4-7 及更宽：SchedBoost 给重负载线程的典型落点
            if is_boost_suspect(actual) {
                s.stats.boost_suspect += 1;
                s.counters.boost_suspect += 1;
            }
        }
        DriftKind::Shifted => {
            s.stats.shifted += 1;
            s.counters.kinds[2] += 1;
            s.stats.external_narrow += 1;
            s.counters.external_narrow += 1;
        }
    }
    let (pkg, is_main) = s
        .thread_pkg
        .get(&tid)
        .cloned()
        .unwrap_or_else(|| (String::new(), false));
    // 现场与判定必须是同一时刻的读数：路径读一次，cpus/eff 跟着这一次读；
    // 打印阶段直接回放，不再重读（重读会把「判定时 0-7、打印时 0-3」印成
    // 一行自相矛盾的话）
    let cpuset = read_thread_cpuset(tid);
    // 证据直接取本轮快照：判定与证据同源，也不再为了一条样本多读一次组
    let snap = crate::snap::of(&cpuset);
    let sample = Drift {
        tid,
        comm: comm.to_string(),
        pkg,
        is_main,
        expect: expect.to_range_string(),
        actual: actual.to_range_string(),
        cpuset,
        cpus: snap.cpus.clone(),
        eff: snap.eff.clone(),
        exported: snap.exported,
        tick: snap.tick,
        mine: crate::cpuset::last_mask_write_of(tid),
    };
    let key = format!("{}→{}", sample.expect, sample.actual);
    *s.samples
        .combo
        .entry((kind as u8, key))
        .or_insert(0) += 1;
    // 裁剪的第一条现场必须回答「少的那几个核去哪了」。这台设备的 cpuset 连
    // effective_cpus 都没导出、父链交集又是全集，唯一能解释的实际是内核把
    // sched_setaffinity 的掩码与在线集合求交——不写清这一点，182 次裁剪
    // 会被读成「规则写错了核」
    // 按「期望集合 + 所在组」去重：同一组同一目标只解释一次，
    // 但线程换到另一个组后仍然要重新解释——结论依赖组，不能复用
    let why_key = format!("{}@{}", sample.expect, sample.cpuset);
    match kind {
        DriftKind::Clip => {
            if s.seen.clip_why.insert(why_key) {
                let line = clip_reason(&sample);
                                emit_line(s, "裁剪", line);
            }
        }
        DriftKind::Shifted => {
            // 与裁剪共用去重集合：键里已含「期望@实际」，不会互相撞
            let key = format!("{}>{}", sample.expect, sample.actual);
            if s.seen.clip_why.insert(key) {
                let line = format!(
                    "{} {} → {}（两边互不包含，被整体挪到别的簇）cpuset={}；\
                     本轮会按目标重新写入，若同一线程反复出现，多半是有外部组件在给它设亲和性",
                    sample_tag(&sample),
                    sample.expect,
                    sample.actual,
                    sample.cpuset
                );
                                emit_line(s, "挪簇", line);
            }
        }
        DriftKind::Reset => {
            let e = s
                .samples
                .reset_hits
                .entry(tid)
                .or_insert_with(|| RewriteHit {
                    comm: comm.to_string(),
                    first_comm: comm.to_string(),
                    ..Default::default()
                });
            // 线程会改名：comm 跟最新一次走，first_comm 留作对照
            e.comm = comm.to_string();
            e.n += 1;
            e.actual = sample.actual.clone();
            // 每次改写都留时间点（用户要的是「什么时候被动过」），
            // 但「谁写的」只解释一次：同一台设备上超集来源就那么几种，
            // 每条都念一遍长句会把「改了什么集合」埋掉
            let first = s.seen.reset_why.is_empty();
            s.seen.reset_why.insert(sample.actual.clone());
            let mut line = format!(
                "{} {} → {}{} cpuset={}",
                sample_tag(&sample),
                sample.expect,
                sample.actual,
                delta_desc(&sample.expect, &sample.actual),
                sample.cpuset
            );
            if first {
                // 来源说明只给一次，重复十五遍不会让人更信
                line.push_str(" ｜ 外部写入，已按规则改回");
            }
            if s.seen.reset_lines < 3 {
                s.seen.reset_lines += 1;
                                emit_line(s, "改写", line);
            } else if s.seen.reset_lines == 3 {
                s.seen.reset_lines += 1;
                tag(
                    "改写",
                    "同批其余线程也被外部改了，不再逐条列出（总数见「改写明细」）",
                );
            }
        }
    }
    counted_as_pre
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DriftKind {
    /// 读回比期望小：被 cpuset 的 effective_cpus 或离线核裁掉
    Clip,
    /// 读回比期望大：被整体重置
    Reset,
    /// 互不包含：被挪到别的簇
    Shifted,
}

/// 「期望比实际多几个核」的解释。差集能完全由离线解释时明确说是热插拔
/// （这是真机上最常见的一类，且会自动恢复）；解释不了才指向组配置，
/// 并给出可核对的落点。两种情况都必须在第一现场说清，否则读者只能
/// 把裁剪当成规则写错了核。
///
/// 入参是判定那一刻的现场：组 cpus/eff 也用 `d.cpus`/`d.eff`，不在打印时
/// 重读。重读会把「采样时 0-3、打印时 0-7」拼成一句自相矛盾的话（N11）
fn clip_reason(d: &Drift) -> String {
    let want = crate::cpuset::parse_cpu_ranges(&d.expect, None);
    let Some(online) = crate::cpuset::online_cpus() else {
        return format!(
            "期望 {} 实际 {}；读不到 /sys/devices/system/cpu/online，无法区分热插拔与组限制",
            d.expect, d.actual
        );
    };
    match classify_clip(&want, &online, crate::cpuset::cpu_is_online) {
        crate::diag_fmt::ClipWhy::Offline(lost) => {
            // online 位图读得到时这层是冗余的，读不到时它是唯一依据；
            // 顺带排掉「online 写着在、单核 online 文件写着 0」这种不一致
            let dead: Vec<String> = (0..64)
                .filter(|&c| lost.is_set(c) && !crate::cpuset::cpu_is_online(c))
                .map(|c| format!("cpu{}", c))
                .collect();
            format!(
                "期望 {} 实际 {}，在线 [{}]，CPU {} 不在线；内核会把 sched_setaffinity 与在线掩码求交，\
                 核上线后下一轮自动恢复（不是规则写错）{}",
                d.expect,
                d.actual,
                online.to_range_string(),
                lost.to_range_string(),
                if dead.is_empty() {
                    String::new()
                } else {
                    format!("；{} 的 online 文件已确认为 0", dead.join("、"))
                }
            )
        }
        crate::diag_fmt::ClipWhy::GroupLimited => group_clip_reason(d, &want),
    }
}

/// 核都「在线」却写不进去时，两种可能必须分开说：
/// 组本身就不含这几个核（改规则或让接管搬组），还是组含这几个核但内核
/// 当下不接受（收核/热插拔/隔离，等下一轮）。
///
/// 曾经的版本一律判成前者，于是真机上打出「差集来自组集合」，用户对着
/// `cpus=0-7` 的组目录反复核对，什么也查不出来——结论本身是错的
fn group_clip_reason(d: &Drift, want: &CpuSet) -> String {
    let expect = &d.expect;
    let actual = &d.actual;
    let gpath = if d.cpuset.trim().is_empty() || d.cpuset.trim() == "-" {
        "未知组（/proc/<tid>/cpuset 读不到）".to_string()
    } else {
        d.cpuset.trim().to_string()
    };
    let eff_note = match (&d.eff, d.exported) {
        (Some(v), true) => format!("cpuset.effective_cpus={}", v),
        (Some(v), false) => format!("effective={}（未导出，按父链交集推算）", v),
        (None, _) => "effective 读不到".to_string(),
    };
    let cpus_note = d
        .cpus
        .as_deref()
        .map(|v| format!("cpus={}", if v.is_empty() { "空" } else { v }))
        .unwrap_or_else(|| "cpus 读不到".to_string());

    // 两个文件都读不到时不要下结论：这正是上一版「照着日志查不出问题」的根源
    if d.cpus.is_none() && d.eff.is_none() {
        return format!(
            "期望 {} 实际 {}，{}（{}，{}）读不到任何集合，无法判断是组限制还是核下电；\
             内核会把写入的掩码与可用集合求交，下一轮会自动重试，届时若仍裁剪请对照组目录",
            expect, actual, gpath, cpus_note, eff_note
        );
    }
    // 采样那一刻的组集合：cpus 在就用 cpus（内核求交用的就是它），
    // 读不到才退回 effective。这里绝不重读，否则就是 N11 那种跨时刻拼接
    let gset = d
        .cpus
        .as_deref()
        .map(|v| crate::cpuset::parse_cpu_ranges(v, None))
        .or_else(|| {
            d.eff
                .as_deref()
                .map(|v| crate::cpuset::parse_cpu_ranges(v, None))
        });
    let mut inter = *want;
    let mut gone = *want;
    if let Some(g) = gset.as_ref() {
        inter.and(g);
        gone.and_not(g);
    }
    let inter_s = inter.to_range_string();
    // 交集与回读不一致，说明组在采样之后被改过。只有这种时候才多印一句：
    // 同源时多印反而让人以为哪里出了问题
    let stale = if inter_s == *actual {
        String::new()
    } else {
        format!(
            "；回读 {} 与采样时的组集合 {} 不一致：组在采样之后被改过（见「组上限」「事件 系统桶 cpus 被改」）",
            actual, inter_s
        )
    };

    if gone.count() > 0 {
        format!(
            "期望 {} 实际 {}，{}({})，该组不含 CPU {}，取交只能是 {}{}；\
             要拿到完整集合需把线程迁进 AppOpt 组（切「强制绑核」或写 @sysgroup=takeover），\
             否则把规则改成组内集合",
            expect,
            actual,
            gpath,
            cpus_note,
            gone.to_range_string(),
            inter_s,
            stale
        )
    } else if d
        .eff
        .as_deref()
        .is_some_and(|e| crate::cpuset::parse_cpu_ranges(e, None).count() == 0)
    {
        format!(
            "期望 {} 实际 {}，{}({}) 的生效集合为空，该组当前不接受任何任务；\
             内核会把写入全部丢弃，等组配置恢复后下一轮自动重试",
            expect, actual, gpath, cpus_note
        )
    } else {
        // 组里有、核也在线，内核仍然裁掉。先看是不是 isolcpus：
        // 隔离核是被开机参数排掉的，重绑不会恢复，等下去等于白等；
        // 而 core_ctl 收核 / 热插拔下一轮会自己好。两种结论必须分开说
        let mut lost = *want;
        lost.and_not(&crate::cpuset::parse_cpu_ranges(actual, None));
        let isolated = crate::cpuset::isolated_cpus().map(|iso| {
            let mut hit = lost;
            hit.and(&iso);
            hit
        });
        match isolated.filter(|h| h.count() > 0) {
            Some(hit) => format!(
                "期望 {} 实际 {}，CPU {} 被内核隔离（isolcpus），普通任务写不进这几个核——\
                 这是开机参数决定的，重绑不会恢复；把规则改成未被隔离的核即可",
                expect,
                actual,
                hit.to_range_string()
            ),
            None => {
                // 归因分三支：写的就是这个窄集合（残留）、写的是更宽的集合
                // （之后被外部收窄）、根本没写过。判定时已把上次写入记进
                // Drift，这里只回放——渲染路径不再读任何共享状态
                let actual_set = crate::cpuset::parse_cpu_ranges(&d.actual, None);
                let mine = match &d.mine {
                    Some((cpus, sec)) if *sec <= 600 => {
                        let wrote = crate::cpuset::parse_cpu_ranges(cpus, None);
                        if wrote == actual_set {
                            "；我方上一轮写的就是这个更窄的集合（残留窄掩码），本轮按目标写宽（自动，不用改规则）"
                                .to_string()
                        } else if actual_set.subset_of(&wrote) {
                            format!(
                                "；我方上一轮写的是更宽的 {}（{} 秒前），之后被外部收窄——按「改写」查厂商 boost/AMS（规则不用改）",
                                cpus, sec
                            )
                        } else {
                            format!(
                                "；我方上次写的是 {}（{} 秒前），与这次回读不同，更像之后被外部改过（规则不用改）",
                                cpus, sec
                            )
                        }
                    }
                    _ => "；我方 10 分钟内没写过它，更像外部组件写的（规则不用改）".to_string(),
                };
                format!(
                    "期望 {} 实际 {}（校验时读回）；{} 里的核都在线，{}({}，{}) 也包含它们，\
                     所以不是组裁的{}。若同一线程反复出现，按「改写」查外部写入方（厂商 boost/HAL）",
                    expect, actual, expect, gpath, cpus_note, eff_note, mine
                )
            }
        }
    }
}

fn read_thread_cpuset(tid: i32) -> String {
    // 持着全局日志锁读 /proc：所有线程的日志都会排在后面
    debug_assert!(!sink_held(), "read_thread_cpuset 不应在 SINK 锁内调用");
    fs::read_to_string(format!("/proc/{}/cpuset", tid))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "-".to_string())
}

/// 写入返回成功、回读却仍是别的集合：cpuset 的 effective_cpus 在起作用，
/// 这种线程再重绑一万次也没用，只会反复迁移
/// 写成功后回读与目标互不包含：线程被挪到了另一个簇，不是被裁小。
/// 只进「改簇」这一档，不碰 `ineffective`——后者必须留给「回读 ⊂ 目标」
pub fn note_shifted_post(tid: i32, comm: &str, want: &CpuSet, after: &CpuSet) {
    let mut guard = sink();
    let Some(s) = guard.as_mut() else { return };
    s.stats.shifted += 1;
    s.counters.kinds[2] += 1;
    let line = format!(
        "挪簇 {}({}) 写后回读 {} → {}（互不包含）",
        if comm.is_empty() { "tid" } else { comm },
        tid,
        want.to_range_string(),
        after.to_range_string()
    );
    crate::log::emit(crate::log::Level::Debug, "挪簇", &line);
}

/// 写完目标、第一次回读不是目标、紧接着第二次回读又是另一个值：
/// 同一条线程在两个相邻瞬间被写成了两个集合。判据本身就是证据，
/// 不需要再猜写入方（厂商 boost / HAL 与模块同时写同一线程）
/// `@pin` 与 `@exempt` 同时命中：exempt 优先（不迁组），但必须让用户知道
/// 这条 thread 的接管没生效，否则会以为 pin 坏了
/// pin 真的下发了一次（目标窄化并被写进组）
pub fn note_pin(comm: &str) {
    let mut guard = sink();
    let Some(s) = guard.as_mut() else { return };
    s.stats.pin_writes += 1;
    let _ = comm;
}

/// follow 把外部集合并进了目标。默认关，只在 `@follow=on` 时出现
pub fn note_follow(comm: &str) {
    let mut guard = sink();
    let Some(s) = guard.as_mut() else { return };
    s.stats.follow_merges += 1;
    let _ = comm;
}

pub fn note_pin_conflict(pkg: &str, comm: &str) {
    static ONCE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if ONCE.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    tag(
        "警告",
        &format!(
            "{}:{} 同时命中 @pin 与 @exempt；exempt 优先，未接管（要接管请从 @exempt 名单移除）",
            pkg, if comm.is_empty() { "*" } else { comm }
        ),
    );
}

pub fn note_ineffective_race(tid: i32, comm: &str, want: &CpuSet, a: &CpuSet, b: &CpuSet) {
    // 锁内只做计数与去重判定；读 /proc、读组生效集合、拼字符串都放到锁外。
    // 这条路径在「外部组件抢写」时会被反复触发，持锁做 IO 会把全局日志堵住
    let key = format!("race{tid}@{}", want.to_range_string());
    {
        let mut guard = sink();
        let Some(s) = guard.as_mut() else { return };
        s.stats.ineffective_race += 1;
        s.counters.race += 1;
        if !s.seen.retarget.insert(key) {
            return;
        }
    }
    let path = read_thread_cpuset(tid);
    let snap = crate::snap::of(&path);
    let line = format!(
        "竞争 {}({}) 目标 {} 两次回读 {} → {} 组 {}（{}）；外部组件与本进程同时写这条线程，\
         既不是组裁也不落退避，按目标下一轮再写",
        if comm.is_empty() { "tid" } else { comm },
        tid,
        want.to_range_string(),
        a.to_range_string(),
        b.to_range_string(),
        path,
        snap.evidence()
    );
    tag("竞争", &line);
    let mut guard = sink();
    if let Some(s) = guard.as_mut() {
        push_event(s, line);
    }
}

/// 写成功、回读仍窄。`ctx` 是判定那一刻的组现场（`cap_verdict` 带出来的），
/// 有它就不再读组——读第二次就可能读到另一个世界（N18）
pub fn note_ineffective(
    tid: i32,
    comm: &str,
    want: &CpuSet,
    after: &CpuSet,
    ctx: Option<&VerdictCtx>,
) {
    // 三态归因：组上限裁窄、其它写入方裁窄、组集合读不到。判据与
    // verdict::classify 同源，不再各写一套
    let state = match ctx {
        Some(c) => match verdict::allowed_from(c.cpus.as_deref(), c.eff.as_deref()) {
            Some(allowed) if c.exported => {
                if verdict::classify(want, after, Some(&allowed)).0 == Kind::Cap {
                    0
                } else {
                    1
                }
            }
            _ => 2,
        },
        // 没有现场（老调用点）：按「读不到」计，宁可少报警也不要误报
        None => 2,
    };
    let (need_sample, pkg, is_main) = {
        let mut guard = sink();
        let Some(s) = guard.as_mut() else { return };
        s.stats.ineffective += 1;
        s.counters.ineffective += 1;
        match state {
            0 => {
                s.counters.clip_group += 1;
                s.stats.clip_group += 1;
            }
            1 => {
                s.counters.clip_other += 1;
                s.stats.clip_other += 1;
            }
            _ => {
                s.counters.clip_unknown += 1;
                s.stats.clip_unknown += 1;
            }
        }
        let (pkg, is_main) = s
            .thread_pkg
            .get(&tid)
            .cloned()
            .unwrap_or_else(|| (String::new(), false));
        (s.samples.ineffective.len() < 2, pkg, is_main)
    };
    if !need_sample {
        return;
    }
    // 现场采集放锁外：样例每个窗口最多 2 条，但这条路径本身是热路径，
    // 不该让 /proc 与 cgroup 的读落在全局日志锁里
    // 有判定现场就回放它，没有才读一次（旧调用点 / 组读不到）
    let (cpuset, cpus, eff, exported, tick) = match ctx {
        Some(c) => (c.path.clone(), c.cpus.clone(), c.eff.clone(), c.exported, c.tick),
        None => {
            let p = read_thread_cpuset(tid);
            let sn = crate::snap::of(&p);
            (p, sn.cpus.clone(), sn.eff.clone(), sn.exported, sn.tick)
        }
    };
    let mine = crate::cpuset::last_mask_write_of(tid);
    let mut guard = sink();
    let Some(s) = guard.as_mut() else { return };
    if s.samples.ineffective.len() < 2 {
        s.samples.ineffective.push(Drift {
            tid,
            comm: comm.to_string(),
            pkg,
            is_main,
            expect: want.to_range_string(),
            actual: after.to_range_string(),
            cpuset,
            cpus,
            eff,
            exported,
            tick,
            mine,
        });
    }
}

/// 无交集要不要升级成 WRN：同一线程连续 3 分钟还在才算
fn unreach_warn_after(age: Duration) -> bool {
    age >= Duration::from_secs(180)
}

/// 因「写了也白写」而跳过的一次重绑
pub fn note_stuck() {
    let mut guard = sink();
    let Some(s) = guard.as_mut() else { return };
    s.stats.stuck_skip += 1;
    s.counters.stuck += 1;
}

/// 线程被系统放在后台组、规则目标又不在该组生效集合内。
/// 这不是失败：内核对 cgroup 迁移和 sched_setaffinity 都会返回 EINVAL，
/// 硬试只会把线程在簇之间来回踢。同类组只说明一次，其余进 60 秒摘要。
/// `eff` 是判定所依据的生效集合，必须一起打出来——否则「4-6 不在该组内」
/// 只是一句无法验证的结论
pub fn note_sysgroup_skip(tid: i32, comm: &str, group: SysGroup, want: &CpuSet, eff: Option<&str>) {
    let mut guard = sink();
    let Some(s) = guard.as_mut() else { return };
    s.stats.sysgroup_skip += 1;
    s.counters.sysgroup += 1;
    if !s.seen.sysgroup.insert(group) {
        return;
    }
    // 与改写/裁剪行同样带 [包名]：`dns-work-15` 这种名字看不出属于谁，
    // 没有包名就无法核对「模块是不是管到了规则外的进程」
    let pkg = s
        .thread_pkg
        .get(&tid)
        .map(|(p, _)| p.as_str())
        .unwrap_or("");
    let name = thread_label(tid, comm, Some(pkg));
    let eff = eff.filter(|s| !s.is_empty()).unwrap_or("未知");
    // 自家组被跳过是模块缺陷，不是系统限制：这句必须与系统组区分
    if group == SysGroup::Own {
        let line = format!(
            "{} 在本模块组（可用 {}），规则 {} 不在该组内 ｜ 属自建组与规则不一致，请附日志反馈；改规则或切接管都无效",
            name,
            eff,
            want.to_range_string()
        );
                        emit_line(s, "已迁组", line);
        return;
    }
    // label 自带「组」字（后台组 / 其他组），模板里不能再补一个
    let line = format!(
        "{} 在 {}（可用 {}），规则 {} 不在该组内，内核必然拒绝绑定 ｜ 来源：eBPF 新线程 \
         ｜ 切前台自动恢复；要强制接管写 @sysgroup=takeover",
        name,
        group.label(),
        eff,
        want.to_range_string()
    );
        emit_line(s, "已迁组", line);
}

/// 校验轮里整批因系统分组被跳过。逐线程播报会把日志刷满，
/// 这里只累加计数，并在首次给出一次结论
pub fn note_sysgroup_batch(n: u64, hint: Option<(SysGroup, String)>) {
    let mut guard = sink();
    let Some(s) = guard.as_mut() else { return };
    s.stats.sysgroup_skip += n;
    s.counters.sysgroup += n;
    // 归因留给总账：这一批线程在哪个组、该组可用哪几个核，
    // 是「游戏切后台」与「规则写错核」的唯一分界
    let (group, eff) = hint.unwrap_or((SysGroup::Unknown, "未知".to_string()));
    let eff = eff.as_str();
    s.blocked_note = Some((group, eff.to_string()));
    if !s.seen.sysgroup.insert(group) {
        return;
    }
    let line = format!(
        "本轮 {} 个线程在 {}（可用 {}），规则要求的核不在该组可用集合内，内核必然拒绝绑定 \
         ｜ 来源：周期校验 ｜ 切前台自动恢复；要强制接管写 @sysgroup=takeover",
        n,
        group.label(),
        eff
    );
        emit_line(s, "已迁组", line);
}

/// 校验轮结束时登记全局状态：受管多少、此刻符合多少、多少被系统组挡住。
///
/// 「近 60 秒重绑 17 个」不能回答「现在绑上没有」——重绑成功、失败、被组
/// 限制的线程混在一起，只能靠读的人自己去减。这一行把它摊开，
/// 用户在 Scene 里看到的和日志给出的必须是同一件事
pub fn note_sync_tally(
    total: usize,
    ok: usize,
    rebound: usize,
    failed: usize,
    blocked: usize,
    stuck: usize,
) {
    let t = SyncTally {
        total,
        ok,
        rebound,
        failed,
        blocked,
        stuck,
    };
    // 另存一份给 Web 与退出对照。周期摘要会 take 掉 sink 里那份，
    // 那份被取走后，问「受管多少」就只能得到 0——正是「账本/受管」
    // 对不上时最需要看这个数
    *lock_ignore_poison(&LAST_TALLY) = Some(t);
    let mut guard = sink();
    let Some(s) = guard.as_mut() else { return };
    // 「发现线程」不等于「绑上了」：线程全部被组挡住、或本轮写入全失败时，
    // total 依然大于 0。用它置位会让首次摘要说「曾经接管过」，而实际
    // 一个线程都没落在目标集合上。只有此刻确实一致（或刚写成功）才算数
    if ok + rebound > 0 {
        s.ever_bound = true;
    }
    s.tally = Some(t);
}

/// 最近一轮同步的受管分布。尚未跑过同步时返回 `None`，
/// 不能当成「受管 0 条」——那会把启动瞬间说成线程全丢了
pub fn managed_now() -> Option<SyncTally> {
    *lock_ignore_poison(&LAST_TALLY)
}

/// 目标集合被所在组的生效集合裁小。写全集时内核会求交，返回成功但回读永远是
/// 子集，接着被判成「写了也白写」白停 300 秒。改成按交集绑之后不会再有回读
/// 不一致，所以这条说明就是唯一的现场记录，同一组只给一次
/// 目标来源变化：降档生效、恢复前台、S7 落点接管。
///
/// 只在来源真的变了时调用。切后台会让上百个线程在同一轮变化，逐条列出
/// 会把真正异常的行冲掉，所以前 3 条逐条、其余合并一行
pub fn note_target_shift(label: &str, from: &str, to: &str, cpus: &str, reason: &str) {
    let mut guard = sink();
    let Some(s) = guard.as_mut() else { return };
    if s.seen.target_shift < 3 {
        s.seen.target_shift += 1;
        tag(
            "目标",
            &format!("{} {} → {}（{}）｜ {}", label, from, to, cpus, reason),
        );
    } else if !s.seen.target_shift_capped {
        s.seen.target_shift_capped = true;
        tag(
            "目标",
            "本窗口其余线程的目标来源变化不再逐条列出（绑定结果不受影响）",
        );
    }
}

/// 线程目标集合被所在组裁小（例如前台组只到 0-5，规则要 4-6）。
/// 按组去重：裁剪会在几百个线程上重复出现，原因却只有一个
pub fn note_group_clip(group: SysGroup, want: &CpuSet, got: &CpuSet, eff: &str) {
    let mut guard = sink();
    let Some(s) = guard.as_mut() else { return };
    if !s.seen.clip.insert(group) {
        return;
    }
    // 这句曾经收在「要拿到完整集合写 @sysgroup=takeover」上，可 takeover 也要
    // cgroup 写权限——自检没通过时那条路根本不存在，等于把人指去撞墙。
    // 现在只说清约束与两条真实出路：让接管恢复，或把规则改成组内集合
    let line = format!(
        "{} 的可用集合是 {}，规则要的 {} 超出该组，实际按 {} 绑定 ｜ 来源：规则命中 \
         ｜ 要拿完整集合需 cgroup 接管可用（启动行应显示「cpuset 就绪」），\
         或把规则改成该组内的集合",
        group.label(),
        eff,
        want.to_range_string(),
        got.to_range_string()
    );
        emit_line(s, "裁剪", line);
}

/// 绑核主路径读了一次 `/proc/<tid>/cgroup`。只累加，不打印：
/// 这个数字唯一的用途是周期总账里的「组归属回读」
/// 本窗口的组归属回读次数，以及其中「距我方上次写掩码 500ms 内」的次数。
///
/// 分子分母都按窗口清零：147 万次回读的那份日志分不清「每轮多读」与
/// 「写后回读浪费」，这两个数一减就看出来了（N13 前哨）
static READS_WINDOW: AtomicU64 = AtomicU64::new(0);
/// 复用计数（M2）：命中 = 没读 /proc 就沿用了上一轮的组归属，未命中 = 读了。
/// 两者之和应≈受管线程数；差值就是本轮新接管/刚退出的
static REUSE_HIT: AtomicU64 = AtomicU64::new(0);
static REUSE_MISS: AtomicU64 = AtomicU64::new(0);
static READS_AFTER_WRITE: AtomicU64 = AtomicU64::new(0);

/// 一次「系统桶 cpus 真变更」：`near` = 发生在我方写该桶后 1 秒内。
/// 只计数，不做判定——H1/H2 要靠 24 小时样本上的 k/N 才下结论
pub fn note_bucket_change(near: bool) {
    let mut guard = sink();
    let Some(s) = guard.as_mut() else { return };
    s.counters.bucket_events += 1;
    if near {
        s.counters.bucket_near += 1;
    }
}

/// 复用判定结果。走原子自增而不是 `sink()`：这条在每轮每线程的路径上，
/// 抢全局锁会把 M2 省下的争用又加回去
pub fn note_reuse(hit: bool) {
    let c = if hit { &REUSE_HIT } else { &REUSE_MISS };
    c.fetch_add(1, Ordering::Relaxed);
}

pub fn note_group_read() {
    READS_WINDOW.fetch_add(1, Ordering::Relaxed);
    if crate::cpuset::since_last_mask_write_ms().is_some_and(|ms| ms < 500) {
        READS_AFTER_WRITE.fetch_add(1, Ordering::Relaxed);
    }
    let mut guard = sink();
    let Some(s) = guard.as_mut() else { return };
    s.counters.group_read += 1;
}

/// 取走本窗口的回读计数与「写后回读」计数
pub fn take_reuse_window() -> (u64, u64) {
    (
        REUSE_HIT.swap(0, Ordering::Relaxed),
        REUSE_MISS.swap(0, Ordering::Relaxed),
    )
}

pub fn take_read_window() -> (u64, u64) {
    (
        READS_WINDOW.swap(0, Ordering::Relaxed),
        READS_AFTER_WRITE.swap(0, Ordering::Relaxed),
    )
}

/// 一条线程按哪条规则绑上的：档位、命中的原 pattern、是否发生同档并集、最终集合。
///
/// 只在「本线程第一次被登记」时调用：同一条通配规则会命中一整批线程，
/// 按 `包:线程名` 去重 + 每窗口 8 条，既能让用户核对「为什么是这几个核」，
/// 又不会把真正异常的行冲出屏幕。
///
/// 跨窗口保留去重集合：一局游戏里同名线程会重建，重新说一遍没有信息量
pub fn note_rule_hit(
    pkg: &str,
    comm: &str,
    spec: crate::config::MatchSpecificity,
    hits: usize,
    cpus: &CpuSet,
    pattern: Option<&str>,
) {
    let mut guard = sink();
    let Some(s) = guard.as_mut() else { return };
    let name = if comm.is_empty() { "<包级>" } else { comm };
    // 先按规则去重：同一个包的同一条兜底规则会命中一整批线程，线程名
    // 各不相同（thread_sp_db_44/45/46…）。只按线程名去重，日志里就是
    // 几十行只差末尾数字的「命中」，真正异常的规则反而被冲走
    let rule_key = format!("{}|{}|{}", pkg, spec.label(), pattern.unwrap_or(""));
    if !s.seen.rule_hit_rule.insert(rule_key) {
        s.counters.rule_hit_repeat += 1;
        return;
    }
    if !s.seen.rule_hit.insert(format!("{}:{}", pkg, name)) {
        return;
    }
    s.counters.rule_hits += 1;
    const DETAIL: u64 = 8;
    if s.counters.rule_hits > DETAIL {
        if !s.seen.rule_hit_capped {
            s.seen.rule_hit_capped = true;
            tag(
                "命中",
                "本窗口其余线程的规则命中不再逐条列出（绑定结果不受影响）",
            );
        }
        return;
    }
    // 档位与原 pattern 分开放：`区间「Thread-[0-9]?」` 能让人一眼看出
    // 这条线程为什么落在这个集合上，而不是只看到一个「已绑定」
    let by = match pattern {
        Some(p) => format!("{}「{}」", spec.label(), p),
        None => spec.label().to_string(),
    };
    let merge = if hits > 1 {
        format!("同档 {} 条取并集", hits)
    } else {
        "无并集".to_string()
    };
    tag(
        "命中",
        &format!(
            "{}:{} ← {} ｜ {} ｜ 目标 {}",
            pkg,
            name,
            by,
            merge,
            cpus.to_range_string()
        ),
    );
}

/// 掩码已经正确、但线程不在 `AppOpt/<目标集合>` 组里。
///
/// 这是接管语义的缺口：只写 `sched_setaffinity` 不写 cpuset 时，系统在进程
/// 状态变化时会把亲和性收敛回「所在组允许的集合」，于是同一批线程被反复
/// 改写。补组之后线程才真正受本模块的组约束。
///
/// **不是故障**：日志里明确写「已补写」，避免用户以为绑定出错
pub fn note_group_fix(tid: i32, dir: &str, comm: &str) {
    let mut guard = sink();
    let Some(s) = guard.as_mut() else { return };
    s.counters.group_fix += 1;
    let name = if comm.is_empty() {
        format!("tid {}", tid)
    } else {
        comm.to_string()
    };
    if !s.seen.group_fix.insert(name.clone()) {
        return;
    }
    // 一批线程首次接管时会同时补组，真机上一分钟三四十条，逐条打印没有信息量。
    // 前 3 条给出线程名就够定位是哪类线程，剩下的只留一行省略提示，
    // 总数由 60 秒汇总那行交代。窗口随 counters 一起清零，下一局重新给 3 条
    const GROUP_FIX_DETAIL: u64 = 3;
    if s.counters.group_fix > GROUP_FIX_DETAIL {
        if !s.seen.group_fix_capped {
            s.seen.group_fix_capped = true;
            tag(
                "改写",
                "…同批线程的组归属也在补写，不再逐条列出（本窗口总数见周期汇总）",
            );
        }
        return;
    }
    let target = if dir.is_empty() {
        "AppOpt".to_string()
    } else {
        format!("AppOpt/{}", dir)
    };
    tag(
        "改写",
        &format!(
            "{} 的掩码已正确但不在 {} 组，已补写组归属（接管语义，不是被系统改回去）",
            name, target
        ),
    );
}

/// 绑核返回 EINVAL 后，按线程此刻所在组重算并写成功的一次「重绑」。
///
/// 与「失败」分开记：线程最终是绑上的，只是规划时的目标过期了——系统在
/// 规划到写入之间把它搬进了另一个组（切后台、厂商 HAL 批量改写）。写成
/// 「失败 / 无效参数」会让用户去查规则，而规则是对的；写成「改写」又会被
/// 读成外部在反复冲掉绑定
pub fn note_group_retarget(tid: i32, comm: &str, want: &CpuSet, got: &CpuSet) {
    // 锁内只计数与去重；读组、拼字符串、写事件都在锁外。这条路径在
    // 「规则与组长期无交集」时会反复触发，持锁做 IO 会拖住全局日志。
    // 收尾走 emit_line：它自己取一次锁且不重入，3.3.8 那次
    // 「第二个 sink() 落在第一个 guard 作用域里」的自锁从结构上不可能再出现。
    let name = {
        let mut guard = sink();
        let Some(s) = guard.as_mut() else { return };
        s.counters.retarget += 1;
        s.stats.retarget += 1;
        let (pkg, _) = s.thread_pkg.get(&tid).cloned().unwrap_or_default();
        let name = thread_label(tid, comm, Some(pkg.as_str()));
        // 同一线程同一目标只解释一次：换组之后结论确实变了，键里带上了实际集合
        let key = format!("{}@{}>{}", name, want.to_range_string(), got.to_range_string());
        if !s.seen.retarget.insert(key) {
            return;
        }
        name
    };
    let group = read_thread_cpuset(tid);
    let line = format!(
        "{} {} → {}（目标与所在组 {} 无交集，已按该组可用集合改写；下一轮按新组重新规划）",
        name,
        want.to_range_string(),
        got.to_range_string(),
        group
    );
    let mut guard = sink();
    if let Some(s) = guard.as_mut() {
        emit_line(s, "重绑", line);
    }
}

/// EINVAL 之后没能按当前组重写：把「为什么放弃」留成证据。
///
/// 只在这一条路径打印，正常频次极低（真机 18 分钟 1 次）。不打印的话，
/// 面板只留一个「失败 / 无效参数」，事后无法区分「组仍宽、
/// 重读也没收窄」和「收窄了但写不进去」——这两种的修法完全不同
pub fn note_retarget_giveup(tid: i32, comm: &str, want: &CpuSet, why: crate::cpuset::Retarget) {
    use crate::cpuset::Retarget;
    let now = Instant::now();
    {
        let mut guard = sink();
        let Some(s) = guard.as_mut() else { return };
        if let Some(prev) = s.retarget_giveup.get(&tid)
            && now.duration_since(*prev) < Duration::from_secs(60)
        {
            return;
        }
        s.retarget_giveup.insert(tid, now);
    }
    // 证据与结论同源：都取本轮快照，不再自己读一次组。采集必须在锁外——
    // 这条路径在「规则与组长期无交集」时会每次重绑都触发一遍
    let path = read_thread_cpuset(tid);
    let snap = crate::snap::of(&path);
    let (label, detail) = match why {
        Retarget::Fixed(g) => (
            "写入失败",
            format!("（计划写 {}，写入被拒）", g.to_range_string()),
        ),
        Retarget::Wide => ("组仍宽", String::new()),
        Retarget::Empty => (
            "交集为空",
            format!(
                "（目标 {} 与组可用集合无交集，{}）",
                want.to_range_string(),
                limit_owner(&path)
            ),
        ),
        Retarget::NoGroup => ("组读不到", String::new()),
    };
    let line = format!(
        "重绑放弃 {}({}) 目标 {} 组 {}（{}）原因 {}{} 本轮 #{}",
        if comm.is_empty() { "tid" } else { comm },
        tid,
        want.to_range_string(),
        path,
        snap.evidence(),
        label,
        detail,
        snap.tick
    );
    tag("重绑", &line);
    let mut guard = sink();
    if let Some(s) = guard.as_mut() {
        push_event(s, line);
    }
}

/// 比较一次在线 CPU 集合，变化说明发生了热插拔。
/// cpuset 会在这个时机重算 effective_cpus 并重置组内线程的亲和性，
/// 这是「刚才绑住了、过一会儿又散了」最常见的成因
pub fn watch_cpu_online() -> Option<(String, String)> {
    let now = fs::read_to_string("/sys/devices/system/cpu/online")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())?;
    let mut guard = sink();
    let s = guard.as_mut()?;
    let prev = s.last_online.replace(now.clone());
    match prev {
        Some(old) if old != now => {
            let line = format!(
                "CPU 在线集合变化: [{}] → [{}]（热插拔会重置 cpuset 组内线程的亲和性，\
                 接下来一轮校验会把它们全部重绑）",
                old, now
            );
                        emit_line(s, "事件", line);
            Some((old, now))
        }
        _ => None,
    }
}

/// 记录一次 S7 事件（迁移成功、回弹、冻结、失败），只进环，不直接上屏
pub fn note_sched(line: impl Into<String>) {
    let mut guard = sink();
    if let Some(s) = guard.as_mut() {
        push_event(s, line.into());
    }
}

/// S7 迁移失败要上屏：它解释了「线程为什么还停在原簇」
pub fn note_sched_failure(line: impl Into<String>) {
    let line = line.into();
    tag("事件", &line);
    note_sched(line);
}

/// 去重集合的窗口维护。
///
/// `Seen` 的 8 个 `HashSet` 在 `sink()` 里只建一次，之后没有任何地方清空；
/// 键里带 `tid` 与目标集合串，随运行时长单调增长——常驻手机上跑几天就是
/// MB 级，而且每次插入前都要先 `format!` 一遍。每个窗口收一次：
/// 单个集合超上限就整表清空（它只影响「同一件事别重复解释」，代价只是
/// 下一窗可能多说一句），`retarget` 直接按窗口清，放弃记录删过期项
fn trim_seen(s: &mut Sink, now: Instant) {
    const CAP: usize = 4096;
    fn cap<T: std::hash::Hash + Eq>(set: &mut std::collections::HashSet<T>) {
        if set.len() >= CAP {
            set.clear();
        }
    }
    cap(&mut s.seen.sysgroup);
    cap(&mut s.seen.clip);
    cap(&mut s.seen.clip_why);
    cap(&mut s.seen.reset_why);
    cap(&mut s.seen.group_fix);
    cap(&mut s.seen.rule_hit);
    cap(&mut s.seen.rule_hit_rule);
    // 「本轮已经解释过这条线程」按窗口生效，跨窗口保留没有信息价值
    s.seen.retarget.clear();
    // 放弃记录只用于 60 秒节流：过期项不清就会按 tid 单调增长
    s.retarget_giveup
        .retain(|_, t| now.saturating_duration_since(*t) < Duration::from_secs(300));
}

/// 用户态事件队列满过一次。频率门由调用方（主循环）控制，这里只在
/// 队列首次满、以及累计丢弃量翻倍时才播报，避免风暴期刷屏
pub fn note_queue_full(dropped: u64) {
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(u64::MAX);
    let last = LAST.load(std::sync::atomic::Ordering::Relaxed);
    if last != u64::MAX && dropped < last.saturating_mul(2) {
        return;
    }
    LAST.store(dropped, std::sync::atomic::Ordering::Relaxed);
    tag(
        "队列",
        &format!(
            "eBPF 事件队列已满（累计丢弃 {dropped} 条），已按全量复核补偿；\
             厂商大批改掩码时才会出现，面板「Q丢弃」可查"
        ),
    );
}

fn push_event(s: &mut Sink, line: String) {
    if s.events.len() >= EVENT_CAP {
        s.events.pop_front();
    }
    s.events.push_back(line);
}

/// 一行日志的唯一出口（调用方已持有 Sink）：入事件环 + 写 stderr。
///
/// 以前是调用点自己写 `tag()` 再 `push_event()`，两行成对出现 10 次；
/// `note_group_retarget` 还曾在同一作用域里二次 `sink()`，3.3.8 真卡过一次自锁。
/// 收成一个调用后，「先写文件、后进环」这种写反的顺序也不可能再出现。
///
/// 先写 stderr 再进事件环：`push_event` 吃 `String`，先 tag 能省掉一次
/// clone。两者是不同的读者（日志文件 / 面板），同一行内部先后不影响
/// 任何一方的可读性。
fn emit_line(s: &mut Sink, tag_name: &str, line: String) {
    tag(tag_name, &line);
    push_event(s, line);
}

/// 「无交集」该怪谁：只有自家组这一种情况是模块缺陷。
///
/// takeover 下把线程迁进自有组是常规动作，同一线程偶发一次无交集不代表
/// 规则写错；此时再劝用户「切强制绑核」就是在指向一个已经开着的开关。
fn unreachable_hint(own: bool, respect: bool) -> &'static str {
    if own {
        "属本模块自建组与目标不一致，改规则或切接管都无效——请附日志"
    } else if respect {
        "改规则为组内集合，或切「强制绑核」把线程搬进 AppOpt 组"
    } else {
        "接管已开启，本轮按目标迁组；同一线程连续 3 分钟出现才需排查规则或 @exempt"
    }
}

/// 「组上限」这句解释属于哪种模式：respect 下按交集就地绑定，takeover 下
/// 本轮已经按目标迁组，剩下的高频出现只说明系统在持续搬它。
fn cap_mode_tail(respect: bool) -> &'static str {
    if respect {
        "respect 下按交集就地绑定、不再往自有组搬"
    } else {
        "takeover 下本轮已按目标迁组；同线程每分钟都出现，说明系统在持续搬它（配合「桶重设」看）"
    }
}

/// 主循环低频调用：每 60 秒给一条「总账」，有异常才追加明细行。
///
/// 布局刻意做成「一行总账 + 若干明细」：
///
/// ```text
/// [+60.5s] 周期  受管 201 ｜ 一致 201 ｜ 本周期改写 2
/// [+60.5s] 周期  改写明细  多核写入 2（4-6→4-7 ×1、4-6→0-7 ×1，外部 HAL/boost，已改回）
/// ```
///
/// 单个日志文件的上限。与 `module/daemon.sh` 的 `LOG_MAX_KB` 保持一致

/// 运行期轮转。`daemon.sh` 只在启动时查一次大小，模块连续跑几小时就能
/// 把日志写到几十 MB——`/data` 是用户分区，占满的后果比丢日志严重得多。
///
/// 认「fd 2 现在指向哪个文件」而不是读某个固定路径：`mv` 之后旧路径已经
/// 指向新 inode，用路径判断会在并发 rename 时轮转错文件（比如把用户刚
/// 导出的日志改名）
/// 总账第一项永远是「此刻受管多少、一致多少」，明细跟在后面。上一版把
/// 「近 60 秒被改了 N 次」放在最前，被真机读成「一直没绑上」，这一条
/// 在 2.5.4~2.5.7 反复出现过三次，不能再靠措辞补救，只能靠布局
pub fn periodic_summary(
    current: &SchedSnapshot,
    sysgroup_respect: bool,
    round: u64,
    d_round: u64,
) {
    crate::log::rotate();
    let now = Instant::now();
    let mut guard = sink();
    let Some(s) = guard.as_mut() else { return };
    trim_seen(s, now);
    let (reads_window, reads_after_write) = take_read_window();
    let (reuse_hit, reuse_miss) = take_reuse_window();
    let fails = std::mem::take(&mut s.counters.fail);
    let rewrites = std::mem::take(&mut s.counters.rewrite);
    let cpuset = std::mem::take(&mut s.counters.cpuset);
    let cpuset_gone = std::mem::take(&mut s.counters.cpuset_gone);
    let sysgroup = std::mem::take(&mut s.counters.sysgroup);
    let unreach = std::mem::take(&mut s.counters.unreachable);
    let unreach_sample = s.samples.unreachable.take();
    let kinds = std::mem::take(&mut s.counters.kinds);
    let empties = std::mem::take(&mut s.counters.empty);
    let combo = std::mem::take(&mut s.samples.combo);
    let reset_hits = std::mem::take(&mut s.samples.reset_hits);
    let caps = std::mem::take(&mut s.counters.cap);
    let cap_top = std::mem::take(&mut s.samples.cap_top);
    let mut cap_groups: Vec<(String, (u32, Option<String>))> =
        std::mem::take(&mut s.samples.cap_groups)
            .into_iter()
            .collect();
    let race_n = std::mem::take(&mut s.counters.race);
    let boost_n = std::mem::take(&mut s.counters.boost);
    let suspect_n = std::mem::take(&mut s.counters.boost_suspect);
    let ext_w = std::mem::take(&mut s.counters.external_widen);
    let ext_n = std::mem::take(&mut s.counters.external_narrow);
    let bucket_events = std::mem::take(&mut s.counters.bucket_events);
    let bucket_near = std::mem::take(&mut s.counters.bucket_near);
    let ineff_n = std::mem::take(&mut s.counters.ineffective);
    let clip_group = std::mem::take(&mut s.counters.clip_group);
    let clip_other = std::mem::take(&mut s.counters.clip_other);
    let clip_unknown = std::mem::take(&mut s.counters.clip_unknown);
    let ineff = std::mem::take(&mut s.samples.ineffective);
    let widen_heal = std::mem::take(&mut s.counters.widen_heal);
    let rewiden = std::mem::take(&mut s.counters.rewiden);
    let bucket_reset = std::mem::take(&mut s.counters.bucket_reset);
    let bucket_combo = std::mem::take(&mut s.samples.bucket_combo);
    let unknown_n = std::mem::take(&mut s.counters.group_unknown);
    let unknown_sample = s.samples.group_unknown.take();
    let stuck = std::mem::take(&mut s.counters.stuck);
    let retarget = std::mem::take(&mut s.counters.retarget);
    let group_fix = std::mem::take(&mut s.counters.group_fix);
    let group_read = std::mem::take(&mut s.counters.group_read);
    // 规则命中明细每窗口重新给 8 条：新开一局、换了应用要能看到新的依据
    std::mem::take(&mut s.counters.rule_hits);
    let hit_repeat = std::mem::take(&mut s.counters.rule_hit_repeat);
    s.seen.rule_hit_capped = false;
    // 省略提示跟着窗口走：下一窗口前 3 条又能逐条打出来
    s.seen.group_fix_capped = false;
    s.seen.reset_lines = 0;
    s.seen.target_shift = 0;
    s.seen.target_shift_capped = false;
    let tally = s.tally.take();
    let prev = s.last_snap.replace(current.clone());

    // 补组是「第一次接管」的一次性动作，通常在启动或规则变更那一分钟出现，
    // 之后归零。单列一行是为了让用户确认它发生过，而不是被当成故障反复解释
    if group_fix > 0 {
        tag(
            "改写",
            &format!(
                "补写组归属 {} 次（近 {} 秒）：这些线程的掩码本来是对的，但不在自己的 cpuset 组里，已迁入以免被系统收敛重置",
                group_fix,
                SUMMARY_GAP.as_secs()
            ),
        );
    }

    // 失败与 cpuset 排在总账前面：它们是「同一件事反复发生」的计数器，
    // 一旦出现就是这一分钟的主要结论，不能让总账把它们盖住
    if fails > 0 {
        tag(
            "失败",
            &format!(
                "绑核失败 {} 次（近 {} 秒）｜ 累计 {}：EPERM/EACCES {}、EINVAL {}、ENOSYS {}、其他 {}",
                fails,
                SUMMARY_GAP.as_secs(),
                s.stats.failed,
                s.stats.eperm,
                s.stats.einval,
                s.stats.enosys,
                s.stats.other
            ),
        );
    }
    if cpuset > 0 {
        // 熔断按「失败类 + 组」分片：这里必须说清是全局停了还是只有某个组停，
        // 否则读者会以为整条 cpuset 通道都不可用
        let paused_groups = crate::apply_affinity::paused_groups();
        let scope = if crate::apply_affinity::cpuset_paused() {
            "全局已暂停重试，等半开试探".to_string()
        } else if paused_groups.is_empty() {
            "仍在重试".to_string()
        } else {
            let list: Vec<String> = paused_groups
                .iter()
                .take(3)
                .map(|(name, secs)| format!("{name}(剩 {secs}s)"))
                .collect();
            format!("组 {} 暂停重试，其余组照常", list.join("、"))
        };
        tag(
            "失败",
            &format!(
                "cpuset 目录写入失败 {} 次（近 {} 秒，累计 {}），{}；绑核由 sched_setaffinity 单独维持",
                cpuset,
                SUMMARY_GAP.as_secs(),
                s.stats.cpuset_fail,
                scope
            ),
        );
    }
    if cpuset_gone > 0 {
        // 单列的理由：它既不是失败（线程本来就要退），也不是什么都没发生
        // （写确实失败在 ESRCH 上）。合并进任何一边都会让那边的数字失真
        tag(
            "提示",
            &format!(
                "cpuset 写入时线程已退出 {} 次（近 {} 秒，累计 {}）：竞态，不计入失败",
                cpuset_gone,
                SUMMARY_GAP.as_secs(),
                s.stats.cpuset_gone
            ),
        );
    }
    // 竞争与「被裁剪」必须分开报：前者是外部组件与我们抢同一条线程，
    // 后者是内核按组收窄。混在一起就永远解释不清「为什么没用组上限」
    // 外部写入必须一句话交代：加核 / 挪核分开，boost 单独点名。
    // 「组不限制却被加核」是 SchedBoost 的指纹，用户拿它决定要不要 @pin
    if ext_w > 0 || ext_n > 0 || boost_n > 0 {
        tag(
            "外写",
            &format!(
                "外部写入 {} 次（近 {} 秒，累计 加核 {} / 挪核 {}）｜ boost {}（疑似 {}，累计 {}）｜ 残留窄掩码 {}",
                ext_w + ext_n,
                SUMMARY_GAP.as_secs(),
                s.stats.external_widen,
                s.stats.external_narrow,
                boost_n,
                suspect_n,
                s.stats.boost,
                s.stats.widen_residual
            ),
        );
    }
    if race_n > 0 {
        tag(
            "竞争",
            &format!(
                "写入竞争 {} 次（近 {} 秒，累计 {}）：写完目标后连续两次回读给出两个不同集合，\
                 说明有组件同时写这条线程；不计入被裁剪、不落退避，下一轮按目标再写",
                race_n,
                SUMMARY_GAP.as_secs(),
                s.stats.ineffective_race
            ),
        );
    }
    if unreach > 0 {
        let body = match unreach_sample {
            Some((comm, tid, expect, cpuset)) => {
                // 自家组无交集改规则/切接管都无效：说清是谁的问题，
                // 否则用户会去开一个已经开着的开关（3.3.6 真机 204 条都这么写）
                let own = cpuset.starts_with(&crate::cpuset::base_cpuset());
                let how = unreachable_hint(own, sysgroup_respect);
                format!(
                    "{} 个线程的目标集合与所在组无交集（累计 {}），如 {}({}) 期望 {} 位置 {}；{}",
                    unreach, s.stats.unreachable, comm, tid, expect, cpuset, how
                )
            }
            None => format!(
                "另有 {} 个线程的目标集合与所在组无交集（累计 {}），已按目标迁组",
                unreach, s.stats.unreachable
            ),
        };
        tag("已迁组", &body);
    }
    // 重绑不是失败：这些线程的目标在规划之后被系统挪了组，已经就地按新组
    // 写回。放在「跳过」之后、「总账」之前——它解释的是「为什么这一分钟
    // 没有失败，却有线程换了集合」
    if retarget > 0 {
        tag(
            "重绑",
            &format!(
                "按当前组改写 {} 次（近 {} 秒，累计 {}）：目标在规划后被系统挪了 cpuset 组，\
                 已按新组可用集合就地写回，下一轮按新组重新规划（不是规则写错）",
                retarget,
                SUMMARY_GAP.as_secs(),
                s.stats.retarget
            ),
        );
    }

    // ── 总账 ──────────────────────────────────────────────────
    match tally.filter(|t| t.total > 0) {
        Some(t) => {
            let mut line = tally_line(
                t,
                Some(crate::lifecycle::managed_count()),
                rewrites,
                s.blocked_note.as_ref(),
                s.stats.clip,
            );
            // 组归属回读次数跟在总账尾部：它是「短路有没有生效」的直接证据。
            // 受管 200、回读 3 说明稳态几乎不碰 /proc；回读 200 则说明
            // 线程每轮都在换组，此时任何「按 PID 缓存」都不解决问题
            if group_read > 0 {
                line.push_str(&format!(" ｜ 组归属回读 {}", group_read));
            }
            // 轮次与回读并排：回读 147 万的那份日志里看不出是 101 轮里
            // 每轮读了一万多遍，还是轮次被桶事件拉高了几倍（N13 前哨）
            if round > 0 {
                // 累计与本窗口并列：只给累计值时，读者无法判断这一分钟多读了
                // 是因为轮次变快，还是同一轮里重复读
                line.push_str(&format!(" ｜ 轮次 {}（本窗口 {}）", round, d_round));
                if group_read > 0 {
                    // 分母必须是本窗口轮次，否则比值随运行时间单调下降（N17）
                    line.push_str(&format!(
                        " ｜ 回读/轮 {:.1}",
                        group_read as f64 / d_round.max(1) as f64
                    ));
                }
            }
            // 复用命中/未命中：比「回读/轮」更硬——它直接说明 M2 生效没生效，
            // 两者之和与受管的差就是「没参与判定」的线程
            if reuse_hit + reuse_miss > 0 {
                line.push_str(&format!(" ｜ 复用命中 {} / 未命中 {}", reuse_hit, reuse_miss));
            }
            if reads_window >= 20 {
                // 写后回读占比：这些读几乎必然与刚写的那次重复，是能省的部分
                line.push_str(&format!(
                    " ｜ 写后回读 {:.0}%",
                    reads_after_write as f64 * 100.0 / reads_window as f64
                ));
            }
            s.empty_repeat = 0;
            s.last_empty = None;
            tag("周期", &line);
        }
        None => {
            let hint = empty_state_hint(tally, s.ever_bound);
            let changed = s.last_empty != Some(hint);
            s.empty_repeat = if changed { 0 } else { s.empty_repeat + 1 };
            s.last_empty = Some(hint);
            // 首次、文案变化、以及每 10 分钟各打一次
            if changed || s.empty_repeat % 10 == 0 {
                tag("周期", hint);
            }
        }
    }

    // ── 持续对抗：同一个线程被反复改写 ────────────────────────
    // 聚合与排版在 diag_fmt，这里只提供 pkg 表
    if let Some(line) = contra_line(&reset_hits, CONTRA_HITS, CONTRA_CAP, |tid| {
        s.thread_pkg.get(&tid).cloned()
    }) {
        tag("周期", &line);
    }

    // ── 明细：每类一行，没有就不打 ───────────────────────────
    if kinds[1] > 0 || kinds[0] > 0 || kinds[2] > 0 {
        let mut segs: Vec<String> = Vec::new();
        if kinds[1] > 0 {
            segs.push(format!(
                "多核写入 {}（{}）",
                kinds[1],
                combo_list(&combo, 1)
            ));
        }
        if kinds[0] > 0 {
            // 这 212 次里绝大多数是「写入前读到旧值」，随后就写宽了：
            // 只报总数会与同一行的「一致 N」自相矛盾，把已写宽的部分
            // 放在括号里，读者一眼能对上
            let healed = if widen_heal > 0 {
                format!("，其中已写宽 {}", widen_heal)
            } else {
                String::new()
            };
            segs.push(format!(
                "写前不一致 {}（{}{}）",
                kinds[0],
                combo_list(&combo, 0),
                healed
            ));
        }
        if kinds[2] > 0 {
            segs.push(format!("挪簇 {}", kinds[2]));
        }
        tag("周期", &format!("改写明细 {}", segs.join(" ｜ ")));
    }
    if bucket_reset > 0 {
        tag(
            "周期",
            &format!(
                "桶重设 {}（{}）：系统改桶 cpus 后把组内线程设成新集合，下一轮按目标写回；\
                 不是外部组件抢绑定",
                bucket_reset,
                combo_list(&bucket_combo, 1)
            ),
        );
    }
    if rewiden > 0 {
        tag(
            "周期",
            &format!(
                "残留窄掩码 {} 次：组允许完整目标、回读却是子集（上一轮写窄的旧值），\
                 已按目标写宽——不是被裁剪，也不计入「已写宽」",
                rewiden
            ),
        );
    }
    if empties > 0 {
        // 空掩码是过渡态，不是裁剪：写清三种成因，否则用户会去查组配置
        tag(
            "周期",
            &format!(
                "读回空集 {}（线程刚创建 / 正在迁组 / 已退出，非裁剪；不计入退避）",
                empties
            ),
        );
    }
    if caps > 0 {
        // 组上限是系统组的稳态，不是失败：给组名、次数、天花板，一句结论。
        // 结论必须跟着组名走——`/foreground` 的 0-5 里还有中核，「系统有意
        // 压在小核」在那句话上就是错的，读数的人会去查省电策略而查不到东西
        cap_groups.sort_by(|a, b| b.1 .0.cmp(&a.1 .0).then(a.0.cmp(&b.0)));
        cap_groups.truncate(2);
        let all_bg = cap_groups
            .iter()
            .all(|(path, _)| path.contains("background") || path.contains("restricted"));
        // 自家组的「上限」是我们自己写的 cpus，不是系统收窄：把它写成系统
        // 行为，用户会去查省电策略而查不到任何东西（3.3.6 真机 786 次/分钟）
        let base = crate::cpuset::base_cpuset();
        let all_own = cap_groups.iter().all(|(path, _)| path.starts_with(&base));
        let segs: Vec<String> = cap_groups
            .iter()
            .map(|(path, (n, eff_at))| {
                // 只在「计数时」与「现在」不同才并列：一样时多印一句反而
                // 让人以为哪里出过问题
                let now = crate::cpuset::group_effective(path)
                    .unwrap_or_else(|| "读不到".to_string());
                cap_group_line(path, *n, eff_at.as_deref(), &now)
            })
            .collect();
        tag(
            "周期",
            &format!(
                "组上限 {caps} 次（同一线程每轮各计一次）：{list}；规则集合超出该组\
                 可用集合，{mode_tail}——{}，不是绑定失败",
                if all_own {
                    "组是本模块自建的，上限来自模块自己而不是系统——这是缺陷，请附日志"
                } else if all_bg {
                    "系统有意把后台线程压在小核"
                } else {
                    "系统把该组收窄了（省电/热管理），线程下一轮按新集合规划"
                },
                list = segs.join("、"),
                mode_tail = cap_mode_tail(sysgroup_respect)
            ),
        );
        // 谁被搬得最勤，直接给名字：用户看到「被改 167 次」时想知道的正是这个
        if !cap_top.is_empty() {
            let mut v: Vec<(String, u32)> = cap_top.into_iter().collect();
            v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
            v.truncate(3);
            let list: Vec<String> = v.iter().map(|(c, n)| format!("{} {}", c, n)).collect();
            tag("周期", &format!("组上限高频线程 {}", list.join("、")));
        }
    }
    if bucket_events > 0 {
        tag(
            "周期",
            &format!(
                "桶变更 {} 次：{} 次在我方写该桶后 1 秒内（疑似对攻），其余更像系统侧；\
                 连续观察 k/N，过半才按 H1 定方案",
                bucket_events, bucket_near
            ),
        );
    }
    // 三态必须覆盖全部「被裁剪」：和不等就是记账漏了一条，宁可自己喊出来
    if ineff_n > 0 && clip_group + clip_other + clip_unknown != ineff_n {
        tag(
            "裁剪",
            &format!(
                "内部计数不一致：三态和 {} ≠ 总数 {}（组上限 {} / 其它 {} / 读不到 {}）",
                clip_group + clip_other + clip_unknown,
                ineff_n,
                clip_group,
                clip_other,
                clip_unknown
            ),
        );
    }
    if ineff_n > 0 {
        // 退避只在真的落了 STUCK 时才有：`stuck` 为 0 却写「按 30/120/300 秒
        // 退避」，读者会以为线程被搁置半分钟，实际下一轮就重算
        let how = if stuck > 0 {
            format!("按 30/120/300 秒退避，本轮跳过 {} 次", stuck)
        } else {
            "未落退避，下一轮按所在组重新规划".to_string()
        };
        tag(
            "裁剪",
            &format!(
                "{} 个线程写入成功但回读仍窄：组上限裁窄 {}、其它写入方裁窄 {}、\
                 组集合读不到 {}（三者之和应为总数），{}",
                ineff_n, clip_group, clip_other, clip_unknown, how
            ),
        );
        for d in ineff {
            // 被裁剪必须给可核对的现场：只打 cpuset 路径，读者无法分清
            // 「组本身只有 0-3」「组是 0-7 但被别人写成 0-3」还是「我们上一轮
            // 自己降档写了 0-3 而这一轮仍按旧目标校验」。
            //
            // 读数回放判定那一刻存下的值，不二次读组；只有「现在」与「当时」
            // 不同才追加一句，把两次观测分开写
            tag("裁剪", &crate::diag_fmt::drift_line(&d));
        }
    }
    if unknown_n > 0 {
        // 不下结论，也不退避：下一轮按同一套逻辑再校验一次即可。写清
        // 「为什么这次没有结论」，否则读者会把它当成新出现的一类故障
        let who = match unknown_sample {
            Some((comm, tid, expect, actual)) => {
                format!("如 {comm}({tid}) 期望 {expect} 读回 {actual}；")
            }
            None => String::new(),
        };
        tag(
            "周期",
            &format!(
                "组未知 {unknown_n} 次（近 {} 秒，累计 {}）：{who}回读不一致，但这一轮读不到\
                 线程所在组的生效集合（线程刚退出、或组正在被系统改写），不判定为裁剪、\
                 不落退避，下一轮照常校验",
                SUMMARY_GAP.as_secs(),
                s.stats.group_unknown
            ),
        );
    }
    if sysgroup > 0 {
        // 两个数必须各自标清来源：`sysgroup` 是判定次数之和（含 eBPF 新线程的
        // 即时判定），`最近一轮` 只看周期校验。上一版把它们写成一句话，
        // 真机上出现「刚报 dns-work-15 被跳过」紧接「最近一轮没有这类线程」。
        //
        // 总账那一行已经写了「被组限制 N」，这里不再重复同一个数字：
        // 相邻两行说同一个 228，读者会以为是两件事
        let head = match tally {
            // 总账刚说过同一个数字，不再重复
            Some(t) if t.blocked > 0 => String::new(),
            // 周期校验没看到、但 eBPF 事件里出现过：说明这些线程已经退出或被搬回，
            // 也要说清「最近一轮是干净的」，否则读者以为两个来源在打架
            Some(_) => "最近一轮没有线程被所在组挡住；".to_string(),
            None => String::new(),
        };
        tag(
            "周期",
            &format!(
                "跳过明细 {}近 {} 秒累计跳过 {} 次（同一线程每轮各计一次，含 eBPF 新线程的即时判定）\
                 ｜ respect 下不硬抢，切前台自动恢复；强制接管写 @sysgroup=takeover",
                head,
                SUMMARY_GAP.as_secs(),
                sysgroup
            ),
        );
    }
    if hit_repeat > 0 {
        // 明细被压掉多少必须报出来：否则读者对比「受管 1300、命中明细 3 条」，
        // 会以为规则大面积没命中
        tag(
            "周期",
            &format!(
                "命中明细 {hit_repeat} 条同包同规则的重复命中未逐条列出（绑定结果不受影响）\
                 ｜ 每包每条规则只报第一条，其余计入此数"
            ),
        );
    }
    let mut hint = std::mem::take(&mut s.allow_hint_shown);
    if let Some(line) = sched_period_line(prev.as_ref(), current, &mut hint) {
        // 先释放锁再打日志，避免写 stdout 阻塞时把诊断入口一起卡住
        s.allow_hint_shown = hint;
        tag("事件", &line);
    } else {
        s.allow_hint_shown = hint;
    }
}

/// S7 周期说明。开着的策略必须能自证「在看、在判、为什么不动」，
/// 否则用户只能看到「开了 S7 就掉帧」，却没有任何可查的因果
fn sched_period_line(
    prev: Option<&SchedSnapshot>,
    cur: &SchedSnapshot,
    allow_hint: &mut bool,
) -> Option<String> {
    if cur.mode == 0 {
        return None;
    }
    let gap = SUMMARY_GAP.as_secs();
    let d = |now: u64, before: u64| now.saturating_sub(before);
    let (ticks, moved, would, bounced, frozen, probed) = match prev {
        Some(p) => (
            d(cur.ticks, p.ticks),
            d(cur.moved, p.moved),
            d(cur.would, p.would),
            d(cur.bounced, p.bounced),
            d(cur.frozen, p.frozen),
            d(cur.probed, p.probed),
        ),
        None => (
            cur.ticks,
            cur.moved,
            cur.would,
            cur.bounced,
            cur.frozen,
            cur.probed,
        ),
    };
    if ticks == 0 {
        // 「规则无跨簇」是静态结论：启动块的策略行已经写明「不会采样」，
        // 运行期再说一遍只是噪声。真机上它每个周期都出现，把真正变化的行挤掉
        if cur.state.contains("无跨簇") {
            return None;
        }
        // 状态没变不重复；变了才值得一行
        if prev.is_some_and(|p| p.state == cur.state) {
            return None;
        }
        return Some(format!("S7 近 {} 秒未推进判定（状态：{}）", gap, cur.state));
    }
    let skip = match prev {
        Some(p) => {
            let mut s = String::new();
            for (i, label) in SKIP_LABELS.iter().enumerate() {
                let v = d(cur.skip[i], p.skip[i]);
                if v > 0 {
                    if !s.is_empty() {
                        s.push_str(" / ");
                    }
                    s.push_str(&format!("{} {}", label, v));
                }
            }
            s
        }
        None => String::new(),
    };
    let load = format!("{}/{}/{}‰", cur.load[0], cur.load[1], cur.load[2]);
    let head = if cur.mode == 2 { "S7" } else { "S7(影子)" };
    let mut line = if cur.mode == 2 {
        format!(
            "{} 近 {} 秒 {} 轮、探测 {} 线程、迁移 {} 次（累计 {}），回弹 {}、冻结 {}，簇负载 {}，状态 {}",
            head, gap, ticks, probed, moved, cur.moved, bounced, frozen, load, cur.state
        )
    } else {
        format!(
            "{} 近 {} 秒 {} 轮、探测 {} 线程、本可迁移 {} 次（未执行），簇负载 {}，状态 {}",
            head, gap, ticks, probed, would, load, cur.state
        )
    };
    if !skip.is_empty() {
        line.push_str(&format!("；跳过：{}", skip));
    }
    // 角色不可迁移占了三成以上时，把真实线程名带上：只说「角色不可迁移 2000」
    // 没法判断该补哪条命名，也没法区分「表太严」和「本来就全是系统线程」
    let role_skip = match prev {
        Some(p) => d(cur.skip[SKIP_ROLE], p.skip[SKIP_ROLE]),
        None => cur.skip[SKIP_ROLE],
    };
    if probed > 0 && role_skip * 10 >= probed * 3 && !cur.unknown.is_empty() {
        let names: Vec<String> = cur
            .unknown
            .iter()
            .map(|(n, c)| format!("{} {}", n, c))
            .collect();
        line.push_str(&format!("；未识别线程名：{}", names.join("、")));
    }
    // 一次都没动、且跳过几乎全是「允许集合不足两层」时，问题不在负载也不在策略，
    // 而是规则本身没跨簇。不明说这一句，用户只能看到「开着 S7 却完全没动」
    let allow_skip = match prev {
        Some(p) => d(cur.skip[SKIP_ALLOW], p.skip[SKIP_ALLOW]),
        None => cur.skip[SKIP_ALLOW],
    };
    if moved == 0 && would == 0 && probed > 0 && allow_skip * 10 >= probed * 9 && !*allow_hint {
        *allow_hint = true;
        line.push_str(
            "；说明：规则的允许集合都只覆盖一个簇，S7 没有可让位的目标，\
             规则写成跨簇（如 all-core）才会生效",
        );
    }
    Some(line)
}

/// Web 能看到的线程级诊断。`expect` 是规则算出的集合，`actual` 是内核当前值
#[derive(Clone)]
pub struct ThreadDiag {
    pub tid: i32,
    pub pkg: String,
    pub comm: String,
    pub expect: String,
    pub actual: String,
    pub ok: bool,
    /// 这条线程所在应用此刻是否在后台。后台线程没绑满规则值是预期结果
    /// （前后台降档、系统后台组限制），不该和「前台线程绑丢了」混在一起数
    pub bg: bool,
}

static THREADS: Mutex<Vec<ThreadDiag>> = Mutex::new(Vec::new());

/// 这条线程此刻「期望被绑在哪里」。
///
/// 前台线程就是规则集合；被降档的后台线程是后台配置（小核），不再拿规则
/// 原值去比——规则写大核、后台组只给 0-3 时，内核必然拒绝绑定，拿 4-7
/// 当期望只会让每一条后台线程都顶着一个假异常。
///
/// 第一个参数必须和执行层同源（`background::should_demote`），不能只看
/// 「是不是后台」：系统 `/background` 组里连显式线程规则都会降档，诊断
/// 若还按「有线程规则就不降」推期望，就会把已经降到位写成「核不可调度」
///
/// 第二个返回值表示「这条期望来自降档」，判定时允许实际值是小核集合的
/// 真子集（组生效集合可能比小核更窄，那属于被系统多裁了一刀，照此处理）。
fn expect_of(demoted: bool, floor: Option<&CpuSet>, rule: &CpuSet) -> (CpuSet, bool) {
    match floor {
        Some(f) if demoted => (*f, true),
        _ => (*rule, false),
    }
}

fn matches(want: &CpuSet, actual: Option<&CpuSet>, demoted: bool) -> bool {
    match actual {
        None => false,
        Some(a) if demoted => a.subset_of(want),
        Some(a) => a == want,
    }
}

pub fn publish_threads(cache: &ProcCache) {
    let cfg = lock_ignore_poison(&crate::config::CURRENT_CONFIG).clone();
    let floor = cfg
        .as_ref()
        .filter(|c| c.foreground_demote)
        .and_then(|c| crate::background::floor_of(&c.topo));
    let mut out: Vec<ThreadDiag> = Vec::new();
    // 先全量收集再排序：`HashMap::iter().take()` 取的是任意 160 条，
    // 游戏 200~400 线程时「前台没绑住」的那条可能整轮缺席，而且每 5 秒
    // 抽到的是不同子集，看起来像线程在闪
    for (&tid, e) in cache.tasks.iter() {
        let actual = CpuSet::get_affinity(tid);
        let bg = crate::background::is_background(e.pid, e.group);
        let demote = floor.is_some()
            && crate::background::should_demote(true, e.is_thread_rule, e.pid, e.group);
        let (want, demoted) = expect_of(demote, floor.as_ref(), &e.cpus);
        out.push(ThreadDiag {
            tid,
            pkg: e.pkg.clone(),
            comm: e.comm.clone(),
            expect: want.to_range_string(),
            actual: actual
                .map(|c| c.to_range_string())
                .unwrap_or_else(|| "已退出".to_string()),
            ok: matches(&want, actual.as_ref(), demoted),
            bg,
        });
    }
    // 只把「前台且没绑住」排到最前：后台线程被系统组或降档压在小核是
    // 策略本身要的结果，把它们顶到第一屏会让真正的问题看起来有一堆
    out.sort_by(|a, b| {
        let bad = |t: &ThreadDiag| !t.ok && !t.bg;
        bad(b)
            .cmp(&bad(a))
            .then_with(|| a.comm.cmp(&b.comm))
            .then_with(|| a.tid.cmp(&b.tid))
    });
    out.truncate(THREAD_CAP);
    *lock_ignore_poison(&THREADS) = out;
}

/// 卡顿信号：Critical 线程在就绪队列上的平均等待
#[derive(Clone, Default)]
pub struct JankSample {
    pub tid: i32,
    pub comm: String,
    pub wait_ms: f64,
    pub switches: u64,
    /// 采样窗口内累计就绪等待，用于判断「等得久但次数少」这种假警报
    pub total_wait_ms: f64,
    /// 当前亲和性与最后一次运行的 CPU
    pub affinity: String,
    pub cpu: String,
}

static JANK: Mutex<Vec<JankSample>> = Mutex::new(Vec::new());

pub struct JankSampler {
    prev: HashMap<i32, (u64, u64)>,
    last: Instant,
}

impl Default for JankSampler {
    fn default() -> Self {
        Self::new()
    }
}

impl JankSampler {
    pub fn new() -> Self {
        Self {
            prev: HashMap::new(),
            last: Instant::now(),
        }
    }

    /// 读取 Critical 线程的 `schedstat` 增量。返回本轮最差的几个，
    /// 同时把超过阈值的写进日志（30 秒最多一条，避免刷屏）
    pub fn sample(&mut self, cache: &ProcCache) -> Vec<JankSample> {
        let dt = self.last.elapsed();
        // 窗口太短时 ds 只有个位数，均值会被单次抖动带偏，宁可不报
        if dt < Duration::from_millis(800) {
            return lock_ignore_poison(&JANK).clone();
        }
        self.last = Instant::now();

        let mut out = Vec::new();
        for (&tid, e) in &cache.tasks {
            if role_of(&e.comm) != Role::Critical {
                continue;
            }
            let Some((runtime, wait, slices)) = read_schedstat(tid) else {
                continue;
            };
            let _ = runtime;
            if let Some((pw, ps)) = self.prev.insert(tid, (wait, slices)) {
                let dw = wait.saturating_sub(pw);
                let ds = slices.saturating_sub(ps);
                // 窗口内调度不到 8 次时，「平均等待」等于拿一两次偶发当结论
                if ds < 8 || dw == 0 {
                    continue;
                }
                let wait_ms = dw as f64 / ds as f64 / 1_000_000.0;
                out.push(JankSample {
                    tid,
                    comm: e.comm.clone(),
                    wait_ms,
                    switches: ds,
                    total_wait_ms: dw as f64 / 1_000_000.0,
                    affinity: CpuSet::get_affinity(tid)
                        .map(|c| c.to_range_string())
                        .unwrap_or_else(|| "-".to_string()),
                    cpu: thread_cpu(tid),
                });
            }
        }
        self.prev.retain(|tid, _| cache.tasks.contains_key(tid));
        out.sort_by(|a, b| b.wait_ms.total_cmp(&a.wait_ms));
        out.truncate(4);

        if let Some(worst) = out.first()
            && worst.wait_ms >= JANK_WARN_MS
        {
            let mut guard = sink();
            if let Some(s) = guard.as_mut()
                && s.last_jank_log.elapsed() >= JANK_LOG_GAP
            {
                s.last_jank_log = Instant::now();
                let line = format!(
                    "卡顿信号: {}({}) 就绪等待均值 {:.1} ms（{} 次调度，累计 {:.0} ms），affinity={}，最后运行 cpu={}",
                    worst.comm,
                    worst.tid,
                    worst.wait_ms,
                    worst.switches,
                    worst.total_wait_ms,
                    worst.affinity,
                    worst.cpu
                );
                                emit_line(s, "事件", line);
            }
        }

        *lock_ignore_poison(&JANK) = out.clone();
        out
    }
}

/// 线程最后一次运行的 CPU：`/proc/<tid>/stat` 第 39 字段。
/// comm 里可能有空格和括号，必须从最后一个 `)` 之后再切
fn thread_cpu(tid: i32) -> String {
    let Ok(s) = fs::read_to_string(format!("/proc/{}/stat", tid)) else {
        return "-".to_string();
    };
    let Some(pos) = s.rfind(')') else {
        return "-".to_string();
    };
    s[pos + 1..]
        .split_whitespace()
        .nth(36)
        .map(|v| v.to_string())
        .unwrap_or_else(|| "-".to_string())
}

/// `/proc/<tid>/schedstat` 三个字段：累计运行 ns、累计就绪等待 ns、调度次数
fn read_schedstat(tid: i32) -> Option<(u64, u64, u64)> {
    let s = fs::read_to_string(format!("/proc/{}/schedstat", tid)).ok()?;
    let mut it = s.split_whitespace();
    let runtime = it.next()?.parse().ok()?;
    let wait = it.next()?.parse().ok()?;
    let slices = it.next()?.parse().ok()?;
    Some((runtime, wait, slices))
}

/// 读一次系统级 CPU 争用，作为卡顿的旁证
pub fn cpu_pressure() -> Option<f64> {
    let s = fs::read_to_string("/proc/pressure/cpu").ok()?;
    let line = s.lines().find(|l| l.starts_with("some"))?;
    let avg = line
        .split_whitespace()
        .find_map(|kv| kv.strip_prefix("avg10="))?;
    avg.parse().ok()
}

/// 面板用的「被裁剪」样本：只装判定那一刻的值。「现在是多少」由
/// `/api/diag` 在请求时读一次——日志渲染不读组，面板按需读（N18/3.7c）
#[derive(Clone)]
pub struct ClipView {
    pub expect: String,
    pub actual: String,
    pub cpuset: String,
    pub cpus: Option<String>,
    pub eff: Option<String>,
    pub tick: u64,
}

pub struct Snapshot {
    pub aff: AffinityStats,
    pub events: Vec<String>,
    pub threads: Vec<ThreadDiag>,
    pub jank: Vec<JankSample>,
    pub pressure: Option<f64>,
    /// 最近一轮同步的分布。周期摘要会把 `s.tally` 取走用于打印，
    /// 这里读的是另存的一份，Web 随时能回答「缓存里到底有多少受管线程」
    pub(crate) tally: Option<SyncTally>,
    /// 最近的绑核失败明细，最新的在前。计数只说明「错了几次」，
    /// 判断「为什么错」要靠它。只含 `FAIL_TTL` 以内的样本
    pub fails: Vec<FailView>,
    /// 保鲜期内的失败样本数（按线程+errno 去重）。累计值只增不减，
    /// 首页的「需注意」要用这个才会在问题消失后自己退场
    pub failed_fresh: usize,
    /// 最近一条「被裁剪」样本（判定时读数），面板据此并列「判定时 / 现在」
    pub clip_view: Option<ClipView>,
}

pub fn snapshot() -> Snapshot {
    let mut guard = sink();
    let now = Instant::now();
    let (aff, events, fails, failed_fresh, clip_view) = match guard.as_mut() {
        Some(s) => {
            let fresh = s.fail_fresh(now);
            (
                s.stats.clone(),
                s.events.iter().cloned().collect(),
                s.fails
                    .iter()
                    .rev()
                    // 保鲜期外的样本不再进面板；唯一清退点就是这里
                    .filter(|f| now.duration_since(f.at) < FAIL_TTL)
                    .map(|f| FailView {
                        tid: f.tid,
                        comm: f.comm.clone(),
                        want: f.want.clone(),
                        errno: f.errno,
                        note: f.note.clone(),
                        age: now.duration_since(f.at).as_secs(),
                    })
                    .collect(),
                fresh,
                s.samples.ineffective.first().map(|d| ClipView {
                    expect: d.expect.clone(),
                    actual: d.actual.clone(),
                    cpuset: d.cpuset.clone(),
                    cpus: d.cpus.clone(),
                    eff: d.eff.clone(),
                    tick: d.tick,
                }),
            )
        }
        None => (AffinityStats::default(), Vec::new(), Vec::new(), 0, None),
    };
    Snapshot {
        aff,
        tally: managed_now(),
        events,
        fails,
        failed_fresh,
        clip_view,
        threads: lock_ignore_poison(&THREADS).clone(),
        jank: lock_ignore_poison(&JANK).clone(),
        pressure: cpu_pressure(),
    }
}

/// 摘要行给 Web 用，避免前端自己拼 errno
pub fn affinity_line(st: &AffinityStats) -> String {
    format!(
        "调用 {} · 真写 {} · 短路 {} · 失败 {}（{}） · 已退出 {}",
        st.calls,
        st.writes,
        st.noop,
        st.failed,
        st.errno_line(),
        st.gone
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apply_affinity::AffinityOutcome;

    /// 失败计数是进程级全局量，`cargo test` 默认多线程并行跑，两个测试互相
    /// 埋点会让「差值断言」偶发失败（本机 4 核就复现过）。凡是要对 failed /
    /// einval / eperm 做差值断言的测试，先拿这把锁
    static FAIL_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn counters_split_by_outcome() {
        let before = snapshot().aff;
        note(ApplyReason::Rule, &AffinityOutcome::Set, true);
        note(ApplyReason::Sync, &AffinityOutcome::Set, false);
        note(ApplyReason::Sched, &AffinityOutcome::Gone, false);
        let after = snapshot().aff;
        assert_eq!(after.calls - before.calls, 3);
        assert_eq!(after.writes - before.writes, 1);
        assert_eq!(after.noop - before.noop, 1);
        assert_eq!(after.gone - before.gone, 1);
    }

    /// 写宽必须拆两本账：治愈（写前不一致的自愈）与残留（上一轮写窄的旧值）。
    /// 合在一起就会让「已写宽」超过它的分母「写前不一致」
    #[test]
    fn widen_is_split_into_heal_and_residual() {
        let _g = FAIL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let before = snapshot().aff;
        note_widen_done();
        note_widen_done();
        let want = set_of(&[4, 5, 6]);
        note_widen_residual(2_000_000_003, "T", &want, &set_of(&[4, 5]));
        let after = snapshot().aff;
        assert_eq!(after.widen_heal - before.widen_heal, 2);
        assert_eq!(after.widen_residual - before.widen_residual, 1);
    }

    /// 组读不到时不许算进「被裁剪」：读失败是 /proc 竞态，不是线程的事
    #[test]
    fn unreadable_group_is_not_counted_as_clip() {
        let _g = FAIL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let before = snapshot().aff;
        let expect = set_of(&[0, 1, 2, 3, 4, 5, 6]);
        let actual = set_of(&[0, 1, 2, 3]);
        // 这个 tid 不存在：thread_cgroup 必然返回 None，即 CapVerdict::Unknown
        note_drift(2_000_000_001, "Ghost", &expect, &actual);
        let after = snapshot().aff;
        assert_eq!(after.group_unknown - before.group_unknown, 1);
        assert_eq!(after.clip - before.clip, 0);
    }

    /// U2：写后互不包含记「改簇」，不记「被裁剪」
    #[test]
    fn stray_is_shifted_not_ineffective() {
        let _g = FAIL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let before = snapshot().aff;
        note_shifted_post(
            3_000_001,
            "X",
            &set_of(&[4, 5, 6]),
            &set_of(&[7]),
        );
        let after = snapshot().aff;
        assert_eq!(after.shifted - before.shifted, 1);
        assert_eq!(after.ineffective, before.ineffective, "改簇不能进被裁剪");
    }

    /// U3：1.5 秒内成对复位才算 boost；2 秒不算
    #[test]
    fn boost_pair_detected() {
        assert!(boost_paired(
            Duration::from_millis(800),
            true,
            true
        ));
        assert!(!boost_paired(
            Duration::from_secs(2),
            true,
            true
        ));
        assert!(!boost_paired(
            Duration::from_millis(800),
            false,
            true
        ));
        assert!(!boost_paired(
            Duration::from_millis(800),
            true,
            false
        ));
    }

    /// U4：只有落到 4-7 及更宽才算 boost 疑似
    #[test]
    fn boost_suspect_needs_big_cores() {
        assert!(is_boost_suspect(&set_of(&[4, 5, 6, 7])));
        assert!(is_boost_suspect(&set_of(&[0, 1, 2, 3, 4, 5, 6, 7])));
        assert!(!is_boost_suspect(&set_of(&[4, 5, 6])));
        assert!(!is_boost_suspect(&set_of(&[0, 1, 2, 3])));
    }

    /// 返回值就是「有没有计入写前不一致」：早退（空集/组上限/组未知/桶重设）
    /// 一律 false。只有它为 true 时，调用方才该记一次「已写宽」
    #[test]
    fn note_drift_returns_whether_it_counted() {
        let _g = FAIL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let expect = set_of(&[0, 1, 2, 3]);
        // 空集：过渡态，早退
        assert!(!note_drift(2_000_000_002, "Ghost", &expect, &set_of(&[])));
        // 超集（重置）：走到底，但不算「写前不一致」——分母只收子集
        assert!(!note_drift(
            2_000_000_002,
            "Ghost",
            &expect,
            &set_of(&[0, 1, 2, 3, 7])
        ));
        assert!(snapshot().aff.empty > 0);
    }

    #[test]
    fn failure_buckets_by_errno() {
        let _g = FAIL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let before = snapshot().aff;
        let mut set = CpuSet::new();
        set.set(1);
        note_failure(2_000_000_000, "T", &set, libc::EINVAL);
        note_failure(2_000_000_000, "T", &set, libc::EPERM);
        let after = snapshot().aff;
        assert_eq!(after.failed - before.failed, 2);
        assert_eq!(after.einval - before.einval, 1);
        assert_eq!(after.eperm - before.eperm, 1);
    }

    /// 「无交集」的归因必须跟当前模式走：takeover 下劝用户「切强制绑核」
    /// 等于让他去开一个已经开着的开关（3.3.6 真机日志里两句自相矛盾）
    #[test]
    fn skip_hint_follows_respect() {
        assert!(unreachable_hint(true, true).contains("属本模块自建组"));
        assert!(unreachable_hint(true, false).contains("属本模块自建组"));
        assert!(unreachable_hint(false, true).contains("切「强制绑核」"));
        assert!(unreachable_hint(false, false).contains("接管已开启"));
        assert!(unreachable_hint(false, false).contains("迁组"));
    }

    /// 「组上限」的后缀同理：respect 与 takeover 是两套事实，不能写死一套
    #[test]
    fn cap_mode_tail_follows_respect() {
        assert!(cap_mode_tail(true).contains("respect"));
        assert!(cap_mode_tail(false).contains("takeover"));
        assert!(cap_mode_tail(false).contains("迁组"));
    }

    /// 面板只该显示近 10 分钟内的失败：旧明细会让首页永远挂一条「绑核异常」。
    /// 清退点必须在输出前（`snapshot()`），否则没有新失败时旧明细永远不走
    #[test]
    fn stale_fail_samples_are_hidden_but_counted() {
        let _g = FAIL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        {
            let mut guard = sink();
            let s = guard.as_mut().expect("sink 已初始化");
            s.fails.retain(|f| f.tid != 999_997);
            s.fails.push_back(FailSample {
                tid: 999_997,
                comm: "OldThread".to_string(),
                want: "4-6".to_string(),
                errno: libc::EINVAL,
                note: String::new(),
                at: Instant::now() - Duration::from_secs(1200),
            });
        }
        let before = snapshot();
        assert!(
            before.fails.iter().all(|f| f.tid != 999_997),
            "过期明细不能出现在面板快照里"
        );
        // 别的用例也会留下新鲜样本：只断言口径一致（展示数 = 新鲜数）
        assert_eq!(
            before.failed_fresh,
            before.fails.len(),
            "failed_fresh 必须等于面板展示的条数"
        );
        // 累计计数不受影响：日志里仍有它，面板只回答「现在有没有问题」
        note_failure(999_997, "OldThread", &set_of(&[4, 5, 6]), libc::ENOSYS);
        {
            let mut guard = sink();
            let s = guard.as_mut().expect("sink 已初始化");
            assert!(s.fail_fresh(Instant::now()) >= 1, "刚发生的失败必须算新鲜的");
        }
    }

    #[test]
    fn fail_samples_keep_one_row_per_thread_and_errno() {
        let _g = FAIL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let set = set_of(&[4, 5, 6]);
        note_failure(999_998, "ProbeThread", &set, libc::ENOSYS);
        note_failure(999_998, "ProbeThread", &set, libc::ENOSYS);
        // 失败样本是全局的，别的测试也会写；只断言自己这条的去重结果
        let mine: Vec<_> = snapshot()
            .fails
            .into_iter()
            .filter(|f| f.tid == 999_998)
            .collect();
        assert_eq!(mine.len(), 1, "同一线程同一 errno 只留一条");
        assert_eq!(mine[0].want, "4-6");
        assert_eq!(mine[0].comm, "ProbeThread");
    }

    #[test]
    fn events_are_bounded() {
        for i in 0..(EVENT_CAP * 3) {
            note_sched(format!("e{}", i));
        }
        let ev = snapshot().events;
        assert_eq!(ev.len(), EVENT_CAP);
        // 事件环是全局的，别的测试并行时也会往里写几条，不能要求
        // 「每一条都是 e」；只要自己的标记还占多数，就说明覆盖语义成立
        let mine = ev.iter().filter(|s| s.starts_with('e')).count();
        assert!(
            mine >= EVENT_CAP / 2,
            "被并发写入挤掉太多：{mine}/{}",
            EVENT_CAP
        );
    }

    /// 同一个包的同一条兜底规则命中一批线程时，线程名各不相同
    /// （thread_sp_db_44/45/46…），不能每来一个就再打一行
    #[test]
    fn same_rule_hits_collapse_to_one_line() {
        let set = set_of(&[4, 5, 6]);
        let spec = crate::config::MatchSpecificity::PackageFallback;
        note_rule_hit("com.probe.collapse", "thread-1", spec, 1, &set, None);
        let base = {
            let mut g = sink();
            let s = g.as_mut().expect("sink 应已初始化");
            (s.counters.rule_hits, s.counters.rule_hit_repeat)
        };
        note_rule_hit("com.probe.collapse", "thread-2", spec, 1, &set, None);
        note_rule_hit("com.probe.collapse", "thread-3", spec, 1, &set, None);
        let after = {
            let mut g = sink();
            let s = g.as_mut().unwrap();
            (s.counters.rule_hits, s.counters.rule_hit_repeat)
        };
        assert_eq!(after.0 - base.0, 0, "同规则不再打明细");
        assert_eq!(after.1 - base.1, 2, "压掉的条数要记账");
    }

    fn set_of(cpus: &[usize]) -> CpuSet {
        let mut s = CpuSet::new();
        for &c in cpus {
            s.set(c);
        }
        s
    }

    /// 漂移必须按「裁剪/重置/挪簇」分开计数：三种故障的处理方式完全不同
    #[test]
    fn drift_kinds_are_distinguished() {
        let expect = set_of(&[4, 5, 6]);
        let before = snapshot().aff;
        note_drift(2_000_000_000, "T", &expect, &set_of(&[4, 5]));
        note_drift(
            2_000_000_000,
            "T",
            &expect,
            &set_of(&[0, 1, 2, 3, 4, 5, 6, 7]),
        );
        note_drift(2_000_000_000, "T", &expect, &set_of(&[0, 1]));
        let after = snapshot().aff;
        // 这个 tid 不存在，组必然读不到：子集这一档按 T2 记「未定」，
        // 不许落进「被裁剪」——读失败不是线程的问题
        assert_eq!(after.clip, before.clip, "组读不到时不许记裁剪");
        assert!(
            after.group_unknown > before.group_unknown,
            "子集且组读不到应记未定"
        );
        assert!(after.reset > before.reset, "超集应计为重置");
        assert!(after.shifted > before.shifted, "互不包含应计为挪簇");
    }

    /// 三态归因必须与 classify 同源：同一次「写成功但回读仍窄」，
    /// 组上限裁窄计 clip_group、别的写入方计 clip_other、组读不到计 clip_unknown。
    /// 这三格是首页只在第三格报警的依据，算错一格就会误报或漏报
    #[test]
    fn ineffective_states_are_counted_separately() {
        let want = set_of(&[0, 1, 2, 3, 4, 5, 6]);
        let after = set_of(&[0, 1, 2, 3]);
        let ctx = |exported: bool, cpus: Option<&str>| VerdictCtx {
            tid: 2_000_000_009,
            start_time: None,
            path: "/foreground".to_string(),
            cpus: cpus.map(|s| s.to_string()),
            eff: cpus.map(|s| s.to_string()),
            exported,
            tick: 1,
        };
        let before = crate::diag::snapshot().aff;
        // 组允许就是 0-3：读回等于交集，属组上限
        note_ineffective(2_000_000_009, "T", &want, &after, Some(&ctx(true, Some("0-3"))));
        // 组允许 0-6、读回 0-3：别人写窄的
        note_ineffective(2_000_000_009, "T", &want, &after, Some(&ctx(true, Some("0-6"))));
        // eff 只是父链推算（不是内核导出）：读不到就是读不到
        note_ineffective(2_000_000_009, "T", &want, &after, Some(&ctx(false, Some("0-3"))));
        let mid = crate::diag::snapshot().aff;
        assert!(mid.clip_group > before.clip_group, "组上限应计 clip_group");
        assert!(mid.clip_other > before.clip_other, "窄于组允许应计 clip_other");
        assert!(mid.clip_unknown > before.clip_unknown, "组读不到应计 clip_unknown");
    }

    /// 读回正好等于「期望在所在组里能拿到的最大值」时，不是「被裁」而是
    /// 「这组只能给这么多」。判定错一次，日志每分钟就会多出上百条「裁剪」，
    /// 把真正被改写的线程埋掉。第一版用「读回==组上限」比，永远不成立
    #[test]
    fn group_cap_is_ceiling_not_failure() {
        use CapVerdict::{Cap, NotCap, Unknown};
        // 用例统一从「组现场」构造快照：判定只吃快照，不再接收裸 eff 字符串
        let snap = |eff: Option<&str>| crate::snap::GroupSnap {
            path: "/foreground".to_string(),
            tick: 3,
            cpus: eff.map(|s| s.to_string()),
            eff: eff.map(|s| s.to_string()),
            exported: eff.is_some(),
            online: None,
        };
        // 规则 4-6，线程在 /foreground（0-5），读回 4-5：正是交集，也是该组能给的全部
        assert_eq!(
            classify_cap(&snap(Some("0-5")), &set_of(&[4, 5, 6]), &set_of(&[4, 5])),
            Cap {
                path: String::new(),
                eff: Some("0-5".to_string())
            }
        );
        // 同组但读回只剩 4，还少一个，属于真裁剪
        assert_eq!(
            classify_cap(&snap(Some("0-5")), &set_of(&[4, 5, 6]), &set_of(&[4])),
            NotCap { ctx: None }
        );
        // 读回比交集还大：不是组上限能解释的
        assert_eq!(
            classify_cap(
                &snap(Some("0-5")),
                &set_of(&[4, 5, 6]),
                &set_of(&[4, 5, 6])
            ),
            NotCap { ctx: None }
        );
        // 交集为空（后台组 0-3）时，任何非空读回都不是「组上限」
        assert_eq!(
            classify_cap(&snap(Some("0-3")), &set_of(&[4, 5, 6]), &set_of(&[0, 1])),
            NotCap { ctx: None }
        );
        // 生效集合读不到：**这是「不知道」，不是「不是组上限」**。
        // 3.2.8 及之前把它判成 NotCap，于是「组一时读不出来」被记成
        // 「写了也白写」，线程白停 30 秒
        assert_eq!(
            classify_cap(&snap(None), &set_of(&[4, 5, 6]), &set_of(&[4, 5])),
            Unknown
        );
        assert_eq!(
            classify_cap(&snap(Some("")), &set_of(&[4, 5, 6]), &set_of(&[4, 5])),
            Unknown
        );
        assert_eq!(
            classify_cap(&snap(Some("读不到")), &set_of(&[4, 5, 6]), &set_of(&[4, 5])),
            Unknown
        );
        // 有内容但一个核都解析不出来，同样是「不知道」
        assert_eq!(
            classify_cap(&snap(Some("x")), &set_of(&[4, 5, 6]), &set_of(&[4, 5])),
            Unknown
        );
    }

    /// 外部改写要一路走到事件环：Drift 构造 → 包名标注 → 差集描述。
    /// 日志层拆分后这条链路跨了两个模块，必须有一个端到端用例盯着
    #[test]
    fn reset_rewrite_reaches_the_event_ring_with_package() {
        let tid = unsafe { libc::syscall(libc::SYS_gettid) } as i32;
        bind_pkg(tid, "com.audit.game", true);
        // 期望是子集、读回是超集 → 分类为 Reset（被整体改大）
        note_drift(
            tid,
            "com.audit.game",
            &set_of(&[4, 5, 6]),
            &set_of(&[4, 5, 6, 7]),
        );
        let sn = snapshot();
        let line = sn
            .events
            .iter()
            .rev()
            .find(|e| e.contains("4-6 → 4-7"))
            .expect("改写行必须进入事件环");
        assert!(line.contains("[com.audit.game]"), "{}", line);
        assert!(line.contains("（多 7）"), "{}", line);
        // 主线程不再重复念截断的 comm
        assert!(!line.contains("主线程 com.audit.game("), "{}", line);
    }

    /// S7 开着却不动时，摘要必须说清「跑了几轮、为什么跳过」
    #[test]
    fn sched_summary_explains_idle_policy() {
        let prev = SchedSnapshot {
            mode: 2,
            state: "运行中",
            ticks: 10,
            probed: 640,
            ..Default::default()
        };
        let mut cur = prev.clone();
        cur.ticks = 22;
        cur.probed = 1408;
        cur.skip[0] = 40;
        cur.skip[1] = 7;
        cur.load = [100, 500, 200];
        let mut hint = false;
        let line = sched_period_line(Some(&prev), &cur, &mut hint).expect("开着 S7 必须有摘要");
        assert!(line.contains("迁移 0 次"), "{}", line);
        assert!(line.contains("跳过"), "{}", line);
        assert!(line.contains("100/500/200"), "{}", line);

        // 关闭时不产出 S7 日志，保持安静
        let mut off = cur.clone();
        off.mode = 0;
        let mut hint2 = false;
        assert!(sched_period_line(Some(&prev), &off, &mut hint2).is_none());
    }

    /// cpuset 失败时给出的现场必须包含目标/父/根三层与线程所在 cpuset，
    /// 缺一层就无法判断是「目录没建成」还是「与父级没有交集」
    #[test]
    fn cpuset_detail_reports_three_layers() {
        let lines = cpuset_detail("0-3", 1);
        assert_eq!(lines.len(), 3);
        assert!(
            lines[0].contains("目标") && lines[0].contains("0-3"),
            "{:?}",
            lines
        );
        assert!(lines[1].contains("父"), "{:?}", lines);
        assert!(
            lines[2].contains("根") && lines[2].contains("线程 1"),
            "{:?}",
            lines
        );
    }

    /// schedstat 在当前内核不存在时要安静跳过，不能 panic 也不能误报
    #[test]
    fn jank_sampler_tolerates_missing_proc() {
        let mut c = ProcCache::new();
        c.tasks.insert(
            2_000_000_000,
            crate::cache::TaskEntry {
                pid: 1,
                pkg: "com.x".into(),
                want: CpuSet::new(),
                cpus: CpuSet::new(),
                cpuset_dir: String::new(),
                is_thread_rule: false,
                unmatched: false,
                comm: "RenderThread".into(),
                applied: true,
                group: crate::cpuset::SysGroup::Unknown,
                group_eff: None,
                blocked: false,
                source: crate::policy::PolicySource::UserRule,
                            cap_hint: None,
                            follow: None,
            },
        );
        let mut s = JankSampler::new();
        // 第一次只建基准
        assert!(s.sample(&c).is_empty() || s.sample(&c).is_empty());
    }

    /// ESRCH 是线程退出竞态，一次组都没写过。沿用「已抬到 base 组」的说明
    /// 会让人去查 cpuset 配置，而真正发生的事只是线程没了
    #[test]
    fn cpuset_target_label_matches_actual_path() {
        use crate::apply_affinity::CpusetFail;
        let gone = CpusetFail::Target(libc::ESRCH).label();
        let rejected = CpusetFail::Target(libc::EINVAL).label();
        assert!(gone.contains("线程已退出"), "{}", gone);
        assert!(!gone.contains("base"), "{}", gone);
        assert!(rejected.contains("base"), "{}", rejected);
    }

    /// 线程退出不能算成「cpuset 目录写入失败」：否则每 60 秒摘要里都会
    /// 冒出一批「仍在重试」，把真正的失败盖掉
    #[test]
    fn esrch_does_not_pollute_cpuset_failure_stats() {
        use crate::apply_affinity::CpusetFail;
        let before = snapshot().aff;
        note_cpuset_failure(2_000_000_000, "4-6", CpusetFail::Target(libc::ESRCH));
        let gone = snapshot().aff;
        assert_eq!(gone.cpuset_fail, before.cpuset_fail);
        assert_eq!(gone.cpuset_gone - before.cpuset_gone, 1);

        note_cpuset_failure(2_000_000_000, "4-6", CpusetFail::Target(libc::EINVAL));
        assert_eq!(snapshot().aff.cpuset_fail - before.cpuset_fail, 1);
    }

    /// 线程已退出时不能再拿 `-` 当路径求父链交集，否则会取到根组的 0-7，
    /// 端出一份「与目标有交集」的假现场
    #[test]
    fn cpuset_detail_marks_dead_thread_without_fake_reachability() {
        let lines = cpuset_detail("4-6", 2_000_000_000);
        assert_eq!(lines.len(), 3);
        assert!(lines[2].contains("已退出"), "{:?}", lines);
        assert!(!lines[2].contains("与目标有交集"), "{:?}", lines);
        // 曾是「-(0-7，其他组组)」：label 已含「组」，格式串又加了一次
        assert!(!lines[2].contains("组组"), "{:?}", lines);
    }

    /// 系统分组播报必须带上判定依据，否则「4-6 不在该组内」无法验证
    #[test]
    fn sysgroup_skip_reports_effective_set() {
        note_sysgroup_skip(
            2_000_000_001,
            "dns-work",
            SysGroup::Other,
            &set_of(&[4, 5, 6]),
            Some("0-3"),
        );
        let ev = snapshot().events;
        let line = ev
            .iter()
            .rev()
            .find(|l| l.contains("dns-work"))
            .expect("应有系统分组播报");
        assert!(line.contains("0-3"), "{}", line);
        assert!(line.contains("4-6"), "{}", line);
        assert!(
            !line.contains("组 组"),
            "标签自带「组」字，不能再补一个：{}",
            line
        );
    }

    /// 裁剪归因必须给出可核对的值，不能只说「来自组集合」。
    /// 组路径读不到时也要明确说读不到，而不是编一个组名
    #[test]
    fn clip_reason_states_group_values_or_says_unknown() {
        // 0-1 / 0-0 在 4 核的 CI 机器上也都在线，才能走到「组限制」分支。
        // 原先写 4-6 / 4-5，4 核上会被判成「核不在线」，测的是另一条分支
        let d = Drift {
            tid: 2_000_000_002,
            comm: "T".to_string(),
            pkg: String::new(),
            expect: "0-1".to_string(),
            actual: "0-0".to_string(),
            cpuset: "-".to_string(),
            cpus: Some("0-7".to_string()),
            eff: Some("0-7".to_string()),
            exported: true,
            tick: 1,
            is_main: false,
            mine: None,
        };
        let line = clip_reason(&d);
        assert!(line.contains("期望"), "{}", line);
        assert!(line.contains("0-0"), "{}", line);
        assert!(
            line.contains("未知组"),
            "读不到 cpuset 时必须直说，不能指向不存在的组：{}",
            line
        );
    }

    /// 取样时的组集合与回读是两个时刻的读数：交集要按取样的组算，
    /// 回读对不上就明说「组被改过」，不能把回读当交集印出去（N11）
    #[test]
    fn clip_reason_prints_intersection_not_readback() {
        let d = Drift {
            tid: 2_000_000_004,
            comm: "tia".to_string(),
            pkg: "com.tencent.tmgp.sgame".to_string(),
            expect: "0-6".to_string(),
            actual: "0-5".to_string(),
            cpuset: "/background".to_string(),
            cpus: Some("0-3".to_string()),
            eff: Some("0-3".to_string()),
            exported: true,
            tick: 1,
            is_main: false,
            mine: None,
        };
        let line = clip_reason(&d);
        assert!(line.contains("取交只能是 0-3"), "{}", line);
        assert!(!line.contains("取交只能是 0-5"), "{}", line);
        assert!(line.contains("组在采样之后被改过"), "{}", line);
        // 采样与回读一致时不多印那一句
        let clean = Drift {
            actual: "0-3".to_string(),
            ..d
        };
        let line2 = clip_reason(&clean);
        assert!(!line2.contains("组在采样之后被改过"), "{}", line2);
    }

    /// 组上限的「次数」必须配计数那一刻的组集合；现值不同才并列（N12）
    #[test]
    fn cap_line_pairs_count_with_count_time_value() {
        assert_eq!(
            cap_group_line("/foreground", 342, Some("0-7"), "0-7"),
            "/foreground 342 次（该组可用 0-7）"
        );
        let moved = cap_group_line("/foreground", 342, Some("0-5"), "0-7");
        assert_eq!(moved, "/foreground 342 次（计数时 0-5，现在 0-7）");
        let unknown = cap_group_line("/x", 3, None, "读不到");
        assert_eq!(unknown, "/x 3 次（计数时读不到，现在 读不到）");
    }

    /// 组目录存在但判成「组不含目标」还是「核不可调度」，两句话指向的处理
    /// 方式完全不同：前者要改规则，后者只需等。这里用真实目录验证分支
    /// 不 panic 且必定给出下一步，避免真机上再出现「照着日志查不出问题」
    #[test]
    fn clip_reason_always_names_a_next_step() {
        for path in [
            "/top-app",
            "/foreground",
            "/background",
            "/nonexistent-group",
        ] {
            let d = Drift {
                tid: 2_000_000_003,
                comm: "T".to_string(),
                pkg: String::new(),
                expect: "4-6".to_string(),
                actual: "4-5".to_string(),
                cpuset: path.to_string(),
                cpus: Some("0-7".to_string()),
                eff: Some("0-7".to_string()),
                exported: true,
                tick: 1,
                is_main: false,
            mine: None,
            };
            let line = clip_reason(&d);
            assert!(
                line.contains("规则") || line.contains("自动"),
                "{} 的解释没有给出处理方式：{}",
                path,
                line
            );
        }
    }

    /// N22：写宽之后被外部收窄，文案必须指向外部写入方，不能再说「残留」。
    /// 三支各一条，断言字符串能区分「残留 / 外部收窄 / 没写过」
    #[test]
    fn clip_reason_external_narrow() {
        let mk = |actual: &str, mine: Option<(String, u64)>| Drift {
            tid: 2_000_000_011,
            comm: "T".to_string(),
            pkg: String::new(),
            expect: "0-3".to_string(),
            actual: actual.to_string(),
            cpuset: "/AppOpt/0-3".to_string(),
            cpus: Some("0-3".to_string()),
            eff: Some("0-3".to_string()),
            exported: true,
            tick: 1,
            is_main: false,
            mine,
        };
        let ext = clip_reason(&mk("0-1", Some(("0-3".to_string(), 1))));
        assert!(ext.contains("之后被外部收窄"), "{}", ext);
        let res = clip_reason(&mk("0-1", Some(("0-1".to_string(), 5))));
        assert!(res.contains("残留窄掩码"), "{}", res);
        let none = clip_reason(&mk("0-1", None));
        assert!(none.contains("10 分钟内没写过"), "{}", none);
    }

    /// 无交集只在连续 3 分钟还在时才升 WRN：边界取 180 秒，179 秒仍算自愈中
    #[test]
    fn unreach_warn_after_waits_three_minutes() {
        assert!(!unreach_warn_after(Duration::from_secs(179)));
        assert!(unreach_warn_after(Duration::from_secs(180)));
    }

    /// EINVAL 之后按当前组重算并写成功的这一条，不能算进「失败 / 无效参数」：
    /// 线程最终是绑上的，算成失败会让用户去改本来就正确的规则
    #[test]
    fn retarget_is_not_counted_as_failure() {
        let _g = FAIL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let before = snapshot().aff;
        note_group_retarget(2_000_000_001, "T", &range("4-6"), &range("0-3"));
        let after = snapshot().aff;
        assert_eq!(after.retarget - before.retarget, 1, "重绑要单独记账");
        assert_eq!(after.failed, before.failed, "重绑不是失败");
        assert_eq!(after.einval, before.einval, "重绑不增加 EINVAL");
    }

    /// 只给次数不给状态，是这套日志被反复误读的根源。
    /// 缓存空了必须明说，不能静默地只留一句「近 60 秒被改了 N 次」
    #[test]
    fn missing_state_is_announced_not_silent() {
        assert!(empty_state_hint(None, false).contains("首轮校验"));
        let empty = SyncTally::default();
        // 从未接管过 = 游戏还没启动，属正常状态，不能说成「进程已退出」
        let never = empty_state_hint(Some(empty), false);
        assert!(never.contains("还没命中"), "{}", never);
        assert!(!never.contains("已退出"), "{}", never);
        // 接管过又归零才算「退出了」
        let gone = empty_state_hint(Some(empty), true);
        assert!(gone.contains("已退出"), "{}", gone);
        assert!(gone.contains("重新接管"), "{}", gone);
        let full = SyncTally {
            total: 3,
            ok: 3,
            ..Default::default()
        };
        assert_eq!(empty_state_hint(Some(full), true), "此刻没有受管线程");
    }

    /// 「受管 N 个 / 当前符合 X」必须能回答 Scene 里看到的到底是什么状态
    #[test]
    fn sync_tally_is_kept_for_summary() {
        let _guard = TALLY_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        note_sync_tally(200, 12, 3, 1, 184, 0);
        let t = sink()
            .as_ref()
            .and_then(|s| s.tally)
            .expect("摘要要取到 tally");
        assert_eq!(
            (t.total, t.ok, t.rebound, t.failed, t.blocked),
            (200, 12, 3, 1, 184)
        );
        // 四个分档加本轮退出的线程应能对上总数
        assert!(t.ok + t.rebound + t.failed + t.blocked <= t.total);
    }

    /// 全局计数只有一份：这两个用例都要写它，串行跑
    static TALLY_TEST_LOCK: Mutex<()> = Mutex::new(());

    /// 周期摘要会把 sink 里那份 take 走。Web 与退出对照读的是另存副本，
    /// 被一起消费掉就会在摘要之后永远显示「受管 0」——而账本/受管
    /// 对不上时，恰恰是这个数最需要看
    #[test]
    fn managed_now_outlives_summary_consumption() {
        let _guard = TALLY_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        note_sync_tally(431, 400, 20, 4, 7, 0);
        assert_eq!(managed_now().map(|t| t.total), Some(431));
        {
            let mut g = sink();
            let taken = g.as_mut().and_then(|s| s.tally.take());
            assert!(taken.is_some(), "摘要应当能取走 sink 里那份");
        }
        assert_eq!(
            managed_now().map(|t| t.total),
            Some(431),
            "另存的副本不能被摘要消费掉"
        );
    }

    /// 状态没变时不重复刷同一行（实测 5 分钟刷了 5 遍「规则无跨簇」），
    /// 状态变了必须重新说明
    #[test]
    fn idle_sched_state_repeats_only_when_it_changes() {
        let mut hint = false;
        // 「规则无跨簇」是静态结论：启动块的策略行已经写明「不会采样」，
        // 运行期出现在这里只是噪声，连首轮也不打
        let static_state = SchedSnapshot {
            mode: 2,
            state: "规则无跨簇",
            ticks: 0,
            ..Default::default()
        };
        assert!(sched_period_line(None, &static_state, &mut hint).is_none());

        // 其它「一轮都没跑」的原因（等待进程）首次要说明，重复则静默
        let wait = SchedSnapshot {
            mode: 2,
            state: "等待被管理进程",
            ticks: 0,
            ..Default::default()
        };
        assert!(sched_period_line(None, &wait, &mut hint).is_some());
        assert!(sched_period_line(Some(&wait), &wait, &mut hint).is_none());

        // 状态真的变了必须重新说明
        let mut moved = wait.clone();
        moved.state = "等待采样窗口";
        assert!(sched_period_line(Some(&wait), &moved, &mut hint).is_some());
    }

    fn range(s: &str) -> CpuSet {
        crate::cpuset::parse_cpu_ranges(s, None)
    }

    #[test]
    fn background_expects_small_cores_not_rule() {
        let rule = range("4-7");
        let floor = range("0-3");
        let (want, demoted) = expect_of(true, Some(&floor), &rule);
        assert!(demoted);
        assert_eq!(want.to_range_string(), "0-3");
        // 落在小核里（含被组再裁一刀）都算正常
        assert!(matches(&want, Some(&range("0-2")), demoted));
        assert!(matches(&want, Some(&range("0-3")), demoted));
        // 混进大核就不是降档该有的样子
        assert!(!matches(&want, Some(&range("0-6")), demoted));
    }

    #[test]
    fn foreground_and_thread_rules_keep_rule_value() {
        let rule = range("4-7");
        let floor = range("0-3");
        let (fg, d1) = expect_of(false, Some(&floor), &rule);
        assert!(!d1);
        assert_eq!(fg.to_range_string(), "4-7");
        assert!(!matches(&fg, Some(&range("0-2")), false));
        // 没有小核集合（拓扑未分层）时保持原样
        let (none, d3) = expect_of(true, None, &rule);
        assert!(!d3);
        assert_eq!(none.to_range_string(), "4-7");
    }

    /// 显式线程规则在 `/background` 里也会被降档（系统组是物理约束），
    /// 诊断必须和这个判据同源，否则会把已经降到位的线程写成「核不可调度」
    #[test]
    fn background_group_demotes_even_thread_rules() {
        assert!(crate::background::should_demote(
            true,
            true,
            1,
            SysGroup::Background
        ));
        assert!(!crate::background::should_demote(
            true,
            true,
            1,
            SysGroup::Own
        ));
    }
}
