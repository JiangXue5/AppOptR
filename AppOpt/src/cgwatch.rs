//! 系统 cpuset 桶被写入时，立刻叫醒主循环跑一轮对账。
//!
//! system_server 的 `libprocessgroup`、厂商 perfmgr 把受管线程搬进
//! `/dev/cpuset/<bucket>/tasks` 时，`affinity_sync` 只能等下一个周期才发现：
//! eBPF 模式 3 个周期（默认 6 秒），/proc 模式 5 个（10 秒）。这里对系统桶的
//! `tasks` 挂 inotify，写入落盘即置标志，主循环据此提前跑一轮。
//!
//! 实测（6.6 内核）：写 `tasks` 到 `IN_MODIFY` 事件约 213 µs，其中写入本身
//! 占 207 µs，通知成本可以忽略。kernfs 文件之所以有 inotify，是因为
//! `vfs_write()` 在写入成功后统一调 `fsnotify_modify()`，与具体文件系统无关。
//!
//! 不解析事件里的 tid：写 `tasks` 只产生 `IN_MODIFY`，事件里没有进程信息。
//! 而一轮 `affinity_sync` 对几百条线程做 `sched_getaffinity` 短路只要亚毫秒，
//! 比「精确定位再单点重绑」省掉整条链路，也不会引入共享状态的并发问题。

use std::ffi::CString;
use std::sync::Once;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// 有未处理的系统桶写入，主循环应立即跑一轮对账
static PENDING: AtomicBool = AtomicBool::new(false);
static STARTED: Once = Once::new();
/// 日志节流：桶写入可能成批出现，每条都打会刷屏
static LAST_LOG: AtomicU64 = AtomicU64::new(0);

/// 是否有待处理的系统桶写入
pub fn pending() -> bool {
    PENDING.load(Ordering::Relaxed)
}

/// 主循环跑完一轮对账后调用。必须在一轮**结束**时清，不能进门就清：
/// 清早了，这一轮期间新到的写入会被吞掉
pub fn clear() {
    PENDING.store(false, Ordering::Relaxed);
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
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    if fd < 0 {
        crate::diag_warn!("inotify 初始化失败，系统迁移仍按周期对账");
        return;
    }

    // 先挂一次再进循环，否则第一次要等满 5 秒
    rearm(fd, root);
    let mut last_rearm = Instant::now();
    let mut buf = [0u8; 4096];
    loop {
        // 每 5 秒无条件重挂一遍。`inotify_add_watch` 对同一路径是幂等的
        // （返回同一个 wd，不会重复入队），所以不必维护 wd 表，也自然
        // 兜住「组被删了又建」这种 watch 失效的情况
        if last_rearm.elapsed() >= Duration::from_secs(5) {
            last_rearm = Instant::now();
            rearm(fd, root);
        }

        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // 200ms 既是事件等待上限，也是重挂节拍。空闲下每秒 5 次唤醒，
        // 每次只是一次 poll 返回，不读 /proc、不做任何写入
        let n = unsafe { libc::poll(&mut pfd, 1, 200) };
        if n <= 0 || pfd.revents & libc::POLLIN == 0 {
            continue;
        }
        // 非阻塞读完整个队列。不再解析事件体：任何一条 IN_MODIFY 都意味着
        // 「某个桶的 tasks 被写过」，足够叫醒一轮对账；IN_Q_OVERFLOW 同理，
        // 溢出只丢条数，不代表没发生
        for _ in 0..64 {
            let r = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
            if r <= 0 {
                break;
            }
        }
        PENDING.store(true, Ordering::Relaxed);
        note_once();
    }
}

fn rearm(fd: i32, root: &str) {
    for b in BUCKETS {
        let Ok(path) = CString::new(format!("{}/{}/tasks", root, b)) else {
            continue;
        };
        // 组不存在时返回 -1，正常：厂商裁剪过的系统没有 restricted
        unsafe { libc::inotify_add_watch(fd, path.as_ptr(), libc::IN_MODIFY) };
    }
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

    #[test]
    fn pending_roundtrip() {
        clear();
        assert!(!pending());
        PENDING.store(true, Ordering::Relaxed);
        assert!(pending());
        clear();
        assert!(!pending());
    }
}
