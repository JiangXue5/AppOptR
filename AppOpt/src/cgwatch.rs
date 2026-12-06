//! 系统 cpuset 桶被写入时，立刻叫醒主循环跑一轮对账。
//!
//! system_server 的 `libprocessgroup`、厂商 perfmgr 改动受管线程的归属时，
//! `affinity_sync` 只能等下一个周期才发现：eBPF 模式 3 个周期（默认 6 秒），
//! /proc 模式 5 个（10 秒）。这里对系统桶挂 inotify，写入落盘即置标志，
//! 主循环据此提前跑一轮。
//!
//! 每个桶要看三个文件，原因是它们各自对应一条独立的改写路径：
//!
//! - `tasks`：按线程迁移，`libprocessgroup` 的主路径
//! - `cgroup.procs`：整进程迁移，部分 vendor / 旧 HAL 走这里。它与 `tasks`
//!   是两个 inode，只 watch 后者会整条漏掉
//! - `cpus`：性能模式切换改桶的核集合，内核会**当轮**把组内线程的掩码按新
//!   集合重设，既不写 `tasks` 也不经过 `sched_setaffinity` 系统调用
//!
//! 实测（6.6 内核）：写 `tasks` 到 `IN_MODIFY` 事件约 213 µs，其中写入本身
//! 占 207 µs，通知成本可以忽略。kernfs 文件之所以有 inotify，是因为
//! `vfs_write()` 在写入成功后统一调 `fsnotify_modify()`，与具体文件系统无关。
//!
//! 不解析事件里的 tid：写这些文件只产生 `IN_MODIFY`，事件里没有进程信息。
//! 而一轮 `affinity_sync` 对几百条线程做 `sched_getaffinity` 短路只要亚毫秒，
//! 比「精确定位再单点重绑」省掉整条链路，也不会引入共享状态的并发问题。

use std::collections::HashMap;
use std::ffi::CString;
use std::sync::Once;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Android 自己维护的 cpuset 桶。
///
/// 只 watch 受管线程可能被搬进去的几个：`system` / `root` / `dex2oat` /
/// `camera-daemon` 不 watch——受管线程不会去那里，而这些桶的写入反而频繁，
/// 白叫醒主循环。
const BUCKETS: &[&str] = &[
    "top-app",
    "foreground",
    "background",
    "system-background",
    "restricted",
];

/// 每个桶要看的文件。下标即 fd 下标，读到哪个 fd 就知道是哪一类变更
const FILES: &[&str] = &["tasks", "cgroup.procs", "cpus"];

/// 桶 `cpus` 在内层数组里的下标：它同时要作废生效集合缓存，与另外两个不同
const CPUS_IDX: usize = 2;

/// inotify 事件掩码。写死数值而不是 `libc::IN_*`：它是内核 ABI，与平台
/// 头文件版本无关，而且 `libc` 在不同目标上给的整数类型不一致，每次都要转
const IN_MODIFY: u32 = 0x0000_0002;
const IN_Q_OVERFLOW: u32 = 0x0000_4000;
const IN_IGNORED: u32 = 0x0000_8000;

/// 全部桶的位图。事件溢出（`IN_Q_OVERFLOW`）时按「所有桶都变了」保守处理
const ALL_BUCKETS: u32 = (1u32 << BUCKETS.len()) - 1;

/// 有未处理的桶写入（`tasks` / `cgroup.procs`）。位图，每个 bit 对应一个桶
static MOVED: AtomicU32 = AtomicU32::new(0);
/// 桶的 `cpus` 被改过。位图，调用方据此只作废受影响的桶
static CPUS_DIRTY: AtomicU32 = AtomicU32::new(0);
/// 桶写入的单调序号。位图会被 `take()` 清空，而「这一轮之后桶有没有再被写」
/// 需要跨轮比较——用序号而不是再借一个位图，是因为调用方只要回答
/// 「我上次看到的序号和现在一样吗」，不需要知道是哪个桶
static MOVES_SEQ: AtomicU32 = AtomicU32::new(0);
static STARTED: Once = Once::new();
/// 日志节流：桶写入可能成批出现，每条都打会刷屏
static LAST_LOG: AtomicU64 = AtomicU64::new(0);

/// 是否有待处理的系统桶写入。
///
/// 只看 `MOVED`：`CPUS_DIRTY` 由主循环每轮开头单独取走，取走时会 `kick()`
/// 补一个 `MOVED` 位。让 `pending()` 也看 `CPUS_DIRTY` 会出问题——主循环
/// 中途的 `take()` 只清 `MOVED`，dirty 不清会让等待时间一直是 0，空转成死循环
pub fn pending() -> bool {
    MOVED.load(Ordering::Relaxed) != 0
}

/// 取走「有线程被搬动」这个信号，返回是否清掉了东西。
///
/// 必须在**跑这一轮之前**调用，而不是跑完之后清：清在跑之前，这一轮期间
/// 新到的写入会重新置位，下一轮立刻再跑；清在跑之后，那几毫秒内到达的写入
/// 会被一起吞掉，要退回周期对账（2–6 秒），正好抵消这里的作用。
///
/// **不清 `CPUS_DIRTY`**——它由每轮开头单独取走，在这里顺手清掉会把
/// 「桶的核集合变了」这件事吞掉，缓存留到 TTL 过期才失效
pub fn take() -> bool {
    MOVED.swap(0, Ordering::Relaxed) != 0
}

/// 取走「哪些桶的 cpus 被改了」。调用方应对每个置位的桶作废生效集合缓存
/// 并让受影响的退避失效：缓存里的旧生效集合（`EFF_TTL` 5 秒）会把写进去的
/// 合法集合判成 `Trimmed`，白白停 30 秒
/// 当前桶写入序号。一轮开始时取一次，结束时再取一次比对
pub fn seq() -> u32 {
    MOVES_SEQ.load(Ordering::Relaxed)
}

/// 自 `seq` 之后是否有过任何桶写入（线程迁移或桶核集合变更）
pub fn wrote_since(seq: u32) -> bool {
    MOVES_SEQ.load(Ordering::Relaxed) != seq
}

pub fn take_cpus_dirty() -> u32 {
    CPUS_DIRTY.swap(0, Ordering::Relaxed)
}

/// 位图里置位的桶名，给日志用
pub fn names(mask: u32) -> Vec<&'static str> {
    BUCKETS
        .iter()
        .enumerate()
        .filter(|(i, _)| mask & (1 << i) != 0)
        .map(|(_, b)| *b)
        .collect()
}

/// 外部触发一轮（热插拔、组重建），与真实写入同等对待。
/// 热插拔是全局事件，这里把全部桶都标上，调用方仍会走全表作废
pub fn kick() {
    MOVED.store(ALL_BUCKETS, Ordering::Relaxed);
}

/// 下标记到桶：`watch_paths` 是「桶在外层、文件在内层」
fn bucket_of(idx: usize) -> usize {
    idx / FILES.len()
}

/// 幂等启动。cpuset 未启用时调用方不该调；重复调用只生效一次
pub fn spawn() {
    STARTED.call_once(|| {
        // base 形如 `/dev/cpuset/AppOpt`，系统桶与它同级
        let base = crate::cpuset::base_cpuset();
        let Some((root, _)) = base.rsplit_once('/') else {
            return;
        };
        let root = root.to_string();
        let spawned = std::thread::Builder::new()
            .name("cgwatch".into())
            .spawn(move || run(&root));
        if spawned.is_err() {
            crate::diag_warn!("cgwatch 线程启动失败，系统迁移仍按周期对账");
        }
    });
}

fn run(root: &str) {
    // 按文件类型分别开 fd，而不是一个 fd 挂 15 个路径：事件体里没有路径，
    // 单 fd 分不出「线程被搬走」和「桶的核集合变了」，后者必须先丢缓存
    let mk = || unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    let fds = [mk(), mk(), mk()];
    if fds.iter().any(|&f| f < 0) {
        crate::diag_warn!("inotify 初始化失败，系统迁移仍按周期对账");
        for &f in &fds {
            if f >= 0 {
                unsafe { libc::close(f) };
            }
        }
        return;
    }

    // 先挂一次再进循环，否则第一次要等满 5 秒
    let mut map: [HashMap<i32, usize>; 3] = std::array::from_fn(|_| HashMap::new());
    let (ok, total) = rearm(&fds, root, &mut map);
    if ok == 0 {
        crate::diag_warn!(
            "系统桶路径一个都挂不上（{} 个），系统迁移仍按周期对账",
            total
        );
    }
    let mut last_rearm = Instant::now();
    let mut buf = [0u8; 4096];
    loop {
        // 每 5 秒无条件重挂一遍。`inotify_add_watch` 对同一路径是幂等的
        // （返回同一个 wd），所以重挂只是兜住「组被删了又建」这种情况；
        // wd 变了说明 inode 换了，映射里旧的那条会由 IN_IGNORED 清掉
        if last_rearm.elapsed() >= Duration::from_secs(5) {
            last_rearm = Instant::now();
            rearm(&fds, root, &mut map);
        }

        let mut pfd: [libc::pollfd; 3] = std::array::from_fn(|i| libc::pollfd {
            fd: fds[i],
            events: libc::POLLIN,
            revents: 0,
        });
        // 200ms 既是事件等待上限，也是重挂节拍。空闲下每秒 5 次唤醒，
        // 每次只是一次 poll 返回，不读 /proc、不做任何写入
        let n = unsafe { libc::poll(pfd.as_mut_ptr(), 3, 200) };
        if n <= 0 {
            continue;
        }
        let (mut moved, mut dirty) = (0u32, 0u32);
        for i in 0..fds.len() {
            if pfd[i].revents & libc::POLLIN == 0 {
                continue;
            }
            // 非阻塞读到 EAGAIN。事件体里的 wd 只在**单个 inotify 实例内**
            // 唯一：三个 fd 各自从 1 开始编号，所以映射必须按 (fd, wd) 建，
            // 只按 wd 查会把 `cpus` 变更认成 `tasks` 变更
            loop {
                let r = unsafe { libc::read(fds[i], buf.as_mut_ptr().cast(), buf.len()) };
                if r <= 0 {
                    break;
                }
                for (wd, mask) in parse_events(&buf[..r as usize]) {
                    if mask & IN_Q_OVERFLOW != 0 {
                        // 队列溢出只丢条数，但丢的那几条里可能有 cpus 变更。
                        // 保守当「全都变了」——多作废一次缓存，比漏掉强
                        moved |= ALL_BUCKETS;
                        dirty |= ALL_BUCKETS;
                        continue;
                    }
                    if mask & IN_IGNORED != 0 {
                        // inode 没了（组被删/重建）：这条 watch 已经失效，
                        // 重挂时会拿到新 wd 并重新入表
                        map[i].remove(&wd);
                        continue;
                    }
                    if mask & IN_MODIFY == 0 {
                        continue;
                    }
                    let Some(&b) = map[i].get(&wd) else {
                        continue;
                    };
                    if i == CPUS_IDX {
                        dirty |= 1 << b;
                    } else {
                        moved |= 1 << b;
                    }
                }
            }
        }
        // 先置位再判断：两个位图都要在 take 之前写入，才不会被这一轮的
        // `take()` 落下
        if dirty != 0 {
            CPUS_DIRTY.fetch_or(dirty, Ordering::Relaxed);
        }
        if moved != 0 {
            MOVED.fetch_or(moved, Ordering::Relaxed);
        }
        if moved != 0 || dirty != 0 {
            MOVES_SEQ.fetch_add(1, Ordering::Relaxed);
        }
        // 核集合变更不在这里打：主循环拿到位图后会打一行带桶名与核范围的
        // 日志，两处都打就变成紧挨着的两条同义句
        if moved != 0 {
            note_once(moved);
        }
    }
}

/// inotify 事件头 16 字节：wd(i32) mask(u32) cookie(u32) len(u32) + name。
/// 抽成纯函数，测试不用真开 inotify
fn parse_events(buf: &[u8]) -> Vec<(i32, u32)> {
    let mut out = Vec::new();
    let mut off = 0usize;
    while off + 16 <= buf.len() {
        let wd = i32::from_ne_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]);
        let mask = u32::from_ne_bytes([buf[off + 4], buf[off + 5], buf[off + 6], buf[off + 7]]);
        let len = u32::from_ne_bytes([buf[off + 12], buf[off + 13], buf[off + 14], buf[off + 15]])
            as usize;
        out.push((wd, mask));
        off += 16 + len;
    }
    out
}

/// 一个桶要挂的全部路径。抽成纯函数，测试不用真开 inotify
fn watch_paths(root: &str) -> Vec<String> {
    let mut out = Vec::with_capacity(BUCKETS.len() * FILES.len());
    for b in BUCKETS {
        for f in FILES {
            out.push(format!("{}/{}/{}", root, b, f));
        }
    }
    out
}

fn rearm(fds: &[i32; 3], root: &str, map: &mut [HashMap<i32, usize>; 3]) -> (usize, usize) {
    let mut ok = 0;
    let mut total = 0;
    for (idx, path) in watch_paths(root).into_iter().enumerate() {
        total += 1;
        let Ok(c) = CString::new(path) else {
            continue;
        };
        // 组或文件不存在返回 -1，正常：厂商裁剪过的系统没有 restricted
        let fidx = idx % FILES.len();
        let wd = unsafe { libc::inotify_add_watch(fds[fidx], c.as_ptr(), IN_MODIFY) };
        if wd >= 0 {
            ok += 1;
            map[fidx].insert(wd, bucket_of(idx));
        }
    }
    (ok, total)
}

/// 日志节流：桶写入可能成批出现，每条都打会刷屏。这里按「哪些桶」说，
/// 因为排查时最重要的问题是「谁在抖」——61 次/112 分钟全是同一个桶，
/// 那是厂商在反复切性能档，AppOpt 只该跟随；分散在多个桶才是系统状态在变
/// 「桶被写入」日志的限流窗口。3.3.3 真机 652 秒里 20 条同类行，
/// 逐条打只把真正有用的那一行埋掉
const NOTE_ONCE_GAP: std::time::Duration = std::time::Duration::from_secs(60);

fn note_once(moved: u32) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let last = LAST_LOG.load(Ordering::Relaxed);
    if now.saturating_sub(last) >= NOTE_ONCE_GAP.as_secs()
        && LAST_LOG
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        crate::diag::tag(
            "事件",
            &format!(
                "系统 cpuset 桶被写入（{} 线程变动），提前跑一轮对账",
                names(moved).join("/")
            ),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// base 的最后一段是自己的组名，父目录才是系统桶所在
    #[test]
    fn root_is_parent_of_base() {
        let base = "/dev/cpuset/AppOpt";
        let (root, name) = base.rsplit_once('/').unwrap();
        assert_eq!(root, "/dev/cpuset");
        assert_eq!(name, "AppOpt");
    }

    /// 自己改 base 名之后，父目录仍然是系统桶所在
    #[test]
    fn root_survives_base_rename() {
        let (root, _) = "/dev/cpuset/AppOpt_2".rsplit_once('/').unwrap();
        assert_eq!(root, "/dev/cpuset");
    }

    /// 三条改写路径都要挂上，少一条就有一条改法看不见
    #[test]
    fn watch_paths_cover_all_buckets_and_files() {
        let p = watch_paths("/dev/cpuset");
        assert_eq!(p.len(), BUCKETS.len() * FILES.len());
        for need in [
            "top-app/tasks",
            "top-app/cgroup.procs",
            "top-app/cpus",
            "restricted/cgroup.procs",
        ] {
            assert!(
                p.iter().any(|x| x.ends_with(need)),
                "缺 {need}：{p:?}"
            );
        }
    }

    #[test]
    fn pending_roundtrip() {
        let _ = take();
        let _ = take_cpus_dirty();
        assert!(!pending());
        MOVED.store(1, Ordering::Relaxed);
        assert!(pending());
        assert!(take(), "第一次取走应返回 true");
        assert!(!pending());
        assert!(!take(), "取走后不该再返回 true");
    }

    /// 取走信号之后新到的写入必须仍然可见：这正是「清在跑之前」的意义
    #[test]
    fn write_during_round_is_not_swallowed() {
        let _ = take();
        MOVED.store(1, Ordering::Relaxed);
        assert!(take());
        MOVED.store(1, Ordering::Relaxed); // 这一轮执行期间到达
        assert!(pending(), "跑这一轮期间到达的写入不能被吞");
        let _ = take();
    }

    #[test]
    fn cpus_dirty_is_one_shot() {
        let _ = take_cpus_dirty();
        CPUS_DIRTY.store(0b101, Ordering::Relaxed);
        assert_eq!(take_cpus_dirty(), 0b101);
        assert_eq!(take_cpus_dirty(), 0);
    }

    #[test]
    fn kick_marks_every_bucket() {
        let _ = take();
        kick();
        assert!(pending());
        assert!(take(), "热插拔是全局事件，不能被当成「没有变动」");
    }

    /// 下标记到桶：watch_paths 是「桶外层、文件内层」，15 条里每 3 条同桶
    #[test]
    fn index_maps_to_bucket() {
        assert_eq!(bucket_of(0), 0);
        assert_eq!(bucket_of(2), 0);
        assert_eq!(bucket_of(3), 1);
        assert_eq!(bucket_of(14), 4);
    }

    /// 事件体里的 wd 必须能定位到具体桶，否则「按桶作废」无从谈起
    #[test]
    fn parse_events_reads_wd_and_mask() {
        // 两条事件：wd=3 的 IN_MODIFY（无 name），wd=7 的 IN_IGNORED
        let mut buf = Vec::new();
        for (wd, mask) in [(3i32, IN_MODIFY), (7, IN_IGNORED)] {
            buf.extend_from_slice(&wd.to_ne_bytes());
            buf.extend_from_slice(&mask.to_ne_bytes());
            buf.extend_from_slice(&0u32.to_ne_bytes()); // cookie
            buf.extend_from_slice(&0u32.to_ne_bytes()); // len
        }
        let ev = parse_events(&buf);
        assert_eq!(ev, vec![(3, IN_MODIFY), (7, IN_IGNORED)]);
    }

    /// 带 name 的事件要把 name 长度算进步进，否则后续事件全错位
    #[test]
    fn parse_events_skips_name_bytes() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&1i32.to_ne_bytes());
        buf.extend_from_slice(&IN_MODIFY.to_ne_bytes());
        buf.extend_from_slice(&0u32.to_ne_bytes());
        buf.extend_from_slice(&8u32.to_ne_bytes()); // name 占 8 字节（含 NUL）
        buf.extend_from_slice(b"tasks\0\0\0");
        buf.extend_from_slice(&2i32.to_ne_bytes());
        buf.extend_from_slice(&IN_MODIFY.to_ne_bytes());
        buf.extend_from_slice(&0u32.to_ne_bytes());
        buf.extend_from_slice(&0u32.to_ne_bytes());
        assert_eq!(parse_events(&buf), vec![(1, IN_MODIFY), (2, IN_MODIFY)]);
    }

    #[test]
    fn names_lists_only_set_bits() {
        assert_eq!(names(0), Vec::<&str>::new());
        assert_eq!(names(0b00110), vec!["foreground", "background"]);
    }
}
