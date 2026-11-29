//! 线程角色判定。S7 让位与 RT 提升共用一张表，避免两处口径漂移。
//!
//! 判错方向的代价不对称：把关键线程判成 Worker，会被迁到小核或降频；
//! 把 Worker 判成 Critical，只是少优化一个线程。所以表只收录确认过的名字，
//! 任何拿不准的命名一律 `Unknown`，不参与 S7，也不参与 RT。

/// 线程角色。只用于筛选，不参与允许集合计算。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Role {
    /// 渲染主线程、音频、引擎主循环：既不让位，也不因 S7 被迁移
    Critical,
    /// 延迟敏感但允许在簇内浮动（GL/Vulkan 提交、推理）
    Latency,
    /// 可被调度的工作线程，S7 的主要对象
    Worker,
    /// 后台任务，S7 优先迁出高负载簇
    Background,
    /// 未知命名，保守不动
    Unknown,
}

/// 精确名表，按字符串比较。游戏引擎与主流渲染栈的固定线程名。
const CRITICAL: &[&str] = &[
    "RenderThread",
    "RHIThread",
    "UnityMain",
    "WZ_Main",
    "_DummyMain",
    "__DoubleMain",
    "GPU Submission",
    "AudioTrack",
    "AudioFlinger",
];

const LATENCY: &[&str] = &[
    "GLThread",
    "VkThread",
    "DAVA::RhiThread",
    "TfLite",
    "VulkanThread",
];

/// 延迟敏感但名字带序号/子名，精确比较覆盖不到。
///
/// `hwuiTask*` 是 RenderThread 拉起来的并行绘制任务：迁走会让一帧的绘制
/// 跨簇分叉，比不动更慢，所以归 Latency（`movable()` 为 false）而不是 Worker
/// Flutter 的 UI 与 Raster 线程必须挡在 Worker 之前：comm 上限 15 字符，
/// `io.flutter.worker` 被截成 `io.flutter.work`，与 `io.flutter.ui` 只差几个
/// 字符。用 `io.flutter` 当前缀会把渲染线程一并判成可迁，直接掉帧
const LATENCY_PREFIX: &[&str] = &[
    "hwuiTask",
    "MediaCodec",
    "Chrome_",
    "io.flutter.ui",
    "io.flutter.rast",
    // V8 的编译/GC 线程池。迁走会让 JS 侧下次编译落在小核
    "V8 DefaultWorke",
    "SurfaceFlinger",
    // SystemUI 主线程。comm 被截到 15 字节后是 `ndroid.systemui`（`com.android.sys`
    // 是另一种截法，老 ROM 会这样），两种都收。它不在表里时会落到 Unknown：
    // S7 每轮记一次「未识别」，真机上 25 分钟刷了 480 次，长期占住 top5 名额，
    // 把真正该补命名的 `lu_worker.*` 挤掉；而且一旦哪天被误判成 Worker 迁走，
    // 状态栏与下拉面板会直接掉帧。归 Latency 而不是 Critical：两者都不迁，
    // 但 Critical 会被 RT 提升，把 SystemUI 主线程提成 RT 会抢占前台渲染
    "ndroid.systemui",
    "com.android.sys",
    // MIUI 启动器主线程（`rt-launcher-main` 截到 15 字节）。真机日志里它
    // 长期占着「未识别线程名」top5：不迁是对的，但每轮记一次未识别既刷日志，
    // 也挡着真正的未命名线程。归 Latency 与 SystemUI 同理，不给 RT
    "rt-launcher-mai",
    // 联发科 MAML 调优框架的异步/初始化线程。它们替内核做 placement 决策，
    // 迁走等于把框架自己的判断打断；不迁最安全
    "maml-",
];

/// 前缀表：这类名字带序号，精确比较覆盖不到
const WORKER_PREFIX: &[&str] = &[
    "Thread-",
    "Worker",
    "worker",
    "PoolThread",
    "Job.Thread",
    "AsyncTask",
    "Task-",
    "Loading-",
    "ForkJoinPool",
    // Flutter/Dart 的后台 isolate（真机日志里的 `io.flutter.work` 是
    // `io.flutter.worker` 被截到 15 字符），与 UI/Raster 线程不同，可让位
    "io.flutter.work",
    "DartWorker",
    // 微信 Mars 的异步日志线程，纯写文件
    "mars::xlog",
    // Android 公共前台线程池（`ThreadPoolForegroundWorker` 截断）。与
    // ThreadPoolExecutor 的 pool-N 同族，可让位
    "ThreadPoolForeg",
];

const BACKGROUND_PREFIX: &[&str] = &[
    "bg",
    "Bg",
    "BG",
    "Background",
    "background",
    // 小米的应用冻结/预加载池。名字带 pool 但不符合 pool-N 格式，
    // 真机上是未识别榜第一名（1024 次/分钟）
    "app-frb-pool",
];

/// 线程池的**模式**命名。非游戏应用（IM、电商、浏览器壳）的线程几乎全是
/// 这一类，光靠前缀表一条都命中不了，真机上 60% 的线程因此落到 Unknown。
///
/// 只收「确定是工作线程」的命名：宁可漏掉（少优化一条线程），也不能把
/// 渲染/音频线程判成 Worker（会被迁到小核）。系统线程（`Signal Catcher`、
/// `Binder:*`、`FinalizerDaemon`）不匹配任何一条，仍然落到 Unknown
fn is_worker_pool(name: &str) -> bool {
    // ThreadPoolExecutor 默认命名：pool-3-thread-1
    if let Some(rest) = name.strip_prefix("pool-")
        && rest.starts_with(|c: char| c.is_ascii_digit())
    {
        return true;
    }
    // RxJava：RxCachedThreadScheduler-1 / RxIoScheduler-2 /
    // RxComputationThreadPool-3，微商/淘宝系 SDK 大量使用
    if name.starts_with("Rx") && (name.contains("Scheduler") || name.contains("ThreadPool")) {
        return true;
    }
    // 网络、图片、下载：都是「可让位」的后台工作线程，迁走不伤主线程
    [
        "OkHttp",
        "cronet",
        "Glide",
        "Fresco",
        "ImageLoader",
        "Download",
        "Upload",
    ]
    .iter()
    .any(|p| name.starts_with(p))
}

/// 判定线程角色。空名（包内无线程规则时用户态不读 comm）视为未知。
pub fn role_of(comm: &str) -> Role {
    if comm.is_empty() {
        return Role::Unknown;
    }
    if CRITICAL.contains(&comm) {
        return Role::Critical;
    }
    if LATENCY.contains(&comm) {
        return Role::Latency;
    }
    if LATENCY_PREFIX.iter().any(|p| comm.starts_with(p)) {
        return Role::Latency;
    }
    // 后台判定先于 Worker：`bgWorker` 这类命名应归为后台
    if BACKGROUND_PREFIX.iter().any(|p| comm.starts_with(p)) {
        return Role::Background;
    }
    if WORKER_PREFIX.iter().any(|p| comm.starts_with(p)) || is_worker_pool(comm) {
        return Role::Worker;
    }
    Role::Unknown
}

impl Role {
    /// S7 只对这两类让位；Critical/Latency/Unknown 一律不动
    pub fn movable(self) -> bool {
        matches!(self, Role::Worker | Role::Background)
    }

    /// RT 只提升 Critical：RT 的意义是不能被抢占，Worker 变 RT 会挤掉整个 CFS
    pub fn rt_candidate(self) -> bool {
        matches!(self, Role::Critical)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn critical_names_are_exact() {
        for n in ["RenderThread", "RHIThread", "UnityMain", "GPU Submission"] {
            assert_eq!(role_of(n), Role::Critical, "{n}");
        }
        // 大小写与前缀都不放宽，避免误判
        assert_eq!(role_of("renderthread"), Role::Unknown);
        assert_eq!(role_of("RenderThread2"), Role::Unknown);
    }

    #[test]
    fn latency_names_are_exact() {
        assert_eq!(role_of("GLThread"), Role::Latency);
        assert_eq!(role_of("VkThread"), Role::Latency);
        assert_eq!(role_of("TfLite"), Role::Latency);
    }

    /// SystemUI 主线程的两种截断名都要认：不认识时 S7 每轮记一次未识别
    #[test]
    fn systemui_main_is_known_and_immovable() {
        for n in ["ndroid.systemui", "com.android.sys"] {
            assert_eq!(role_of(n), Role::Latency, "{n}");
            assert!(!role_of(n).movable(), "{n} 不能被 S7 迁走");
            assert!(!role_of(n).rt_candidate(), "{n} 不该被 RT 提升");
        }
    }

    #[test]
    fn worker_prefix_matches_numbered_threads() {
        assert_eq!(role_of("Thread-12"), Role::Worker);
        assert_eq!(role_of("PoolThread"), Role::Worker);
        assert_eq!(role_of("AsyncTask#3"), Role::Worker);
    }

    #[test]
    fn background_wins_over_worker() {
        // `bgWorker` 同时命中 bg 前缀与 Worker 前缀，必须归为后台
        assert_eq!(role_of("bgWorker"), Role::Background);
        assert_eq!(role_of("BackgroundLoad"), Role::Background);
    }

    #[test]
    fn empty_and_unknown_are_unknown() {
        assert_eq!(role_of(""), Role::Unknown);
        assert_eq!(role_of("some.random.name"), Role::Unknown);
    }

    #[test]
    fn only_worker_and_background_are_movable() {
        assert!(Role::Worker.movable());
        assert!(Role::Background.movable());
        assert!(!Role::Critical.movable());
        assert!(!Role::Latency.movable());
        assert!(!Role::Unknown.movable());
    }

    /// 非游戏应用的线程池命名。真机上这类线程占了探测总数的一半以上，
    /// 不收进来 S7 的候选池就一直是空的
    #[test]
    fn java_thread_pools_are_workers() {
        for n in [
            "pool-3-thread-1",
            "pool-12-thread-4",
            "RxCachedThreadScheduler-1",
            "RxIoScheduler-2",
            "RxComputationThreadPool-3",
            "ForkJoinPool-1-worker-2",
            "OkHttp Dispatcher",
            "OkHttp ConnectionPool",
            "cronet-impl-thread",
            "Glide-source-th-0",
            "ImageLoader-1",
            "Download-2",
        ] {
            assert_eq!(role_of(n), Role::Worker, "{n}");
        }
    }

    /// 只有「pool- + 数字」才算线程池。`pool-worker` 这类自定义名不该被误判，
    /// 否则一个前缀就能把所有 `pool` 开头的线程卷进迁移
    #[test]
    fn worker_pool_needs_a_number() {
        assert_eq!(role_of("pool-worker"), Role::Unknown);
        assert_eq!(role_of("pooled"), Role::Unknown);
        assert_eq!(role_of("RxBus"), Role::Unknown);
    }

    /// 运行时与渲染线程必须留在 Unknown/Latency：它们一旦被当成 Worker，
    /// 迁到小核的代价远大于「少优化一条线程」
    #[test]
    fn runtime_threads_stay_unknown() {
        for n in [
            "Signal Catcher",
            "Binder:1234_1",
            "FinalizerDaemon",
            "ReferenceQueueDaemon",
            "HeapTaskDaemon",
            "Jit thread pool",
            "Profile Saver",
        ] {
            assert_eq!(role_of(n), Role::Unknown, "{n}");
        }
        // hwui 并行绘制任务归 Latency：不可迁，但也不再算「未知」
        assert_eq!(role_of("hwuiTask0"), Role::Latency);
        assert_eq!(role_of("hwuiTask12"), Role::Latency);
    }

    /// 真机日志里实际出现的命名。Flutter 的 ui/raster 与 worker 只差几个
    /// 字符，判错一个就是渲染线程被迁走
    #[test]
    fn flutter_threads_are_split_by_role() {
        assert_eq!(role_of("io.flutter.work"), Role::Worker);
        assert_eq!(role_of("io.flutter.ui"), Role::Latency);
        assert_eq!(role_of("io.flutter.rast"), Role::Latency);
        assert_eq!(role_of("DartWorker"), Role::Worker);
        assert_eq!(role_of("mars::xlog"), Role::Worker);
        assert_eq!(role_of("V8 DefaultWorke"), Role::Latency);
        assert_eq!(role_of("SurfaceFlinger"), Role::Latency);
        // 没有 `io.flutter` 这种宽前缀，未知变体仍不动
        assert_eq!(role_of("io.flutter.foo"), Role::Unknown);
    }

    #[test]
    fn only_critical_is_rt_candidate() {
        assert!(Role::Critical.rt_candidate());
        for r in [Role::Latency, Role::Worker, Role::Background, Role::Unknown] {
            assert!(!r.rt_candidate(), "{:?}", r);
        }
    }

    /// 真机 7 小时日志里「未识别线程名」长期被这几个占满（每轮各计一次）。
    /// 它们要么是系统 UI 主线程，要么是厂商调优框架，都不该被 S7 迁走
    #[test]
    fn vendor_threads_leave_unknown() {
        assert_eq!(role_of("rt-launcher-mai"), Role::Latency, "启动器主线程");
        assert_eq!(role_of("maml-async-runt"), Role::Latency, "MTK MAML");
        assert_eq!(role_of("maml-init-runti"), Role::Latency, "MTK MAML");
        assert_eq!(role_of("ThreadPoolForeg"), Role::Worker, "公共前台池");
        assert_eq!(role_of("app-frb-pool"), Role::Background, "小米冻结池");
        // 这些都是「不动」或「可让位」，没有一个是 RT 候选
        assert!(!Role::Latency.rt_candidate());
        assert!(!Role::Background.rt_candidate());
    }
}
