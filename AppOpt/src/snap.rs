//! 组快照：一轮校验内，同一个 cpuset 组只读一次
//!
//! 系统每秒都在改组（桶 `cpus` 改写、整进程迁移、核上下电），而一次
//! 「写进去被裁」的校验要问「组允许什么」最多七次：规划、写前、漂移归类、
//! 写后判定、重绑（读两次）、放弃证据。六次读落在六个瞬间，就会给出互相
//! 矛盾的结论——3.3.2 真机日志里「组 cpus=0-3、`0-6∩0-3=0-3`，结论却说
//! 『不是组的上限』」和「组 cpus=0-3，重绑却报『无收窄』」都是这么来的。
//!
//! 这里把一轮里第一次读到的组状态冻结下来，本轮所有消费者都用它。

use crate::cpuset::{self, CpuSet};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::RwLock;
use std::time::Instant;

/// 当前轮次。每轮入口加一，旧快照随之作废
static TICK: AtomicU64 = AtomicU64::new(1);
/// 本轮内按组路径缓存的现场。第二个字段是这一批快照的取样时刻：
/// 事件驱动路径可能长时间不进新轮次，超过 `MAX_AGE` 就当过期，宁可重读
static STORE: RwLock<Option<(u64, HashMap<String, GroupSnap>, Instant)>> = RwLock::new(None);
/// 真正读盘的次数。只给单测断言「同 tick 只读一次」用
static READS: AtomicU64 = AtomicU64::new(0);

/// 快照最长保鲜时间。正常路径每轮（≤60 秒）就会换一次；这个上限只兜
/// 「只剩事件驱动、迟迟没有新轮次」的极端情形
const MAX_AGE: std::time::Duration = std::time::Duration::from_secs(5);

/// 一个组的完整现场：全是「读到的原文」，不做任何推断
#[derive(Clone, Default, Debug)]
pub struct GroupSnap {
    /// 组路径，如 `/background`
    #[allow(dead_code)] // 证据行不贴路径（面板截断），保留给调试打印
    pub path: String,
    /// 取样时的轮次
    pub tick: u64,
    /// 组自己的 `cpus`（硬上限，不含祖先限制）
    pub cpus: Option<String>,
    /// 生效集合。`exported=false` 时是按父链求交算出来的推测值
    pub eff: Option<String>,
    /// `eff` 是否来自内核导出文件（`cpuset.effective_cpus`）
    pub exported: bool,
    /// 取样瞬间的在线核。核被 core_ctl 下电时，写进去的 bit 会静默消失
    pub online: Option<CpuSet>,
}

/// 写后回读与目标的关系。四态，与 `diag::CapVerdict` 一一对应，
/// 只多一个 `Empty`（组与目标完全不相交，属配置冲突）
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[cfg(test)]
pub enum SnapVerdict {
    /// 内核按组求交后就是这个集合，再写也写不宽
    Cap,
    /// 组允许完整目标：回读偏窄只能是自己上一轮写窄了
    NotCap,
    /// 交集为空：组与目标不相交，不是「裁小」而是配置冲突
    Empty,
    /// 读不到组：不下结论
    Unknown,
}

impl GroupSnap {
    /// 这个组此刻实际能给的集合。三段回退，顺序不能改：
    /// 1) `eff`：导出值时是内核给的，父链值时是按 `cpus` 求交的推测；
    /// 2) `cpus`：忽略祖先限制，**比真实可调度集合更宽**，只当兜底——
    ///    写一个更宽的集合内核只会裁回去，不会出错；
    /// 3) 都没有 → `None`，交给规划层按「不猜」处理（`fit_rule` 判 Open）。
    ///
    /// 最后必须 ∩ 在线集合：核下电时写入的 bit 会静默消失，不先扣掉就会
    /// 把「核不在线」误算成「组裁的」
    pub fn allowed(&self) -> Option<CpuSet> {
        let base = self
            .eff
            .as_deref()
            .map(|s| cpuset::parse_cpu_ranges(s, None))
            .filter(|s| s.count() > 0)
            .or_else(|| {
                self.cpus
                    .as_deref()
                    .map(|s| cpuset::parse_cpu_ranges(s, None))
                    .filter(|s| s.count() > 0)
            })?;
        match self.online {
            Some(online) if online.count() > 0 => {
                let mut x = base;
                x.and(&online);
                (x.count() > 0).then_some(x)
            }
            _ => Some(base),
        }
    }

    /// 目标与组的交集。与目标相同（组不限制）返回 `None`；
    /// 交集为空返回 `Some(空集)`——那是配置冲突，由调用方单列，
    /// 不在这里替用户猜一个「整组接管」
    pub fn narrow(&self, want: &CpuSet) -> Option<CpuSet> {
        let allowed = self.allowed()?;
        let mut inter = *want;
        inter.and(&allowed);
        if inter == *want {
            None
        } else {
            Some(inter)
        }
    }

    /// 回读归类。判定只看这一份快照，写前写后同源
    #[cfg(test)]
    pub fn verdict(&self, want: &CpuSet, actual: &CpuSet) -> SnapVerdict {
        // 判据只有 `verdict::classify` 一处；这里只是把它映射成沿用多年的
        // 三态枚举，别在这里另写一遍交集逻辑（N19：同一谓词三处实现，
        // 修一处另两处仍是旧口径）
        match crate::verdict::classify(want, actual, self.allowed().as_ref()).0 {
            crate::verdict::Kind::Unknown => SnapVerdict::Unknown,
            crate::verdict::Kind::Empty => SnapVerdict::Empty,
            crate::verdict::Kind::Cap => SnapVerdict::Cap,
            _ => SnapVerdict::NotCap,
        }
    }

    /// 规划用的生效集合字符串（已扣掉离线核）。`None` = 不限制/读不到
    pub fn eff_str(&self) -> Option<String> {
        self.allowed().map(|s| s.to_range_string())
    }

    /// 证据行里的一句话：组 cpus 与生效集合
    pub fn evidence(&self) -> String {
        format!(
            "cpus={} effective={}{}",
            self.cpus.clone().unwrap_or_else(|| "读不到".to_string()),
            self.eff.clone().unwrap_or_else(|| "读不到".to_string()),
            if self.exported { "" } else { "(父链)" }
        )
    }
}

fn lock() -> std::sync::RwLockWriteGuard<'static, Option<(u64, HashMap<String, GroupSnap>, Instant)>> {
    STORE.write().unwrap_or_else(|e| e.into_inner())
}

fn read_lock() -> std::sync::RwLockReadGuard<'static, Option<(u64, HashMap<String, GroupSnap>, Instant)>>
{
    STORE.read().unwrap_or_else(|e| e.into_inner())
}

/// 进入新一轮。只由一轮校验的唯一入口调用（`cache::affinity_sync`、
/// `ebpf_mode::full_scan`），**不要**挂在 2 秒主循环上：一轮校验可能跨两次
/// 迭代，挂错会让快照在中途被换掉，矛盾照旧
pub fn begin_round() -> u64 {
    let t = TICK.fetch_add(1, Ordering::SeqCst) + 1;
    let mut g = lock();
    *g = None;
    t
}

/// 当前轮次
pub fn tick() -> u64 {
    TICK.load(Ordering::SeqCst)
}

/// 组的整体失效（桶 `cpus` 被改、CPU 热插拔）。保留快照轮次不变，
/// 只把这一轮已读到的组信息丢掉，下一次 `of` 重新读盘
pub fn invalidate_all() {
    let mut g = lock();
    *g = None;
}

/// 本轮内该路径的组现场。第一次调用读盘，之后返回克隆
pub fn of(path: &str) -> GroupSnap {
    debug_assert!(
        !crate::diag::sink_held(),
        "snap::of 可能读 cgroupfs，不应在 SINK 锁内调用"
    );
    let t = tick();
    {
        let g = read_lock();
        if let Some((tick, map, at)) = g.as_ref()
            && *tick == t
            && at.elapsed() < MAX_AGE
            && let Some(s) = map.get(path)
        {
            return s.clone();
        }
    }
    READS.fetch_add(1, Ordering::Relaxed);
    let (cpus, eff, exported) = cpuset::read_group_files(path);
    let snap = GroupSnap {
        path: path.to_string(),
        tick: t,
        cpus,
        eff,
        exported,
        online: cpuset::online_cpus(),
    };
    {
        let mut g = lock();
        let need_new = g.as_ref().is_none_or(|(tick, _, at)| *tick != t || at.elapsed() >= MAX_AGE);
        if need_new {
            *g = Some((t, HashMap::new(), Instant::now()));
        }
        if let Some((_, map, _)) = g.as_mut() {
            map.insert(path.to_string(), snap.clone());
        }
    }
    snap
}

/// 读盘次数（单测用）
#[allow(dead_code)] // /api/diag 读数统计在 C6 接
pub fn reads() -> u64 {
    READS.load(Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set_of(cpus: &[usize]) -> CpuSet {
        let mut s = CpuSet::new();
        for &c in cpus {
            s.set(c);
        }
        s
    }

    fn snap(cpus: Option<&str>, eff: Option<&str>, exported: bool, online: Option<&[usize]>) -> GroupSnap {
        GroupSnap {
            path: "/x".to_string(),
            tick: 1,
            cpus: cpus.map(|s| s.to_string()),
            eff: eff.map(|s| s.to_string()),
            exported,
            online: online.map(set_of),
        }
    }

    /// U1：回退顺序必须是 eff → cpus → None
    #[test]
    fn allowed_prefers_effective_then_cpus() {
        let s = snap(Some("0-7"), Some("0-3"), true, None);
        assert_eq!(s.allowed(), Some(set_of(&[0, 1, 2, 3])));
        let s = snap(Some("0-3"), None, false, None);
        assert_eq!(s.allowed(), Some(set_of(&[0, 1, 2, 3])));
        let s = snap(None, None, false, None);
        assert_eq!(s.allowed(), None);
    }

    /// U2：在线集合必须在最后求交，离线的核不算「组允许」
    #[test]
    fn allowed_masks_offline_cores() {
        let s = snap(Some("0-7"), Some("0-7"), true, Some(&[0, 1, 2, 3, 4, 5, 6]));
        assert_eq!(s.allowed(), Some(set_of(&[0, 1, 2, 3, 4, 5, 6])));
        assert_eq!(s.narrow(&set_of(&[0, 1, 2, 3, 4, 5, 6, 7])), Some(set_of(&[0, 1, 2, 3, 4, 5, 6])));
    }

    /// U3：目标与组无交集 → Empty，不记 Cap
    #[test]
    fn empty_intersection_is_its_own_state() {
        let s = snap(Some("0-3"), Some("0-3"), true, None);
        assert_eq!(s.narrow(&set_of(&[4, 5, 6])), Some(set_of(&[])));
        assert_eq!(
            s.verdict(&set_of(&[4, 5, 6]), &set_of(&[0, 1, 2, 3])),
            SnapVerdict::Empty
        );
        // 组允许完整目标 → NotCap（这是「自己写窄了」，不是组裁的）
        let s = snap(Some("0-7"), Some("0-7"), true, None);
        assert_eq!(s.narrow(&set_of(&[4, 5, 6])), None);
        assert_eq!(
            s.verdict(&set_of(&[4, 5, 6]), &set_of(&[4, 5])),
            SnapVerdict::NotCap
        );
        // 读回正好是交集 → Cap（3.3.2 那两条自相矛盾的样本）
        let s = snap(Some("0-3"), Some("0-3"), true, None);
        assert_eq!(
            s.verdict(&set_of(&[0, 1, 2, 3, 4, 5, 6]), &set_of(&[0, 1, 2, 3])),
            SnapVerdict::Cap
        );
    }

    /// U4：同 tick 只读一次；换轮次后重读
    #[test]
    fn snapshot_reads_once_per_tick() {
        begin_round();
        let before = reads();
        let a = of("/definitely-not-a-cgroup");
        let b = of("/definitely-not-a-cgroup");
        assert_eq!(reads() - before, 1, "同 tick 第二次读必须命中缓存");
        assert_eq!(a.tick, b.tick);
        begin_round();
        let before = reads();
        let c = of("/definitely-not-a-cgroup");
        assert_eq!(reads() - before, 1, "新轮次必须重读");
        assert!(c.tick > a.tick);
    }
}
