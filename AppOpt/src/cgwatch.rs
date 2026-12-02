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

use std::ffi::CString;
use std::sync::Once;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// 有未处理的桶写入（`tasks` / `cgroup.procs`），主循环应立即跑一轮对账
static PENDING: AtomicBool = AtomicBool::new(false);
/// 桶的 `cpus` 被改过：生效集合整体变了，跑这一轮之前必须先失效缓存
static CPUS_CHANGED: AtomicBool = AtomicBool::new(false);
static STARTED: Once = Once::new();
/// 日志节流：桶写入可能成批出现，每条都打会刷屏
static LAST_LOG: AtomicU64 = AtomicU64::new(0);

/// 是否有待处理的系统桶写入
pub fn pending() -> bool {
    PENDING.load(Ordering::Relaxed)
}

/// 取走「有待处理写入」这个信号。
///
/// 必须在**跑这一轮之前**调用，而不是跑完之后清：清在跑之前，这一轮期间
/// 新到的写入会重新置位，下一轮立刻再跑；清在跑之后，那几毫秒内到达的写入
/// 会被一起吞掉，要退回周期对账（2–6 秒），正好抵消这里的作用
pub fn take() -> bool {
    PENDING.swap(false, Ordering::Relaxed)
}

/// 取走「桶的 cpus 被改过」这个一次性信号。调用方拿到 true 时必须先
/// `cpuset::invalidate_effective_all()`，再跑这一轮对账：缓存里的旧生效集合
/// （`EFF_TTL` 5 秒）会把写进去的合法集合判成 `Trimmed`，白白停 30 秒
pub fn take_cpus_changed() -> bool {
    CPUS_CHANGED.swap(false, Ordering::Relaxed)
}

/// 外部触发一轮（热插拔、组重建），与真实写入同等对待
pub fn kick() {
    PENDING.store(true, Ordering::Relaxed);
}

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
    let (ok, total) = rearm(&fds, root);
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
        // （返回同一个 wd，不会重复入队），所以不必维护 wd 表，也自然
        // 兜住「组被删了又建」这种 watch 失效的情况
        if last_rearm.elapsed() >= Duration::from_secs(5) {
            last_rearm = Instant::now();
            rearm(&fds, root);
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
        let (mut hit_move, mut hit_cpus) = (false, false);
        for i in 0..fds.len() {
            if pfd[i].revents & libc::POLLIN == 0 {
                continue;
            }
            // 非阻塞读完整个队列。不解析事件体：文件 watch 的事件没有 name，
            // 条数也不重要，读到 EAGAIN 为止即可；IN_Q_OVERFLOW 同理，
            // 溢出只丢条数，不代表没发生
            for _ in 0..64 {
                let r = unsafe { libc::read(fds[i], buf.as_mut_ptr().cast(), buf.len()) };
                if r <= 0 {
                    break;
                }
            }
            if i == CPUS_IDX {
                hit_cpus = true;
            } else {
                hit_move = true;
            }
        }
        // cpus 变更要单独记：它的语义是「生效集合变了」，光置 pending 不够
        if hit_cpus {
            CPUS_CHANGED.store(true, Ordering::Relaxed);
        }
        if hit_move || hit_cpus {
            PENDING.store(true, Ordering::Relaxed);
            note_once();
        }
    }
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

fn rearm(fds: &[i32; 3], root: &str) -> (usize, usize) {
    let mut ok = 0;
    let mut total = 0;
    for (idx, path) in watch_paths(root).into_iter().enumerate() {
        total += 1;
        let Ok(c) = CString::new(path) else {
            continue;
        };
        // 组或文件不存在返回 -1，正常：厂商裁剪过的系统没有 restricted
        let fd = fds[idx % FILES.len()];
        if unsafe { libc::inotify_add_watch(fd, c.as_ptr(), libc::IN_MODIFY) } >= 0 {
            ok += 1;
        }
    }
    (ok, total)
}

fn note_once() {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let last = LAST_LOG.load(Ordering::Relaxed);
    if now.saturating_sub(last) >= 10
        && LAST_LOG
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        crate::diag::tag("事件", "系统 cpuset 桶被写入，提前跑一轮对账");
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
        assert!(!pending());
        PENDING.store(true, Ordering::Relaxed);
        assert!(pending());
        assert!(take(), "第一次取走应返回 true");
        assert!(!pending());
        assert!(!take(), "取走后不该再返回 true");
    }

    /// 取走信号之后新到的写入必须仍然可见：这正是「清在跑之前」的意义
    #[test]
    fn write_during_round_is_not_swallowed() {
        let _ = take();
        PENDING.store(true, Ordering::Relaxed);
        assert!(take());
        PENDING.store(true, Ordering::Relaxed); // 这一轮执行期间到达
        assert!(pending(), "跑这一轮期间到达的写入不能被吞");
    }

    #[test]
    fn cpus_changed_is_one_shot() {
        let _ = take_cpus_changed();
        CPUS_CHANGED.store(true, Ordering::Relaxed);
        assert!(take_cpus_changed());
        assert!(!take_cpus_changed());
    }

    #[test]
    fn kick_marks_pending() {
        let _ = take();
        kick();
        assert!(pending());
        assert!(take());
    }
}
