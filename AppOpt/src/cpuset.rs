use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::CString;
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::io::Write as _;

use std::sync::{Mutex, RwLock};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

pub const CPU_SETSIZE: usize = 1024;
pub const CPU_WORD_BITS: usize = 64;
pub const CPU_WORDS: usize = CPU_SETSIZE / CPU_WORD_BITS;

/// BASE_CPUSET 运行时路径，web 端可热更新，未设置时默认 /dev/cpuset/AppOpt
static BASE_CPUSET_PATH: RwLock<Option<String>> = RwLock::new(None);

pub const DEFAULT_CPUSET_NAME: &str = "AppOpt";

/// 校验 cpuset 目录名。名字直接拼进 `/dev/cpuset/<name>`，`/` 之外
/// `.` 与 `..` 同样危险：`.` 退化成根组（线程被迁进去就不再受系统分组约束），
/// `..` 让 base 变成 `/dev`，随后会在 `/dev` 下建 cpus/mems 与集合目录。
///
/// 命令行、配置文件、Web 接口、`set_base_cpuset` 共用这一个判据：以前各处
/// 各写一套，`-b .` 能过命令行的检查却在设置时被静默拒绝，结果单实例锁
/// 按 `.` 命名、实际操作的却是默认目录，两个进程可以同时管一个 cpuset
pub fn validate_cpuset_name(name: &str) -> Result<(), &'static str> {
    if name.is_empty() {
        return Err("目录名不能为空");
    }
    if name.len() >= 64 {
        return Err("目录名过长");
    }
    if name == "." || name == ".." {
        return Err("不能用 . 或 .. 作为目录名");
    }
    if name.contains('/') || name.contains("..") {
        return Err("目录名不能包含路径分隔符或 ..");
    }
    if name.bytes().any(|b| b <= b' ') {
        return Err("目录名不能包含空白或控制字符");
    }
    if is_system_group(name) {
        return Err("不能与 Android 系统 cpuset 组重名");
    }
    Ok(())
}

/// Android / 厂商内核里由系统自己管理的 cpuset 组。
///
/// 这些名字必须禁掉：`init_cpu_topo` 会对 `/dev/cpuset/<name>` 直接
/// `mkdir` + `chmod` + `chown` + 覆写 `cpus`/`mems`，撞上系统组就会把
/// Android 的前后台调度限制改成我们的样子，而且不可撤销。
/// 列表取 AOSP init.rc 里的标准组，加上几个常见厂商扩展
const SYSTEM_GROUPS: &[&str] = &[
    "top-app",
    "foreground",
    "background",
    "system-background",
    "restricted",
    "system",
    "root",
    "dex2oat",
    "camera-daemon",
    "foreground/rt",
    "nnapi-hal",
    "vendor",
];

fn is_system_group(name: &str) -> bool {
    SYSTEM_GROUPS.contains(&name)
}

/// 运行中改名请求。Web 线程不能直接改：`BASE_CPUSET_PATH` 一换，
/// 下一次释放就会用新名字判定组归属，旧组里的线程被当成「别人的组」，
/// 只还原亲和性不迁出，账本记录随后被删——线程永久留在旧 cpuset 里，
/// 而孤儿扫描以新 base 为入口，再也找不到它们。
/// 所以改名必须由主循环按「先释放、再切换」的顺序执行。
static PENDING_BASE: RwLock<Option<String>> = RwLock::new(None);

/// 请求把 base 切到 `name`，真正生效在主循环的配置重载分支
pub fn request_base_cpuset(name: &str) -> Result<(), &'static str> {
    validate_cpuset_name(name)?;
    if let Ok(mut g) = PENDING_BASE.write() {
        *g = Some(name.to_string());
    }
    Ok(())
}

/// 取走待切换的名字。返回 Some 时，调用方必须先释放旧组
pub fn take_pending_base() -> Option<String> {
    PENDING_BASE.write().ok().and_then(|mut g| g.take())
}

/// 设置 BASE_CPUSET 目录名。失败时返回原因，调用方必须停下来——
/// 静默回落到默认目录会让「锁名」和「实际路径」对不上
pub fn set_base_cpuset(name: &str) -> Result<(), &'static str> {
    validate_cpuset_name(name)?;
    *BASE_CPUSET_PATH.write().unwrap() = Some(format!("/dev/cpuset/{}", name));
    Ok(())
}

pub fn base_cpuset() -> String {
    BASE_CPUSET_PATH
        .read()
        .unwrap()
        .clone()
        .unwrap_or_else(|| "/dev/cpuset/AppOpt".to_string())
}

/// base 目录的最后一段，用来把「自己的组」和系统组分开
fn base_name() -> String {
    base_cpuset()
        .rsplit('/')
        .next()
        .unwrap_or("AppOpt")
        .to_string()
}

/// 线程所在的 cpuset 组。Android 在组配置变化时会把组内线程的亲和性
/// 强制收敛到组生效集合，这是「刚绑上又变回去」最主要的来源：
/// 不接管组，任何 sched_setaffinity 都会被下一次收敛覆盖
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub enum SysGroup {
    #[default]
    Unknown,
    /// AppOpt 自己建的组，系统不会碰
    Own,
    TopApp,
    Foreground,
    /// background / system-background / restricted：系统有意压在小核
    Background,
    Other,
}

impl SysGroup {
    pub fn label(self) -> &'static str {
        match self {
            SysGroup::Own => "AppOpt",
            SysGroup::TopApp => "top-app",
            SysGroup::Foreground => "foreground",
            SysGroup::Background => "后台组",
            SysGroup::Other => "其他组",
            SysGroup::Unknown => "未知",
        }
    }
}

/// 读线程所在 cpuset 组路径。cgroup v1 形如 `3:cpuset:/top-app`，
/// v2 形如 `0::/top-app`，两种都要认
pub fn thread_cgroup(tid: i32) -> Option<String> {
    let raw = fs::read_to_string(format!("/proc/{}/cgroup", tid)).ok()?;
    for line in raw.lines() {
        let mut it = line.splitn(3, ':');
        let _id = it.next()?;
        let ctrl = it.next()?;
        let path = it.next()?;
        // v2 的控制器列为空；v1 只有 cpuset 那一行才是我们要的
        if ctrl.is_empty() || ctrl.split(',').any(|c| c == "cpuset") {
            return Some(path.trim().to_string());
        }
    }
    None
}

/// 按组路径归类。只看第一段，子组（如 /foreground/bg）跟随父组语义
/// 读线程在 schedtune（挂载点 `/dev/stune`，控制器名 `schedtune`）层级里的组。
///
/// 这是判断前后台时唯一不会被我们夺走的信号：cpuset 组一旦被
/// `@group=own` 接管，名字就变成 `AppOpt/<集合>`，之后系统把应用切进切出
/// 都不会再改它；而 AMS 每次改前后台都会同步写 stune 组。
///
/// cgroup v2 把 cpuset 与 stune 合并成一个层级（控制器列为空），那时没有
/// 独立信号，返回 `None` 交给 `oom_score_adj` 兜底。
pub fn stune_group(tid: i32) -> Option<SysGroup> {
    let raw = fs::read_to_string(format!("/proc/{}/cgroup", tid)).ok()?;
    for line in raw.lines() {
        let mut it = line.splitn(3, ':');
        let _id = it.next()?;
        let ctrl = it.next()?;
        let path = it.next()?;
        if !ctrl.split(',').any(|c| c == "schedtune" || c == "stune") {
            continue;
        }
        return Some(classify_group(path.trim()));
    }
    None
}

pub fn classify_group(path: &str) -> SysGroup {
    let p = path.trim_matches('/');
    let base = base_name();
    if !base.is_empty() && (p == base || p.starts_with(&format!("{}/", base))) {
        return SysGroup::Own;
    }
    match p.split('/').next().unwrap_or("") {
        "top-app" => SysGroup::TopApp,
        "foreground" => SysGroup::Foreground,
        "background" | "system-background" | "restricted" => SysGroup::Background,
        "" => SysGroup::Unknown,
        _ => SysGroup::Other,
    }
}

/// 生效集合是从哪种途径拿到的。
///
/// 「读不到导出值」和「导出值为空」是两件事：前者靠父链求交兜底，后者是
/// 内核明确说「这组没有可运行核」。把来源写进启动行，排查时不用再猜这台
/// 机器走的是哪条路——真机上两种布局的差异会让同一份配置表现完全不同
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum EffectiveCpuSource {
    /// cgroup v1 导出：`cpuset.effective_cpus`
    CpusetEffectiveCpus,
    /// cgroup v2 导出：`cpuset.cpus.effective`
    CpusetCpusEffective,
    /// 少数厂商内核只导出不带前缀的 `effective_cpus`
    EffectiveCpus,
    /// 没有任何导出值，按父链 `cpus` 求交算出来
    FallbackCpus,
    /// 导出值读不到、父链也求不出来
    Unavailable,
}

impl EffectiveCpuSource {
    /// 日志里显示的名字。写成文件名而不是枚举名，读者能直接去目录里核对
    pub fn label(self) -> &'static str {
        match self {
            Self::CpusetEffectiveCpus => "cpuset.effective_cpus",
            Self::CpusetCpusEffective => "cpuset.cpus.effective",
            Self::EffectiveCpus => "effective_cpus",
            Self::FallbackCpus => "父链 cpus 求交",
            Self::Unavailable => "不可用",
        }
    }

    /// 是否来自内核导出。父链求交在「子组 cpus 超出父组」时结果一致，
    /// 但父组文件缺失或只读时可能算偏，日志里要能区分
    pub fn exported(self) -> bool {
        matches!(
            self,
            Self::CpusetEffectiveCpus | Self::CpusetCpusEffective | Self::EffectiveCpus
        )
    }
}

/// 探测顺序。`effective_cpus` 放最后：v2 没有这个文件，v1 也不会同时导出
/// 两个，放在后面只是多一次失败的 open，不会读错
const EFFECTIVE_FILES: [(&str, EffectiveCpuSource); 3] = [
    (
        "cpuset.effective_cpus",
        EffectiveCpuSource::CpusetEffectiveCpus,
    ),
    (
        "cpuset.cpus.effective",
        EffectiveCpuSource::CpusetCpusEffective,
    ),
    ("effective_cpus", EffectiveCpuSource::EffectiveCpus),
];

/// 读导出值并说明来源。空文件按「没导出」处理：v1 的空 effective 表示
/// 该组没有可运行核，让父链求交去给出同样的空结果，归因更准
pub fn read_effective_with_source(dir: &str) -> Option<(String, EffectiveCpuSource)> {
    for (name, src) in EFFECTIVE_FILES {
        if let Ok(s) = fs::read_to_string(format!("{}/{}", dir, name)) {
            let t = s.trim();
            if !t.is_empty() {
                return Some((t.to_string(), src));
            }
        }
    }
    None
}

/// 生效集合的文件名：v1 是 `cpuset.effective_cpus`，v2 是 `cpuset.cpus.effective`。
/// 只读其中一个会让现场信息永远是 `-`，而这一格恰好是判断「不可达」的关键
pub fn read_effective(dir: &str) -> Option<String> {
    read_effective_with_source(dir).map(|(v, _)| v)
}

/// 读一层的 CPU 集合，返回（内容，是否 v2 布局）。
/// 内容为空是有意义的：v2 的空 `cpuset.cpus` 表示「继承父级」，
/// v1 的空 `cpus` 表示「本组没有 CPU」，两者语义相反，不能混
fn read_cpus_file(dir: &str) -> Option<(String, bool)> {
    for (name, v2) in [("cpus", false), ("cpuset.cpus", true)] {
        if let Ok(s) = fs::read_to_string(format!("{}/{}", dir, name)) {
            return Some((s.trim().to_string(), v2));
        }
    }
    None
}

/// 按内核定义自己算生效集合：自身 `cpus` 与所有祖先 `cpus` 的交集。
///
/// 真机 2.3.7 的日志里 `effective` 恒为 `-`——部分 Android 内核不导出
/// `cpuset.effective_cpus`。于是「可达性」永远未知，「尊重系统分组」这条
/// 逻辑一次都没生效，`/background`(0-3) 的线程照样被硬写 4-6，
/// `+2599s` 之后每分钟 495 次 EINVAL 就是这么来的。
///
/// 交集是内核的定义本身，读不到导出值时按定义算，结果一致，也不依赖
/// 内核导出了哪些文件。
pub fn effective_by_walk(root: &str, path: &str) -> Option<String> {
    let mut levels: Vec<String> = vec![root.to_string()];
    let mut cur = root.to_string();
    for seg in path.trim_matches('/').split('/') {
        if seg.is_empty() {
            continue;
        }
        cur.push('/');
        cur.push_str(seg);
        levels.push(cur.clone());
    }
    let mut acc: Option<CpuSet> = None;
    let mut saw_any = false;
    for lv in &levels {
        // 这一层没有 cpus 文件（尚未建的组）就跳过，不当作空集
        let Some((raw, is_v2)) = read_cpus_file(lv) else {
            continue;
        };
        saw_any = true;
        if raw.is_empty() {
            if is_v2 {
                // v2 空值 = 继承父级
                continue;
            }
            // v1 空值 = 本组不可运行任何任务
            return Some(String::new());
        }
        let set = parse_cpu_ranges(&raw, None);
        acc = Some(match acc {
            Some(mut a) => {
                a.and(&set);
                a
            }
            None => set,
        });
    }
    if !saw_any {
        return None;
    }
    acc.map(|s| s.to_range_string())
}

/// `thread_cgroup` 的计数版，供绑核主路径使用。
///
/// 只为周期总账统计「一轮到底读了几次组归属」——这是判断要不要做 PID 级
/// 缓存的唯一依据。诊断路径仍走裸函数：那些读取由限流控制，按需触发，
/// 混进来会让读数失去意义
pub fn thread_cgroup_counted(tid: i32) -> Option<String> {
    crate::diag::note_group_read();
    thread_cgroup(tid)
}

/// 组路径（`/top-app` 这类）对应的生效集合。优先用内核导出值，
/// 读不到再按父链交集自己算
/// cpuset 挂载点 + 组路径 → 绝对目录。这是模块内**唯一**知道挂载点的地方：
/// 以前 `group_effective` 补了前缀、`note_bucket_cpus_changed` 没补，于是桶事件
/// 每次读 `/top-app/cpus` 都失败，去抖里 `cur` 恒为空、`changed` 恒真
pub fn group_dir(path: &str) -> String {
    format!("/dev/cpuset{}", path.trim_end_matches('/'))
}

pub fn group_effective(path: &str) -> Option<String> {
    debug_assert!(
        !crate::diag::sink_held(),
        "group_effective 读 cgroupfs，不应在 SINK 锁内调用"
    );
    let dir = group_dir(path);
    effective_at(&dir)
}

/// 任意 cpuset 目录（挂载点绝对路径）的生效集合。
///
/// 现场打印与组判定必须走同一个口子：一边只读导出文件、另一边按父链求交，
/// 同一个「现场」里就会出现「目标 effective=-，线程组却是 0-7」这种对不上的画面
pub fn effective_at(dir: &str) -> Option<String> {
    effective_at_with_source(dir).map(|(v, _)| v)
}

/// 同 `effective_at`，额外带回来源。父链求交成功但导出值缺失时，
/// 调用方需要知道这个结果不是内核给的，诊断里要写清
pub fn effective_at_with_source(dir: &str) -> Option<(String, EffectiveCpuSource)> {
    let d = dir.trim_end_matches('/');
    if let Some(v) = read_effective_with_source(d) {
        return Some(v);
    }
    effective_by_walk("/dev/cpuset", &cgroup_rel(d))
        .filter(|s| !s.is_empty())
        .map(|s| (s, EffectiveCpuSource::FallbackCpus))
}

/// 组目录自己的 `cpus` 原文，不做父链求交。
///
/// 生效集合是「所有祖先的交集」，用它无法区分「这一层就没写进去」和
/// 「祖先把它卡住了」。裁剪归因要把两个数都摆出来：用户看到
/// 「组 cpus=4-5、effective=4-5」就知道是组本身只有 4-5，而不是核坏了
pub fn group_cpus(dir: &str) -> Option<String> {
    read_cpus_file(dir.trim_end_matches('/')).map(|(s, _)| s)
}

/// 一次读齐一个组的两份数据（组 `cpus` + 生效集合，并带回生效集合的来源）。
///
/// 快照层只用这一个口子：组路径、`cpus`、`effective` 必须来自同一次采样，
/// 分两次读就会出现「路径是新的、生效集合是旧的」这种半新半旧的现场
pub fn read_group_files(path: &str) -> (Option<String>, Option<String>, bool) {
    let p = path.trim();
    if p.is_empty() || p == "-" {
        return (None, None, false);
    }
    let dir = format!("/dev/cpuset{}", p.trim_end_matches('/'));
    let exported = read_effective(&dir).is_some();
    (group_cpus(&dir), effective_at(&dir), exported)
}

/// 线程所在组的现场：组自己的 cpus、生效集合，以及生效集合是否来自内核导出。
///
/// 裁剪归因不能只给结论，必须给可核对的数字。真机上出现过日志说
/// 「差集来自组集合」，用户去翻组目录却发现 `cpus=0-7` 的情况——
/// 那时结论是错的，真正原因是 CPU 在 online 里却不可调度
pub fn group_evidence(path: &str) -> (Option<String>, Option<String>, bool) {
    debug_assert!(
        !crate::diag::sink_held(),
        "group_evidence 读 cgroupfs，不应在 SINK 锁内调用"
    );
    let p = path.trim();
    if p.is_empty() || p == "-" {
        return (None, None, false);
    }
    let dir = format!("/dev/cpuset{}", p.trim_end_matches('/'));
    let exported = read_effective(&dir).is_some();
    (group_cpus(&dir), effective_at(&dir), exported)
}

/// 当前在线的 CPU 集合（`/sys/devices/system/cpu/online`）。
///
/// 真机上「规则写 4-6、回读 4-5」不能只归因于 cpuset：这批设备连
/// `cpuset.effective_cpus` 都没导出，父链交集又是 0-7。真正的减法发生在
/// 内核把 `sched_setaffinity` 的掩码与 `cpu_active_mask` 求交——核被
/// hotplug 或 core_ctl 下电时，写进去的 bit 会静默消失。打印裁剪现场时
/// 必须带上这个值，否则读者只能把它当成配置错误
pub fn online_cpus() -> Option<CpuSet> {
    let s = fs::read_to_string("/sys/devices/system/cpu/online").ok()?;
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    Some(parse_cpu_ranges(t, None))
}

/// `isolcpus=` 隔离出去的核。它们仍显示 online、也仍在 cpuset 的
/// effective_cpus 里，但内核不会把普通任务放上去，`sched_setaffinity`
/// 写进去会被静默裁掉。真机日志里「核都在线、组也包含，却写不进去」
/// 多半是这一条，而不是 core_ctl 收核——后者下一轮会自己恢复，
/// 隔离核一辈子不恢复，两者的处置完全不同（改规则 vs 等）
pub fn isolated_cpus() -> Option<CpuSet> {
    let s = fs::read_to_string("/sys/devices/system/cpu/isolated").ok()?;
    Some(parse_cpu_ranges(s.trim(), None))
}

/// 生效集合的短时缓存。校验一轮要遍历几百个线程，同一组会被反复求交
/// （`/foreground` 上 172 个线程就是 344 次 open + 按父链求交）。
/// 组配置以秒级稳定，5 秒缓存既跟得上真实变更，也不会把这份开销摊到每个线程
#[allow(dead_code)] // 规划已改吃快照；缓存仍供 /api/diag 命中率统计与手动排查
const EFF_TTL: Duration = Duration::from_secs(5);
/// 硬容量上限。TTL 只保证「旧的不被读」，不保证表不会长：
/// 短时间内遍历到大量不同组路径时，过期项还没被清掉就会继续插入。
/// Android 的 cpuset 目录数量有限，128 条足够覆盖，超了就淘汰最早的一条
#[allow(dead_code)]
const EFF_CACHE_CAP: usize = 128;
/// 组路径 → (读取时刻, 生效集合)。`None` 表示读不到，同样缓存：
/// 读不到时按父链求交会连撞几次失败，没必要每个线程重来一遍
type EffCache = HashMap<String, (Instant, Option<String>)>;
static EFF_CACHE: RwLock<Option<EffCache>> = RwLock::new(None);
/// 命中/未命中计数。唯一用途是回答「5 秒 TTL 够不够」：命中率高说明
/// 大多数求交在窗口内复用，未命中率高就得怀疑线程在多个组之间被搬来搬去
static EFF_HIT: AtomicU64 = AtomicU64::new(0);
static EFF_MISS: AtomicU64 = AtomicU64::new(0);

/// 缓存运行数据。只在 `/api/diag` 里出现，不参与任何判定
pub struct EffCacheStat {
    pub hit: u64,
    pub miss: u64,
    pub size: usize,
}

pub fn eff_cache_stat() -> EffCacheStat {
    EffCacheStat {
        hit: EFF_HIT.load(Ordering::Relaxed),
        miss: EFF_MISS.load(Ordering::Relaxed),
        size: EFF_CACHE
            .read()
            .ok()
            .and_then(|g| g.as_ref().map(HashMap::len))
            .unwrap_or(0),
    }
}

/// 插入前的容量整理：先清过期，仍然满就淘汰最早写入的一条。
/// 这里不引入 LRU：缓存只有一百多条，线性扫一遍比维护链表便宜，
/// 也不会因为顺序字段写错而误淘汰刚写进去的热点
#[allow(dead_code)]
fn eff_make_room(m: &mut EffCache, now: Instant) {
    if m.len() < EFF_CACHE_CAP {
        return;
    }
    m.retain(|_, (at, _)| now.duration_since(*at) < EFF_TTL);
    // 过期项清完仍然满，就逐条淘汰最早写入的，直到留出一个空位。
    // 一次只淘汰一条是不够的：表可能已经超了很多，插入后仍然超限
    while m.len() >= EFF_CACHE_CAP {
        let Some(oldest) = m
            .iter()
            .min_by_key(|(_, (at, _))| *at)
            .map(|(k, _)| k.clone())
        else {
            break;
        };
        m.remove(&oldest);
    }
}

/// 强制直读一次并回填缓存（read-through）。规划路径必须走这条。
///
/// 只靠 5 秒 TTL 不够：系统桶改 `cpus` 后内核当轮就把组内线程的掩码按新
/// 集合重设，而缓存里可能还留着改之前的宽集合。作废与回填发生在两个线程上
/// 时尤其明显——主循环读完旧值、cgwatch 恰好插进来作废、主循环再把旧值写回，
/// 这条「新鲜的旧值」会存活整整一个 TTL。
///
/// 也不能「只在首次绑定或目标变更时直读」：那几轮线程的亲和性刚被系统改写，
/// `reuse` 判据（组为 Own 且回读等于上轮落点）恰好为假，正是最热的路径。
///
/// 每次都真读，但把结果写回缓存：同一轮里同组的其余线程仍然命中，
/// open 次数与原来同阶（每组每轮一次，而不是每线程一次）
#[allow(dead_code)]
pub fn group_effective_fresh(path: &str) -> Option<String> {
    let now = Instant::now();
    EFF_MISS.fetch_add(1, Ordering::Relaxed);
    let v = group_effective(path);
    if let Ok(mut g) = EFF_CACHE.write() {
        let m = g.get_or_insert_with(HashMap::new);
        eff_make_room(m, now);
        m.insert(path.to_string(), (now, v.clone()));
    }
    v
}

#[allow(dead_code)]
pub fn group_effective_cached(path: &str) -> Option<String> {
    let now = Instant::now();
    if let Ok(g) = EFF_CACHE.read()
        && let Some(m) = g.as_ref()
        && let Some((at, v)) = m.get(path)
        && now.duration_since(*at) < EFF_TTL
    {
        EFF_HIT.fetch_add(1, Ordering::Relaxed);
        return v.clone();
    }
    EFF_MISS.fetch_add(1, Ordering::Relaxed);
    let v = group_effective(path);
    if let Ok(mut g) = EFF_CACHE.write() {
        let m = g.get_or_insert_with(HashMap::new);
        eff_make_room(m, now);
        m.insert(path.to_string(), (now, v.clone()));
    }
    v
}

/// 作废某个组的生效集合缓存。热插拔、组收紧、EINVAL 之后必须重读：
/// 缓存里的旧值会让同一轮判定反复落在「规则可达」上，写入却一直被拒
pub fn invalidate_effective(path: &str) {
    if let Ok(mut g) = EFF_CACHE.write()
        && let Some(m) = g.as_mut()
    {
        m.remove(path);
    }
    // 组上限变了，「写进去也会被裁」的结论就不能再沿用
    crate::apply_affinity::reset_stuck();
}

/// 只作废一个桶及其子树的生效集合缓存，返回被作废的旧值。
///
/// 系统桶的 `cpus` 被改时，内核当轮就把组内线程的掩码按新集合重设。整表
/// 作废是对的，但代价与频次不成比例：真机 112 分钟 61 次、中位间隔 1.2 秒，
/// 每次都把「写进去也会被裁」的退避全清，30/120/300 的阶梯等于不存在。
///
/// 子树必须一起作废：`effective_cpus` 是逐级求交的，父桶收窄后子桶的值全部
/// 过期（`/background/top` 这类厂商分层）。反过来子桶变了不影响父桶，
/// 但按子树整片清最多多一次重读，比漏掉安全。
///
/// 返回旧值是为了判断退避：把它解析出来与本轮重读的新值求并，就是「曾被这个
/// 桶限制过的核集合」，只有目标落在其中的线程才有理由重新试一次。
pub fn invalidate_effective_subtree(root: &str) -> Vec<String> {
    let r = root.trim_end_matches('/');
    let pre = format!("{r}/");
    let mut old = Vec::new();
    if let Ok(mut g) = EFF_CACHE.write()
        && let Some(m) = g.as_mut()
    {
        let keys: Vec<String> = m
            .keys()
            .filter(|k| key_under(k, r, &pre))
            .cloned()
            .collect();
        for k in keys {
            if let Some((_, Some(v))) = m.remove(&k) {
                old.push(v);
            }
        }
    }
    old
}

/// 缓存键是否落在桶 `r` 的子树里。`pre` 是 `"{r}/"`。
///
/// `/background` 命中自己，`/dev/cpuset/background/top` 命中子树；
/// `/system-background` 不会被 `/background/` 误伤——它前面是 `system-`，
/// 没有斜杠，`contains` 不成立
fn key_under(k: &str, r: &str, pre: &str) -> bool {
    let kk = k.trim_end_matches('/');
    kk == r || kk.contains(pre)
}

/// 最近一次**我方**写线程掩码的时刻与值，按 tid 留最近 512 条。
///
/// 两个用途都在归因：系统桶 `cpus` 被改时「距我方上次写多少毫秒」，能区分
/// 「我们的写把桶顶回去」与「厂商性能档在抖」；日志里「期望 0-6 实际 0-3」
/// 这类残留窄掩码，要能回答「0-3 是不是我方上一轮自己写的」。
/// 不放进 Sink：写路径可能持着日志锁，这里用独立互斥量，避免锁序问题。
/// 最近一次写的时刻（`START` 起算的毫秒 +1；0 表示还没写过）。用原子量
/// 而不是加锁：回读热路径每轮都要问一次，147 万次里再抢一次锁不值得
static LAST_WRITE_MS: AtomicU64 = AtomicU64::new(0);
static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
static MASK_WRITES: Mutex<VecDeque<(i32, String, Instant)>> = Mutex::new(VecDeque::new());
const MASK_WRITE_MEMO: usize = 512;

/// 记一次成功的掩码写入。`set_affinity` 成功即调，覆盖快路径、重绑、
/// EINVAL 后改窄重写三条路径
fn remember_mask_write(tid: i32, cpus: &CpuSet) {
    let now = Instant::now();
    let ms = START.get_or_init(Instant::now).elapsed().as_millis() as u64;
    LAST_WRITE_MS.store(ms + 1, Ordering::Relaxed);
    let mut g = MASK_WRITES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(pos) = g.iter().position(|(t, _, _)| *t == tid) {
        g.remove(pos);
    }
    g.push_back((tid, cpus.to_range_string(), now));
    while g.len() > MASK_WRITE_MEMO {
        g.pop_front();
    }
}

/// 距我方最近一次写线程掩码多少毫秒；`None` = 本次启动还没写过
pub fn since_last_mask_write_ms() -> Option<u64> {
    let v = LAST_WRITE_MS.load(Ordering::Relaxed);
    if v == 0 {
        return None;
    }
    let now = START.get_or_init(Instant::now).elapsed().as_millis() as u64 + 1;
    Some(now.saturating_sub(v))
}

/// 我方最近一次给这个线程写了什么、多少秒前。找不到就是没写过
pub fn last_mask_write_of(tid: i32) -> Option<(String, u64)> {
    let g = MASK_WRITES.lock().unwrap_or_else(|e| e.into_inner());
    g.iter()
        .rev()
        .find(|(t, _, _)| *t == tid)
        .map(|(_, c, at)| (c.clone(), at.elapsed().as_secs()))
}

/// 一个桶 `cpus` 变更的完整现场。旧值取自去抖 memo（上一次见到的值），
/// 不重读 cgroupfs：事件到达时文件早已被改写，重读只会把新值当旧值
pub struct BucketChange {
    pub name: String,
    pub changed: bool,
    pub old: Option<String>,
    pub new: String,
    pub area: CpuSet,
    /// 距我方上一次往**这个桶**里写线程多少毫秒（`None` = 本次启动没写过）。
    /// H1（对攻）看的是「改动紧随我方写」；H2（系统侧）则随机分布
    pub since_ms: Option<u64>,
}

impl BucketChange {
    /// 给日志用的一行「foreground 0-5→0-7」。原值重写返回 `None`：
    /// 调用方另有「被写入但值未变」的文案，不该混在一起
    pub fn describe(&self) -> Option<String> {
        if !self.changed {
            return None;
        }
        let old = self.old.as_deref().filter(|s| !s.is_empty()).unwrap_or("-");
        let new = if self.new.is_empty() { "-" } else { self.new.as_str() };
        Some(format!("{} {}→{}", self.name, old, new))
    }
}

/// 系统桶的 `cpus` 被外部改过：作废该桶子树的缓存、让受影响的退避失效，
/// 带回旧值/新值与受影响的核集合（新旧并集）。
///
/// 把三步收在一处，是因为漏掉任何一步都会回到旧行为：只作废不作废退避，
/// 线程仍要在 30 秒后才重试；只作废退避不重读，这一轮又按旧集合判成裁剪。
pub fn note_bucket_cpus_changed(bucket: &str) -> BucketChange {
    // 先比值再动作：厂商/性能模式切换经常把同一组 `cpus` 原值重写一遍，
    // inotify 照样报 IN_MODIFY。真机 11 分钟里 19 次「桶 cpus 被改」全是
    // 0-7 → 0-7，每次都在清退避，30 秒阶梯从来没跑完过
    static MEMO: std::sync::Mutex<Option<std::collections::HashMap<String, String>>> =
        std::sync::Mutex::new(None);
    let cur = group_cpus(&group_dir(bucket)).unwrap_or_default();
    let (changed, old) = {
        let mut g = MEMO.lock().unwrap_or_else(|e| e.into_inner());
        let m = g.get_or_insert_with(HashMap::new);
        let prev = m.get(bucket).cloned();
        (cpus_memo_changed(m, bucket, &cur), prev)
    };
    let name = bucket.trim_matches('/').to_string();
    let since_ms = since_bucket_write(&format!("/{}", name.trim_matches('/')));
    if changed {
        // 归因计数：1 秒内算「紧随我方写」（H1），否则更可能是系统侧（H2）
        crate::diag::note_bucket_change(near_write(since_ms));
    }
    if !changed {
        return BucketChange {
            name,
            changed: false,
            old,
            new: cur,
            area: CpuSet::new(),
            since_ms,
        };
    }
    // 组的 cpus 真的变了：这一轮已冻结的组现场立刻不成立。不清快照，
    // 桶改后的 5 秒（MAX_AGE）内判定/规划/重绑都会按旧值说话
    crate::snap::invalidate_all();
    let mut area = CpuSet::new();
    for s in invalidate_effective_subtree(bucket) {
        area.or(&parse_cpu_ranges(&s, None));
    }
    if let Some(s) = group_effective(bucket) {
        area.or(&parse_cpu_ranges(&s, None));
    }
    // 只清「当前就在这个桶里」的退避：19 次事件涉及 4 个桶，按并集全清
    // 等于每次把 30/120/300 的阶梯抹平
    crate::apply_affinity::reset_stuck_in(bucket, &area);
    BucketChange {
        name,
        changed: true,
        old,
        new: cur,
        area,
        since_ms,
    }
}

/// `cpus` 事件去抖的纯计算部分：值没变（且读到了）就算没变。
/// 空串表示读不到——读不到不能当「没变」，否则真变更会被吞掉
fn cpus_memo_changed(m: &mut HashMap<String, String>, bucket: &str, cur: &str) -> bool {
    // 读不到 ≠ 变了：读失败时返回 false，且**不写 memo**——否则失败值会被
    // 固化成基准，下一次读到真值反而算一次「变更」
    if cur.is_empty() {
        return false;
    }
    match m.insert(bucket.to_string(), cur.to_string()) {
        Some(prev) if prev == cur => false,
        _ => true,
    }
}

/// 作废某线程**所在组**的缓存。写入失败时连组路径都要重读：
/// 线程可能刚被系统搬进另一个组，缓存的还是搬家前那个组的生效集合
pub fn invalidate_effective_of(tid: i32) {
    if let Some(path) = thread_cgroup(tid) {
        invalidate_effective(&path);
    }
}

/// 写入返回 EINVAL 后的处置结论。三态必须分开：
/// 收窄了并写 / 收不到更窄的 / 组与目标根本不相交——
/// 三者的修法完全不同，混成一个「失败」就只能靠猜
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Retarget {
    /// 可以按这个更窄的集合重写
    Fixed(CpuSet),
    /// 组仍允许完整目标：那次 EINVAL 另有原因，重写一遍是同一个结果
    Wide,
    /// 组与目标没有交集：配置冲突，不替系统猜「整组接管」
    Empty,
    /// 组读不到（线程刚退出 / 组正在改写）
    NoGroup,
}

/// 写入返回 EINVAL 时，按线程**本轮快照**重算一个写得进去的集合。
///
/// EINVAL 的含义是「目标与线程当前 cpuset 生效集合无交集」。规划与写入之间
/// 系统可能已经把线程搬进另一个组（前后台切换、厂商 HAL 批量改写整批线程）。
/// 归因、重绑、证据必须吃同一份快照：3.3.2 的「重绑放弃 … 组 cpus=0-3
/// 原因 无收窄」就是重绑临时读到的 eff 回退成父链全集造成的
pub fn retarget_to_group(tid: i32, want: &CpuSet) -> Retarget {
    let Some(path) = thread_cgroup(tid) else {
        return Retarget::NoGroup;
    };
    let snap = crate::snap::of(&path);
    retarget_from(want, &snap)
}

/// 纯计算：脱离 /dev/cpuset 可测。判据只有一条——快照里组实际允许的集合
fn retarget_from(want: &CpuSet, snap: &crate::snap::GroupSnap) -> Retarget {
    if snap.allowed().is_none() {
        return Retarget::NoGroup;
    }
    match snap.narrow(want) {
        None => Retarget::Wide,
        Some(n) if n.count() == 0 => Retarget::Empty,
        Some(n) => Retarget::Fixed(n),
    }
}

/// 生效集合**整体**变了（CPU 热插拔、桶的 `cpus` 被改）：逐个路径作废既慢
/// 又会漏，因为不知道内核这一下改了多少个组。
///
/// 快照也必须一起作废：桶 `cpus` 被改后，这一轮已冻结的组现场已经不成立
pub fn invalidate_effective_all() {
    if let Ok(mut g) = EFF_CACHE.write() {
        *g = None;
    }
    crate::snap::invalidate_all();
    crate::apply_affinity::reset_stuck();
}

const _: () = assert!(std::mem::size_of::<CpuSet>() == std::mem::size_of::<libc::cpu_set_t>());

#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct CpuSet {
    pub bits: [u64; CPU_WORDS],
}

impl std::fmt::Debug for CpuSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "CpuSet({})", self.to_range_string())
    }
}

impl CpuSet {
    pub fn new() -> Self {
        CpuSet::default()
    }

    pub fn set(&mut self, cpu: usize) {
        if cpu < CPU_SETSIZE {
            self.bits[cpu / CPU_WORD_BITS] |= 1u64 << (cpu % CPU_WORD_BITS);
        }
    }

    pub fn is_set(&self, cpu: usize) -> bool {
        cpu < CPU_SETSIZE && self.bits[cpu / CPU_WORD_BITS] & (1u64 << (cpu % CPU_WORD_BITS)) != 0
    }

    pub fn count(&self) -> usize {
        self.bits.iter().map(|&b| b.count_ones() as usize).sum()
    }

    pub fn or(&mut self, other: &CpuSet) {
        for (d, &s) in self.bits.iter_mut().zip(other.bits.iter()) {
            *d |= s;
        }
    }

    /// 交集。S7 把目标簇限制在规则允许集合内时用，避免把线程放到规则之外
    pub fn and(&mut self, other: &CpuSet) {
        for (d, &s) in self.bits.iter_mut().zip(other.bits.iter()) {
            *d &= s;
        }
    }

    /// 差集：留在自己里、但不在 `other` 里的核。
    /// 诊断用它回答「规则要的核里有几个此刻不在线」
    pub fn and_not(&mut self, other: &CpuSet) {
        for (d, &s) in self.bits.iter_mut().zip(other.bits.iter()) {
            *d &= !s;
        }
    }

    /// 是否为另一集合的子集。诊断用它区分「被 cpuset 裁小」与「被整体重置」：
    /// 前者是写进去又被内核求交，后者是写进去之后被别的东西改回了全核
    pub fn subset_of(&self, other: &CpuSet) -> bool {
        self.bits
            .iter()
            .zip(other.bits.iter())
            .all(|(a, b)| a & !b == 0)
    }

    pub fn to_range_string(self) -> String {
        let mut result = String::new();
        let mut start: Option<usize> = None;
        let mut end: Option<usize> = None;
        let mut first = true;

        for (word_idx, &word) in self.bits.iter().enumerate() {
            if word == 0 {
                if start.is_some() {
                    push_range(&mut result, start, end, &mut first);
                    start = None;
                    end = None;
                }
                continue;
            }
            let base = word_idx * CPU_WORD_BITS;
            for bit in 0..CPU_WORD_BITS {
                if word & (1u64 << bit) != 0 {
                    let cpu = base + bit;
                    if start.is_none() {
                        start = Some(cpu);
                        end = Some(cpu);
                    } else if end.is_some_and(|e| cpu == e + 1) {
                        end = Some(cpu);
                    } else {
                        push_range(&mut result, start, end, &mut first);
                        start = Some(cpu);
                        end = Some(cpu);
                    }
                }
            }
        }
        push_range(&mut result, start, end, &mut first);
        result
    }

    pub fn get_affinity(tid: i32) -> Option<CpuSet> {
        Real::get_affinity(tid)
    }

    pub fn set_affinity(&self, tid: i32) -> io::Result<()> {
        Real::set_affinity(self, tid)
    }
}

/// 线程亲和性：唯一需要内核的两种操作。真实实现是 `Real`，测试用自己
/// 的类型实现它，就能在没有内核支持的机器上跑「失败分支」与「重试」逻辑
pub trait ThreadOps {
    fn get_affinity(tid: i32) -> Option<CpuSet>;
    fn set_affinity(cpus: &CpuSet, tid: i32) -> io::Result<()>;
}

/// 建组与写组文件：mkdir/chmod/chown 三个系统调用加读写两个文件。
/// 只在这五个动作上开洞，其余（`cpus`/`mems` 的内容解析、可用集合求交）
/// 都是纯函数，本来就测得到
pub trait GroupOps {
    fn mkdir(&self, path: &std::path::Path) -> io::Result<()>;
    fn chmod(&self, path: &std::path::Path, mode: u32) -> io::Result<()>;
    fn chown(&self, path: &std::path::Path, uid: u32, gid: u32) -> io::Result<()>;
    fn read(&self, path: &std::path::Path) -> io::Result<String>;
    fn write(&self, path: &std::path::Path, data: &str) -> io::Result<()>;
}

/// 真实内核与文件系统
pub(crate) struct Real;

impl ThreadOps for Real {
    fn get_affinity(tid: i32) -> Option<CpuSet> {
        let mut curr = CpuSet::new();
        let ret = unsafe {
            libc::sched_getaffinity(
                tid,
                std::mem::size_of::<CpuSet>(),
                &mut curr as *mut CpuSet as *mut libc::cpu_set_t,
            )
        };
        if ret == -1 { None } else { Some(curr) }
    }

    fn set_affinity(cpus: &CpuSet, tid: i32) -> io::Result<()> {
        let ret = unsafe {
            libc::sched_setaffinity(
                tid,
                std::mem::size_of::<CpuSet>(),
                cpus as *const CpuSet as *const libc::cpu_set_t,
            )
        };
        if ret == -1 {
            Err(io::Error::last_os_error())
        } else {
            remember_mask_write(tid, cpus);
            Ok(())
        }
    }
}

impl GroupOps for Real {
    fn mkdir(&self, path: &std::path::Path) -> io::Result<()> {
        let c =
            CString::new(path.as_os_str().as_encoded_bytes()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        if unsafe { libc::mkdir(c.as_ptr(), 0o755) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn chmod(&self, path: &std::path::Path, mode: u32) -> io::Result<()> {
        let c =
            CString::new(path.as_os_str().as_encoded_bytes()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        if unsafe { libc::chmod(c.as_ptr(), mode) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn chown(&self, path: &std::path::Path, uid: u32, gid: u32) -> io::Result<()> {
        let c =
            CString::new(path.as_os_str().as_encoded_bytes()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        if unsafe { libc::chown(c.as_ptr(), uid, gid) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn read(&self, path: &std::path::Path) -> io::Result<String> {
        fs::read_to_string(path)
    }

    fn write(&self, path: &std::path::Path, data: &str) -> io::Result<()> {
        fs::write(path, data)
    }
}

fn push_range(s: &mut String, start: Option<usize>, end: Option<usize>, first: &mut bool) {
    if let (Some(lo), Some(hi)) = (start, end) {
        if !*first {
            s.push(',');
        }
        if lo == hi {
            let _ = write!(s, "{}", lo);
        } else {
            let _ = write!(s, "{}-{}", lo, hi);
        }
        *first = false;
    }
}

pub fn parse_cpu_ranges(spec: &str, present: Option<&CpuSet>) -> CpuSet {
    let mut set = CpuSet::new();
    if spec.is_empty() {
        return set;
    }
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (lo, hi) = if let Some(pos) = part.find('-') {
            let a: usize = part[..pos].parse().ok().unwrap_or(usize::MAX);
            let b: usize = part[pos + 1..].parse().ok().unwrap_or(a);
            if a == usize::MAX {
                continue;
            }
            if a > b { (b, a) } else { (a, b) }
        } else {
            let a: usize = part.parse().ok().unwrap_or(usize::MAX);
            if a == usize::MAX {
                continue;
            }
            (a, a)
        };
        for i in lo..=hi.min(CPU_SETSIZE - 1) {
            if let Some(present) = present
                && !present.is_set(i)
            {
                continue;
            }
            set.set(i);
        }
    }
    set
}

/// 语义核心名 → 规范名。同时接受 `e-core` 与 `{e_core}`：
/// 花括号形式与「按拓扑展开的占位符」写法一致，旧写法永久兼容。
///
/// 校验（`spec_like`）与解析（`parse_cpu_spec`）必须共用这一个判据，
/// 否则会出现「配置校验通过、解析出空集合」这种只在一侧报错的裂口
fn core_alias(name: &str) -> Option<&'static str> {
    let bare = name
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .unwrap_or(name);
    Some(match bare {
        "e-core" | "e_core" => "e-core",
        "p-core" | "p_core" => "p-core",
        "hp-core" | "hp_core" => "hp-core",
        "all-core" | "all_core" => "all-core",
        _ => return None,
    })
}

/// 该段是否是语义核心名（含花括号写法）
pub fn is_semantic_core(name: &str) -> bool {
    core_alias(name).is_some()
}

/// 语义核心名对应的集合。展开发生在配置解析阶段（Present 拓扑），
/// 执行时再被目标组的生效集合裁剪
pub fn semantic_core<'a>(name: &str, topo: &'a CpuTopology) -> Option<&'a CpuSet> {
    match core_alias(name)? {
        "e-core" => Some(&topo.e_core),
        "p-core" => Some(&topo.p_core),
        "hp-core" => Some(&topo.hp_core),
        "all-core" => Some(&topo.present_cpus),
        _ => None,
    }
}

/// 解析 CPU 规格，支持语义核心名(e-core/p-core/hp-core/all-core，
/// 也接受 `{e_core}` 写法)与数字范围混合
pub fn parse_cpu_spec(spec: &str, topo: &CpuTopology) -> CpuSet {
    let mut set = CpuSet::new();
    if spec.is_empty() {
        return set;
    }
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        // 语义名展开为对应核心层，其余按数字范围解析
        match semantic_core(part, topo) {
            Some(seg) => set.or(seg),
            None => set.or(&parse_cpu_ranges(part, Some(&topo.present_cpus))),
        }
    }
    set
}

/// 创建 cpuset 子目录并写入 cpus 与 mems
pub(crate) fn create_cpuset_dir(path: &str, cpus: &str, mems: &str) -> bool {
    ensure_group_dir(&Real, path, cpus, mems)
}

/// 建组 + 写 cpus/mems 的完整流程，系统调用全部经 `GroupOps`。
/// 已存在（EEXIST）按「接管」处理：cpus/mems 照样覆盖成本轮的值，
/// 这是 `create_cpuset_dir` 的既有语义，`create_base_dir` 另有归属判断
fn ensure_group_dir<S: GroupOps>(sys: &S, path: &str, cpus: &str, mems: &str) -> bool {
    let dir = std::path::Path::new(path);
    if let Err(e) = sys.mkdir(dir)
        && e.raw_os_error() != Some(libc::EEXIST)
    {
        return false;
    }
    if sys.chmod(dir, 0o755).is_err() {
        return false;
    }
    if sys.chown(dir, 0, 0).is_err() {
        return false;
    }
    if sys.write(&dir.join("cpus"), cpus).is_err() {
        return false;
    }
    sys.write(&dir.join("mems"), mems).is_ok()
}

#[cfg(test)]
mod t6_mock {
    use super::*;
    use std::cell::RefCell;
    use std::path::Path;

    /// 记录调用顺序并注入失败：建组逻辑（含 EEXIST 容忍、失败短路）不需要
    /// root、不需要真 cpuset 就能验证
    struct Mock {
        calls: RefCell<Vec<String>>,
        mkdir_err: Option<i32>,
        chmod_err: bool,
        mems_err: bool,
    }
    impl Mock {
        fn new() -> Mock {
            Mock { calls: RefCell::new(Vec::new()), mkdir_err: None, chmod_err: false, mems_err: false }
        }
        fn log(&self, s: String) {
            self.calls.borrow_mut().push(s);
        }
    }
    impl GroupOps for Mock {
        fn mkdir(&self, path: &Path) -> io::Result<()> {
            self.log(format!("mkdir {}", path.display()));
            match self.mkdir_err {
                Some(code) => Err(io::Error::from_raw_os_error(code)),
                None => Ok(()),
            }
        }
        fn chmod(&self, path: &Path, mode: u32) -> io::Result<()> {
            self.log(format!("chmod {:o} {}", mode, path.display()));
            if self.chmod_err { Err(io::Error::from_raw_os_error(libc::EPERM)) } else { Ok(()) }
        }
        fn chown(&self, path: &Path, uid: u32, gid: u32) -> io::Result<()> {
            self.log(format!("chown {}:{} {}", uid, gid, path.display()));
            Ok(())
        }
        fn read(&self, _path: &Path) -> io::Result<String> {
            Ok(String::new())
        }
        fn write(&self, path: &Path, data: &str) -> io::Result<()> {
            self.log(format!("write {} = {}", path.display(), data));
            if self.mems_err && path.ends_with("mems") {
                Err(io::Error::from_raw_os_error(libc::EACCES))
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn group_dir_creation_logs_five_syscalls_in_order() {
        let m = Mock::new();
        assert!(ensure_group_dir(&m, "/dev/cpuset/AppOpt/test", "0-7", "0"));
        assert_eq!(
            *m.calls.borrow(),
            vec![
                "mkdir /dev/cpuset/AppOpt/test".to_string(),
                "chmod 755 /dev/cpuset/AppOpt/test".to_string(),
                "chown 0:0 /dev/cpuset/AppOpt/test".to_string(),
                "write /dev/cpuset/AppOpt/test/cpus = 0-7".to_string(),
                "write /dev/cpuset/AppOpt/test/mems = 0".to_string(),
            ]
        );
    }

    #[test]
    fn existing_group_dir_is_taken_over_not_aborted() {
        let m = Mock { mkdir_err: Some(libc::EEXIST), ..Mock::new() };
        assert!(ensure_group_dir(&m, "/dev/cpuset/AppOpt", "0-7", "0"));
        assert!(m.calls.borrow().iter().any(|c| c.starts_with("chmod")));
    }

    #[test]
    fn mkdir_failure_other_than_eexist_short_circuits() {
        let m = Mock { mkdir_err: Some(libc::EACCES), ..Mock::new() };
        assert!(!ensure_group_dir(&m, "/dev/cpuset/AppOpt", "0-7", "0"));
        assert_eq!(m.calls.borrow().len(), 1, "建目录失败后不该再碰别的节点");
    }

    #[test]
    fn chmod_failure_stops_before_writing() {
        let m = Mock { chmod_err: true, ..Mock::new() };
        assert!(!ensure_group_dir(&m, "/dev/cpuset/AppOpt", "0-7", "0"));
        assert!(!m.calls.borrow().iter().any(|c| c.starts_with("write")));
    }

    #[test]
    fn mems_write_failure_is_reported() {
        let m = Mock { mems_err: true, ..Mock::new() };
        assert!(!ensure_group_dir(&m, "/dev/cpuset/AppOpt", "0-7", "0"));
        assert!(m.calls.borrow().iter().any(|c| c.ends_with("mems = 0")));
    }
}

/// 建 base 目录。与子目录不同，base 的名字来自用户配置，可能撞上已存在的
/// 他人目录（另一个模块的组、厂商自建组）。`create_cpuset_dir` 对 EEXIST
/// 是「直接接管」语义，用在这里就会把别人组的 cpus/mems 改成我们的值。
///
/// 这里多一道归属判断：目录已存在时，它的 `cpus` 必须与我们要写的有交集——
/// 我们每次都写当前在线集合，所以有理交是「上一轮自己写的」的充分迹象；
/// 完全无交集说明这个组有自己的 CPU 限制，不是我们建的，一个字节都不改。
/// 名字层面的系统组由 `validate_cpuset_name` 挡住，这里是第二道。
pub(crate) fn create_base_dir(path: &str, cpus: &str, mems: &str) -> bool {
    let cpus_path = format!("{}/cpus", path);
    if let Ok(raw) = fs::read_to_string(&cpus_path) {
        let old = raw.trim();
        if !old.is_empty() {
            let old_set = parse_cpu_ranges(old, None);
            let want = parse_cpu_ranges(cpus, None);
            if old_set.count() > 0 && want.count() > 0 && {
                let mut any = false;
                for cpu in 0..CPU_SETSIZE {
                    if old_set.is_set(cpu) && want.is_set(cpu) {
                        any = true;
                        break;
                    }
                }
                !any
            } {
                crate::diag::tag(
                    "警告",
                    &format!(
                        "{} 已存在且 cpus={}（本次为 {}），与本模块管理的集合无交集，拒绝接管",
                        path, old, cpus
                    ),
                );
                return false;
            }
        }
    }
    create_cpuset_dir(path, cpus, mems)
}

/// 回收 `AppOpt/` 下不再被规则引用、且没有线程驻留的空子目录。
///
/// 只读 + `rmdir`，不做递归：`tasks` 非空一律跳过，`referenced` 里的名字跳过。
/// `rmdir` 失败（非空 / 权限 / 已被删除）全部忽略——清目录是尽力而为，
/// 一个删不掉不该让整轮 GC 报错。返回实际删除的数量。
///
/// 调用方必须在删除后让 `READY_DIRS` 失效（本函数内部已做），否则缓存仍认为
/// 目录就绪，下一次写入会得到 ENOENT，白白触发一轮重建。
pub fn gc_empty_dirs(referenced: &HashSet<String>) -> usize {
    let removed = gc_empty_dirs_at(&base_cpuset(), referenced);
    if removed > 0 {
        crate::apply_affinity::reset_cpuset_dir_cache();
        // 生效集合缓存也按组路径存：被删目录的旧值（很可能是「读不到」甚至
        // 是删除瞬间的 None）会在同名目录重建后继续命中 5 秒。命中 None 会
        // 让判定退回「组不限制」，按全集写进去又被新目录裁小，随后被判成
        // 「写了也白写」停 300 秒。整表清空比逐条删便宜，且只在真删了目录时发生
        if let Ok(mut g) = EFF_CACHE.write() {
            *g = None;
        }
        crate::apply_affinity::reset_stuck();
    }
    removed
}

/// `gc_empty_dirs` 的实现，base 可注入以便测试
fn gc_empty_dirs_at(base: &str, referenced: &HashSet<String>) -> usize {
    let entries = match fs::read_dir(base) {
        Ok(e) => e,
        Err(_) => return 0,
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        // file_type 不跟随符号链接：cgroupfs 里不该有，但别的一旦有就跳过
        if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let name = match entry.file_name().to_str() {
            Some(n) if !n.is_empty() => n.to_string(),
            _ => continue,
        };
        if !gc_reclaimable(base, &name, referenced) {
            continue;
        }
        let path = format!("{}/{}", base, name);
        let Ok(c_path) = CString::new(path) else {
            continue;
        };
        // 直接 rmdir 由内核判定是否为空，避免 stat 与删除之间的竞态
        if unsafe { libc::rmdir(c_path.as_ptr()) } == 0 {
            removed += 1;
        }
    }
    removed
}

/// 单个目录是否满足回收条件：无引用、且 `tasks` 可读且为空。
/// 读不到 `tasks` 就当成「可能有线程」，宁可留一个空目录。
fn gc_reclaimable(base: &str, name: &str, referenced: &HashSet<String>) -> bool {
    if referenced.contains(name) {
        return false;
    }
    match fs::read_to_string(format!("{}/{}/tasks", base, name)) {
        Ok(s) => s.trim().is_empty(),
        Err(_) => false,
    }
}

/// 把一个线程号写进 cgroup 的 `tasks`。
///
/// **必须一次 write 写完，且不带换行。** `writeln!` 会被展开成两次 write
/// （先写数字，再写 `"\n"`）；内核 `__cgroup_procs_write` 收到的第二段是空内容，
/// `kstrtoint(strstrip(buf))` 失败，直接返回 `EINVAL`。于是「线程其实已经迁进
/// 目标组」被读成「EINVAL 迁移失败」：2.3.8 的自检就是被这一行判成
/// 「本机不接受 cgroup 接管」，把整条 cgroup 路关掉了；两步迁组里的 base
/// 回退也一并被误判成「连 base 都写不进去」。
pub fn attach_task(path: &str, tid: i32) -> io::Result<()> {
    let mut buf = [0u8; 12];
    let n = {
        let mut cur = std::io::Cursor::new(&mut buf[..]);
        write!(cur, "{}", tid)?;
        cur.position() as usize
    };
    let mut f = fs::OpenOptions::new().append(true).open(path)?;
    f.write_all(&buf[..n])?;
    if let Some(b) = bucket_of(path) {
        let mut g = BUCKET_WRITES.lock().unwrap_or_else(|e| e.into_inner());
        g.get_or_insert_with(HashMap::new).insert(b, Instant::now());
    }
    Ok(())
}

/// 我方写线程的桶时间戳。只用来回答「这次桶变更离我方写多远」，
/// 不参与任何判定；读不到就算了，不补默认值
static BUCKET_WRITES: Mutex<Option<HashMap<String, Instant>>> = Mutex::new(None);

/// `/dev/cpuset/background/top/tasks` → `/background`。系统桶的第一段就是
/// 桶名；`/dev/cpuset/AppOpt/...` 归到 `/AppOpt`（自建组，不是系统桶）
fn bucket_of(path: &str) -> Option<String> {
    let rest = path.strip_prefix("/dev/cpuset")?;
    let mut it = rest.trim_start_matches('/').split('/');
    let head = it.next().filter(|s| !s.is_empty())?;
    Some(format!("/{head}"))
}

/// 「这次桶变更是不是紧随我方写」：1 秒内算。抽成函数是为了让 999/1000
/// 这条边界可测——判据写错一位，k/N 的分母分子就全错
fn near_write(ms: Option<u64>) -> bool {
    ms.is_some_and(|ms| ms < 1_000)
}

/// 距我方上次往该桶写线程多少毫秒；`None` = 本次启动没写过
fn since_bucket_write(bucket: &str) -> Option<u64> {
    let g = BUCKET_WRITES.lock().unwrap_or_else(|e| e.into_inner());
    g.as_ref()?.get(bucket).map(|t| t.elapsed().as_millis() as u64)
}

/// 把挂载路径换成 cgroup 内的相对路径。
///
/// `/proc/<tid>/cgroup` 里的路径永远相对层级根（`/AppOpt`），而 base 是挂载点
/// 下的完整路径（`/dev/cpuset/AppOpt`）。两者直接比较**在任何设备上都不相等**——
/// 2.3.9 的自检就因此把「已经迁进去了」读成「线程仍在原组」，判成
/// 「本机不接受 cgroup 接管」，把整条 cgroup 路永久关掉。日志里那句
/// 「写入返回成功但线程仍在 /AppOpt」正是这个断言失败的产物：
/// `/AppOpt` 就是 base 目录，它其实成功了
fn cgroup_rel(path: &str) -> String {
    let p = path.trim_end_matches('/');
    match p.strip_prefix("/dev/cpuset") {
        Some("") => "/".to_string(),
        Some(rest) if rest.starts_with('/') => rest.to_string(),
        _ => p.to_string(),
    }
}

/// 建组自检：把自己写进 base 的 tasks 一次，写进去之后**回读组归属**，
/// 两件事都对才算真的能用。写返回 0 不代表迁进去了（只读挂载、内核裁剪都可能），
/// 不看回读就下结论，等于用「没报错」冒充「成功了」。
///
/// 真机上出现过「mkdir、写 cpus/mems 全部成功，但写 tasks 一直 EINVAL、
/// `cpuset.effective_cpus` 也读不到」的情况——文件都在，cgroup 却不接受
/// 任何任务。不试一次就无从判断，只能每分钟撞一次失败。
///
/// 失败时立刻把 cpuset 关掉：剩下唯一的绑核手段是 sched_setaffinity，
/// 而它会被系统改组配置时重置，这个结论必须一次说清，而不是反复重试。
fn probe_cpuset(base: &str) -> Result<(), String> {
    let tid = unsafe { libc::syscall(libc::SYS_gettid) } as i32;
    // 写文件用挂载路径，比较用 cgroup 相对路径，两者不能混
    let base_dir = base.trim_end_matches('/');
    let base_norm = cgroup_rel(base);
    // 自检会短暂改变自己的组与亲和性，先备份再恢复，不能留下副作用
    let orig = thread_cgroup(tid);
    let backup = CpuSet::get_affinity(tid);
    let res = (|| {
        attach_task(&format!("{}/tasks", base_dir), tid)
            .map_err(|e| format!("写入失败（{}）", e))?;
        match thread_cgroup(tid) {
            Some(p) if p.trim_end_matches('/') == base_norm => Ok(()),
            Some(p) => Err(format!("写入返回成功但线程仍在 {}（组被禁用或只读）", p)),
            None => Err("写入后读不到线程组归属".to_string()),
        }
    })();
    // 恢复现场：先写回原组，再恢复亲和性。顺序反了会被迁组再裁一次
    if let Some(p) = orig.as_deref()
        && p.trim_end_matches('/') != base_norm
    {
        let _ = attach_task(
            &format!("/dev/cpuset{}/tasks", p.trim_end_matches('/')),
            tid,
        );
    }
    if let Some(b) = backup {
        let _ = b.set_affinity(tid);
    }
    res
}

#[derive(Clone)]
pub struct CpuTopology {
    /// 可调度的 CPU 集合（present ∩ online）。
    ///
    /// 名字沿用历史的 `present`，实际语义是「能写进亲和性掩码的核」。
    /// 离线核刻意不进来：执行层不做 `Rule ∩ online` 的求交，把离线位写进
    /// 掩码只会换来「内核接受但回读不一致」，随后被判成「写了也白写」
    /// 停 300 秒。真机热插拔时这比少绑一个核贵得多
    pub present_cpus: CpuSet,
    pub present_str: String,
    pub mems_str: String,
    pub cpuset_enabled: bool,
    pub e_core: CpuSet,
    pub p_core: CpuSet,
    pub hp_core: CpuSet,
    /// 按 capacity/max_freq 升序排列的**每一层**原始分组，只含在线 CPU。
    ///
    /// `e_core` / `p_core` / `hp_core` 是它的三档视图：≥3 层时首层为 e、
    /// 末层为 hp、中间层并集为 p。保留原始层是为了让「1+2+2+3」这类四簇
    /// 机器不被压成三档后丢失信息——S7 选簇、跨簇判定都需要知道真实簇数。
    /// 无分层信息时为空，读取方必须回退到 e/p/hp
    pub all_tiers: Vec<CpuSet>,
    /// 分层依据：capacity / max_freq / fallback
    pub topo_source: &'static str,
    /// 簇数不足 3 时语义名做了降级映射，规则生效范围与原意不同
    pub topo_degraded: bool,
}

#[cfg(test)]
impl CpuTopology {
    /// 空拓扑，仅供单元测试与空配置使用，不能参与真实决策
    pub fn empty() -> Self {
        Self {
            present_cpus: CpuSet::new(),
            present_str: String::new(),
            mems_str: String::new(),
            cpuset_enabled: false,
            e_core: CpuSet::new(),
            p_core: CpuSet::new(),
            hp_core: CpuSet::new(),
            all_tiers: Vec::new(),
            topo_source: "fallback",
            topo_degraded: true,
        }
    }
}

/// 读取 cpuN/online，节点缺失（如 CPU0）视为在线
pub(crate) fn cpu_is_online(cpu: usize) -> bool {
    match fs::read_to_string(format!("/sys/devices/system/cpu/cpu{}/online", cpu)) {
        Ok(s) => s.trim() != "0",
        Err(_) => true,
    }
}

/// 读取单核 capacity，部分内核不提供该节点时返回 0
pub(crate) fn cpu_capacity(cpu: usize) -> u64 {
    fs::read_to_string(format!("/sys/devices/system/cpu/cpu{}/cpu_capacity", cpu))
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
}

/// cpufreq policy 或单核 capacity 归并出的候选核组
struct CoreGroup {
    cpus: Vec<usize>,
    capacity: u64,
    max_freq: u64,
}

/// 排序指标：capacity 优先，缺失时整体回退 max_freq。
/// 一次只用一种指标，避免部分簇的缺失值以 0 参与比较被误判成 e-core。
#[derive(Clone, Copy)]
enum RankMetric {
    Capacity,
    MaxFreq,
}

impl RankMetric {
    /// 只有参与分组的簇全部具备同一指标时才可用，否则返回 None 交由调用方降级
    fn pick(groups: &[&CoreGroup]) -> Option<Self> {
        if groups.is_empty() {
            return None;
        }
        if groups.iter().all(|g| g.capacity > 0) {
            Some(RankMetric::Capacity)
        } else if groups.iter().all(|g| g.max_freq > 0) {
            Some(RankMetric::MaxFreq)
        } else {
            None
        }
    }

    fn key(self, g: &CoreGroup) -> u64 {
        match self {
            RankMetric::Capacity => g.capacity,
            RankMetric::MaxFreq => g.max_freq,
        }
    }

    fn source(self) -> &'static str {
        match self {
            RankMetric::Capacity => "capacity",
            RankMetric::MaxFreq => "max_freq",
        }
    }
}

/// 按单一指标排序并合并同指标的簇，结果升序。
///
/// 返回 `None` 表示两种指标都不完整——此时不能猜分层，只能整体降级。
/// 排序与合并是 e/p/hp 三档视图和四层原始视图的共同前提，抽出来是为了
/// 两者不会因为一处改口径而出现「三档说 3 层、原始层说 4 层」的矛盾
fn rank_groups(
    entries: &[CoreGroup],
    online: &CpuSet,
) -> Option<(Vec<(u64, CpuSet)>, &'static str)> {
    // 全部离线的簇不参与分组，其指标缺失也不应牵连整体判定
    let active: Vec<&CoreGroup> = entries
        .iter()
        .filter(|g| g.cpus.iter().any(|&c| online.is_set(c)))
        .collect();
    let metric = RankMetric::pick(&active)?;

    let mut groups: Vec<(u64, CpuSet)> = Vec::new();
    for g in active {
        let key = metric.key(g);
        let mut set = CpuSet::new();
        for &c in &g.cpus {
            if online.is_set(c) {
                set.set(c);
            }
        }
        if set.count() == 0 {
            continue;
        }
        match groups.iter_mut().find(|(k, _)| *k == key) {
            Some((_, exist)) => exist.or(&set),
            None => groups.push((key, set)),
        }
    }
    groups.sort_by_key(|(k, _)| *k);
    Some((groups, metric.source()))
}

/// 由候选簇推导语义核心集合：指标完整时按单一指标排序分组，
/// 两种指标都不完整时不猜测分层，直接降级到全部在线 CPU。
///
/// 生产路径走 `classify_tiers` + `derive_cores`（要先拿到原始层再派生三档）；
/// 这里保留单步入口，只给单元测试对照用——两者一旦分叉，测试会立刻发现
#[cfg(test)]
fn classify_cores(
    entries: &[CoreGroup],
    online: &CpuSet,
) -> (CpuSet, CpuSet, CpuSet, &'static str, bool) {
    match rank_groups(entries, online) {
        Some((groups, source)) => map_cores(groups, online, source),
        None => (*online, *online, *online, "fallback", true),
    }
}

/// 保留每一层的原始分组（升序），供 `CpuTopology::all_tiers` 使用。
///
/// 与 `classify_cores` 共用 `rank_groups`：三档视图是这一份数据的派生结果，
/// 不是另算一遍。无分层信息时返回空 Vec，调用方回退到 e/p/hp
fn classify_tiers(entries: &[CoreGroup], online: &CpuSet) -> (Vec<CpuSet>, &'static str) {
    match rank_groups(entries, online) {
        Some((groups, source)) => (groups.into_iter().map(|(_, set)| set).collect(), source),
        None => (Vec::new(), "fallback"),
    }
}

/// 无 cpufreq policy 时按每核 capacity 归并候选簇。
/// 只有全部在线 CPU 都读得到容量才分组：部分 CPU 缺失时分组会漏掉这些 CPU，
/// 排名也随之失真，此时返回空由调用方降级到全部在线 CPU。
fn group_by_cpu_capacity(online: &CpuSet, capacity_of: impl Fn(usize) -> u64) -> Vec<CoreGroup> {
    let mut by_cap: Vec<(u64, Vec<usize>)> = Vec::new();
    let mut missing = false;
    for cpu in 0..CPU_SETSIZE {
        if !online.is_set(cpu) {
            continue;
        }
        let cap = capacity_of(cpu);
        if cap == 0 {
            missing = true;
            continue;
        }
        match by_cap.iter_mut().find(|(c, _)| *c == cap) {
            Some(g) => g.1.push(cpu),
            None => by_cap.push((cap, vec![cpu])),
        }
    }
    if missing {
        return Vec::new();
    }
    by_cap
        .into_iter()
        .map(|(capacity, cpus)| CoreGroup {
            cpus,
            capacity,
            max_freq: 0,
        })
        .collect()
}

/// CPU 分层检测：优先按 capacity 分组，缺失时回退 cpuinfo_max_freq。
/// 只纳入在线 CPU。返回升序的每一层与分层依据；层数不足时由 `derive_cores`
/// 决定语义名怎么降级
fn detect_tiers(online: &CpuSet) -> (Vec<CpuSet>, &'static str) {
    let mut entries: Vec<CoreGroup> = Vec::new();

    if let Ok(dirs) = fs::read_dir("/sys/devices/system/cpu/cpufreq") {
        for entry in dirs.flatten() {
            let path = entry.path();
            if !path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("policy"))
            {
                continue;
            }
            let cpus: Vec<usize> = ["related_cpus", "cpus"]
                .iter()
                .find_map(|f| fs::read_to_string(path.join(f)).ok())
                .map(|s| {
                    s.split_whitespace()
                        .filter_map(|c| c.parse().ok())
                        .collect()
                })
                .unwrap_or_default();
            if cpus.is_empty() {
                continue;
            }
            let max_freq: u64 = fs::read_to_string(path.join("cpuinfo_max_freq"))
                .ok()
                .and_then(|s| s.trim().parse().ok())
                .unwrap_or(0);
            let capacity = cpus.iter().map(|&c| cpu_capacity(c)).max().unwrap_or(0);
            // 指标全缺的簇也要保留：它确实存在，只是无法参与排序，
            // 由 classify_cores 判定是否整体降级，不能在此静默丢弃
            entries.push(CoreGroup {
                cpus,
                capacity,
                max_freq,
            });
        }
    }

    // 无 cpufreq（部分内核裁剪）时仍可按每核 capacity 分层
    if entries.is_empty() {
        entries = group_by_cpu_capacity(online, cpu_capacity);
    }

    classify_tiers(&entries, online)
}

/// 由升序的原始层派生三档语义集合。
///
/// 1 层：三者同集合；2 层：p-core 跟随末层（避免 p-core 规则被静默丢弃）；
/// 3 层及以上：首层 e-core、末层 hp-core、中间层并集 p-core。
/// 直接复用 `map_cores`，保证「三档」与「原始层」永远出自同一次排序
fn derive_cores(
    tiers: &[CpuSet],
    online: &CpuSet,
    source: &'static str,
) -> (CpuSet, CpuSet, CpuSet, bool) {
    let groups: Vec<(u64, CpuSet)> = tiers
        .iter()
        .enumerate()
        .map(|(i, set)| (i as u64, *set))
        .collect();
    let (e, p, h, _, degraded) = map_cores(groups, online, source);
    (e, p, h, degraded)
}

/// 核组按 key 升序映射到语义核心名。
/// 1 组：三者同集合；2 组：p-core 跟随末组（避免 p-core 规则被静默丢弃）；
/// 3 组及以上：首组 e-core、末组 hp-core、中间并集为 p-core。
fn map_cores(
    groups: Vec<(u64, CpuSet)>,
    online: &CpuSet,
    source: &'static str,
) -> (CpuSet, CpuSet, CpuSet, &'static str, bool) {
    let n = groups.len();
    match n {
        0 => (*online, *online, *online, "fallback", true),
        1 => (groups[0].1, groups[0].1, groups[0].1, source, true),
        2 => (groups[0].1, groups[1].1, groups[1].1, source, true),
        _ => {
            let mut p = CpuSet::new();
            for (_, set) in &groups[1..n - 1] {
                p.or(set);
            }
            let h = groups[n - 1].1;
            if p.count() == 0 {
                p = h;
            }
            (groups[0].1, p, h, source, false)
        }
    }
}

/// 启动行的分层说明。抽成纯函数只为能单测文案——这是用户唯一能看到的
/// 拓扑结论，层数口径改过一次（三档去重 → 原始层数），必须钉住。
///
/// 层数按原始层算：四簇机器（1+2+2+3）的 p-core 是中间两层并集，
/// 按三档去重会写成「核心层 3」，与实际簇数不符
fn topo_line(t: &CpuTopology) -> String {
    if t.topo_degraded {
        return format!(
            "未能分层（{}，三档同为 {}，语义核心名不生效）",
            t.topo_source, t.present_str
        );
    }
    let layers = t.all_tiers.len().max(1);
    let mut s = format!(
        "e-core {} ｜ p-core {} ｜ hp-core {} ｜ 分层依据 {} ｜ 核心层 {}",
        t.e_core.to_range_string(),
        t.p_core.to_range_string(),
        t.hp_core.to_range_string(),
        t.topo_source,
        layers
    );
    if layers > 3 {
        // 只说「4 层」而不说 p-core 是并集，读者会以为少了一档
        s.push_str(&format!("（p-core 为中间 {} 层并集）", layers - 2));
    }
    s
}

/// 初始化 CPU 拓扑，检测 cpuset 可用性并创建 BASE_CPUSET 目录
pub fn init_cpu_topo() -> CpuTopology {
    let raw = fs::read_to_string("/sys/devices/system/cpu/present")
        .ok()
        .or_else(|| fs::read_to_string("/sys/devices/system/cpu/possible").ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut present = parse_cpu_ranges(raw.as_deref().unwrap_or(""), None);
    if present.count() == 0 {
        let n = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
        present = parse_cpu_ranges(&format!("0-{}", n.saturating_sub(1)), None);
    }

    // 离线 CPU 不进入规则集合与 cpuset 写入集合
    let mut online = CpuSet::new();
    for cpu in 0..CPU_SETSIZE {
        if present.is_set(cpu) && cpu_is_online(cpu) {
            online.set(cpu);
        }
    }
    if online.count() == 0 {
        online = present;
    }

    let (tiers, topo_source) = detect_tiers(&online);
    let (e, p, h, topo_degraded) = derive_cores(&tiers, &online, topo_source);

    let mut topo = CpuTopology {
        present_cpus: online,
        present_str: online.to_range_string(),
        mems_str: String::new(),
        cpuset_enabled: false,
        e_core: e,
        p_core: p,
        hp_core: h,
        all_tiers: tiers,
        topo_source,
        topo_degraded,
    };

    crate::diag::tag(
        "环境",
        &format!("CPU 在线 {} ｜ {}", topo.present_str, topo_line(&topo)),
    );

    let cpuset_path = CString::new("/dev/cpuset").expect("常量字符串无 NUL");
    if unsafe { libc::access(cpuset_path.as_ptr(), libc::F_OK) } != 0 {
        return topo;
    }

    let mems = fs::read_to_string("/dev/cpuset/mems")
        .ok()
        .and_then(|s| {
            let t = s.trim().to_string();
            if t.is_empty() { None } else { Some(t) }
        })
        .unwrap_or_else(|| "0".to_string());
    topo.mems_str = mems;

    if !create_base_dir(&base_cpuset(), &topo.present_str, &topo.mems_str) {
        return topo;
    }
    match probe_cpuset(&base_cpuset()) {
        Ok(()) => {
            topo.cpuset_enabled = true;
            // 生效集合来自导出文件还是父链求交，决定了后面所有「组上限」
            // 判断的可信度。真机上两种布局的解释完全不同，启动时就说清
            let eff_src = ["/dev/cpuset/top-app", "/dev/cpuset"]
                .iter()
                .find_map(|d| effective_at_with_source(d).map(|(_, s)| s))
                .unwrap_or(EffectiveCpuSource::Unavailable);
            // 来源决定「组上限」判断的可信度：导出值是内核当面给的，
            // 父链求交是我们按定义算的，读不到就只能退化直写
            let eff_note = match eff_src {
                EffectiveCpuSource::Unavailable => "（读不到，组可达性判定退化为直写）",
                s if !s.exported() => "（按父链求交，非内核导出）",
                _ => "",
            };
            // 成功也要留一行：真机上「有没有接管成功」直接决定后面所有
            // 绑核行为的解释，不打印就只能靠猜
            crate::diag::tag(
                "环境",
                &format!(
                    "cpuset 可用 {} ｜ 自检通过（tasks 可写）｜ 生效集合来源 {}{} ｜ respect 下只迁「组内能凑出规则核」的线程，后台组不硬抢",
                    base_cpuset(),
                    eff_src.label(),
                    eff_note
                ),
            );
        }
        Err(e) => {
            // 目录建得出、文件写得进，但内核不接受任务：这台设备上
            // cgroup 接管这条路是死的，早说清楚好过每分钟失败一次
            crate::diag::tag(
                "警告",
                &format!(
                    "cpuset 自检失败：{}。本机不接受 cgroup 接管线程，绑核只靠 sched_setaffinity，\
                     系统改动组配置时会被重置",
                    e
                ),
            );
        }
    }

    topo
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(cpus: &[usize]) -> CpuSet {
        let mut s = CpuSet::new();
        for &c in cpus {
            s.set(c);
        }
        s
    }

    /// 临时目录。三种 effective 布局靠它挨个搭出来，
    /// 真机上不可能为了跑测试去改 /dev/cpuset
    fn tmp(tag: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("appopt-eff-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).expect("建临时目录");
        p
    }

    fn write(p: &std::path::Path, v: &str) {
        fs::write(p, v).expect("写测试文件");
    }

    /// 三种导出布局都要认，顺序不能反：v1 与 v2 同时存在时以 v1 为准，
    /// 因为 v1 的 `cpuset.effective_cpus` 是内核算好的最终值
    #[test]
    fn effective_reads_all_three_layouts() {
        let d = tmp("layouts");
        write(&d.join("cpuset.effective_cpus"), "0-3\n");
        let (v, src) = read_effective_with_source(d.to_str().unwrap()).expect("v1");
        assert_eq!(
            (v.as_str(), src),
            ("0-3", EffectiveCpuSource::CpusetEffectiveCpus)
        );

        let d2 = tmp("layouts-v2");
        write(&d2.join("cpuset.cpus.effective"), "4-7\n");
        let (v, src) = read_effective_with_source(d2.to_str().unwrap()).expect("v2");
        assert_eq!(
            (v.as_str(), src),
            ("4-7", EffectiveCpuSource::CpusetCpusEffective)
        );

        let d3 = tmp("layouts-bare");
        write(&d3.join("effective_cpus"), "0-7\n");
        let (v, src) = read_effective_with_source(d3.to_str().unwrap()).expect("裸名");
        assert_eq!(
            (v.as_str(), src),
            ("0-7", EffectiveCpuSource::EffectiveCpus)
        );

        for d in [d, d2, d3] {
            let _ = fs::remove_dir_all(&d);
        }
    }

    /// 三种文件都不存在：必须返回 None 交给父链求交，
    /// 而不是编一个空集合出去（空集合会被当成「这组没有可运行核」）
    #[test]
    fn effective_all_missing_is_none() {
        let d = tmp("missing");
        assert!(read_effective_with_source(d.to_str().unwrap()).is_none());
        let _ = fs::remove_dir_all(&d);
    }

    /// 空文件 = 没导出。v1 的空 effective 语义是「无可运行核」，
    /// 但那时父链求交也会得到空结果，让后者给归因（能说清是哪一层卡的）
    #[test]
    fn effective_empty_file_falls_through() {
        let d = tmp("empty");
        write(&d.join("cpuset.effective_cpus"), "  \n");
        write(&d.join("cpuset.cpus.effective"), "2-5\n");
        let (v, src) = read_effective_with_source(d.to_str().unwrap()).expect("应落到 v2");
        assert_eq!(
            (v.as_str(), src),
            ("2-5", EffectiveCpuSource::CpusetCpusEffective)
        );
        let _ = fs::remove_dir_all(&d);
    }

    /// 文件位置被建成了目录（读到 EISDIR）：按不可用跳过，落到下一级。
    /// 真机上出现过厂商把节点做成目录、`read_to_string` 一直失败的情况
    #[test]
    fn effective_unreadable_falls_through() {
        let d = tmp("isdir");
        fs::create_dir_all(d.join("cpuset.effective_cpus")).expect("建同名目录");
        write(&d.join("effective_cpus"), "6,7\n");
        let (v, src) = read_effective_with_source(d.to_str().unwrap()).expect("应落到裸名");
        assert_eq!(
            (v.as_str(), src),
            ("6,7", EffectiveCpuSource::EffectiveCpus)
        );
        let _ = fs::remove_dir_all(&d);
    }

    /// 差集只留「自己要了、对方没有」的核：裁剪归因靠它区分
    /// 「核下线」与「组集合限制」，多算或少算一个核就会给出相反的结论
    #[test]
    fn and_not_leaves_only_missing_cpus() {
        let mut s = set(&[4, 5, 6]);
        s.and_not(&set(&[0, 1, 2, 3, 5, 7]));
        assert_eq!(s.to_range_string(), "4,6");
        // 完全包含时结果为空
        let mut t = set(&[4, 5]);
        t.and_not(&set(&[0, 1, 2, 3, 4, 5, 6, 7]));
        assert_eq!(t.count(), 0);
    }

    #[test]
    fn three_clusters_map_by_key_order() {
        let online = set(&[0, 1, 2, 3, 4, 5, 6, 7]);
        let groups = vec![
            (400, set(&[0, 1, 2, 3])),
            (700, set(&[4, 5])),
            (1024, set(&[6, 7])),
        ];
        let (e, p, h, src, degraded) = map_cores(groups, &online, "capacity");
        assert_eq!(e, set(&[0, 1, 2, 3]));
        assert_eq!(p, set(&[4, 5]));
        assert_eq!(h, set(&[6, 7]));
        assert_eq!(src, "capacity");
        assert!(!degraded);
    }

    #[test]
    fn two_clusters_keep_pcore_rules_alive() {
        // 两簇设备 p-core 必须落到末簇，否则规则会被 parse 阶段丢弃
        let online = set(&[0, 1, 2, 3, 4, 5, 6, 7]);
        let groups = vec![(400, set(&[0, 1, 2, 3])), (1024, set(&[4, 5, 6, 7]))];
        let (e, p, h, _, degraded) = map_cores(groups, &online, "capacity");
        assert_eq!(e, set(&[0, 1, 2, 3]));
        assert_eq!(p, set(&[4, 5, 6, 7]));
        assert_eq!(h, set(&[4, 5, 6, 7]));
        assert!(degraded);
    }

    #[test]
    fn single_cluster_aliases_every_semantic_name() {
        let online = set(&[0, 1, 2, 3]);
        let (e, p, h, src, degraded) = map_cores(vec![(1, online)], &online, "fallback");
        assert_eq!(e, online);
        assert_eq!(p, online);
        assert_eq!(h, online);
        assert_eq!(src, "fallback");
        assert!(degraded);
    }

    #[test]
    fn no_groups_falls_back_to_all_online() {
        let online = set(&[0, 1]);
        let (e, p, h, src, degraded) = map_cores(Vec::new(), &online, "max_freq");
        assert_eq!((e, p, h), (online, online, online));
        assert_eq!(src, "fallback");
        assert!(degraded);
    }

    #[test]
    fn four_clusters_merge_middle_into_pcore() {
        let online = set(&[0, 1, 2, 3, 4, 5, 6, 7]);
        let groups = vec![
            (100, set(&[0, 1])),
            (200, set(&[2, 3])),
            (300, set(&[4, 5])),
            (400, set(&[6, 7])),
        ];
        let (e, p, h, _, degraded) = map_cores(groups, &online, "max_freq");
        assert_eq!(e, set(&[0, 1]));
        assert_eq!(p, set(&[2, 3, 4, 5]));
        assert_eq!(h, set(&[6, 7]));
        assert!(!degraded);
    }

    /// 四层机器（1+2+2+3）必须保住原始层：三档视图里 p-core 是中间两层
    /// 的并集，但 S7 选簇要知道真实层数与每层边界
    #[test]
    fn all_tiers_keep_every_cluster_of_four_layer_soc() {
        let online = set(&[0, 1, 2, 3, 4, 5, 6, 7]);
        let entries = vec![
            grp(&[0], 200, 0),
            grp(&[1, 2], 500, 0),
            grp(&[3, 4], 800, 0),
            grp(&[5, 6, 7], 1024, 0),
        ];
        let (tiers, src) = classify_tiers(&entries, &online);
        assert_eq!(src, "capacity");
        assert_eq!(tiers.len(), 4, "四簇不能被压成三档：{:?}", tiers);
        assert_eq!(tiers[0], set(&[0]));
        assert_eq!(tiers[1], set(&[1, 2]));
        assert_eq!(tiers[2], set(&[3, 4]));
        assert_eq!(tiers[3], set(&[5, 6, 7]));

        let (e, p, h, degraded) = derive_cores(&tiers, &online, src);
        assert_eq!(e, set(&[0]));
        assert_eq!(p, set(&[1, 2, 3, 4]));
        assert_eq!(h, set(&[5, 6, 7]));
        assert!(!degraded);
    }

    /// 2+2+4：三档与三层一一对应
    #[test]
    fn all_tiers_two_plus_two_plus_four() {
        let online = set(&[0, 1, 2, 3, 4, 5, 6, 7]);
        let entries = vec![
            grp(&[0, 1], 300, 0),
            grp(&[2, 3], 600, 0),
            grp(&[4, 5, 6, 7], 1024, 0),
        ];
        let (tiers, src) = classify_tiers(&entries, &online);
        assert_eq!(tiers, vec![set(&[0, 1]), set(&[2, 3]), set(&[4, 5, 6, 7])]);
        let (e, p, h, degraded) = derive_cores(&tiers, &online, src);
        assert_eq!((e, p, h), (set(&[0, 1]), set(&[2, 3]), set(&[4, 5, 6, 7])));
        assert!(!degraded);
    }

    /// 1+3+4：层数够三档，但与「小核 4 个」的常见布局一样要求层边界准确
    #[test]
    fn all_tiers_one_plus_three_plus_four() {
        let online = set(&[0, 1, 2, 3, 4, 5, 6, 7]);
        let entries = vec![
            grp(&[0], 200, 0),
            grp(&[1, 2, 3], 700, 0),
            grp(&[4, 5, 6, 7], 1024, 0),
        ];
        let (tiers, src) = classify_tiers(&entries, &online);
        assert_eq!(tiers, vec![set(&[0]), set(&[1, 2, 3]), set(&[4, 5, 6, 7])]);
        let (e, p, h, _) = derive_cores(&tiers, &online, src);
        assert_eq!((e, p, h), (set(&[0]), set(&[1, 2, 3]), set(&[4, 5, 6, 7])));
    }

    /// 单层 / 两层：三档全部降级，all_tiers 仍如实反映层数
    #[test]
    fn all_tiers_single_and_two_layer_degrade() {
        let online = set(&[0, 1, 2, 3]);

        let one = vec![grp(&[0, 1, 2, 3], 1024, 0)];
        let (tiers, src) = classify_tiers(&one, &online);
        assert_eq!(tiers.len(), 1);
        let (e, p, h, degraded) = derive_cores(&tiers, &online, src);
        assert_eq!((e, p, h), (online, online, online));
        assert!(degraded);

        let two = vec![grp(&[0, 1], 512, 0), grp(&[2, 3], 1024, 0)];
        let (tiers, src) = classify_tiers(&two, &online);
        assert_eq!(tiers.len(), 2);
        let (e, p, h, degraded) = derive_cores(&tiers, &online, src);
        // 两档时 p-core 跟随末层，避免 p-core 规则被静默丢成小核
        assert_eq!((e, p, h), (set(&[0, 1]), set(&[2, 3]), set(&[2, 3])));
        assert!(degraded);
    }

    /// 全离线的簇整层消失：不能留一个空层去占 hp-core 的位置
    #[test]
    fn all_tiers_drop_fully_offline_cluster() {
        let online = set(&[0, 1, 2, 3]);
        let entries = vec![
            grp(&[0, 1], 300, 0),
            grp(&[2, 3], 700, 0),
            grp(&[4, 5], 1024, 0), // 整簇离线
        ];
        let (tiers, src) = classify_tiers(&entries, &online);
        assert_eq!(tiers.len(), 2, "离线簇不该占层：{:?}", tiers);
        let (e, p, h, degraded) = derive_cores(&tiers, &online, src);
        assert_eq!(e, set(&[0, 1]));
        assert_eq!(p, set(&[2, 3]), "hp 落回最后仍在线的那层");
        assert_eq!(h, set(&[2, 3]));
        assert!(degraded);
    }

    #[test]
    fn numeric_ranges_respect_present_mask() {
        let present = set(&[0, 2, 4]);
        assert_eq!(parse_cpu_ranges("0-7", Some(&present)), present);
        assert_eq!(parse_cpu_ranges("1-5", Some(&present)), set(&[2, 4]));
    }

    fn topo3() -> CpuTopology {
        CpuTopology {
            present_cpus: set(&[0, 1, 2, 3, 4, 5, 6, 7]),
            present_str: "0-7".into(),
            mems_str: "0".into(),
            cpuset_enabled: true,
            e_core: set(&[0, 1, 2, 3]),
            p_core: set(&[4, 5]),
            hp_core: set(&[6, 7]),
            all_tiers: vec![set(&[0, 1, 2, 3]), set(&[4, 5]), set(&[6, 7])],
            topo_source: "capacity",
            topo_degraded: false,
        }
    }

    /// 占位符与旧语义名必须展开成同一集合：新增写法是为了「配置里一眼看出
    /// 这是按拓扑展开的」，不是为了引入第二套语义
    /// 启动行的层数按原始层，不按三档去重
    #[test]
    fn topo_line_reports_real_cluster_count() {
        let mut t = topo3();
        let line = topo_line(&t);
        assert!(line.contains("核心层 3"), "{}", line);
        assert!(!line.contains("并集"), "三簇不该提并集：{}", line);

        // 四簇：p-core 是中间两层并集，必须写出来
        t.all_tiers = vec![set(&[0]), set(&[1, 2]), set(&[3, 4]), set(&[5, 6, 7])];
        t.p_core = set(&[1, 2, 3, 4]);
        t.hp_core = set(&[5, 6, 7]);
        let line = topo_line(&t);
        assert!(line.contains("核心层 4"), "{}", line);
        assert!(line.contains("p-core 为中间 2 层并集"), "{}", line);

        // 降级：不能说「核心层 N」，否则会被读成分层成功
        t.topo_degraded = true;
        let line = topo_line(&t);
        assert!(line.contains("未能分层"), "{}", line);
        assert!(!line.contains("核心层"), "{}", line);
    }

    #[test]
    fn brace_placeholders_expand_like_legacy_names() {
        let t = topo3();
        assert_eq!(parse_cpu_spec("{e_core}", &t), set(&[0, 1, 2, 3]));
        assert_eq!(parse_cpu_spec("{p_core}", &t), set(&[4, 5]));
        assert_eq!(parse_cpu_spec("{hp_core}", &t), set(&[6, 7]));
        assert_eq!(parse_cpu_spec("{all_core}", &t), t.present_cpus);

        // 旧写法永久兼容，两者结果必须一致
        assert_eq!(parse_cpu_spec("e-core", &t), parse_cpu_spec("{e_core}", &t));
        assert_eq!(
            parse_cpu_spec("hp-core", &t),
            parse_cpu_spec("{hp_core}", &t)
        );

        // 与数字混合、花括号里写连字符都要认
        assert_eq!(parse_cpu_spec("{hp_core},0", &t), set(&[0, 6, 7]));
        assert_eq!(parse_cpu_spec("{hp-core}", &t), set(&[6, 7]));

        // 未知占位符不能悄悄展开成全集——那会把「写错了」变成「绑了所有核」
        assert_eq!(parse_cpu_spec("{x_core}", &t).count(), 0);
        assert!(!is_semantic_core("{x_core}"));
        assert!(is_semantic_core("{e_core}"));
        assert!(is_semantic_core("all-core"));
    }
    fn grp(cpus: &[usize], capacity: u64, max_freq: u64) -> CoreGroup {
        CoreGroup {
            cpus: cpus.to_vec(),
            capacity,
            max_freq,
        }
    }

    #[test]
    fn capacity_complete_ranks_by_capacity_only() {
        // max_freq 顺序与 capacity 相反：混用指标会把首簇排错
        let online = set(&[0, 1, 2, 3, 4, 5, 6, 7]);
        let entries = vec![
            grp(&[0, 1, 2, 3], 400, 3_000_000),
            grp(&[4, 5], 700, 2_000_000),
            grp(&[6, 7], 1024, 1_000_000),
        ];
        let (e, p, h, src, degraded) = classify_cores(&entries, &online);
        assert_eq!(e, set(&[0, 1, 2, 3]));
        assert_eq!(p, set(&[4, 5]));
        assert_eq!(h, set(&[6, 7]));
        assert_eq!(src, "capacity");
        assert!(!degraded);
    }

    #[test]
    fn capacity_partial_switches_whole_ranking_to_max_freq() {
        // 缺 capacity 的簇不能以 0 参与排序，整体改用 max_freq
        let online = set(&[0, 1, 2, 3, 4, 5, 6, 7]);
        let entries = vec![
            grp(&[0, 1, 2, 3], 0, 1_000_000),
            grp(&[4, 5], 700, 2_000_000),
            grp(&[6, 7], 1024, 3_000_000),
        ];
        let (e, p, h, src, degraded) = classify_cores(&entries, &online);
        assert_eq!(e, set(&[0, 1, 2, 3]));
        assert_eq!(p, set(&[4, 5]));
        assert_eq!(h, set(&[6, 7]));
        assert_eq!(src, "max_freq");
        assert!(!degraded);
    }

    #[test]
    fn both_metrics_partial_degrades_to_all_online() {
        let online = set(&[0, 1, 2, 3]);
        let entries = vec![grp(&[0, 1], 0, 1_000_000), grp(&[2, 3], 512, 0)];
        let (e, p, h, src, degraded) = classify_cores(&entries, &online);
        assert_eq!((e, p, h), (online, online, online));
        assert_eq!(src, "fallback");
        assert!(degraded);
    }

    #[test]
    fn cluster_without_metrics_is_not_ranked_as_ecore() {
        // 旧逻辑缺 capacity 时改用 max_freq，该簇 key 落成 0 被排到最前，
        // 与小核簇合并成 e-core；现在两种指标都不完整，整体降级
        let online = set(&[0, 1, 2, 3, 4, 5]);
        let entries = vec![
            grp(&[0, 1], 512, 0),
            grp(&[2, 3], 0, 0),
            grp(&[4, 5], 1024, 0),
        ];
        let (e, p, h, src, degraded) = classify_cores(&entries, &online);
        assert_eq!((e, p, h), (online, online, online));
        assert_eq!(src, "fallback");
        assert!(degraded);
    }

    #[test]
    fn per_cpu_capacity_groups_when_cpufreq_missing() {
        let online = set(&[0, 1, 2, 3, 4, 5]);
        let caps = [400u64, 400, 700, 700, 1024, 1024];
        let entries = group_by_cpu_capacity(&online, |c| caps[c]);
        assert_eq!(entries.len(), 3);
        let (e, p, h, src, degraded) = classify_cores(&entries, &online);
        assert_eq!(e, set(&[0, 1]));
        assert_eq!(p, set(&[2, 3]));
        assert_eq!(h, set(&[4, 5]));
        assert_eq!(src, "capacity");
        assert!(!degraded);
    }

    #[test]
    fn partial_cpu_capacity_without_cpufreq_degrades() {
        // 只有一个 CPU 缺容量时不能只给其余 CPU 分组
        let online = set(&[0, 1, 2, 3]);
        let caps = [512u64, 512, 512, 0];
        let entries = group_by_cpu_capacity(&online, |c| caps[c]);
        assert!(entries.is_empty());
        let (e, p, h, src, degraded) = classify_cores(&entries, &online);
        assert_eq!((e, p, h), (online, online, online));
        assert_eq!(src, "fallback");
        assert!(degraded);
    }

    #[test]
    fn no_metric_degrades_every_semantic_name() {
        let online = set(&[0, 1]);
        let (e, p, h, src, degraded) = classify_cores(&[], &online);
        assert_eq!((e, p, h), (online, online, online));
        assert_eq!(src, "fallback");
        assert!(degraded);
    }

    #[test]
    fn offline_cluster_metrics_do_not_force_degrade() {
        // cpu4-7 离线，该簇指标全缺只影响它自己，不应牵连在线簇的分层
        let online = set(&[0, 1, 2, 3]);
        let entries = vec![
            grp(&[0, 1], 512, 0),
            grp(&[2, 3], 1024, 0),
            grp(&[4, 5, 6, 7], 0, 0),
        ];
        let (e, p, h, src, degraded) = classify_cores(&entries, &online);
        assert_eq!(e, set(&[0, 1]));
        assert_eq!(p, set(&[2, 3]));
        assert_eq!(h, set(&[2, 3]));
        assert_eq!(src, "capacity");
        assert!(degraded);
    }

    /// 写入必须一次完成且不带换行。`writeln!` 会被拆成「数字」+「\n」两次
    /// write，内核收到只有换行的第二段直接返回 EINVAL——线程其实已经迁进去了，
    /// 却被记成失败。2.3.8 的自检就是被这一行判成「本机不接受 cgroup 接管」
    #[test]
    fn attach_task_writes_digits_only_in_one_shot() {
        let dir = std::env::temp_dir().join(format!("ao_attach_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("tasks");
        fs::write(&p, "").unwrap();

        attach_task(p.to_str().unwrap(), 13552).unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"13552", "不得带换行符");
        let _ = fs::remove_dir_all(&dir);
    }

    /// 自检回读的路径口径：/proc/<tid>/cgroup 给的是 `/AppOpt`，
    /// base 给的是 `/dev/cpuset/AppOpt`。修复前两者直接比较，永远不等，
    /// 于是「迁移成功」被读成「线程仍在原组」，cgroup 路被永久关掉
    #[test]
    fn probe_compares_paths_in_same_units() {
        assert_eq!(cgroup_rel("/dev/cpuset/AppOpt"), "/AppOpt");
        assert_eq!(cgroup_rel("/dev/cpuset/AppOpt/"), "/AppOpt");
        assert_eq!(cgroup_rel("/AppOpt"), "/AppOpt");
        assert_eq!(cgroup_rel("/dev/cpuset"), "/");
        assert_eq!(cgroup_rel("/dev/cpuset/"), "/");
        // 真正的失败必须仍然判得出来：线程在别的组
        assert_ne!(cgroup_rel("/dev/cpuset/AppOpt"), "/top-app");
        assert_ne!(cgroup_rel("/dev/cpuset/AppOpt"), "/AppOpt2");
    }

    /// Android 的 cpuset 组名决定线程能不能上大核，分类错一个，
    /// 「尊重系统分组」就会误伤前台线程或白放过后台线程
    #[test]
    fn group_classification_covers_android_sets() {
        assert_eq!(classify_group("/top-app"), SysGroup::TopApp);
        assert_eq!(classify_group("/foreground"), SysGroup::Foreground);
        assert_eq!(classify_group("/foreground/bg"), SysGroup::Foreground);
        assert_eq!(classify_group("/background"), SysGroup::Background);
        assert_eq!(classify_group("/system-background"), SysGroup::Background);
        assert_eq!(classify_group("/restricted"), SysGroup::Background);
        assert_eq!(classify_group("/AppOpt"), SysGroup::Own);
        assert_eq!(classify_group("/AppOpt/4-6"), SysGroup::Own);
        assert_eq!(classify_group("/"), SysGroup::Unknown);
        assert_eq!(classify_group("/camera-daemon"), SysGroup::Other);
    }

    /// 生效集合必须自己按父链求交集：真机 2.3.7 的日志里
    /// `cpuset.effective_cpus` 读不到，导致「可达性」永远未知，
    /// background(0-3) 的线程被硬写 4-6，每分钟几百次 EINVAL
    #[test]
    fn effective_walks_ancestors_and_intersects() {
        let root = std::env::temp_dir().join(format!("ao_walk_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let r = root.to_str().unwrap();
        fs::create_dir_all(root.join("AppOpt/4-6")).unwrap();
        fs::create_dir_all(root.join("background")).unwrap();
        fs::write(root.join("cpus"), "0-7\n").unwrap();
        fs::write(root.join("AppOpt/cpus"), "0-7\n").unwrap();
        fs::write(root.join("AppOpt/4-6/cpus"), "4-6\n").unwrap();
        fs::write(root.join("background/cpus"), "0-3\n").unwrap();

        assert_eq!(
            effective_by_walk(r, "/AppOpt/4-6").as_deref(),
            Some("4-6"),
            "三层交集应等于最内层"
        );
        assert_eq!(effective_by_walk(r, "/background").as_deref(), Some("0-3"));
        assert_eq!(effective_by_walk(r, "/").as_deref(), Some("0-7"));

        // 子组超出父组时必须被裁掉，这正是「内核为什么拒绝」的依据
        fs::write(root.join("AppOpt/4-6/cpus"), "4-9\n").unwrap();
        assert_eq!(effective_by_walk(r, "/AppOpt/4-6").as_deref(), Some("4-7"));

        let _ = fs::remove_dir_all(&root);
    }

    /// v2 的空 `cpuset.cpus` 表示继承父级，v1 的空 `cpus` 表示本组
    /// 没有 CPU。两种语义相反，判错会把「继承全核」当成「无核可用」
    #[test]
    fn effective_handles_v2_inheritance_and_v1_empty() {
        let root = std::env::temp_dir().join(format!("ao_walk2_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let r = root.to_str().unwrap();
        fs::create_dir_all(root.join("top-app")).unwrap();
        fs::create_dir_all(root.join("empty_v1")).unwrap();
        fs::write(root.join("cpuset.cpus"), "0-7\n").unwrap();
        fs::write(root.join("cpuset.mems"), "0\n").unwrap();
        fs::write(root.join("top-app/cpuset.cpus"), "\n").unwrap();
        fs::write(root.join("empty_v1/cpus"), "\n").unwrap();

        assert_eq!(
            effective_by_walk(r, "/top-app").as_deref(),
            Some("0-7"),
            "v2 空值继承父级"
        );
        assert_eq!(
            effective_by_walk(r, "/empty_v1").as_deref(),
            Some(""),
            "v1 空值表示该组不能运行任务"
        );

        // 显式值时 v2 同样要参与交集
        fs::write(root.join("top-app/cpuset.cpus"), "4-7\n").unwrap();
        assert_eq!(effective_by_walk(r, "/top-app").as_deref(), Some("4-7"));

        let _ = fs::remove_dir_all(&root);
    }

    /// 生效集合的文件名 v1/v2 不同，只认一种就会把所有组都判成「未知」
    #[test]
    fn effective_reads_both_cgroup_layouts() {
        let dir = std::env::temp_dir().join(format!("ao_eff_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        fs::write(dir.join("cpuset.effective_cpus"), "0-3\n").unwrap();
        assert_eq!(
            read_effective(dir.to_str().unwrap()).as_deref(),
            Some("0-3")
        );

        fs::remove_file(dir.join("cpuset.effective_cpus")).unwrap();
        fs::write(dir.join("cpuset.cpus.effective"), "4-7\n").unwrap();
        assert_eq!(
            read_effective(dir.to_str().unwrap()).as_deref(),
            Some("4-7")
        );

        fs::remove_file(dir.join("cpuset.cpus.effective")).unwrap();
        assert_eq!(read_effective(dir.to_str().unwrap()), None);
        let _ = fs::remove_dir_all(&dir);
    }

    /// 三种布局各自能被认出来，且顺序是 v1 → v2 → 裸名。
    ///
    /// 顺序不是随便定的：同一个目录里同时存在两种文件只可能是内核在过渡期
    /// 双写，此时 v1 的值才是内核真正用来计算的那个。裸名 `effective_cpus`
    /// 放最后，避免某些 ROM 的无关文件被当成效生集合
    #[test]
    fn effective_source_names_three_layouts_in_order() {
        let dir = std::env::temp_dir().join(format!("ao_effsrc_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let d = dir.to_str().unwrap();

        // 只有 v1
        fs::write(dir.join("cpuset.effective_cpus"), "0-3\n").unwrap();
        assert_eq!(
            read_effective_with_source(d),
            Some(("0-3".to_string(), EffectiveCpuSource::CpusetEffectiveCpus))
        );

        // v1 + v2 同时存在：v1 优先
        fs::write(dir.join("cpuset.cpus.effective"), "4-7\n").unwrap();
        assert_eq!(
            read_effective_with_source(d).map(|(_, s)| s),
            Some(EffectiveCpuSource::CpusetEffectiveCpus)
        );

        // 只剩 v2
        fs::remove_file(dir.join("cpuset.effective_cpus")).unwrap();
        assert_eq!(
            read_effective_with_source(d),
            Some(("4-7".to_string(), EffectiveCpuSource::CpusetCpusEffective))
        );

        // 只剩裸名
        fs::remove_file(dir.join("cpuset.cpus.effective")).unwrap();
        fs::write(dir.join("effective_cpus"), "6-7\n").unwrap();
        assert_eq!(
            read_effective_with_source(d),
            Some(("6-7".to_string(), EffectiveCpuSource::EffectiveCpus))
        );

        // 空文件算「没导出」，不能返回空串——空串会被当成「该组无核」，
        // 与「读不到」的处理方向相反
        fs::write(dir.join("effective_cpus"), "  \n").unwrap();
        assert_eq!(read_effective_with_source(d), None);

        let _ = fs::remove_dir_all(&dir);
    }

    /// 来源的可读名与「是否内核导出」两件事都要对：父链求交的结果
    /// 与导出值在子组越界时可能不同，日志里必须能区分
    #[test]
    fn effective_source_labels_are_distinguishable() {
        assert_eq!(
            EffectiveCpuSource::CpusetEffectiveCpus.label(),
            "cpuset.effective_cpus"
        );
        assert!(EffectiveCpuSource::CpusetCpusEffective.exported());
        assert!(EffectiveCpuSource::EffectiveCpus.exported());
        assert!(!EffectiveCpuSource::FallbackCpus.exported());
        assert!(!EffectiveCpuSource::Unavailable.exported());
    }

    /// 回收判定只放行「无引用 + tasks 为空」的目录：有线程驻留的目录一旦被删，
    /// 线程会瞬间落回 root cpuset，等于把系统分组限制整个绕开
    #[test]
    fn gc_only_reclaims_unreferenced_empty_dirs() {
        let base = std::env::temp_dir().join(format!("ao_gc_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        // 空、无引用 → 可回收
        fs::create_dir_all(base.join("0-3")).unwrap();
        fs::write(base.join("0-3/tasks"), "").unwrap();

        // 空、但被规则引用 → 不可回收
        fs::create_dir_all(base.join("4-7")).unwrap();
        fs::write(base.join("4-7/tasks"), "\n").unwrap();

        // 有线程 → 不可回收
        fs::create_dir_all(base.join("0-7")).unwrap();
        fs::write(base.join("0-7/tasks"), "1234\n").unwrap();

        // 没有 tasks（不是 cgroup 目录 / 读失败）→ 不可回收
        fs::create_dir_all(base.join("6-7")).unwrap();

        let b = base.to_str().unwrap();
        let mut referenced = HashSet::new();
        referenced.insert("4-7".to_string());
        assert!(gc_reclaimable(b, "0-3", &referenced), "空且无引用应回收");
        assert!(!gc_reclaimable(b, "4-7", &referenced), "被引用不能回收");
        assert!(!gc_reclaimable(b, "0-7", &referenced), "有线程不能回收");
        assert!(
            !gc_reclaimable(b, "6-7", &referenced),
            "读不到 tasks 不能回收"
        );

        let _ = fs::remove_dir_all(&base);
        // base 不存在时整体返回 0，不 panic
        assert_eq!(gc_empty_dirs_at(b, &referenced), 0);
    }

    /// 命令行、配置文件、Web 接口、set_base_cpuset 必须共用同一套判据。
    /// 以前命令行只拦 `/`，`-b .` 能过；设置阶段静默拒掉后回落到默认目录，
    /// 于是锁名按 `.` 建、实际却操作 `/dev/cpuset/AppOpt`，两个实例能同时管
    /// 命令行、配置文件、Web 接口、set_base_cpuset 必须共用同一套判据。
    /// 以前命令行只拦 `/`，`-b .` 能过；设置阶段静默拒掉后回落到默认目录，
    /// 于是锁名按 `.` 建、实际却操作 `/dev/cpuset/AppOpt`，两个实例能同时管
    #[test]
    fn cpuset_name_is_validated_consistently() {
        for bad in ["", ".", "..", "a/b", "a..b", "a b", "a\tb"] {
            assert!(validate_cpuset_name(bad).is_err(), "{:?} 应当被拒绝", bad);
        }
        let long = "x".repeat(64);
        assert!(validate_cpuset_name(&long).is_err(), "64 字符应被拒绝");
        for ok in ["AppOpt", "AppOpt-8", "sched_2", &"x".repeat(63)] {
            assert!(validate_cpuset_name(ok).is_ok(), "{:?} 应当通过", ok);
        }
    }

    /// 生效集合缓存的容量上限是硬的：TTL 只保证过期项不被读，
    /// 不能阻止短时间内插入大量未过期路径把表撑大
    #[test]
    fn eff_cache_capacity_is_hard_capped() {
        let now = Instant::now();
        let mut m: EffCache = HashMap::new();
        // 全部在 TTL 内，retain 清不掉，只能靠淘汰最早的一条
        for i in 0..EFF_CACHE_CAP + 32 {
            m.insert(
                format!("/g{i}"),
                (now - Duration::from_millis(i as u64), None),
            );
        }
        eff_make_room(&mut m, now);
        assert!(m.len() < EFF_CACHE_CAP, "容量必须落到上限以下");
        // 写入最早的那条被淘汰，最新插入的保留
        assert!(!m.contains_key(&format!("/g{}", EFF_CACHE_CAP + 31)));
        assert!(m.contains_key("/g0"));
    }

    /// Android 的系统组名必须挡在校验层：init 会直接 chmod/chown 并覆写
    /// 这些目录的 cpus/mems，撞上 `top-app` 就等于改掉系统调度限制
    #[test]
    fn system_group_names_are_rejected() {
        for bad in [
            "top-app",
            "foreground",
            "background",
            "system-background",
            "restricted",
            "system",
            "root",
            "dex2oat",
            "camera-daemon",
        ] {
            assert!(
                validate_cpuset_name(bad).is_err(),
                "{:?} 是系统组，必须拒绝",
                bad
            );
        }
        for ok in ["AppOpt", "appopt", "AppOpt-2", "top-app2", "my-top-app"] {
            assert!(validate_cpuset_name(ok).is_ok(), "{:?} 应当通过", ok);
        }
    }

    /// 已存在的目录只有在「cpus 与我们管理的集合有交集」时才接管。
    /// 无交集说明这是别人的组（另一个模块、厂商自建），一个字节都不能改
    #[test]
    fn base_dir_refuses_foreign_cpus() {
        let d = tmp("foreign-base");
        write(&d.join("cpus"), "0-1\n");
        write(&d.join("mems"), "0\n");
        let p = d.to_str().unwrap();

        assert!(!create_base_dir(p, "4-7", "0"), "无交集必须拒绝接管");
        assert_eq!(
            fs::read_to_string(d.join("cpus")).unwrap().trim(),
            "0-1",
            "拒绝时不能改写原有 cpus"
        );

        // 有交集 = 上一轮自己写的（或 CPU 集合因热插拔缩过），可以接管
        let d2 = tmp("own-base");
        write(&d2.join("cpus"), "4-7\n");
        write(&d2.join("mems"), "0\n");
        assert!(create_base_dir(d2.to_str().unwrap(), "4-6", "0"));
        assert_eq!(
            fs::read_to_string(d2.join("cpus")).unwrap().trim(),
            "4-6",
            "接管后按本次集合重写"
        );
    }

    /// 改名请求只登记、不立刻改全局路径：改了之后释放逻辑就会把旧组
    /// 当成别人的组，只还原亲和性不迁出，线程留在旧目录里
    #[test]
    fn base_rename_is_deferred_and_validated() {
        assert!(
            request_base_cpuset("top-app").is_err(),
            "系统组名不能进改名队列"
        );
        assert!(request_base_cpuset("AppOpt-Next").is_ok());
        assert_eq!(take_pending_base().as_deref(), Some("AppOpt-Next"));
        assert!(take_pending_base().is_none(), "取走后清空");
    }

    /// 我方写过的掩码要能按 tid 查回来：残留窄掩码的归因全靠这条
    #[test]
    fn mask_write_memo_remembers_last_value() {
        let a = parse_cpu_ranges("0-3", None);
        remember_mask_write(910_001, &a);
        let (got, _) = last_mask_write_of(910_001).expect("刚写过就该查得到");
        assert_eq!(got, "0-3");
        // 同一个 tid 再写一次：只留最新值，不重复占位
        let b = parse_cpu_ranges("4-6", None);
        remember_mask_write(910_001, &b);
        assert_eq!(last_mask_write_of(910_001).unwrap().0, "4-6");
        assert!(since_last_mask_write_ms().is_some(), "写过之后必须有时间戳");
    }

    /// 没写过的线程不能凭空给出「我方写过」
    #[test]
    fn mask_write_memo_absent_for_unknown_tid() {
        assert!(last_mask_write_of(910_777).is_none());
    }

    /// 1 秒是「谁先动手」的分界：999ms 算紧随，1000ms 已经算系统侧；
    /// 没写过则不能算
    #[test]
    fn near_write_boundary_is_one_second() {
        assert!(near_write(Some(0)));
        assert!(near_write(Some(999)));
        assert!(!near_write(Some(1_000)));
        assert!(!near_write(Some(5_000)));
        assert!(!near_write(None));
    }

    /// 桶归属只取第一段：系统桶名就是第一段，自建组归到 base 名下
    #[test]
    fn bucket_of_uses_first_segment() {
        assert_eq!(
            bucket_of("/dev/cpuset/background/top/tasks").as_deref(),
            Some("/background")
        );
        assert_eq!(
            bucket_of("/dev/cpuset/AppOpt/4-6/tasks").as_deref(),
            Some("/AppOpt")
        );
        assert_eq!(bucket_of("/proc/123/tasks"), None);
    }

    /// 桶变更行必须带旧值→新值；原值重写不给这一行
    #[test]
    fn bucket_change_describe_names_old_and_new() {
        let ch = BucketChange {
            name: "foreground".into(),
            changed: true,
            old: Some("0-5".into()),
            new: "0-7".into(),
            area: parse_cpu_ranges("0-7", None),
            since_ms: None,
        };
        assert_eq!(ch.describe().as_deref(), Some("foreground 0-5→0-7"));
        let same = BucketChange {
            changed: false,
            ..ch
        };
        assert!(same.describe().is_none());
    }

    /// 桶 `cpus` 被原值重写：inotify 报事件但值没变，不能清退避。
    /// 真机 19 次事件全是 0-7 → 0-7，30 秒阶梯一次没跑完
    #[test]
    fn cpus_event_is_deduped_by_value() {
        let mut m = HashMap::new();
        assert!(cpus_memo_changed(&mut m, "/top-app", "0-7"));
        assert!(!cpus_memo_changed(&mut m, "/top-app", "0-7"));
        assert!(!cpus_memo_changed(&mut m, "/top-app", "0-7"));
        assert!(cpus_memo_changed(&mut m, "/top-app", "0-6"));
        // 读不到 ≠ 变了：返回 false 且不写 memo——把失败值固化成基准，
        // 下一次读到真值反而会被当成一次变更
        assert!(!cpus_memo_changed(&mut m, "/background", ""));
        assert!(m.get("/background").is_none());
        assert!(cpus_memo_changed(&mut m, "/background", "0-3"));
        assert!(!cpus_memo_changed(&mut m, "/background", ""));
    }

    /// 组路径必须补成绝对目录：`group_cpus` 直接拼 `{dir}/cpus`，
    /// 传 `/top-app` 会读成 `/top-app/cpus`（N16 的根因）
    #[test]
    fn group_dir_adds_mount_point_once() {
        assert_eq!(group_dir("/top-app"), "/dev/cpuset/top-app");
        assert_eq!(group_dir("/top-app/"), "/dev/cpuset/top-app");
        assert_eq!(group_dir("/"), "/dev/cpuset");
    }

    /// 整表作废之后必须真的重新读：桶的 cpus 被改时，旧缓存会让这一轮
    /// 把写进去的合法集合判成「被裁」，线程白停 30 秒
    #[test]
    fn invalidate_all_drops_effective_cache() {
        let p = "/dev/cpuset/appopt-test-bucket";
        let _ = group_effective_cached(p);
        let miss0 = EFF_MISS.load(Ordering::Relaxed);
        invalidate_effective_all();
        let _ = group_effective_cached(p);
        assert!(
            EFF_MISS.load(Ordering::Relaxed) > miss0,
            "作废后必须重新求交，不能命中旧缓存"
        );
    }

    /// 按桶作废只清该桶子树：`/system-background` 与 `/background` 是两个
    /// 独立桶，前者被误伤就意味着它的线程要多停一次 30 秒
    #[test]
    fn subtree_key_matching() {
        let r = "/background";
        let pre = "/background/";
        assert!(key_under("/background", r, pre), "桶自己");
        assert!(key_under("/background/", r, pre), "尾斜杠");
        assert!(key_under("/background/top", r, pre), "子桶");
        assert!(
            key_under("/dev/cpuset/background/top", r, pre),
            "绝对路径形态"
        );
        assert!(!key_under("/system-background", r, pre), "同后缀的另一个桶");
        assert!(!key_under("/top-app", r, pre), "不相干的桶");
    }

    /// EINVAL 后的重算：交集非空取交集，空则整组接管，目标本来就在组内则不动
    #[test]
    fn retarget_falls_back_to_group_set() {
        let r = |s: &str| parse_cpu_ranges(s, None);
        // 规则 4-6、线程被压进 /background(0-3)：交集为空 → 整组
        // 快照化之后判据只剩 `narrow`：组允许什么，就写什么
        let snap = |cpus: &str, eff: &str| crate::snap::GroupSnap {
            path: "/background".to_string(),
            tick: 1,
            cpus: Some(cpus.to_string()),
            eff: Some(eff.to_string()),
            exported: true,
            online: None,
        };
        assert_eq!(retarget_from(&r("4-6"), &snap("0-3", "0-3")), Retarget::Empty);
        assert_eq!(retarget_from(&r("4-6"), &snap("0-7", "0-7")), Retarget::Wide);
        assert_eq!(retarget_from(&r("4-6"), &snap("0-5", "0-5")), Retarget::Fixed(r("4-5")));
        // 组比目标宽（eff 0-6 ⊇ 4-6）：目标本来写得进去，EINVAL 另有原因
        assert_eq!(retarget_from(&r("4-6"), &snap("0-7", "0-6")), Retarget::Wide);
        // 部分相交：只写交集，不要整个组
        assert_eq!(retarget_from(&r("0-6"), &snap("0-3", "0-3")), Retarget::Fixed(r("0-3")));
        // 规则 0-6、组只到 0-3：取交集，等价于降档
    }
}
