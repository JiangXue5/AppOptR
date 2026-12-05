use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::FileExt;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::config::AppConfig;
use crate::cpuset::{CpuSet, CpuTopology, base_cpuset, create_cpuset_dir};
use crate::{MAX_PKG_LEN, MAX_THREAD_LEN, diag, lock_ignore_poison};

/// 栈上构建 /proc/{pid}/{suffix} 路径读取文件
fn read_proc_file<'a>(pid: i32, suffix: &str, buf: &'a mut [u8]) -> Option<&'a [u8]> {
    let mut path = [0u8; 32];
    let mut cur = std::io::Cursor::new(&mut path[..]);
    write!(cur, "/proc/{}/{}", pid, suffix).ok()?;
    let len = cur.position() as usize;
    let path_str = std::str::from_utf8(&path[..len]).ok()?;
    let file = fs::File::open(path_str).ok()?;
    let n = file.read_at(buf, 0).ok()?;
    (n > 0).then_some(&buf[..n])
}

pub(crate) fn read_cmdline(pid: i32) -> Option<String> {
    let mut buf = [0u8; MAX_PKG_LEN];
    let bytes = read_proc_file(pid, "cmdline", &mut buf)?;
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    let cmdline = std::str::from_utf8(&bytes[..end]).ok()?;
    let name = cmdline.rsplit('/').next().unwrap_or(cmdline);
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.to_string())
}

/// 进程的 real uid。`/proc/<pid>` 目录属主就是它，一次 stat 即可；
/// dumpable=0 的进程属主会变成 root，此时按「非应用进程」放行，方向是保守的
pub(crate) fn proc_uid(pid: i32) -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(format!("/proc/{}", pid)).ok().map(|m| m.uid())
}

/// 包名是否真属于这个进程。`cmdline` 与 `comm` 都是进程自己写的，改个名字就能
/// 蹭到目标游戏的大核规则，甚至按 `@rt` 拿到 SCHED_RR。包目录的属主由 installd
/// 建立、应用本身改不了，用它做交叉校验。
///
/// 判定不了时（读不到 uid、包目录不存在、系统进程）返回 true：这是一道加分项，
/// 不能因为某个 ROM 目录布局不同就把正常应用全部拒掉
pub(crate) fn pkg_owned(pid: i32, pkg: &str) -> bool {
    use std::os::unix::fs::MetadataExt;

    let Some(uid) = proc_uid(pid) else {
        return true;
    };
    // 10000 以下是非应用 uid（root/system/shell），不参与包名匹配
    if uid < 10_000 {
        return true;
    }
    // 多用户：uid = userId * 100000 + appId，包目录在 /data/user/<userId>/ 下
    let path = format!("/data/user/{}/{}", uid / 100_000, pkg);
    match fs::metadata(&path) {
        Ok(md) => md.uid() == uid,
        Err(_) => true,
    }
}

pub(crate) fn tid_comm(tid: i32) -> Option<String> {
    let mut buf = [0u8; MAX_THREAD_LEN];
    let bytes = read_proc_file(tid, "comm", &mut buf)?;
    let end = bytes
        .iter()
        .position(|&b| b == 0 || b == b'\n')
        .unwrap_or(bytes.len());
    let name = std::str::from_utf8(&bytes[..end]).ok()?;
    Some(name.trim().to_string())
}

pub(crate) fn task_tids(pid: i32) -> Option<Vec<i32>> {
    let mut path_buf = [0u8; 32];
    let mut cur = std::io::Cursor::new(&mut path_buf[..]);
    write!(cur, "/proc/{}/task", pid).ok()?;
    let len = cur.position() as usize;
    let task_path = std::str::from_utf8(&path_buf[..len]).unwrap();
    let task_dir = fs::read_dir(task_path).ok()?;
    Some(
        task_dir
            .flatten()
            .filter_map(|tent| tent.file_name().to_string_lossy().parse::<i32>().ok())
            .collect(),
    )
}

/// 已就绪的 cpuset 子目录名。目录名由 CPU 集合派生，建成后内容不变，
/// 每个线程每次命中都重复 mkdir/chmod/chown/写 cpus+mems 是纯浪费（5 次系统调用）
static READY_DIRS: Mutex<Option<HashSet<String>>> = Mutex::new(None);

/// 连续失败多少次后暂停尝试
const CPUSET_TRIP_FAILS: u32 = 3;
/// 首次暂停时长。半开放行一次试探，避免设备只是短暂异常就永久放弃 cpuset
const CPUSET_PAUSE: Duration = Duration::from_secs(120);
/// 暂停上限：真机上「组不可用」是静态事实，每分钟试探一次纯属噪音，
/// 退到 10 分钟一次，既保留自愈能力又不占日志
const CPUSET_PAUSE_MAX: Duration = Duration::from_secs(600);

struct Breaker {
    fails: u32,
    until: Option<Instant>,
    tripped: bool,
    /// 已经熔断过几次。每多一次，暂停时长翻倍
    trips: u32,
}

impl Breaker {
    const fn new() -> Self {
        Self {
            fails: 0,
            until: None,
            tripped: false,
            trips: 0,
        }
    }

    /// 本轮应暂停多久：120 s → 240 → 480 → 600 封顶。
    /// 半开再失败说明不是瞬时抖动，缩短间隔只会持续撞同一个失败路径
    fn pause(&self) -> Duration {
        let secs = CPUSET_PAUSE.as_secs() << self.trips.min(3);
        Duration::from_secs(secs.min(CPUSET_PAUSE_MAX.as_secs()))
    }

    /// 是否允许再尝试写 cpuset。暂停到期后放行一次（半开），成功则彻底恢复
    fn gate(&mut self, now: Instant) -> bool {
        match self.until {
            Some(t) if now < t => false,
            Some(_) => {
                self.until = None;
                true
            }
            None => true,
        }
    }

    /// 记一次失败，返回是否需要打熔断日志（只在首次熔断时）
    fn failed(&mut self, now: Instant) -> bool {
        self.fails = self.fails.saturating_add(1);
        if self.fails < CPUSET_TRIP_FAILS {
            return false;
        }
        // 半开试探再失败只延长暂停，不重复刷同一条熔断日志
        let announce = !self.tripped;
        self.tripped = true;
        let pause = self.pause();
        self.trips = self.trips.saturating_add(1);
        self.until = Some(now + pause);
        announce
    }

    fn ok(&mut self) {
        *self = Self::new();
    }

    fn paused(&self, now: Instant) -> bool {
        self.until.is_some_and(|t| now < t)
    }
}

/// 熔断作用域。全局只留给「连 base 都写不进」这类挂载/权限级故障；
/// 单个子组不可用只停这个组，不能让一个包的 `NoDir` 把其他包的绑定一起停掉
#[derive(Clone, PartialEq, Eq, Hash)]
enum Scope {
    Global,
    Group(String),
}

/// 组名取路径最后一段。`dir` 是相对 base 的目录名（`4-6`、`top-app`）
fn group_name(dir: &str) -> Option<String> {
    let name = dir.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    (!name.is_empty()).then(|| name.to_string())
}

fn scope_of(f: CpusetFail, dir: &str) -> Option<Scope> {
    match f {
        // 单线程与目标组无交集：一条线程的问题，不算通道故障（维持原判）
        CpusetFail::Target(_) => None,
        // 连 base 都写不进 = 挂载或权限级，整条 cpuset 通道都该停
        CpusetFail::Base(_) => Some(Scope::Global),
        CpusetFail::NoDir => match group_name(dir) {
            Some(name) => Some(Scope::Group(name)),
            None => Some(Scope::Global),
        },
    }
}

struct Breakers {
    global: Breaker,
    groups: HashMap<String, Breaker>,
}

impl Breakers {
    fn new() -> Self {
        Self {
            global: Breaker::new(),
            groups: HashMap::new(),
        }
    }
}

static BREAKERS: Mutex<Option<Breakers>> = Mutex::new(None);

fn with_breakers<R>(f: impl FnOnce(&mut Breakers) -> R) -> R {
    let mut guard = lock_ignore_poison(&BREAKERS);
    f(guard.get_or_insert_with(Breakers::new))
}

/// 该目录此刻能否写组。组级优先，组通过再问全局
fn cpuset_gate(dir: &str) -> bool {
    let now = Instant::now();
    with_breakers(|b| {
        if let Some(name) = group_name(dir)
            && let Some(g) = b.groups.get_mut(&name)
            && !g.gate(now)
        {
            return false;
        }
        b.global.gate(now)
    })
}

/// 这一组写成功了：组级熔断立即解除。**必须带 dir**，否则组级永远不会恢复
fn cpuset_ok(dir: &str) {
    with_breakers(|b| {
        if let Some(name) = group_name(dir) {
            b.groups.remove(&name);
        }
        b.global.ok();
    })
}

fn cpuset_failed(f: CpusetFail, dir: &str) {
    let Some(scope) = scope_of(f, dir) else { return };
    let now = Instant::now();
    let (announce, pause) = with_breakers(|b| match &scope {
        Scope::Global => (b.global.failed(now), b.global.pause()),
        Scope::Group(name) => {
            let g = b.groups.entry(name.clone()).or_insert_with(Breaker::new);
            (g.failed(now), g.pause())
        }
    });
    if announce {
        let scope_text = match &scope {
            Scope::Global => String::new(),
            Scope::Group(name) => format!("组 {name} "),
        };
        diag::note_cpuset_tripped(f.errno(), CPUSET_TRIP_FAILS, pause, &scope_text);
    }
}

/// 全局熔断是否暂停中（挂载/权限级）。供摘要说明「没在重试」而不是「没失败」
pub fn cpuset_paused() -> bool {
    with_breakers(|b| b.global.paused(Instant::now()))
}

/// 正在暂停的组（组名、剩余秒数），按名字排序。给摘要行与面板用
pub fn paused_groups() -> Vec<(String, u64)> {
    let now = Instant::now();
    with_breakers(|b| {
        let mut v: Vec<(String, u64)> = b
            .groups
            .iter()
            .filter_map(|(name, g)| {
                let until = g.until?;
                (until > now).then(|| (name.clone(), until.duration_since(now).as_secs()))
            })
            .collect();
        v.sort_by(|a, b| a.0.cmp(&b.0));
        v
    })
}

/// 写进去又被裁掉的线程。这类线程每轮都会「读回不一致 → 再写 → 还是不一致」，
/// 几百个线程反复迁移会持续打断正在跑渲染的核，是 S7 之外最大的抖动源。
/// 对它们暂停重绑，保留内核当前值，等 cpuset 侧修好或线程重建
/// 「写进去也被裁」的暂停阶梯（秒）。
///
/// 一次 `Trimmed` 可能只是核刚好下电一瞬间，直接停 5 分钟会把游戏里最痛的
/// 那一下钉死：大核下电 → 写不进 → 30 秒后重试，而不是 300 秒后。
/// 同目标连续命中才升级，目标一变就从头算
pub(crate) const STUCK_BACKOFF: [u64; 3] = [30, 120, 300];
const STUCK_CAP: usize = 2048;

/// 暂停记录：到期时刻 + 当时的目标集合 + 连续命中次数。
///
/// 只按 tid 记的话，用户把规则从「写不进的 4-6」改成「写得到的 4-5」之后，
/// 新目标明明能生效，这条线程却还要在暂停期里被跳过——期间被系统改写也不会
/// 纠正。目标一变就作废，是最基本的失效条件；「回读是否仍是目标的真子集」
/// 由调用方结合当前状态判断，见 `stuck_holds`
#[derive(Clone)]
struct StuckRec {
    until: Instant,
    cpus: CpuSet,
    hits: u8,
    /// 落退避时线程所在的组（形如 `/top-app`）。桶变更只该放开这个桶的
    /// 记录，不能因为一次 `top-app` 的 cpus 重写就把 background 的阶梯清掉
    bucket: String,
    /// 落退避时的线程身份。号复用后新线程不该继承旧线程的阶梯；
    /// 落记录那一刻读不到身份就存 `None`，只按时间判据
    identity: Option<crate::lifecycle::TaskIdentity>,
}

static STUCK: Mutex<Option<std::collections::HashMap<i32, StuckRec>>> = Mutex::new(None);

/// 暂停期是否还该生效。
///
/// 不只看时间：`Trimmed`（回读是目标的真子集）才是「写进去被裁」这个结论的
/// 前提。回读变成别的集合，说明线程被改走、或者组已经放宽，前提没了，
/// 必须立刻重试——否则退避期就成了「放任被改写」的窗口
fn stuck_holds(curr: Option<&CpuSet>, target: &CpuSet) -> bool {
    curr.is_some_and(|a| a.count() > 0 && a != target && a.subset_of(target))
}

fn stuck_hit(tid: i32, target: &CpuSet) -> bool {
    let mut guard = lock_ignore_poison(&STUCK);
    let Some(map) = guard.as_mut() else {
        return false;
    };
    let Some(rec) = map.get(&tid) else {
        return false;
    };
    // 号被复用：旧线程「写不进」的结论对新线程不成立
    if let Some(id) = rec.identity
        && !crate::lifecycle::identity_of(tid).is_some_and(|n| n.same_thread(&id))
    {
        map.remove(&tid);
        return false;
    }
    if rec.cpus != *target {
        // 目标变了：上次「写不进」的结论对新目标不成立
        map.remove(&tid);
        return false;
    }
    let hold = Instant::now() < rec.until;
    if !hold {
        map.remove(&tid);
    }
    hold
}

fn stuck_mark(tid: i32, target: &CpuSet) {
    let mut guard = lock_ignore_poison(&STUCK);
    let map = guard.get_or_insert_with(std::collections::HashMap::new);
    if map.len() >= STUCK_CAP {
        let now = Instant::now();
        map.retain(|_, r| r.until > now);
    }
    let identity = crate::lifecycle::identity_of(tid);
    let hits = map
        .get(&tid)
        .filter(|r| r.cpus == *target)
        .map(|r| r.hits.saturating_add(1))
        .unwrap_or(1);
    let step = (hits.saturating_sub(1) as usize).min(STUCK_BACKOFF.len() - 1);
    let bucket = crate::cpuset::thread_cgroup(tid).unwrap_or_default();
    map.insert(
        tid,
        StuckRec {
            until: Instant::now() + Duration::from_secs(STUCK_BACKOFF[step]),
            cpus: *target,
            hits,
            bucket,
            identity,
        },
    );
}

/// 当前状态已经不属于「被裁」：撤掉暂停，让这一轮照常重试
fn stuck_clear(tid: i32) {
    if let Ok(mut g) = STUCK.lock()
        && let Some(map) = g.as_mut()
    {
        map.remove(&tid);
    }
}

/// 生效集合变了（热插拔、组被重配、目录重建）：所有「写不进」的判断都是
/// 按旧集合得出的，整表作废比逐条推导可靠
pub(crate) fn reset_stuck() {
    if let Ok(mut g) = STUCK.lock() {
        *g = None;
    }
}

/// 只让「目标与该区域相交」的退避失效。
///
/// 桶的 `cpus` 变了时，只有被这个桶限制过的线程才有理由重新试一次。整表清
/// 会把别的桶攒下的退避一起丢掉——真机上桶核集合 1.2 秒改一次，退避阶梯
/// 被抹平后，那些「确实写不进去」的线程就变成了每轮空转。
///
/// 判据用交集而不是组路径：退避记录里没有组路径，而「目标与桶有交集」是
/// 必要条件（目标被这个桶裁过，交集必然非空）。代价是可能多清几条不相干
/// 的记录，多试一次的代价远小于漏清后 5 分钟不动。
pub(crate) fn reset_stuck_in(bucket: &str, area: &CpuSet) {
    if area.count() == 0 {
        return;
    }
    let prefix = bucket.trim_end_matches('/');
    if let Ok(mut g) = STUCK.lock()
        && let Some(m) = g.as_mut()
    {
        m.retain(|_, r| {
            // 只放行「就在这个桶里」的线程：别的桶被改不该动它的阶梯
            let in_bucket = prefix.is_empty() || r.bucket.starts_with(prefix);
            let mut inter = r.cpus;
            inter.and(area);
            !(in_bucket && inter.count() > 0)
        });
    }
}

/// 不分桶的旧入口，保留给「全局热插拔」这类真全局事件
#[allow(dead_code)] // 测试与全局事件用；桶事件走 reset_stuck_in
pub(crate) fn reset_stuck_touching(area: &CpuSet) {
    reset_stuck_in("", area);
}

/// 被暂停重绑的线程数，Web 诊断展示用
pub fn stuck_count() -> usize {
    let guard = lock_ignore_poison(&STUCK);
    let now = Instant::now();
    guard
        .as_ref()
        .map(|m| m.values().filter(|r| r.until > now).count())
        .unwrap_or(0)
}

/// 判断子目录是否就绪，未就绪则创建一次；base cpuset 由 init_cpu_topo 负责，不在此重建
fn dir_ready(dir: &str, topo: &CpuTopology) -> bool {
    if dir.is_empty() {
        return true;
    }
    let mut guard = lock_ignore_poison(&READY_DIRS);
    let ready = guard.get_or_insert_with(HashSet::new);
    if ready.contains(dir) {
        return true;
    }
    let path = format!("{}/{}", base_cpuset(), dir);
    if create_cpuset_dir(&path, dir, &topo.mems_str) {
        ready.insert(dir.to_string());
        true
    } else {
        false
    }
}

/// 目录被外部删除后失效缓存，下次事件重建
fn dir_invalidate(dir: &str) {
    if dir.is_empty() {
        return;
    }
    let mut guard = lock_ignore_poison(&READY_DIRS);
    if let Some(ready) = guard.as_mut() {
        ready.remove(dir);
    }
}

/// base cpuset 改名后旧路径全部失效
pub fn reset_cpuset_dir_cache() {
    let mut guard = lock_ignore_poison(&READY_DIRS);
    if let Some(ready) = guard.as_mut() {
        ready.clear();
    }
}

/// 线程当前所在的 cpuset 目录（绝对路径）。cgroup 里记录的是相对层级根的路径，
/// Android 把 cpuset 层级挂在 `/dev/cpuset`，所以 `/background` 要补前缀
fn cgroup_dir(tid: i32) -> Option<String> {
    // 线程同时属于多个子系统，每行一个；512 字节在层数多时会截断
    let mut buf = [0u8; 1024];
    let bytes = read_proc_file(tid, "cgroup", &mut buf)?;
    let s = std::str::from_utf8(bytes).ok()?;
    for line in s.lines() {
        let mut it = line.splitn(3, ':');
        let _ = it.next()?;
        let ctrl = it.next()?;
        let path = it.next()?.trim();
        if !ctrl.split(',').any(|c| c == "cpuset") {
            continue;
        }
        if path == "/" || path.is_empty() {
            return Some("/dev/cpuset".to_string());
        }
        return Some(if path.starts_with("/dev/cpuset/") {
            path.to_string()
        } else {
            format!("/dev/cpuset{}", path)
        });
    }
    None
}

/// 把 tid 挂到 cpuset 子目录，目录缺失时重建一次（外部删除兜底）。
/// 失败原因必须带出去：cpuset 写不进去时只剩 sched_setaffinity 兜底，
/// 这往往就是「有时绑得住、有时绑不住」的那一半
fn write_task(dir: &str, tid: i32, topo: &CpuTopology) -> Result<(), CpusetFail> {
    let base = base_cpuset();
    let path = if dir.is_empty() {
        format!("{}/tasks", base)
    } else {
        format!("{}/{}/tasks", base, dir)
    };
    // 必须一次性写完整数字：带换行会被内核当成两段，第二段（只有 `\n`）
    // 直接被判 EINVAL，于是「已经迁进去了」被读成「EINVAL 失败」
    let append = |p: &str| crate::cpuset::attach_task(p, tid);
    let errno = |e: std::io::Error| e.raw_os_error().unwrap_or(0);

    // base 目录由 init_cpu_topo 负责，这里只追加 tasks
    if dir.is_empty() {
        return append(&path).map_err(|e| CpusetFail::Base(errno(e)));
    }
    if !dir_ready(dir, topo) {
        // 建不出目录（只读/权限），按原行为仅靠 sched_setaffinity
        return Err(CpusetFail::NoDir);
    }
    let first = match append(&path) {
        Ok(()) => return Ok(()),
        Err(e) => errno(e),
    };
    // 目录被外部删除：先失效再重建一次，重建后补写
    if first == libc::ENOENT {
        dir_invalidate(dir);
        return if dir_ready(dir, topo) {
            append(&path).map_err(|e| CpusetFail::Target(errno(e)))
        } else {
            Err(CpusetFail::NoDir)
        };
    }
    // EINVAL 不是权限问题：内核 cpuset_can_attach 要求线程「当前允许的 CPU」
    // 与目标组的生效集合有交集，否则直接拒绝。线程被系统放在 background(0-3)、
    // 规则却要 4-6 时交集为空，写一万次都是 EINVAL。
    // 先写 base（全核，与任何线程都有交集，必然成功）把线程抬出来，
    // 第二次写目标组就有交集了。中间是毫秒级窗口，好过一直绑不上
    if first == libc::EINVAL {
        // 记一条「迁组」：用户看到线程从 4-6 跑到 0-3 会以为是别的模块抢归属，
        // 这条日志把因果说清楚（EINVAL 兜底：原组与目标组无交集）
        let from = cgroup_dir(tid)
            .map(|c| c.trim_start_matches("/sys/fs/cgroup").to_string())
            .unwrap_or_else(|| "未知".into());
        crate::diag::tag(
            "迁组",
            &format!("tid {} {} → {}（EINVAL 兜底：原组与目标无交集）", tid, from, dir),
        );
        // 连 base 都失败，说明问题在挂载或权限，与目标集合无关；
        // 这一区分决定了用户该改规则还是改模块安装方式
        // 先记下原组，目标组仍失败时要能原路退回
        let orig = cgroup_dir(tid);
        if append(&format!("{}/tasks", base)).is_err() {
            return Err(CpusetFail::Base(first));
        }
        return match append(&path) {
            Ok(()) => Ok(()),
            Err(e) => {
                // 抬到 base 之后目标组还是写不进去：必须把线程写回原组。
                // 否则它就一直留在全核 base 上，等于绕过系统对后台线程的限制，
                // 比「没绑上」更糟
                if let Some(o) = orig.filter(|o| *o != base) {
                    let _ = append(&format!("{}/tasks", o));
                }
                Err(CpusetFail::Target(errno(e)))
            }
        };
    }
    Err(CpusetFail::Target(first))
}

/// cpuset 写入失败的三种形态。它们的处理方式完全不同，混成一句
/// 「写入失败」等于什么都没说：
/// - `NoDir`：模块没权限建组，重试无用，只能改安装或 SELinux
/// - `Base`：连全核 base 都写不进去，是挂载/权限问题
/// - `Target`：base 成功而目标组仍拒绝，说明该组的生效集合为空，
///   或与线程原组无交集——改规则或迁出原组才有出路
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum CpusetFail {
    NoDir,
    Base(i32),
    Target(i32),
}

impl CpusetFail {
    pub(crate) fn errno(self) -> Option<i32> {
        match self {
            CpusetFail::NoDir => None,
            CpusetFail::Base(e) | CpusetFail::Target(e) => Some(e),
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            CpusetFail::NoDir => "目录未建成（权限或只读挂载）",
            CpusetFail::Base(_) => "连 base 全核都写不进去（挂载或权限）",
            // 只有 EINVAL 才会先写 base 再写目标。ESRCH 是线程在两次写之间退出了，
            // 一次组都没写过，沿用「已抬到 base」会把人引去查 cpuset 配置
            CpusetFail::Target(e) if e == libc::ESRCH => "线程已退出，cpuset 未做任何迁移",
            CpusetFail::Target(_) => "已抬到 base 组，目标组仍拒绝（生效集合为空或与原组无交集）",
        }
    }
}

/// 失败原因的分类。日志里给 `errno 22` 没有意义，读者要的是「哪一类失败」：
/// 线程没了、组目录不在、权限不够、集合非法、还是写了但没生效
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ApplyErrorKind {
    /// 线程已经不在。`affinity_apply` 里 ESRCH 直接转成 `Gone`（要清缓存），
    /// 这个分类留给读回或上层判定的「线程消失」，两者处理方向不同
    ThreadGone,
    /// ENOENT：目标组目录不存在（组被删或挂载丢失）
    PathMissing,
    /// EPERM / EACCES：没有写权限
    PermissionDenied,
    /// EINVAL：掩码非法，或与当前有效集无交集（热插拔、组刚收紧）
    InvalidCpuSet,
    /// 内核返回成功但读回不一致：被 cgroup 裁掉或写进了不可调度的核
    ReadbackMismatch,
    /// 其余
    Other,
}

impl ApplyErrorKind {
    fn from_errno(errno: i32) -> Self {
        match errno {
            libc::ESRCH => Self::ThreadGone,
            libc::ENOENT => Self::PathMissing,
            libc::EPERM | libc::EACCES => Self::PermissionDenied,
            libc::EINVAL => Self::InvalidCpuSet,
            _ => Self::Other,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::ThreadGone => "线程已退出",
            Self::PathMissing => "组目录不存在",
            Self::PermissionDenied => "没有写权限",
            Self::InvalidCpuSet => "集合非法或与有效集无交集",
            Self::ReadbackMismatch => "写入成功但未生效",
            Self::Other => "其他错误",
        }
    }
}

/// 亲和性写入结果。必须把「线程已退出」和「设置失败」分开：
/// 前者要清理状态，后者必须保留旧状态，绝不能当成迁移成功
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AffinityOutcome {
    /// 内核已接受该集合，或线程本来就在目标集合上（短路）
    Set,
    /// ESRCH：线程已退出，调用方应清理缓存与调度状态
    Gone,
    /// 上一轮已证明「写进去也会被裁」，本轮按暂停期没有发起写入。
    ///
    /// 必须与 `Set` 分开：此刻线程**不在**目标集合上。早先这条路径返回
    /// `(Set, false)`，周期校验据此计进「当前一致」，总账里的「一致」
    /// 于是比实际高——用户看到的是虚假的健康，而线程其实跑在别处
    Stuck,
    /// 写入失败，附带分类。调用方按分类决定是退避、清缓存还是留给下一轮
    Failed(ApplyErrorKind),
}

/// 写入原因。诊断需要把「规则重扫」「定期校验」「S7 迁移」分开计数，
/// 否则 once 一个失败，根本不知道是哪条路径在写
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ApplyReason {
    Rule,
    Sync,
    Sched,
}

/// 回读与目标的三种关系。`sched_setaffinity` 返回 0 只代表内核接受了参数，
/// 最终生效集合还要和 cpuset 的 `effective_cpus`、`cpu_active_mask` 求交：
///
/// - `Exact`：完全一致，按目标维持；
/// - `Trimmed`：回读是目标的真子集。这是合法裁剪（组只能跑这几核、核被
///   hotplug 下电），不是失败——按目标维持会每轮重写、每轮被裁一次；
/// - `Stray`：与目标无关的集合，说明写入没生效或被别人改走，必须报失败
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Readback {
    Exact,
    Trimmed,
    Stray,
}

/// 分类必须放在一处：S7 与周期校验各自解释一次「回读不一致」，
/// 结果就是一边当失败、一边当成功
pub fn classify_readback(target: &CpuSet, actual: &CpuSet) -> Readback {
    if actual == target {
        Readback::Exact
    } else if actual.count() > 0 && actual.subset_of(target) {
        Readback::Trimmed
    } else {
        Readback::Stray
    }
}

/// 一次「写入 + 回读」的完整结果。`readback` 为 `None` 表示没做成校验
/// （写入失败，或线程在读回前退出），调用方不能再拿 `Set` 当「确认生效」
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ApplyReport {
    pub outcome: AffinityOutcome,
    pub wrote: bool,
    pub readback: Option<Readback>,
    /// 回读到的实际集合，`Trimmed` 时就是内核接受的子集
    pub actual: Option<CpuSet>,
}

impl ApplyReport {
    /// 完全没写成：结果里不放任何可能被误读成「已生效」的字段
    pub fn failed(outcome: AffinityOutcome) -> Self {
        Self {
            outcome,
            wrote: false,
            readback: None,
            actual: None,
        }
    }
}

/// 统一的写入验证层：写亲和性、回读、分类，一次说清「到底生效了没有」。
///
/// 只给需要确认结果的路径用（S7 迁移、规则重绑）。周期校验内部已经按
/// `Sync` 语义做过一次回读，不必再套一层
pub fn apply_and_verify(
    tid: i32,
    cpus: &CpuSet,
    cpuset_dir: Option<&str>,
    topo: &CpuTopology,
    reason: ApplyReason,
    comm: &str,
    verify_group: bool,
) -> ApplyReport {
    let (outcome, wrote) = affinity_apply(tid, cpus, cpuset_dir, topo, reason, comm, verify_group);
    if outcome != AffinityOutcome::Set {
        return ApplyReport {
            outcome,
            wrote,
            readback: None,
            actual: None,
        };
    }
    let Some(actual) = CpuSet::get_affinity(tid) else {
        // 写成功、读的时候线程已经没了：结果不可判定，调用方按未确认处理
        return ApplyReport {
            outcome,
            wrote,
            readback: None,
            actual: None,
        };
    };
    let readback = classify_readback(cpus, &actual);
    if readback == Readback::Trimmed {
        // 事件路径（降档翻转、规则变更）过去在这里直接记「被裁剪」，
        // 而周期同步路径同样的物理事件记「组上限」——两条路径口径不一致，
        // 面板上就留下一条永远解释不清的「被裁剪 1」
        handle_trimmed(tid, comm, cpus, &actual, false);
    }
    ApplyReport {
        outcome,
        wrote,
        readback: Some(readback),
        actual: Some(actual),
    }
}

/// 写成功、但回读是目标的真子集时的统一处理。
///
/// 两条路径（周期同步的回读、事件写入后的 verify）过去各写一套，同一种
/// 物理事件被记成「组上限」或「被裁剪」，面板上于是长期挂一条无法解释的
/// 「被裁剪 1」。这里统一：
///
/// - 回读正好是所在组上限：不是失败，记「组上限」，下一轮按新组规划；
/// - 组允许完整目标、回读却是子集：内核没有裁，是上一轮写窄的残留
///   （或别人写的）。当场按目标重写一次，成功记「已写宽」；
/// - 重写失败或读不到组：才落退避与「被裁剪」。
fn handle_trimmed(tid: i32, comm: &str, want: &CpuSet, after: &CpuSet, may_backoff: bool) {
    match diag::note_group_cap(tid, comm, want, after) {
        // 组上限：内核按组求交，再写也不会变，不记故障
        diag::CapVerdict::Cap { .. } => {}
        diag::CapVerdict::Unknown => {}
        diag::CapVerdict::NotCap { ctx } => {
            // 组允许完整目标 → 不是组裁的，重写一次就能恢复
            let wrote = after.subset_of(want) && want.set_affinity(tid).is_ok();
            if wrote {
                let first = CpuSet::get_affinity(tid);
                if first.is_some_and(|now| now == *want) {
                    diag::note_widen_residual(tid, comm, want, after);
                    return;
                }
                // 刚写完、回读不是目标，紧接着再读一次却是另一个集合：
                // 两个瞬间给出两个答案，说明有组件和我们同时写这条线程。
                // 这不是「组裁小」，落进「被裁剪」会让人以为内核在收窄；
                // 也不能落退避——退避 30 秒等于把线程拱手让给它
                if let Some(a) = first
                    && let Some(b) = CpuSet::get_affinity(tid)
                    && a != b
                {
                    diag::note_ineffective_race(tid, comm, want, &a, &b);
                    return;
                }
            }
            if may_backoff {
                stuck_mark(tid, want);
            }
            diag::note_ineffective(tid, comm, want, after, ctx.as_ref());
        }
    }
}

/// 对单线程应用亲和性。cpuset 目录只是辅助手段，成败以内核返回为准。
/// 返回 `(结果, 是否真的写入)`：短路的「已一致」不算写入，
/// 定期校验可以据此判断线程是否被外部改写
///
/// `verify_group` 只在「首次绑定 / 目标变更」时为真：掩码已经一致但线程不在
/// 自己的 cpuset 组里时，仍然要补写一次组归属。稳态传 `false`，不做任何
/// 额外读取——每轮都校验等于把省下来的 open 又还回去
pub fn affinity_apply(
    tid: i32,
    cpus: &CpuSet,
    cpuset_dir: Option<&str>,
    topo: &CpuTopology,
    reason: ApplyReason,
    comm: &str,
    verify_group: bool,
) -> (AffinityOutcome, bool) {
    // 当前亲和只读一次：暂停判据和「已一致」短路都要用，分开读就是两次
    // sched_getaffinity，而这条路径每秒要跑几百次
    let curr_now = CpuSet::get_affinity(tid);
    // 上一轮已经证明「写进去也会被裁」，这一轮别再动它：
    // 反复迁移只会把线程在簇之间踢来踢去。
    // 但暂停只对同一类失败有效：回读已经不是目标的子集，说明线程被改走、
    // 或者组放宽了，前提没了，必须立刻重试
    if reason == ApplyReason::Sync && stuck_hit(tid, cpus) {
        if stuck_holds(curr_now.as_ref(), cpus) {
            diag::note_stuck();
            // 不能报 Set：调用方会把它算成「此刻已经一致」，而线程实际在别处
            return (AffinityOutcome::Stuck, false);
        }
        stuck_clear(tid);
    }
    // sched_getaffinity 短路，已符合目标零开销返回。
    // 但「掩码对」不等于「接管成功」：线程可能仍在 top-app，系统下一次状态
    // 变化就会把亲和性收敛回组允许集合。verify_group 为真时补一次组归属
    let mut mask_same = false;
    // 写前读到与目标不一致：本次若写宽成功，就把它记成「其中已写宽」，
    // 否则「写前不一致 N」会与同一行的「一致 N」自相矛盾
    let mut pre_drift = false;
    if let Some(curr) = curr_now.as_ref() {
        if *curr == *cpus {
            if !verify_group {
                diag::note(reason, &AffinityOutcome::Set, false);
                return (AffinityOutcome::Set, false);
            }
            mask_same = true;
        } else if reason == ApplyReason::Sync {
            // 只有真的不一致才叫漂移：补组时掩码本来是对的，
            // 记成漂移会让人以为系统在改写
            // 返回值 = 这次有没有真的计入「写前不一致」：被组上限/桶重设
            // 吃掉的那些不能算，否则同一行会出现「其中已写宽 30 > 总数 29」
            pre_drift = diag::note_drift(tid, comm, cpus, curr);
        }
    }
    // None 表示这条路径明确不碰 cpuset（S7 迁移）。cgroup 迁移比
    // sched_setaffinity 重得多，每次动态迁移都做一遍只会放大抖动
    let mut group_written = false;
    if topo.cpuset_enabled
        && let Some(dir) = cpuset_dir
        && cpuset_gate(dir)
    {
        match write_task(dir, tid, topo) {
            Ok(()) => {
                cpuset_ok(dir);
                group_written = true;
                // 只有真的写进去了才报「已补写」：写组失败会走下面的
                // note_cpuset_failure，两句话不能同时出现
                if mask_same {
                    diag::note_group_fix(tid, dir, comm);
                }
            }
            Err(f) => {
                diag::note_cpuset_failure(tid, if dir.is_empty() { "<base>" } else { dir }, f);
                // 只有全局性失败才计入熔断。`Target(EINVAL)` 是单个线程与目标组
                // 无交集（规则要 4-6、线程被压在 0-3），几十个线程各撞一次就把
                // 整条 cpuset 通道停 2 分钟，是明显的误伤
                if !matches!(f, CpusetFail::Target(_)) {
                    cpuset_failed(f, dir);
                }
            }
        }
    }
    // 迁组时内核会把亲和性收敛到新组允许的集合。若收敛后仍等于目标
    // （组比目标宽），不必再写一次：这次只算了补组，不该计成「改写」
    if mask_same && CpuSet::get_affinity(tid).is_some_and(|now| now == *cpus) {
        // 这次调用仍然要进统计：否则「补组」在总账里完全看不见。
        // `wrote` 传 false——亲和性没写，写的只是组归属，已单独计入 `group_fix`
        diag::note(reason, &AffinityOutcome::Set, false);
        return (AffinityOutcome::Set, group_written);
    }
    match cpus.set_affinity(tid) {
        Ok(()) => {
            diag::note(reason, &AffinityOutcome::Set, true);
            // 定期校验必须回读确认：内核返回 0 不代表生效，cpuset 会把
            // 写入的集合和 effective_cpus 求交，交集不足时下一次读回还是旧值
            //
            // 两种「不一致」的处理必须分开，否则会用一个错误掩盖另一个：
            // - Trimmed：目标里有核不在生效集合里（组裁剪、大簇下电）。
            //   再写一万次结果都一样，记下来停 5 分钟，别每轮空转
            // - Stray：回读的是完全另一个集合。这不是「写不进」，是别人
            //   改的（taskset、LKT/Uperf、厂商调度）。停 5 分钟等于放任
            //   线程被改走五分钟，下一轮必须重试
            if reason == ApplyReason::Sync
                && let Some(after) = CpuSet::get_affinity(tid)
            {
                match classify_readback(cpus, &after) {
                    Readback::Exact => {
                        if pre_drift {
                            diag::note_widen_done();
                        }
                    }
                    Readback::Trimmed => {
                        handle_trimmed(tid, comm, cpus, &after, true);
                    }
                    // 回读与目标互不包含：这不是「被裁小」，是线程被挪到了
                    // 另一个簇。记进 ineffective 会让「被裁剪」与「被挪簇」
                    // 两个数互相污染
                    Readback::Stray => diag::note_shifted_post(tid, comm, cpus, &after),
                }
            }
            (AffinityOutcome::Set, true)
        }
        Err(e) => {
            let errno = e.raw_os_error().unwrap_or(0);
            let kind = ApplyErrorKind::from_errno(errno);
            if kind == ApplyErrorKind::ThreadGone {
                diag::note(reason, &AffinityOutcome::Gone, false);
                return (AffinityOutcome::Gone, false);
            }
            // EINVAL 多半是热插拔或组刚收紧，而生效集合缓存还是 5 秒前的旧值。
            // 当场作废缓存，下一轮按新值重算——不作废就要等 TTL 过期再等一个
            // 校验周期，恢复窗口接近 11 秒
            if kind == ApplyErrorKind::InvalidCpuSet {
                crate::cpuset::invalidate_effective_of(tid);
                // 规划到写入之间，系统可能已经把这条线程搬进了另一个 cpuset
                // 组（前后台切换、厂商 HAL 批量改写整批线程）。目标与新组无
                // 交集时，重试多少次都是 EINVAL；而按新组重算一次当场就能写
                // 成功——否则线程要在系统给的集合上待一整轮，面板还留一条
                // 「失败 / 无效参数」等用户去查配置。
                //
                // S7 迁移不走这条：它的落点记在另一本账里，这里改写成组集合
                // 后 `apply_and_verify` 会把回读判成 Stray（不在 S7 目标内），
                // 落点反而记不上；交回下一轮重新决策更干净
                if reason != ApplyReason::Sched {
                    // 四态分开：收窄并写成功 / 组仍宽 / 组与目标不相交 /
                    // 组读不到。后三种都落「失败」，但修法完全不同，
                    // 所以放弃时必须留一条与结论同源的证据
                    match crate::cpuset::retarget_to_group(tid, cpus) {
                        crate::cpuset::Retarget::Fixed(fix) if fix.set_affinity(tid).is_ok() => {
                            diag::note(reason, &AffinityOutcome::Set, true);
                            diag::note_group_retarget(tid, comm, cpus, &fix);
                            return (AffinityOutcome::Set, true);
                        }
                        other => diag::note_retarget_giveup(tid, comm, cpus, other),
                    }
                }
            }
            diag::note(reason, &AffinityOutcome::Failed(kind), false);
            diag::note_failure(tid, comm, cpus, errno);
            (AffinityOutcome::Failed(kind), false)
        }
    }
}

/// 遍历 /proc 匹配目标进程，返回 匹配数与总进程数。
/// 是否读线程名交给调用方用 `cfg.needs_comm` 判断，这里不再传旧的包级标记
pub(crate) fn proc_walk(
    cfg: &AppConfig,
    mut filter: impl FnMut(i32) -> bool,
    mut f: impl FnMut(i32, &str),
) -> (usize, i32) {
    let Some(entries) = fs::read_dir("/proc").ok() else {
        return (0, 0);
    };
    let mut count = 0;
    let mut total: i32 = 0;
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else {
            continue;
        };
        total += 1;
        if !filter(pid) {
            continue;
        }
        let Some(pkg) = read_cmdline(pid).or_else(|| tid_comm(pid)) else {
            continue;
        };
        if !cfg.pkgs.contains(&pkg) {
            continue;
        }
        // 名字可以自己改，属主不能。放在 here 而不是匹配函数里，
        // 是因为这条路径要拿 pid 才能校验
        if !pkg_owned(pid, &pkg) {
            continue;
        }
        f(pid, &pkg);
        count += 1;
    }
    (count, total)
}

/// 全量扫描专用：一趟 `/proc` 同时拿到 PID 集合与匹配进程。
///
/// 以前 `read_pid_set()` 与 `proc_walk()` 各遍历一次 `/proc`，同一批目录项
/// 读了两遍。进程数上千时多出来的 syscall 全落在全量对账这一秒里。
/// 这里借 `filter` 收集 pid：它在读 cmdline 之前对每个条目调用一次，
/// 正好是「这个 pid 存在」的完整集合
pub(crate) fn proc_walk_set(
    cfg: &AppConfig,
    mut f: impl FnMut(i32, &str),
) -> (usize, HashSet<i32>) {
    let mut pids = HashSet::new();
    let (count, _) = proc_walk(
        cfg,
        |pid| {
            pids.insert(pid);
            true
        },
        |pid, pkg| f(pid, pkg),
    );
    (count, pids)
}

#[cfg(test)]
mod tests {
    /// 熔断作用域隔离：一个组不可用不应停掉别的组；只有 Base 级才全局停
    #[test]
    fn breaker_scopes_isolate_groups() {
        *lock_ignore_poison(&BREAKERS) = None;
        for _ in 0..CPUSET_TRIP_FAILS {
            cpuset_failed(CpusetFail::NoDir, "4-6");
        }
        assert!(!cpuset_gate("4-6"), "失败组应暂停");
        assert!(cpuset_gate("0-3"), "其它组不受影响");
        assert!(!cpuset_paused(), "组级熔断不应升级为全局暂停");
        cpuset_ok("4-6");
        assert!(cpuset_gate("4-6"), "成功一次即解除该组");

        for _ in 0..CPUSET_TRIP_FAILS {
            cpuset_failed(CpusetFail::Base(libc::EACCES), "");
        }
        assert!(cpuset_paused(), "base 写不进 = 全局暂停");
        assert!(!cpuset_gate("0-3"), "全局暂停覆盖所有组");
        *lock_ignore_poison(&BREAKERS) = None;
    }

    use super::*;

    /// 内核 pid_max 上限 4194304，更大的 tid 必然不存在
    const GHOST: i32 = 2_000_000_000;

    fn self_tid() -> i32 {
        unsafe { libc::syscall(libc::SYS_gettid) as i32 }
    }

    /// 身份校验是加分项：判不了的情况必须放行，不能因为某个 ROM 目录布局不同
    /// 就把正常应用全部拒掉
    #[test]
    fn pkg_owned_fails_open_when_unknown() {
        let pid = std::process::id() as i32;
        // 测试进程是 root（uid < 10000），不参与包名校验
        assert!(proc_uid(pid).is_some());
        assert!(pkg_owned(pid, "com.example.anything"));
        // 不存在的 pid 读不到 uid，同样放行
        assert!(pkg_owned(GHOST, "com.example.anything"));
    }

    /// 已经符合目标集合时短路返回，不产生任何系统调用
    #[test]
    fn matching_set_short_circuits_to_set() {
        let topo = CpuTopology::empty();
        let tid = self_tid();
        let curr = CpuSet::get_affinity(tid).expect("读取自身亲和性失败");
        assert_eq!(
            affinity_apply(tid, &curr, None, &topo, ApplyReason::Rule, "", false).0,
            AffinityOutcome::Set
        );
    }

    /// EINVAL 等失败必须如实报告，不能被当成设置成功
    #[test]
    fn invalid_set_is_reported_as_failed() {
        let topo = CpuTopology::empty();
        let tid = self_tid();
        // 空集合对内核是非法参数（EINVAL），不会改变当前亲和性
        // 空集合对内核是非法参数，分类必须是 InvalidCpuSet：
        // 这一类会作废生效集合缓存，下一轮重算，不能被归到「其他」
        assert_eq!(
            affinity_apply(
                tid,
                &CpuSet::new(),
                None,
                &topo,
                ApplyReason::Rule,
                "",
                false
            )
            .0,
            AffinityOutcome::Failed(ApplyErrorKind::InvalidCpuSet)
        );
    }

    /// 熔断必须「第三次失败才播报、暂停期满半开、半开再失败不重复刷屏」
    #[test]
    fn breaker_trips_after_three_failures_and_recovers() {
        let mut b = Breaker::new();
        let t0 = Instant::now();
        assert!(b.gate(t0));
        assert!(!b.failed(t0));
        assert!(!b.failed(t0));
        assert!(b.failed(t0), "第三次失败才熔断并播报");
        assert!(!b.gate(t0));
        assert!(b.paused(t0));

        // 暂停期满放行一次试探
        let later = t0 + CPUSET_PAUSE + Duration::from_secs(1);
        assert!(b.gate(later));
        // 试探再失败：重新计时，但不重复播报同一条熔断日志
        assert!(!b.failed(later));
        assert!(b.paused(later));

        // 成功一次即彻底恢复
        b.ok();
        assert!(b.gate(later));
        assert!(!b.paused(later));
    }

    /// 线程已退出与设置失败要分开，前者要清状态
    #[test]
    fn vanished_thread_is_reported_as_gone() {
        let topo = CpuTopology::empty();
        let mut one = CpuSet::new();
        one.set(0);
        assert_eq!(
            affinity_apply(GHOST, &one, None, &topo, ApplyReason::Rule, "", false).0,
            AffinityOutcome::Gone
        );
    }

    fn set(spec: &str) -> CpuSet {
        crate::cpuset::parse_cpu_ranges(spec, None)
    }

    /// 三种回读关系不能混：合法裁剪既不是失败，也不能当成按目标生效
    #[test]
    fn readback_distinguishes_trim_from_mismatch() {
        assert_eq!(classify_readback(&set("4-7"), &set("4-7")), Readback::Exact);
        // cpuset 只能跑 4-5：内核接受了请求，但裁掉了够不到的核
        assert_eq!(
            classify_readback(&set("4-7"), &set("4-5")),
            Readback::Trimmed
        );
        // 被挪回小核：与目标无关，属于写入没生效
        assert_eq!(classify_readback(&set("4-7"), &set("0-3")), Readback::Stray);
        // 空集合不是「合法的子集」，是线程已无可运行核
        assert_eq!(
            classify_readback(&set("4-7"), &CpuSet::new()),
            Readback::Stray
        );
    }

    /// 写入验证层在目标就是当前集合时必须报 Exact，不能把短路当成没校验
    #[test]
    fn apply_and_verify_reports_exact_on_noop() {
        let topo = CpuTopology::empty();
        let tid = self_tid();
        let curr = CpuSet::get_affinity(tid).expect("读取自身亲和性失败");
        let rep = apply_and_verify(tid, &curr, None, &topo, ApplyReason::Sched, "", false);
        assert_eq!(rep.outcome, AffinityOutcome::Set);
        assert!(!rep.wrote);
        assert_eq!(rep.readback, Some(Readback::Exact));
        assert_eq!(rep.actual, Some(curr));
    }

    /// STUCK 是全局表，这两个用例都断言整表状态，并行跑会互相清掉
    static STUCK_LOCK: Mutex<()> = Mutex::new(());

    /// 距离暂停到期的剩余秒数，用于断言退避档位
    fn stuck_remaining(tid: i32) -> Option<u64> {
        let g = lock_ignore_poison(&STUCK);
        let m = g.as_ref()?;
        m.get(&tid)
            .map(|r| r.until.saturating_duration_since(Instant::now()).as_secs())
    }

    /// 暂停记录绑定目标集合：规则从「写不进的 4-6」改成「写得到的 4-5」后，
    /// 新目标必须立刻能过闸。只按 tid 记会让用户改完配置还要等满五分钟
    #[test]
    fn stuck_expires_when_target_changes() {
        let _g = lock_ignore_poison(&STUCK_LOCK);
        let tid = 990_001;
        let blocked = set("4-6");
        let fixed = set("4-5");
        stuck_mark(tid, &blocked);

        assert!(stuck_hit(tid, &blocked), "同一目标仍在暂停期内");
        assert!(!stuck_hit(tid, &fixed), "目标变了就该立刻放行");
        // 失效是一次性的：再查同一目标也不会恢复暂停
        assert!(!stuck_hit(tid, &blocked));

        // 目标没变时，暂停到期后同样放行
        stuck_mark(tid, &blocked);
        {
            let mut g = lock_ignore_poison(&STUCK);
            let m = g.as_mut().unwrap();
            m.insert(
                tid,
                StuckRec {
                    until: Instant::now() - Duration::from_secs(1),
                    cpus: blocked,
                    hits: 1,
                    bucket: "/top-app".to_string(),
                    identity: None,
                },
            );
        }
        assert!(!stuck_hit(tid, &blocked), "过期记录应被清掉");
    }

    /// 组上限变了（热插拔、目录重建）整表作废：所有「写不进」的结论
    /// 都是按旧生效集合得出的
    #[test]
    fn reset_stuck_clears_everything() {
        let _g = lock_ignore_poison(&STUCK_LOCK);
        let a = set("0-1");
        stuck_mark(990_002, &a);
        stuck_mark(990_003, &a);
        assert!(stuck_count() >= 2);
        reset_stuck();
        assert_eq!(stuck_count(), 0);
        assert!(!stuck_hit(990_002, &a));
    }

    /// 桶的 cpus 变了只该放开被这个桶限制过的线程。
    /// 整表清会让别的桶「确实写不进去」的线程也每轮重试，正是 5.2 要修的
    #[test]
    fn reset_stuck_touching_spares_unrelated() {
        let _g = lock_ignore_poison(&STUCK_LOCK);
        reset_stuck();
        stuck_mark(990_101, &set("0-3"));
        stuck_mark(990_102, &set("4-6"));
        reset_stuck_touching(&set("0-3"));
        assert!(
            stuck_hit(990_102, &set("4-6")),
            "目标在大核的退避不该被小核桶的变更清掉"
        );
        assert!(
            !stuck_hit(990_101, &set("0-3")),
            "目标落在这个桶里的退避必须立刻放开"
        );
        reset_stuck();
    }

    /// 空区域（桶读不到生效集合）不该变成「全清」：那是旧行为，等于没改
    #[test]
    fn reset_stuck_touching_ignores_empty_area() {
        let _g = lock_ignore_poison(&STUCK_LOCK);
        reset_stuck();
        stuck_mark(990_111, &set("0-3"));
        reset_stuck_touching(&CpuSet::new());
        assert!(stuck_hit(990_111, &set("0-3")));
    }

    /// 暂停只对「回读仍是目标的真子集」有效。
    ///
    /// 回读变成别的集合，说明线程被改走或组放宽了，前提没了，必须立刻重试；
    /// 否则退避期就成了「放任被改写」的窗口
    #[test]
    fn stuck_holds_only_while_still_trimmed() {
        let target = set("4-6");
        assert!(stuck_holds(Some(&set("4-5")), &target), "真子集才算同类裁剪");
        assert!(
            !stuck_holds(Some(&set("0-3")), &target),
            "被改走必须立刻重试"
        );
        assert!(
            !stuck_holds(Some(&set("4-7")), &target),
            "组放宽后必须重试"
        );
        assert!(!stuck_holds(Some(&set("")), &target), "空集不算裁剪");
        assert!(!stuck_holds(Some(&target), &target), "已一致不需要暂停");
        assert!(!stuck_holds(None, &target), "线程没了不该留着记录");
    }

    /// 连续命中才升级退避：第一次 30 秒，第三次封顶 300 秒；
    /// 目标一变命中次数归零
    #[test]
    fn stuck_backoff_escalates_only_on_same_target() {
        let _g = lock_ignore_poison(&STUCK_LOCK);
        let tid = 990_004;
        let a = set("4-6");
        let b = set("4-5");

        stuck_mark(tid, &a);
        let first = stuck_remaining(tid).unwrap();
        assert!(first <= 30, "首次退避不超过 30 秒，实际 {first} 秒");

        stuck_mark(tid, &a);
        let second = stuck_remaining(tid).unwrap();
        assert!(second > 30, "同目标第二次应升级，实际 {second} 秒");

        // 目标变了：命中次数重置，回到第一档
        stuck_mark(tid, &b);
        let reset = stuck_remaining(tid).unwrap();
        assert!(reset <= 30, "换目标后回到首档，实际 {reset} 秒");
        reset_stuck();
    }
}
