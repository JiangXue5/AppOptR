//! 归因判定的**唯一**实现：给定「期望 / 实际 / 组允许集合」出结论。
//!
//! 过去同一个谓词（`actual == expect ∩ allowed`）散在三处：写前 `note_drift`、
//! 写后 `handle_trimmed`、汇总 `periodic_summary`，每处各写一遍，修一处另两处
//! 仍是旧口径。这里收成一个纯函数，入口只负责构造现场，不再各自判断。

use crate::cpuset::CpuSet;

/// 判定现场：判定那一刻的线程与组。**不许在打印时重读**——判定与打印相隔
/// 最多 60 秒，中间线程可能已被系统搬组，重读就会印出「组 cpus=0-3」而判定
/// 用的是另一个时刻的 0-7（N18 的自相矛盾行就是这么来的）
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct VerdictCtx {
    pub tid: i32,
    /// 进程启动时间（防 tid 复用）。拿不到时为 None，仅作辅助证据
    pub start_time: Option<u64>,
    /// 判定那一刻线程所在组
    pub path: String,
    /// 组自己 `cpus` 原文。`None` = 读不到
    pub cpus: Option<String>,
    /// 组生效集合原文。`exported=false` 时是父链推算的弱证据
    pub eff: Option<String>,
    /// `eff` 是否由内核导出
    pub exported: bool,
    /// 采样时的轮次
    pub tick: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Kind {
    /// 组与目标完全不相交：配置冲突，不是「裁小」
    Empty,
    /// 读回正好是「期望 ∩ 组允许」：组上限，稳态
    Cap,
    /// 读回是期望的真子集：被裁窄
    Clip,
    /// 读回是期望的超集：被重置/写宽
    Reset,
    /// 互不包含：被挪簇
    Shift,
    /// 组归属或允许集合读不到
    Unknown,
}

#[cfg(test)]
impl Kind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Kind::Empty => "无交集",
            Kind::Cap => "组上限",
            Kind::Clip => "被裁窄",
            Kind::Reset => "被重置",
            Kind::Shift => "被挪簇",
            Kind::Unknown => "组未知",
        }
    }
}

/// 判定表（与历史行为等价，只是收在一处）：
///
/// | 条件 | Kind |
/// |---|---|
/// | `allowed` 读不到 | `Unknown` |
/// | `expect ∩ allowed = ∅` | `Empty` |
/// | `actual == expect ∩ allowed` | `Cap` |
/// | `actual ⊂ expect` | `Clip` |
/// | `expect ⊂ actual` | `Reset` |
/// | 其余 | `Shift` |
///
/// 返回交集，供调用方打印「取交只能是 X」——它必须是这里算出来的那个集合，
/// 不能拿回读顶替（N11 的错句）
pub(crate) fn classify(
    expect: &CpuSet,
    actual: &CpuSet,
    allowed: Option<&CpuSet>,
) -> (Kind, CpuSet) {
    let Some(a) = allowed else {
        return (Kind::Unknown, CpuSet::new());
    };
    let mut inter = *expect;
    inter.and(a);
    if inter.count() == 0 {
        return (Kind::Empty, inter);
    }
    let kind = if inter == *actual {
        Kind::Cap
    } else if actual.subset_of(expect) {
        Kind::Clip
    } else if expect.subset_of(actual) {
        Kind::Reset
    } else {
        Kind::Shift
    };
    (kind, inter)
}

/// 用现场里的字符串还原「组允许集合」。顺序与 `GroupSnap::allowed` 一致：
/// 先 `eff`（内核导出或父链推算），没有再退回组自己的 `cpus`
pub(crate) fn allowed_from(cpus: Option<&str>, eff: Option<&str>) -> Option<CpuSet> {
    let parse = |s: &str| {
        let set = crate::cpuset::parse_cpu_ranges(s, None);
        (set.count() > 0).then_some(set)
    };
    eff.and_then(parse).or_else(|| cpus.and_then(parse))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(xs: &[usize]) -> CpuSet {
        let mut s = CpuSet::new();
        for &x in xs {
            s.set(x);
        }
        s
    }

    /// 组允许 0-3、期望 0-6、读回 0-3：这是组上限
    #[test]
    fn intersection_counts_as_cap() {
        let (k, inter) = classify(&set(&[0, 1, 2, 3, 4, 5, 6]), &set(&[0, 1, 2, 3]), Some(&set(&[0, 1, 2, 3])));
        assert_eq!(k, Kind::Cap);
        assert_eq!(inter, set(&[0, 1, 2, 3]));
    }

    /// 组允许完整目标、读回却是子集：不是组裁的，是别人写窄了
    #[test]
    fn subset_below_full_group_is_clip() {
        let (k, inter) = classify(&set(&[0, 1, 2, 3, 4, 5, 6]), &set(&[0, 1, 2, 3]), Some(&set(&[0, 1, 2, 3, 4, 5, 6, 7])));
        assert_eq!(k, Kind::Clip);
        assert_eq!(inter, set(&[0, 1, 2, 3, 4, 5, 6]));
    }

    /// 读回比期望还宽：被重置（桶重设、外部写宽）
    #[test]
    fn superset_is_reset() {
        assert_eq!(
            classify(&set(&[0, 1, 2, 3]), &set(&[0, 1, 2, 3, 4, 5, 6, 7]), Some(&set(&[0, 1, 2, 3, 4, 5, 6, 7]))).0,
            Kind::Reset
        );
    }

    /// 互不包含：挪簇
    #[test]
    fn crossing_sets_are_shift() {
        assert_eq!(
            classify(&set(&[0, 1, 2, 3]), &set(&[4, 5]), Some(&set(&[0, 1, 2, 3, 4, 5, 6, 7]))).0,
            Kind::Shift
        );
    }

    /// 组与目标无交集：配置冲突，不能记成「组把它裁到 0 个」
    #[test]
    fn empty_intersection_is_empty() {
        let (k, inter) = classify(&set(&[4, 5, 6]), &set(&[0, 1]), Some(&set(&[0, 1, 2, 3])));
        assert_eq!(k, Kind::Empty);
        assert_eq!(inter.count(), 0);
    }

    /// 组读不到：未知，任何结论都不能下
    #[test]
    fn missing_group_is_unknown() {
        assert_eq!(classify(&set(&[0]), &set(&[0]), None).0, Kind::Unknown);
    }

    /// 只读回组 `cpus` 也能判定（`eff` 缺失时的退路）
    #[test]
    fn allowed_falls_back_to_cpus() {
        assert_eq!(allowed_from(Some("0-6"), None), Some(set(&[0, 1, 2, 3, 4, 5, 6])));
    }

    /// 两者都空才是「读不到」，空串不能被当成 0 个核
    #[test]
    fn empty_strings_are_not_allowed() {
        assert_eq!(allowed_from(Some(""), Some("")), None);
        assert_eq!(allowed_from(None, None), None);
    }

    /// 交集必须由期望与组共同决定，回读不参与
    #[test]
    fn intersection_ignores_actual() {
        let want = set(&[4, 5, 6]);
        let allowed = set(&[0, 1, 2, 3, 4, 5]);
        let (_, a) = classify(&want, &set(&[4, 5]), Some(&allowed));
        let (_, b) = classify(&want, &set(&[0, 1]), Some(&allowed));
        assert_eq!(a, b);
        assert_eq!(a, set(&[4, 5]));
    }

    /// 组上限覆盖「读回等于交集」的全部情形，包括全等
    #[test]
    fn exact_match_is_cap() {
        assert_eq!(classify(&set(&[4, 5]), &set(&[4, 5]), Some(&set(&[4, 5, 6]))).0, Kind::Cap);
    }

    /// 空期望不能 panic，也不能判成 Cap
    #[test]
    fn empty_expect_is_empty_intersection() {
        let (k, inter) = classify(&CpuSet::new(), &CpuSet::new(), Some(&set(&[0])));
        assert_eq!(k, Kind::Empty);
        assert_eq!(inter.count(), 0);
    }

    /// 所有 Kind 都有稳定的日志名，改文案时不会漏
    #[test]
    fn kind_names_are_stable() {
        assert_eq!(Kind::Cap.as_str(), "组上限");
        assert_eq!(Kind::Clip.as_str(), "被裁窄");
        assert_eq!(Kind::Unknown.as_str(), "组未知");
    }
}
