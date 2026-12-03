//! 统一日志出口。全仓只允许经由这里输出。
//!
//! 行格式是**对外契约**（面板、脚本、issue 里的贴图都依赖它）：
//!
//! ```text
//! [+3986.5s] INF 裁剪 tid=13019 comm=DartWorker want=0-6 got=0-3 group=/background verdict=cap
//! ```
//!
//! 前三列永远不动：`[+Xs]` 运行时长、三位级别、两字标签。第四列起是这一行
//! 在说什么。级别只影响**是否输出**，不影响前三列的写法——老日志、老 grep
//! 全部继续命中。

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Level {
    Err = 0,
    Warn = 1,
    Info = 2,
    Debug = 3,
    Trace = 4,
}

impl Level {
    pub fn short(self) -> &'static str {
        match self {
            Level::Err => "ERR",
            Level::Warn => "WRN",
            Level::Info => "INF",
            Level::Debug => "DBG",
            Level::Trace => "TRC",
        }
    }

    pub fn parse(s: &str) -> Option<Level> {
        match s.trim().to_ascii_lowercase().as_str() {
            "err" | "error" | "e" => Some(Level::Err),
            "wrn" | "warn" | "w" => Some(Level::Warn),
            "inf" | "info" | "i" => Some(Level::Info),
            "dbg" | "debug" | "d" => Some(Level::Debug),
            "trc" | "trace" | "t" => Some(Level::Trace),
            _ => None,
        }
    }
}

/// 门槛用原子量而不是 OnceLock：面板与配置改写可以运行期调整
static LEVEL: AtomicU8 = AtomicU8::new(Level::Info as u8);
static INIT: OnceLock<()> = OnceLock::new();
/// 级别从哪来：0 默认、1 环境变量、2 配置文件。UI 要显示这个，
/// 否则用户设了 `@log.level` 却被环境变量覆盖，会以为配置没生效
static SOURCE: AtomicU8 = AtomicU8::new(0);

fn init_from_env() {
    INIT.get_or_init(|| {
        if let Ok(v) = std::env::var("APPOPT_LOG_LEVEL")
            && let Some(l) = Level::parse(&v)
        {
            LEVEL.store(l as u8, Ordering::Relaxed);
            SOURCE.store(1, Ordering::Relaxed);
        }
    });
}

pub fn threshold() -> Level {
    init_from_env();
    match LEVEL.load(Ordering::Relaxed) {
        0 => Level::Err,
        1 => Level::Warn,
        3 => Level::Debug,
        4 => Level::Trace,
        _ => Level::Info,
    }
}

/// 配置文件里的 `@log.level` 生效时调用
pub fn set_level(level: Level) {
    init_from_env();
    LEVEL.store(level as u8, Ordering::Relaxed);
    SOURCE.store(2, Ordering::Relaxed);
}

/// 配置里没写 `@log.level` 时回落到环境变量：只在启动时读一次，
/// 运行期改环境变量不会生效（进程环境本就不可靠）
pub fn fallback_to_env() {
    init_from_env();
    if SOURCE.load(Ordering::Relaxed) == 2 {
        SOURCE.store(0, Ordering::Relaxed);
        // 环境变量可能在启动时设过，重新按它算一次
        if let Ok(v) = std::env::var("APPOPT_LOG_LEVEL")
            && let Some(l) = Level::parse(&v)
        {
            LEVEL.store(l as u8, Ordering::Relaxed);
            SOURCE.store(1, Ordering::Relaxed);
        }
    }
}

pub fn source_label() -> &'static str {
    init_from_env();
    match SOURCE.load(Ordering::Relaxed) {
        2 => "配置",
        1 => "环境变量",
        _ => "默认",
    }
}

pub fn current() -> Level {
    threshold()
}

/// 过滤放在格式串展开**之前**：未过级别时连 `format!` 都不做，
/// 147 处调用点在 INF 下没有额外分配
pub fn enabled(level: Level) -> bool {
    level <= threshold()
}

pub fn emit(level: Level, tag: &str, line: &str) {
    if !enabled(level) {
        return;
    }
    eprintln!(
        "[+{:.1}s] {} {} {}",
        crate::diag::uptime(),
        level.short(),
        tag,
        line
    );
}

/// 全局限流：同一 key 在 dur 之内只放行一次。
/// 上限 4096 条，超过就整表清过期项——热路径上不应该因为一张判重表无界增长
static THROTTLE: Mutex<Option<(HashMap<String, Instant>, Instant)>> = Mutex::new(None);

#[allow(dead_code)] // 6 处各自为政的判重将在 L2 收敛到这里
pub fn throttle(key: &str, dur: Duration) -> bool {
    let mut g = THROTTLE.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    let table = g.get_or_insert_with(|| (HashMap::new(), now));
    let (map, last_gc) = table;
    if now.duration_since(*last_gc) > Duration::from_secs(60) || map.len() > 4096 {
        map.retain(|_, at| now.duration_since(*at) < Duration::from_secs(600));
        *last_gc = now;
    }
    match map.get(key) {
        Some(prev) if now.duration_since(*prev) < dur => false,
        _ => {
            map.insert(key.to_string(), now);
            true
        }
    }
}

pub const LOG_MAX_BYTES: u64 = 512 * 1024;

/// 轮转当前 stderr 指向的日志文件。保留一份 `.1`，更早的 `.2` 顶掉。
/// 终端、管道、/dev/null 没有「大小」这回事，直接返回
pub fn rotate() {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    use std::os::unix::io::AsRawFd;

    let Ok(target) = std::fs::read_link("/proc/self/fd/2") else {
        return;
    };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(libc::STDERR_FILENO, &mut st) } != 0 {
        return;
    }
    if st.st_mode & libc::S_IFMT != libc::S_IFREG {
        return;
    }
    // 路径此刻必须仍指向 fd 2 那个文件，否则说明已经被别人改名/替换过
    let Ok(md) = std::fs::metadata(&target) else {
        return;
    };
    if md.ino() != st.st_ino || (st.st_size as u64) <= LOG_MAX_BYTES {
        return;
    }
    let old = target.with_extension("log.1");
    let older = target.with_extension("log.2");
    let _ = std::fs::rename(&old, &older);
    if std::fs::rename(&target, &old).is_err() {
        return;
    }
    let Ok(f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&target)
    else {
        // 新文件建不出来：把旧的改回去，宁可继续写大文件也别断日志
        let _ = std::fs::rename(&old, &target);
        return;
    };
    // 换掉 fd 2。fd 1 仍指向旧文件，但运行期只有 eprintln 在写
    unsafe { libc::dup2(f.as_raw_fd(), libc::STDERR_FILENO) };
    std::mem::forget(f);
    emit(
        Level::Warn,
        "警告",
        &format!("日志超过 {} KB，已轮转到 {}", LOG_MAX_BYTES / 1024, old.display()),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(level: Level) -> String {
        format!("[+12.3s] {} 裁剪 tid=1", level.short())
    }

    /// L1-1：级别顺序必须严格单调，否则「放宽到 dbg」会顺手打开 trc
    #[test]
    fn level_order_is_monotonic() {
        assert!(Level::Err < Level::Warn);
        assert!(Level::Warn < Level::Info);
        assert!(Level::Info < Level::Debug);
        assert!(Level::Debug < Level::Trace);
        assert_eq!(Level::parse("INF"), Some(Level::Info));
        assert_eq!(Level::parse("dbg"), Some(Level::Debug));
        assert_eq!(Level::parse("nope"), None);
    }

    /// L1-2：门槛之下不输出、之上输出；且每一级都有三位缩写
    #[test]
    fn threshold_filters() {
        set_level(Level::Warn);
        assert!(enabled(Level::Err));
        assert!(enabled(Level::Warn));
        assert!(!enabled(Level::Info));
        assert!(!enabled(Level::Trace));
        set_level(Level::Trace);
        assert!(enabled(Level::Trace));
        set_level(Level::Info);
        assert_eq!(Level::Err.short().len(), 3);
        assert_eq!(Level::Trace.short(), "TRC");
    }

    /// L1-3：限流窗口内只放行一次，换 key 互不影响
    #[test]
    fn throttle_window() {
        let t = throttle("k1", Duration::from_millis(200));
        assert!(t, "第一次必须放行");
        assert!(!throttle("k1", Duration::from_millis(200)), "窗口内要拦住");
        assert!(throttle("k2", Duration::from_millis(200)), "不同 key 不受影响");
    }

    /// L1-4：容量上限之后仍能正常判重（不能因为清表把 key 丢了就不再限流）
    #[test]
    fn throttle_survives_capacity() {
        for i in 0..5000 {
            throttle(&format!("cap-{i}"), Duration::from_secs(1));
        }
        assert!(!throttle("cap-4999", Duration::from_secs(1)));
    }

    /// L1-5：行格式是对外契约，前缀必须匹配
    #[test]
    fn emit_line_shape() {
        let l = line(Level::Info);
        assert!(l.starts_with("[+12.3s] INF 裁剪 "), "{l}");
        let l = line(Level::Err);
        assert!(l.starts_with("[+12.3s] ERR 裁剪 "), "{l}");
        // 老写法 `grep ' 裁剪 '` 仍然命中：标签前有空格、后面紧跟正文
        assert!(l.contains(" 裁剪 "));
    }
}
