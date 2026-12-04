//! 前后台降档（融合方案第十二节）。
//!
//! 只在用户显式打开 `@foreground_demote=on` 时参与决策，默认关闭——
//! 默认配置下的绑核结果必须与 2.6.1 逐核一致。
//!
//! 判据按「应用」而不是「线程」：同进程的所有线程共享一个 stune 组与一个
//! `oom_score_adj`，逐线程各判一次既浪费读取、又会在边界值上得出互相矛盾
//! 的结论（几百个线程里一半降一半不降）。
//!
//! 顺序上先看系统 schedtune 组，再看 `oom_score_adj`。cpuset 组名在接管后
//! 就丢了，stune 组是 AMS 每次切前后台都会同步改写、我们又从不碰的那份。
//! 未知一律不动：把前台线程误降成小核的代价远大于少降一个后台线程。

use std::collections::HashMap;
use std::fs;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::cpuset::{CpuSet, CpuTopology, SysGroup};
use crate::lock_ignore_poison;

/// `oom_score_adj` 达到这个值视为后台。
///
/// 不能取 900（cached）：游戏切到后台后往往先停在 previous app（700），
/// 要等系统真把它回收成 cached 才到 900，中间几分钟都判不出来——「切后台了
/// 还占着大核」就是这么来的。700 与 Android 的 `PREVIOUS_APP_ADJ` 对齐：
/// 应用不在前台就降，回到前台立刻恢复。可见（visible 100）、常驻通知
/// （perceptible 200）、前台服务（200~250）不降，分屏、画中画、后台播放
/// 这类「用户仍在使用」的进程因此不会被误压到小核
const BACKGROUND_OOM: i32 = 700;

/// 进程级判定的缓存时长。同进程所有线程共用一个结论，逐线程各读一次
/// `/proc/<tid>/cgroup` 纯属浪费；1 秒足够让切后台在下一个复核周期前被发现，
/// 又不会让几百个线程变成几百次 open
const APP_CACHE_TTL: Duration = Duration::from_secs(1);
const APP_CACHE_CAP: usize = 64;

static APP_CACHE: Mutex<Option<HashMap<i32, (Instant, bool, u64)>>> = Mutex::new(None);

/// 前后台判定要保持多久才允许翻转。
///
/// 系统桶的 `cpus` 与 stune 组在息屏/亮屏、抬腕、AOD 之间会连着抖几秒：
/// 真机日志里 24 次息屏紧跟着 24 次点亮，其中 8 次间隔不到 30 秒。每抖一次
/// 就整批线程在 0-3 与 0-6 之间搬一遍，写入量成百上千，绑核结果却什么都没变。
/// 让「后台」这个结论站住 8 秒再翻，短抖动就被整段吃掉
const FLIP_HOLD: Duration = Duration::from_secs(8);

/// pid → (进程启动时刻, 已确认的稳定状态, 与它不一致的原始值首次出现的时刻)。
/// 第一个字段才是对外的结论，第三个字段只在翻转窗口里有意义。
/// 启动时刻用来识别「同一个 pid 换了一个进程」——不带它，新进程会继承
/// 旧进程的后台结论，最长 8 秒
static APP_STABLE: Mutex<Option<HashMap<i32, (u64, bool, Option<Instant>)>>> = Mutex::new(None);

/// 原始判定加滞回：与已确认状态不一致的读数必须连续出现 `FLIP_HOLD`，
/// 才允许翻转。首次见到的进程直接以原始值为准，不额外等 8 秒
fn with_hysteresis(pid: i32, start: u64, raw: bool, now: Instant) -> bool {
    let mut guard = lock_ignore_poison(&APP_STABLE);
    let map = guard.get_or_insert_with(HashMap::new);
    if map.len() >= APP_CACHE_CAP {
        map.retain(|_, (_, _, since)| since.is_some_and(|t| now.saturating_duration_since(t) < FLIP_HOLD));
    }
    // 启动时刻变了 = 这个号已经被另一个进程拿走，结论与滞回窗口全部作废
    if map.get(&pid).is_some_and(|(s, _, _)| *s != start) {
        map.remove(&pid);
    }
    match map.get_mut(&pid) {
        None => {
            map.insert(pid, (start, raw, None));
            raw
        }
        Some((_, stable, pending)) => {
            if *stable == raw {
                *pending = None;
                return *stable;
            }
            match pending {
                Some(at) if now.saturating_duration_since(*at) >= FLIP_HOLD => {
                    *stable = raw;
                    *pending = None;
                    raw
                }
                Some(_) => *stable,
                None => {
                    *pending = Some(now);
                    *stable
                }
            }
        }
    }
}

/// 读 `oom_score_adj`。读不到返回 `None`，调用方按「不知道」处理，不猜
pub fn oom_score_adj(tid: i32) -> Option<i32> {
    fs::read_to_string(format!("/proc/{tid}/oom_score_adj"))
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// 进程此刻是不是后台。缓存 1 秒，同进程的线程共用一次读取。
///
/// 返回 `None` 表示两个信号都读不到（进程刚退出、或内核没挂 stune）。
/// 调用方一律按「前台」处理：判错方向的代价不对称
pub fn app_background(pid: i32) -> Option<bool> {
    let now = Instant::now();
    {
        let mut guard = lock_ignore_poison(&APP_CACHE);
        let map = guard.get_or_insert_with(HashMap::new);
        if let Some(&(at, bg, _)) = map.get(&pid)
            && now.saturating_duration_since(at) < APP_CACHE_TTL
        {
            return Some(bg);
        }
    }
    // 先判定、再读身份：进程已退出时 `probe` 就失败了，省掉一次 /proc 读。
    // 身份读失败（刚好退出）按 0 处理，这一轮结论照旧，下一轮按新进程重判
    let raw = probe_background(pid)?;
    let start = crate::lifecycle::identity_of(pid)
        .map(|i| i.start_time)
        .unwrap_or(0);
    let bg = with_hysteresis(pid, start, raw, now);
    let mut guard = lock_ignore_poison(&APP_CACHE);
    let map = guard.get_or_insert_with(HashMap::new);
    if map.len() >= APP_CACHE_CAP {
        map.retain(|_, (at, _, _)| now.saturating_duration_since(*at) < APP_CACHE_TTL);
    }
    map.insert(pid, (now, bg, start));
    Some(bg)
}

/// 真正的判定：`oom_score_adj` 优先，stune 组次之。
///
/// 顺序不能反。`oom_score_adj` 是 AMS 按进程状态直接写的，前台进程拿不到
/// 700（`PREVIOUS_APP_ADJ`）及以上；stune 在部分 ROM 上滞后——后台播放、
/// 常驻通知、厂商 boost 都会让已经进了 `/background` 的进程继续停在
/// `top-app`。先看 stune 会把这条硬信号整个挡掉
fn probe_background(pid: i32) -> Option<bool> {
    let oom = oom_score_adj(pid);
    if oom.is_some_and(|v| v >= BACKGROUND_OOM) {
        return Some(true);
    }
    if let Some(g) = crate::cpuset::stune_group(pid) {
        match g {
            SysGroup::Background => return Some(true),
            SysGroup::TopApp | SysGroup::Foreground => return Some(false),
            _ => {}
        }
    }
    oom.map(|v| v >= BACKGROUND_OOM)
}

/// 线程此刻是不是后台。
///
/// `Background` 组直接回答「是」。`/top-app`、`/foreground` 不再无条件判
/// 前台：previous app、刚降级的前台服务都还挂在这两个组里，组名只说明
/// 系统把它放在哪，不说明它还在前台。这两个组也走一次进程级信号（有 1 秒
/// 缓存，同进程共用一个结论），读不到时按前台处理——判错方向的代价不对称
pub fn is_background(pid: i32, group: SysGroup) -> bool {
    match group {
        SysGroup::Background => true,
        _ => app_background(pid).unwrap_or(false),
    }
}

/// 降档目标（小核集合）。拓扑未分层时三档指向同一个全集，降档没有意义，
/// 返回 `None` 让调用方保持原集合
pub fn floor_of(topo: &CpuTopology) -> Option<CpuSet> {
    if topo.topo_degraded || topo.e_core.count() == 0 {
        return None;
    }
    // 小核集合可能含离线核，但执行层会按组生效集合/亲和性求交，
    // 这里不做额外裁剪：裁剪一次就要多维护一份「在线」快照
    Some(topo.e_core)
}

/// 该不该对这一条线程降档。
///
/// - 用户开了开关
/// - 系统已经把它放进 `/background`：这是物理约束，显式线程规则也压不过
/// - 否则线程没有命中显式线程规则（用户写明的绑定优先于自动策略），
///   且确实判成后台
pub fn should_demote(enabled: bool, is_thread_rule: bool, pid: i32, group: SysGroup) -> bool {
    if !enabled {
        return false;
    }
    // `/background` 只有小核。规则写的是中核/大核时，目标与组生效集合
    // 无交集，`sched_setaffinity` 与 `cpuset_can_attach` 都会拒绝——
    // 「显式规则优先」在这里是一张空头支票：每轮注定失败一次，诊断还会
    // 写成「核不可调度，下轮重试」。只有靠 stune/oom 推断出来的后台才
    // 让位给显式规则，因为那种情况下规则在自己组里是写得进去的
    if group == SysGroup::Background {
        return true;
    }
    !is_thread_rule && is_background(pid, group)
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

    fn topo(e: &[usize], p: &[usize], h: &[usize], degraded: bool) -> CpuTopology {
        CpuTopology {
            present_cpus: set(&[0, 1, 2, 3, 4, 5, 6, 7]),
            present_str: "0-7".into(),
            mems_str: "0".into(),
            cpuset_enabled: true,
            e_core: set(e),
            p_core: set(p),
            hp_core: set(h),
            all_tiers: vec![],
            topo_source: "capacity",
            topo_degraded: degraded,
        }
    }

    #[test]
    fn floor_is_e_core_when_layered() {
        let t = topo(&[0, 1, 2, 3], &[4, 5], &[6, 7], false);
        assert_eq!(floor_of(&t), Some(set(&[0, 1, 2, 3])));
    }

    /// 未分层时三档都是全集，降档会把全部核再写一遍，纯属浪费
    #[test]
    fn floor_is_none_when_degraded() {
        let t = topo(&[0, 1, 2, 3], &[0, 1, 2, 3], &[0, 1, 2, 3], true);
        assert_eq!(floor_of(&t), None);
    }

    /// 短抖动要被吃掉：3 秒的「后台」读数不能翻转，8 秒后必须翻转；
    /// 回到前台同理。息屏/抬腕抖动是 0-3↔0-6 反复搬运的主要来源
    #[test]
    fn background_flip_needs_hold() {
        let t0 = Instant::now();
        assert!(!with_hysteresis(7701, 42, false, t0), "首次见到直接以原始值为准");
        assert!(!with_hysteresis(7701, 42, true, t0 + Duration::from_secs(1)), "1 秒不够");
        assert!(!with_hysteresis(7701, 42, true, t0 + Duration::from_secs(3)), "3 秒不够");
        // 中途回到前台：待定计时清零，不能累计
        assert!(!with_hysteresis(7701, 42, false, t0 + Duration::from_secs(4)));
        assert!(!with_hysteresis(7701, 42, true, t0 + Duration::from_secs(8)), "重新计时");
        assert!(with_hysteresis(7701, 42, true, t0 + Duration::from_secs(17)));
        // 翻转后同样要站住 8 秒才能回前台
        assert!(with_hysteresis(7701, 42, false, t0 + Duration::from_secs(18)));
        assert!(!with_hysteresis(7701, 42, false, t0 + Duration::from_secs(26)));
    }

    #[test]
    fn background_group_is_demoted() {
        assert!(is_background(1, SysGroup::Background));
    }

    /// 前台组不再无条件判前台：previous app 还挂在 top-app 上，
    /// 组名本身不足以下结论。读不到进程级信号时按前台处理
    #[test]
    fn foreground_groups_fall_back_to_process_signal() {
        assert!(!is_background(i32::MAX - 7, SysGroup::TopApp));
        assert!(!is_background(i32::MAX - 7, SysGroup::Foreground));
    }

    /// 接管组与未知组读不到任何信号时按前台处理：不知道就不动
    #[test]
    fn unknown_oom_does_not_demote() {
        assert!(!is_background(i32::MAX - 7, SysGroup::Own));
        assert!(!is_background(i32::MAX - 7, SysGroup::Unknown));
    }

    /// 显式线程规则优先只适用于「推断出来的后台」。系统已经把它放进
    /// `/background` 时，那里只有小核，规则写的中核/大核是一条空头支票
    #[test]
    fn background_group_overrides_thread_rule() {
        assert!(should_demote(true, true, 1, SysGroup::Background));
        assert!(!should_demote(true, true, 1, SysGroup::Own));
        assert!(should_demote(true, false, 1, SysGroup::Background));
        assert!(!should_demote(false, false, 1, SysGroup::Background));
    }
}
