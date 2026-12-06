#![recursion_limit = "256"] // json! 字段多了会撞默认 128
#![cfg(any(target_os = "linux", target_os = "android"))]
#[cfg(target_pointer_width = "32")]
compile_error!("AppOpt requires 64-bit target due to cpu_set_t binary layout assumptions");

mod apply_affinity;
mod arbiter;
mod auto_assign;
mod background;
mod cache;
mod cgwatch;
mod cmd;
mod config;
mod cpuset;
mod diag;
mod diag_fmt;
mod ebpf_mode;
mod evict;
mod lifecycle;
mod load;
mod log;
mod pmu;
mod pmu_allocator;
mod pmu_lambda;
mod policy;
mod proc_mode;
mod roles;
mod rt;
mod rule_edit;
mod rule_match;
mod sched;
mod screen;
mod snap;
mod verdict;
mod web;

use std::env;
use std::fs;
use std::os::unix::io::AsRawFd;
use std::process;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use crate::apply_affinity::{
    AffinityOutcome, ApplyErrorKind, ApplyReason, ApplyReport, Readback, apply_and_verify,
};
use crate::cache::ProcCache;
use crate::config::{
    AppConfig, CHECK_INTERVAL, CONFIG_FILE, CURRENT_CONFIG, SchedMode, config_loader, init_inotify,
    load_config,
};
use crate::cpuset::{init_cpu_topo, set_base_cpuset};
use crate::ebpf_mode::{
    DROPPED_TOTAL, EbpfState, affinity_check, comm_map_init, config_rescan, ebpf_init,
    event_dispatch, full_scan, reconcile,
};
use crate::proc_mode::{ProcScanState, cache_sync};
use crate::sched::SchedState;
use crate::web::{
    MODE_FORCE, SETTINGS_FILE, WEB_ENABLED, WEB_STATS, WebStats, cache_stats, settings_load,
    settings_save, web_start,
};

pub const MAX_PKG_LEN: usize = 128;
pub const MAX_THREAD_LEN: usize = 32;

pub static CONFIG_UPDATED: AtomicBool = AtomicBool::new(false);
/// 上一份总账打出的累计轮次，用来算「本窗口轮次」
static LAST_ROUND: AtomicU64 = AtomicU64::new(0);

/// 自动模式下 eBPF 初始化失败后的放弃标记，用户强制切换时清除
pub static EBPF_GAVE_UP: AtomicBool = AtomicBool::new(false);

/// 取锁，忽略 poison。
///
/// poison 只说明有线程持锁时 panic 过，锁保护的数据对本进程而言仍是那个临界区
/// 最后一次写下的完整状态（缓存、计数器、账本都是就地更新）。为了「数据可能
/// 不一致」而让整个守护进程随 panic 一起停摆，代价更大：进程一退，已绑的线程
/// 和 RT 时间片就没人回收了。
///
/// 但也不能每次访问都报一遍：`into_inner` 不会清掉 poison 标志，不清的话之后
/// 每一次 lock 都走这里，日志会被同一句警告刷满，把真正有用的行挤出去。
/// 只报一次，然后把标志清掉。
pub(crate) fn lock_ignore_poison<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(e) => {
            static WARNED: AtomicBool = AtomicBool::new(false);
            if !WARNED.swap(true, Ordering::Relaxed) {
                eprintln!("警告: 互斥锁中毒（持锁线程曾 panic），已忽略并继续");
            }
            let guard = e.into_inner();
            mutex.clear_poison();
            guard
        }
    }
}

fn print_help(prog_name: &str) {
    println!("Usage: {} [OPTIONS]", prog_name);
    println!("Options:");
    println!("  -c <config_file>   指定配置文件 (默认: ./applist.conf)");
    println!("  -s <interval>      设置检查间隔(秒) (必须>=1, 默认: 2)");
    println!("  -b <cpuset_name>   指定 BASE_CPUSET 目录名 (默认: AppOpt)");
    println!("  -w                 启用网页前端 (仅本机 127.0.0.1:8889)");
    println!("  -v                 显示程序版本");
    println!("  -h                 显示帮助信息");
    println!();
    println!("示例:");
    println!("  {} -c /data/applist.conf -s 3", prog_name);
    println!("  {} -b MyAppOpt", prog_name);
    println!();
    println!("应用设置保存于 ./AppOpt.json，首次运行自动创建；");
    println!("命令行参数优先于设置文件，web 端修改会写回该文件。");
    println!();
    println!("规则格式:");
    println!("  # 注释以 # 或 // 开头");
    println!("  com.example=0-3           包级规则，绑定到 CPU 0-3");
    println!("  com.example=e-core        语义核心，绑定到全部小核");
    println!("  com.example=p-core        语义核心，绑定到全部中核");
    println!("  com.example=hp-core       语义核心，绑定到全部大核");
    println!("  com.example={{hp_core}}    同上，占位符写法（按拓扑展开，与旧写法等价）");
    println!();
    println!("  块语法，包级规则 + 线程规则");
    println!("  com.example {{");
    println!("    RenderThread=6-7");
    println!("    Thread-1=0-5");
    println!("  }}");
    println!("  线程 RenderThread 绑定到 CPU 6-7");
    println!("  线程 Thread-1 绑定到 CPU 0-5");
}

/// 单实例锁的持有者，进程退出（含被 kill）时由内核自动释放
struct InstanceLock {
    // 句柄存活即持锁，无需手动解锁
    _file: fs::File,
}

/// 退出标志。信号处理函数里只做原子写，真正的清理放回主循环
static SHUTDOWN: AtomicBool = AtomicBool::new(false);

/// 屏态翻转间隔短于这个值，就在日志里标成「疑似抖动」。
/// 12 秒能盖住 AOD 抬手亮屏（4~8 秒）又不误伤真实的锁屏-解锁操作
const SCREEN_FLIP_BRIEF: Duration = Duration::from_secs(12);

extern "C" fn on_exit_signal(_sig: libc::c_int) {
    SHUTDOWN.store(true, Ordering::Release);
}

/// 注册 SIGTERM / SIGINT。模块停止一般靠 pkill，不接这个信号
/// RT 时间片就只能等下次启动恢复
fn install_exit_handler() {
    unsafe {
        libc::signal(
            libc::SIGTERM,
            on_exit_signal as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGINT,
            on_exit_signal as *const () as libc::sighandler_t,
        );
    }
}

/// 同一 cpuset 目录只允许一个进程管理，不同 -b 名称各自成锁、仍可并行。
///
/// 锁文件与可执行文件同目录（模块安装后即模块目录），文件内的 PID 仅用于冲突提示。
/// 目录不可写、SELinux 受限等情况一律视为“锁不可用”并放行，避免模块整体失效。
fn instance_lock(cpuset_name: &str) -> Option<InstanceLock> {
    let dir = env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .or_else(|| env::current_dir().ok())
        .unwrap_or_else(|| ".".into());
    let path = dir.join(format!(".AppOpt.{}.lock", cpuset_name));
    let file = match fs::OpenOptions::new().create(true).append(true).open(&path) {
        Ok(f) => f,
        Err(e) => {
            crate::diag::tag(
                "警告",
                &format!("无法创建锁文件 {}（{}），跳过单实例检查", path.display(), e),
            );
            return None;
        }
    };
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
            let holder = fs::read_to_string(&path).unwrap_or_default();
            let holder = holder.trim();
            if holder.is_empty() {
                crate::diag::tag(
                    "失败",
                    &format!("已有实例在管理 cpuset 目录 {}，本进程退出", cpuset_name),
                );
            } else {
                crate::diag::tag(
                    "失败",
                    &format!(
                        "已有实例（pid {}）在管理 cpuset 目录 {}，本进程退出",
                        holder, cpuset_name
                    ),
                );
            }
            crate::diag::tag("警告", "如需并行，请用 -b 指定不同的 cpuset 目录名");
            process::exit(0);
        }
        crate::diag::tag(
            "警告",
            &format!(
                "锁文件 {} 加锁失败（{}），跳过单实例检查",
                path.display(),
                err
            ),
        );
        return None;
    }
    // 仅作冲突提示用途，不参与运行判定
    let _ = fs::write(&path, format!("{}\n", process::id()));
    Some(InstanceLock { _file: file })
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let prog_name = &args[0];

    // 参数解析先行，-v/-h/错误用法在设置加载前退出，不产生文件副作用
    let (mut cli_cfg, mut cli_interval, mut cli_cpuset, mut cli_web) = (None, None, None, false);

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "-c" => {
                i += 1;
                if i < args.len() {
                    cli_cfg = Some(args[i].clone());
                } else {
                    eprintln!("错误: -c 需要指定配置文件路径");
                    process::exit(1);
                }
            }
            "-s" => {
                i += 1;
                if i < args.len() {
                    let val: u64 = match args[i].parse() {
                        Ok(v) if v >= 1 => v,
                        _ => {
                            eprintln!("无效的时间间隔: {}", args[i]);
                            eprintln!("间隔必须是 >=1 的整数");
                            process::exit(1);
                        }
                    };
                    cli_interval = Some(val);
                } else {
                    eprintln!("错误: -s 需要指定时间间隔");
                    process::exit(1);
                }
            }
            "-w" => {
                cli_web = true;
            }
            "-b" => {
                i += 1;
                if i < args.len() {
                    // 与 set_base_cpuset 同一个判据：这里放过去的怪名字，
                    // 到了设置阶段会被拒，锁名与实际目录就对不上了
                    if let Err(why) = crate::cpuset::validate_cpuset_name(&args[i]) {
                        eprintln!("无效的 cpuset 目录名: {}（{}）", args[i], why);
                        process::exit(1);
                    }
                    cli_cpuset = Some(args[i].clone());
                } else {
                    eprintln!("错误: -b 需要指定 cpuset 目录名");
                    process::exit(1);
                }
            }
            "-v" => {
                if crate::ebpf_mode::ebpf_probe() {
                    println!("AppOpt 版本 {} eBPF", env!("CARGO_PKG_VERSION"));
                } else {
                    println!("AppOpt 版本 {}", env!("CARGO_PKG_VERSION"));
                }
                process::exit(0);
            }
            "-h" => {
                print_help(prog_name);
                process::exit(0);
            }
            other => {
                eprintln!("未知选项: {}", other);
                print_help(prog_name);
                process::exit(1);
            }
        }
        i += 1;
    }

    // 应用设置持久化于 AppOpt.json，命令行参数优先覆盖
    let st = settings_load(SETTINGS_FILE);
    let config_file = cli_cfg.unwrap_or(st.config_file);
    let sleep_interval = cli_interval.unwrap_or(st.check_interval);
    let cpuset_name = cli_cpuset.unwrap_or(st.cpuset_name);
    let web_enable = cli_web || st.web_enable;

    // 单实例锁贯穿整个运行生命周期，先于 cpuset 初始化，避免重复建目录与双份绑核
    let _instance = instance_lock(&cpuset_name);

    // 启动块第一行：版本 + pid + 墙钟 + 本次真正生效的参数。
    // 日志是追加写的，模块重启后同一文件里会有多段 [+0.0s]，只有这行能划出
    // 「这段属于哪一次启动、用的是哪套参数」
    crate::diag::tag(
        "启动",
        &format!(
            "AppOpt v{} ｜ pid {} ｜ {} ｜ 检查间隔 {}s ｜ cpuset 组 {}",
            env!("CARGO_PKG_VERSION"),
            std::process::id(),
            wall_clock(),
            sleep_interval,
            cpuset_name
        ),
    );
    if crate::web::SETTINGS_FRESH.load(Ordering::Relaxed) {
        crate::diag::tag("配置", "首次运行，已写入默认设置 AppOpt.json");
    }

    // 锁内先恢复上次异常退出留下的 RT 时间片，避免多实例互相覆盖备份
    rt::init();
    // 正常退出（SIGTERM/SIGINT）也要还原时间片，否则只能等下次启动兜底
    install_exit_handler();

    // 先设置 cpuset 路径再初始化拓扑，init_cpu_topo 会创建 BASE_CPUSET 目录。
    // 名字非法必须当场退出：锁已经按这个名字建好了，回落到默认目录等于
    // 两个实例管同一个 cpuset
    if let Err(why) = set_base_cpuset(&cpuset_name) {
        eprintln!("无效的 cpuset 目录名 {}：{}", cpuset_name, why);
        process::exit(1);
    }
    let topo = init_cpu_topo();

    if fs::metadata(&config_file).is_err() {
        let initial_content = "# 规则编写与使用说明请参考 http://AppOpt.suto.top\n\n";
        if fs::write(&config_file, initial_content).is_ok() {
            crate::diag::tag(
                "警告",
                &format!("配置文件不存在，已重建空文件：{}", config_file),
            );
        }
    }

    {
        let mut guard = lock_ignore_poison(&CONFIG_FILE);
        *guard = config_file.clone();
    }
    CHECK_INTERVAL.store(sleep_interval, Ordering::Release);
    MODE_FORCE.store(st.mode, Ordering::Release);

    let mut tmp_mtime: i64 = -1;
    let initial_config = match load_config(&config_file, &topo, &mut tmp_mtime) {
        Some(cfg) => cfg,
        None => {
            crate::diag::tag("失败", "初始配置加载失败，退出");
            process::exit(1);
        }
    };

    // 启动也要应用全局运行参数：日志门槛在解析结果里，但只有发布配置时
    // 才会被推进 log::LEVEL。以前启动直接塞进 CURRENT_CONFIG、跳过这一步，
    // 于是 `@log.level` 从开机起就无效，界面来源一直显示「默认」
    crate::config::apply_runtime_globals(&initial_config);
    {
        let mut guard = lock_ignore_poison(&CURRENT_CONFIG);
        *guard = Some(Arc::new(initial_config));
    }
    CONFIG_UPDATED.store(true, Ordering::Release);

    // 上次若是被 `kill -9` 结束的，账本随进程消失而线程仍挂在 AppOpt 各组里。
    // 先对账：仍匹配规则的交给下面的全量扫描重新接管，已不匹配规则但还在
    // 子组里的移回主体（在线全核）解除限制，原组未知的一律不猜
    if let Some(cfg) = lock_ignore_poison(&CURRENT_CONFIG).clone() {
        crate::lifecycle::sweep_orphans(&cfg);
    }

    // RT 全局参数只在这里改一次，配置热更新走循环里的 prepare
    if let Some(cfg) = lock_ignore_poison(&CURRENT_CONFIG).clone() {
        rt::prepare(&cfg);
    }

    init_inotify(&config_file);

    // Web → 主循环的命令通道（T4）。必须早于 web_start：handler 启动后
    // 任意时刻都可能保存规则，通道没装就只能退回同步重载
    let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
    crate::cmd::install(cmd_tx);

    if web_enable {
        // 绑定失败时不落盘，否则会把 web_enable 写成 false，一次端口冲突永久关闭 Web
        if web_start() {
            // -w 或设置恢复启用后落盘，重启保持开启
            settings_save();
        } else {
            crate::diag::tag("失败", "Web 启动失败，保留原有 web_enable 设置");
        }
    }

    // 守护进程模式，保存 JoinHandle 用于 panic 恢复检测
    let mut config_handle = thread::spawn(config_loader);

    let mut proc_state: Option<ProcScanState> = None;
    let mut affinity_deadline = Instant::now();
    let prog_start = Instant::now();
    let mut web_stats_deadline = Instant::now();
    // 事件丢弃对账周期，只读一次内核计数器，不产生额外轮询
    let mut reconcile_deadline = Instant::now();
    // 预支 60 秒使首次重试立即到期
    let mut ebpf_retry_at = Instant::now()
        .checked_sub(Duration::from_secs(60))
        .unwrap_or_else(Instant::now);

    // S7 状态。模式由配置驱动，off 时 tick 立即返回，不读 /proc/stat
    let mut sched_state = SchedState::new();
    // 息屏判定。只有 @screen=relax 时才探测，默认配置下不读任何 /sys 节点
    let mut screen_state = screen::ScreenState::new();
    let mut screen_relaxed = false;
    // 上一次屏态翻转的时刻。AOD、抬腕亮屏、双击亮屏会让判据在几秒内反复跳，
    // 十几秒内的二次翻转几乎都是抖动而不是两次真实操作。状态机照常切换
    // （宁可多复核），只在文案里标出来，免得用户以为模块自己在乱切
    let mut screen_flip_at: Option<Instant> = None;
    let mut sched_deadline = Instant::now();
    // Auto Assign 候选落盘周期。观察是内存累加的，写盘一分钟一次足够，
    // 不必让每个新线程都碰一次文件
    let mut cand_deadline = Instant::now();
    // 开关从 on 变 off 时清一次观察，稳态不重复加锁
    let mut cand_was_on = false;
    // 诊断：卡顿信号 1 秒采样（样本够多才可信），线程表 5 秒刷新一次
    let mut jank = diag::JankSampler::new();
    let mut jank_deadline = Instant::now();
    let mut diag_deadline = Instant::now();
    let mut summary_deadline = Instant::now();
    // PMU 观察窗口。与 S7 独立：S7 要快，PMU 靠窗口差分才稳定。
    // 默认关，关掉时 tick 只是清一次状态就返回
    let mut pmu_deadline = Instant::now();
    // 恢复失败记录的重试周期。只在配置变化时扫一遍的话，一次 EPERM/EINVAL
    // 要等到用户下次改配置才会再试，这期间线程一直停在被限制的集合里
    let mut recovery_deadline = Instant::now();
    // 账本双写对账周期（3.4.0 B1a 过渡期）。上一次的不一致条数：
    // 只在「出现」或「条数变化」时报，正常恒为 0，报成周期行会把日志淹掉
    let mut ledger_deadline = Instant::now();
    let mut last_drift = 0usize;
    // 缓存↔账本对账（3.4.0 批 3.5，N4）：与双写对账同周期，只报不修
    let mut last_cache_audit = (0usize, 0usize);
    // 上一版的黑名单/豁免。这两个名单一改，判断依据就整体变了：账本里没有
    // 记录的线程（上次运行遗留、被外部塞进组）此刻才算「已经不受管」，
    // 必须无条件扫一遍组目录。其余配置改动仍按释放结果决定要不要扫
    let mut prev_guard: Option<(Vec<String>, Vec<String>)> = None;

    // 恢复的强制 proc 模式无需 eBPF 初始化
    let mut ebpf_state: Option<EbpfState> = if MODE_FORCE.load(Ordering::Relaxed) == 2 {
        None
    } else {
        ebpf_init()
    };
    // 启动块收尾：所有组件就绪后才说「开始运行」。但 eBPF 白名单是在第一轮
    // 循环里写进 map 的，在这里打「就绪」会让「组件  eBPF 白名单已配置」
    // 落到它后面，启动块看着像没收尾。改到第一轮白名单处理完之后再打
    let mut announced = false;
    // 首轮循环不等于「用户改了配置」：启动时 CONFIG_UPDATED 是刻意置位的
    // （否则 sched/RT/日志级别不会首次生效），但启动阶段已经扫过一次孤儿，
    // 账本此刻是空的。若首轮照常走 release+sweep，等于把 101 个线程
    // 「搬出再搬进」一遍，还多出第二条自相矛盾的遗留日志
    let mut first_pass = true;
    // 仅自动模式失败一次即放弃；强制 eBPF 需持续重试，强制 proc 无需 eBPF
    if ebpf_state.is_none() && MODE_FORCE.load(Ordering::Relaxed) == 0 {
        EBPF_GAVE_UP.store(true, Ordering::Relaxed);
    }

    loop {
        if SHUTDOWN.load(Ordering::Acquire) {
            crate::diag::tag("事件", "收到退出信号：先释放接管（含 RT），再还原时间片");
            // 规则还在，但模块要走：线程不该继续留在 AppOpt/<集合> 里被限制。
            // 身份与组归属两项检查照做，拿不准的一律不动。
            // RT 所有权也在账本里，release 时同一趟把 RR 收回来
            if let Some(cfg) = lock_ignore_poison(&CURRENT_CONFIG).clone() {
                // 先摆出「账本几条 / 缓存里受管几条」。两个数对不上时，
                // 下面的释放会按账本走——账本为空就等于什么都没还，
                // 而日志否则只会显示「时间片已恢复」，看不出线程还钉着
                let records = crate::lifecycle::managed_count();
                let tally = crate::diag::managed_now();
                let managed = tally.map_or(0, |t| t.total);
                let blocked = tally.map_or(0, |t| t.blocked);
                // 缓存里的受管数天然略大于账本：被系统组挡住的线程、
                // 写入失败的线程都还没登记。超出的部分才是登记漏了
                let unlogged = managed.saturating_sub(records + blocked);
                if tally.is_some() && managed > 0 && unlogged > 2 {
                    crate::diag::tag(
                        "警告",
                        &format!(
                            "账本 {} 条 / 受管 {} 条，其中 {} 条没有登记：这趟释放不会动它们，\
                             退出后亲和性仍是规则值（见 /api/diag.ledger）",
                            records, managed, unlogged
                        ),
                    );
                } else {
                    crate::diag::tag(
                        "事件",
                        &format!("账本 {} 条 / 受管 {} 条，开始释放", records, managed),
                    );
                }
                crate::lifecycle::release_unmanaged(&cfg, true);
            }
            // 线程已经由上面那步处理完，这里只剩全局时间片
            rt::shutdown();
            break;
        }
        // Web 投递的命令先处理：Reload 会在返回前发布新快照并回执，
        // handler 拿到确认后再读 `current_cfg()` 才不会读到上一份
        crate::cmd::drain(&cmd_rx);
        // 先 swap CONFIG_UPDATED 再获取 cfg 防止漏更新
        let config_changed = CONFIG_UPDATED.swap(false, Ordering::AcqRel);
        let Some(cfg) = lock_ignore_poison(&CURRENT_CONFIG).clone() else {
            thread::sleep(Duration::from_millis(100));
            continue;
        };
        let interval = CHECK_INTERVAL.load(Ordering::Relaxed).max(1);
        let mode = MODE_FORCE.load(Ordering::Relaxed);

        // 系统桶监听只依赖 cpuset 路径，与 eBPF / proc 模式无关。
        // `spawn` 是幂等的，每轮调用只在首次真正起线程
        if cfg.topo.cpuset_enabled {
            crate::cgwatch::spawn();
        }

        // 热插拔会让 cpuset 重算 effective_cpus 并重置组内线程亲和性。
        // 生效集合整体变了：先丢缓存，再立刻补一轮，别等周期。
        // 顺序不能反——缓存里是 5 秒前的旧集合，先跑一轮只会把新掩码判成「被裁」。
        //
        // 还有一条更隐蔽的：规则在解析时就与在线核求过交，大簇下线时
        // `com.game=6-7` 会被判「目标核一个都用不上」直接丢掉。只重绑不重解析，
        // 大簇回来以后那条规则也永远不在了
        if diag::watch_cpu_online().is_some() {
            crate::cpuset::invalidate_effective_all();
            crate::config::mark_topo_stale();
            crate::config::config_reload_now();
            cgwatch::kick();
        }

        // 息屏放松：只有 @screen=relax 才探测，默认配置下不读任何 /sys 节点。
        // 切换时清掉 S7 采样基准，避免亮屏首轮拿「息屏那段没负载」的平均值裁决；
        // 线程的落点与冷却保留，亮屏后不必重新学习
        let relax = cfg.screen_relax && !screen_state.observe();
        let mut resume_now = false;
        if relax != screen_relaxed {
            screen_relaxed = relax;
            let gap = screen_flip_at.map(|t| t.elapsed());
            screen_flip_at = Some(Instant::now());
            let brief = gap.filter(|d| *d < SCREEN_FLIP_BRIEF);
            if relax {
                let mut line = format!(
                    "屏幕熄灭（判据 {}）：周期复核降为 60 秒，S7 与卡顿采样暂停",
                    screen_state.source()
                );
                if let Some(d) = brief {
                    line.push_str(&format!(
                        "（距上次点亮仅 {} 秒，疑似 AOD/抬腕抖动，仍按当前状态处理）",
                        d.as_secs()
                    ));
                }
                crate::diag::tag("事件", &line);
                sched_state.pause();
            } else {
                let mut line = "屏幕点亮：恢复常规周期复核".to_string();
                if let Some(d) = brief {
                    line.push_str(&format!(
                        "（距上次熄灭仅 {} 秒，疑似 AOD/抬腕抖动）",
                        d.as_secs()
                    ));
                }
                crate::diag::tag("事件", &line);
                sched_state.resume();
                resume_now = true;
            }
        }

        // 模式切换必须立即生效：`on -> off` 依赖 policy_sig 变化触发全量重扫，
        // 这里同时清空 S7 状态，让已迁移线程按规则重新落地
        let mut base_switched = false;
        if config_changed {
            // 改 base 目录必须在这里做，不能在 Web 请求线程里做：释放旧组
            // 时要用旧 base 判定归属。顺序固定为「先释放、再换名、再建目录」
            if let Some(new_base) = crate::cpuset::take_pending_base() {
                // force：改名后旧组里的每一条都要还回去，不能按「是否仍匹配规则」
                // 过滤——匹配与否跟组归属是两件事
                let rep = crate::lifecycle::release_unmanaged(&cfg, true);
                // 账本只覆盖「我们接管过的」线程。被外部塞进旧组、或上个进程
                // 被 kill -9 留下的那些不在账本里，必须趁旧 base 还有效时扫一遍：
                // 换名之后孤儿扫描以新目录为入口，再也看不到它们
                crate::lifecycle::sweep_orphans(&cfg);
                if let Err(why) = set_base_cpuset(&new_base) {
                    crate::diag::tag("失败", &format!("切换 cpuset 目录失败：{}", why));
                } else {
                    crate::apply_affinity::reset_cpuset_dir_cache();
                    if cfg.topo.cpuset_enabled {
                        crate::cpuset::create_base_dir(
                            &crate::cpuset::base_cpuset(),
                            &cfg.topo.present_str,
                            &cfg.topo.mems_str,
                        );
                    }
                    base_switched = true;
                    crate::diag::tag(
                        "配置",
                        &format!(
                            "cpuset 基目录切到 {}（旧组已释放 {} 条，重绑 {} 条失败待重试）",
                            new_base, rep.released, rep.failed
                        ),
                    );
                }
            }
            // 规则可能被删掉了：先把不再受管的线程还回原组，再回收空目录。
            // 顺序不能反——线程还留在子组里，目录就不是空的，GC 只会白跑一趟
            // 名单基线首轮也要记录，否则第一次感知不到「用户改了黑名单」
            let guard = {
                let mut b: Vec<String> = cfg.blacklist.iter().cloned().collect();
                let mut e: Vec<String> = cfg.exempt.iter().cloned().collect();
                b.sort();
                e.sort();
                (b, e)
            };
            let guard_changed = prev_guard.as_ref() != Some(&guard);
            prev_guard = Some(guard);
            if first_pass {
                // 启动时 main.rs 已经 sweep_orphans 过一次，账本为空：
                // 这一轮再 release+sweep 只会把线程搬出再搬进（真机上表现为
                // 两条相反的遗留日志）。首轮只做「让新配置生效」这件事
            } else {
                let rep = crate::lifecycle::release_unmanaged(&cfg, false);
                // 名单变了就必须扫：账本只记「本轮之前接管过」的线程，
                // 而被外部塞进组、或上个进程被 kill -9 留下的线程不在账本里，
                // 只看释放结果会漏掉它们。sweep 内部按新规则重新判定归属，
                // 仍匹配的只计数不动，不会把刚接管的线程放走
                if guard_changed || rep.released > 0 || rep.dropped > 0 {
                    crate::lifecycle::sweep_orphans(&cfg);
                }
            }
            // 只改规则时模式不变，set_mode 会直接返回；不单独唤醒，
            // 新规则最坏要等一个休眠间隔（30 秒）才参与判定
            sched_state.note_config_change();
            // 离开 on（含 on -> shadow）必须丢掉缓存里的 S7 落点，
            // 否则定期校验会一直按旧落点维持，等于模式没关掉
            let switched = sched_state.set_mode(cfg.sched);
            if switched && cfg.sched != SchedMode::On {
                if let Some(es) = ebpf_state.as_mut() {
                    es.cache.clear_sched();
                }
                if let Some(ps) = proc_state.as_mut() {
                    ps.cache.clear_sched();
                }
            }
            // 先按新配置复核 RT 所有权，再决定时间片是否需要改写或还原
            rt::prune(&cfg);
            rt::prepare(&cfg);
            // 规则删掉后，对应的空 cpuset 目录不会自己消失；留在这里的
            // 空目录会让下一次同集合规则命中时复用旧 cpus 值（如果生效集合变过）。
            // 只删「无引用 + tasks 为空」的目录，有线程驻留的一律跳过。
            // 引用集必须包含线程规则派生出的目录名——那类目录不在
            // `rule.cpuset_dir` 里，漏掉会把正在用的目录当成无主
            let referenced = cfg.referenced_cpuset_dirs();
            let removed = crate::cpuset::gc_empty_dirs(&referenced);
            if removed > 0 {
                crate::diag::tag("配置", &format!("回收 {} 个空 cpuset 目录", removed));
            }
        }
        // 首轮结束。之后每次 CONFIG_UPDATED 都是真的用户侧改动
        first_pass = false;

        // 恢复失败的记录按 30 秒重试。这类线程的规则已经撤了，不会再有
        // 配置变化把它带回上面的分支；不主动重试就只能等退出时才还。
        // 只取待恢复的那几条：健康记录不参与克隆，也不为它们重读 /proc
        if crate::lifecycle::recovery_required() > 0
            && recovery_deadline.elapsed() >= Duration::from_secs(30)
        {
            recovery_deadline = Instant::now();
            crate::lifecycle::retry_recovery(&cfg);
        }

        // 配置加载线程 panic 恢复
        if config_handle.is_finished() {
            crate::diag::tag("警告", "配置加载线程异常退出，尝试重启");
            config_handle = thread::spawn(config_loader);
        }

        // 强制 /proc 时卸载 eBPF 并触发全量扫描
        if mode == 2 && ebpf_state.is_some() {
            crate::diag::tag("事件", "工作模式切换：/proc 轮询");
            ebpf_state = None;
            let cache = proc_state.get_or_insert_with(ProcScanState::new);
            cache.request_full_scan();
            affinity_deadline = Instant::now();
        }

        // eBPF 缺失时周期重试，自动模式失败一次后放弃，强制模式持续重试
        if mode != 2
            && ebpf_state.is_none()
            && (mode == 1 || !EBPF_GAVE_UP.load(Ordering::Relaxed))
            && ebpf_retry_at.elapsed() >= Duration::from_secs(30)
        {
            ebpf_retry_at = Instant::now();
            if let Some(mut new_es) = ebpf_init() {
                if comm_map_init(&mut new_es.bpf, &cfg.pkgs, new_es.comm_capacity) {
                    crate::diag::tag("警告", "eBPF 白名单容量不足，保持 /proc 轮询");
                    if mode == 0 {
                        EBPF_GAVE_UP.store(true, Ordering::Relaxed);
                    }
                } else {
                    crate::diag::tag("事件", "工作模式切换：eBPF 事件驱动");
                    full_scan(&cfg, &mut new_es);
                    ebpf_state = Some(new_es);
                    affinity_deadline = Instant::now();
                }
            } else if mode == 0 {
                EBPF_GAVE_UP.store(true, Ordering::Relaxed);
            }
        }

        let mut ebpf_dead = false;

        // base 换过之后所有落点路径都失效：全量重扫按新目录重建缓存，
        // 否则 affinity_sync 还拿着旧路径往旧组里写
        if base_switched
            && let Some(es) = ebpf_state.as_mut()
        {
            full_scan(&cfg, es);
            affinity_deadline = Instant::now();
        }

        let need_reload = if let Some(es) = ebpf_state.as_mut() {
            if config_changed {
                let r = comm_map_init(&mut es.bpf, &cfg.pkgs, es.comm_capacity);
                if !r {
                    // 只重建规则变化的包，未变化的包不重新绑定
                    config_rescan(&cfg, es);
                }
                r
            } else {
                false
            }
        } else {
            false
        };

        if need_reload {
            ebpf_state = None;
            if let Some(mut new_es) = ebpf_init() {
                if comm_map_init(&mut new_es.bpf, &cfg.pkgs, new_es.comm_capacity) {
                    crate::diag::tag("警告", "eBPF 重载后白名单容量仍不足，回退到 /proc 轮询");
                    continue;
                }
                full_scan(&cfg, &mut new_es);
                ebpf_state = Some(new_es);
            }
            continue;
        }

        // 白名单已在上一段处理完，此刻启动块才真正收尾
        if !announced {
            diag::announce();
            announced = true;
        }

        // 桶的 cpus 被改过：内核当轮就把组内线程的掩码按新集合重设了，
        // 而生效集合缓存还是旧值。不先作废，这一轮会把写进去的合法集合
        // 判成 Trimmed，白停 30 秒。
        //
        // 只作废真正被改过的桶（含子树），不再整表清：真机上桶核集合
        // 1.2 秒改一次，整表清会把所有桶攒下的退避一起抹平，30/120/300
        // 的阶梯从来没生效过
        let dirty = cgwatch::take_cpus_dirty();
        if dirty != 0 {
            let names = cgwatch::names(dirty);
            let mut area = crate::cpuset::CpuSet::new();
            let mut detail: Vec<String> = Vec::new();
            for b in &names {
                let ch = crate::cpuset::note_bucket_cpus_changed(&format!("/{b}"));
                if let Some(d) = ch.describe() {
                    detail.push(d);
                }
                if let Some(ms) = ch.since_ms
                    && ch.changed
                {
                    detail.push(format!("距我方上次写该桶 {}ms", ms));
                }
                area.or(&ch.area);
            }
            // 「距我方上次写线程掩码」是归因的核心：桶在 200ms 内跟着我们变，
            // 才像是我们的写把它顶回去；隔了几十秒就是厂商性能档在抖
            let since = match crate::cpuset::since_last_mask_write_ms() {
                Some(ms) => format!("距我方上次写线程掩码 {}ms", ms),
                None => "本次启动还没写过线程掩码".to_string(),
            };
            let span = area.to_range_string();
            // 只有真变了才叫醒：原值重写不该让 1490 条线程白跑一遍
            if !span.is_empty() {
                // 掩码已经被内核重设，等周期对账要 2–6 秒：补一个「有变动」
                // 位，让本轮立刻跑一遍
                cgwatch::kick();
            }
            if span.is_empty() {
                // 只被原值重写：不作废任何东西，也就不能报「已作废」
                crate::diag::tag(
                    "事件",
                    &format!(
                        "系统桶 cpus 被写入但值未变：{}；{}；未作废生效集合与退避（避免把 30 秒阶梯清成 0）",
                        names.join(" "),
                        since
                    ),
                );
            } else {
                crate::diag::tag(
                    "事件",
                    &format!(
                        "系统桶 cpus 被改：{}；{}；已按桶作废生效集合与退避（涉及 {}）",
                        if detail.is_empty() { names.join(" ") } else { detail.join("，") },
                        since,
                        span
                    ),
                );
            }
        }

        if let Some(es) = ebpf_state.as_mut() {
            // 200ms 一轮：系统桶被写过时最多等这么久就能进下一轮对账，
            // 而空闲下每秒 5 次唤醒只做一次 recv + 几次原子读，不碰 /proc。
            // 息屏回退 1 秒——迁移事件少，但 pending 仍会被看到，不至于
            // 因为息屏就完全不管
            let wait = if cgwatch::pending() {
                Duration::ZERO
            } else if relax {
                Duration::from_secs(1)
            } else {
                Duration::from_millis(200)
            };
            /// 单轮最多处理多少条事件。生产端在风暴时可以远超消费能力，
            /// 不限上限会让主循环被事件永久占住，周期对账和 UI 一起停摆
            const EVENT_BATCH: usize = 512;
            match es.event_rx.recv_timeout(wait) {
                Ok(event) => {
                    crate::ebpf_mode::Q_INFLIGHT.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                    let mut batch: Vec<crate::ebpf_mode::EbpfProcEvent> =
                        Vec::with_capacity(64);
                    batch.push(event);
                    while batch.len() < EVENT_BATCH {
                        match es.event_rx.try_recv() {
                            Ok(e) => {
                                crate::ebpf_mode::Q_INFLIGHT
                                    .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                                batch.push(e);
                            }
                            Err(_) => break,
                        }
                    }
                    // 同一线程的同类事件只保留最后一条：批次内先 fork 后 exit
                    // 这种同键事件，前一条的结论已经被后一条覆盖。保序不变
                    let mut last: std::collections::HashMap<(i32, u32), usize> =
                        std::collections::HashMap::new();
                    for (i, e) in batch.iter().enumerate() {
                        last.insert((e.tid, e.event_type), i);
                    }
                    for (i, e) in batch.iter().enumerate() {
                        if last.get(&(e.tid, e.event_type)) != Some(&i) {
                            continue;
                        }
                        event_dispatch(e, &cfg, es);
                    }
                    // 队列满过 = 有事件被丢：等价于「有线程被搬动」，做一次全量复核
                    if crate::ebpf_mode::q_full_take() {
                        crate::cgwatch::kick();
                        // 限流交给 diag 的播报去重（同一句一分钟内只出一次）
                        crate::diag::note_queue_full(
                            crate::ebpf_mode::Q_DROP.load(std::sync::atomic::Ordering::Relaxed),
                        );
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    ebpf_dead = true;
                }
            }

            // 息屏时复查降到 60 秒：事件仍逐个处理，新建线程的首次绑定不受影响，
            // 只是「已绑定线程是否被外部改写」这件事没那么急。
            // 有系统桶写入时不等周期，立刻跑一轮
            let ebpf_gap = if cgwatch::pending() {
                0
            } else if relax {
                60
            } else {
                3 * interval
            };
            if resume_now || affinity_deadline.elapsed() >= Duration::from_secs(ebpf_gap) {
                // 取走在跑之前：这一轮期间新到的写入会重新置位，下一轮立刻补上。
                // 反过来「跑完再清」会把那几毫秒内的写入一起吞掉
                cgwatch::take();
                affinity_check(es, &cfg);
                affinity_deadline = Instant::now();
            }

            // RingBuf 满时事件会静默丢失，60 秒对账一次，命中丢失即全量重扫
            if reconcile_deadline.elapsed() >= Duration::from_secs(60) {
                reconcile_deadline = Instant::now();
                reconcile(es, &cfg);
            }
        } else {
            let cache = proc_state.get_or_insert_with(ProcScanState::new);
            if config_changed {
                cache.request_full_scan();
            }
            cache_sync(&cfg, cache);
            // 息屏时降到 60 秒；force_affinity（新线程、配置变更、回退重建）
            // 仍然立即执行，否则息屏期间新启动的应用会迟迟绑不上
            let proc_gap = if cgwatch::pending() {
                0
            } else if relax {
                60
            } else {
                5 * interval
            };
            if resume_now
                || affinity_deadline.elapsed() >= Duration::from_secs(proc_gap)
                || cache.force_affinity
            {
                // 取走在跑之前：理由同 eBPF 分支
                cgwatch::take();
                // ESRCH 的线程由 `affinity_sync` 内部的 `task_gone` 收回账本
                // （含 RT 所有权），这里只需要驱动一轮同步
                for _ in cache.cache.affinity_sync(&cfg) {}
                affinity_deadline = Instant::now();
                cache.force_affinity = false;
            }
            // sleep 不可中断，切成 100ms 片才能在系统桶被写时提前醒来。
            // 循环体（含 cache_sync 的 /proc 扫描）仍然每 interval 走一遍，
            // 这里只是把等待切碎，不改变扫描频率
            let wake = Instant::now() + Duration::from_secs(interval);
            while Instant::now() < wake && !cgwatch::pending() {
                thread::sleep(Duration::from_millis(100));
            }
        }

        if ebpf_dead {
            crate::diag::tag("警告", "eBPF 事件通道断开，回退到 /proc 轮询");
            ebpf_state = None;
            let cache = proc_state.get_or_insert_with(ProcScanState::new);
            cache.request_full_scan();
            affinity_deadline = Instant::now();
        }

        // 账本双写对账（3.4.0 B1a 过渡期）。`TAKEOVERS` 与 `LEDGER` 同时写，
        // 任何一条写入路径只落了其中一侧，都会在这里露出来——v3 就漏过
        // proc 模式那处 `note_applied`，只写镜像、事实源没有。
        //
        // 只报不修：拿一条可能有 bug 的路径去覆盖另一条，两边都不再可信。
        // 60 秒一次，比一次完整缓存重建的周期短，能把漂移定位到最近那次改动。
        if ledger_deadline.elapsed() >= Duration::from_secs(60) {
            ledger_deadline = Instant::now();
            let drift = crate::lifecycle::reconcile_ledgers();
            if drift.total() != last_drift {
                if drift.total() == 0 {
                    crate::diag::tag("账本", "双写对账恢复一致");
                } else {
                    crate::diag::tag(
                        "账本",
                        &format!("双写{}；只报不修，用于定位漏写的写入路径", drift.summary()),
                    );
                    crate::diag::tag("账本", &format!("差异：{}", drift.sample(5)));
                }
                last_drift = drift.total();
            }
            // 缓存与账本的键集对账：`受管 825（账本 828）` 这类差异以前没人比。
            // 只报不修，且在条数变化时才打，避免每 60 秒重复同一行
            let audit = match (&ebpf_state, &proc_state) {
                (Some(es), _) => crate::lifecycle::audit_against(&es.cache.tasks),
                (None, Some(ps)) => crate::lifecycle::audit_against(&ps.cache.tasks),
                _ => (0, 0),
            };
            if audit != last_cache_audit {
                if audit == (0, 0) {
                    crate::diag::tag("账本", "缓存对账恢复一致");
                } else {
                    crate::diag::tag(
                        "账本",
                        &format!(
                            "缓存对账 账本多 {} / 缓存多 {}（只报不修：账本多=缓存已丢但账本没清）",
                            audit.0, audit.1
                        ),
                    );
                }
                last_cache_audit = audit;
            }
        }

        // Auto Assign：只写候选文件，不碰主配置。关掉开关时清空内存观察，
        // 下次打开重新积累，避免把旧计数当新数据
        if cfg.auto_assign {
            cand_was_on = true;
            if cand_deadline.elapsed() >= Duration::from_secs(60) {
                cand_deadline = Instant::now();
                let added = crate::auto_assign::flush(&cfg);
                if added > 0 {
                    crate::diag::tag(
                        "候选",
                        &format!(
                            "新增 {} 条 Auto Assign 候选，见 AppOpt.autocache.conf（WebUI 规则页可确认）",
                            added
                        ),
                    );
                }
            }
        } else if cand_was_on {
            crate::auto_assign::reset();
            cand_was_on = false;
        }

        // S7 采样与迁移。off 时 tick 立即返回，只刷新一次快照供 Web 显示
        if sched_deadline.elapsed() >= sched::sample_period() {
            sched_deadline = Instant::now();
            // 息屏期间不采样也不迁移：这段时间的负载不代表前台体验，
            // 采到的平均值只会让亮屏首轮的裁决偏向「该回小核」。
            // 仍 publish 一次，让 Web 上的状态显示「息屏暂停」而不是停在旧结论
            if relax {
                // 息屏期间改 @sched 也要立即生效：`on -> off` 必须让已迁移的
                // 线程按规则落地，不能等到亮屏。模式真变了就重新进入暂停态
                if sched_state.set_mode(cfg.sched) {
                    sched_state.pause();
                }
                sched_state.publish();
            } else {
                let _ = sched_state.set_mode(cfg.sched);
                let moves = if cfg.sched == SchedMode::On {
                    match (&ebpf_state, &proc_state) {
                        (Some(es), _) => sched_state.tick(&cfg, &es.cache),
                        (None, Some(ps)) => sched_state.tick(&cfg, &ps.cache),
                        _ => Vec::new(),
                    }
                } else {
                    // off / shadow：只推进采样与 would 统计，候选迁移直接丢弃。
                    // 主循环只有这一条通往亲和性写入的路径，shadow 不可能执行迁移
                    match (&ebpf_state, &proc_state) {
                        (Some(es), _) => {
                            sched_state.tick(&cfg, &es.cache);
                        }
                        (None, Some(ps)) => {
                            sched_state.tick(&cfg, &ps.cache);
                        }
                        _ => {}
                    }
                    Vec::new()
                };
                for m in &moves {
                    let rep = match (&mut ebpf_state, &mut proc_state) {
                        (Some(es), _) => apply_move(&mut es.cache, &cfg, m),
                        (None, Some(ps)) => apply_move(&mut ps.cache, &cfg, m),
                        _ => ApplyReport::failed(AffinityOutcome::Failed(ApplyErrorKind::Other)),
                    };
                    // 只有内核确认写入成功，settle 才会提交落点与 moved；
                    // 被 cpuset 裁剪时按实际生效的子集提交，别让下一轮再迁一次
                    sched_state.settle(m, rep.outcome, rep.actual);
                }

                sched_state.publish();
            }
        }

        // PMU 观察：只采样、只写日志与 Web 面板，不参与任何迁移决策。
        // 息屏时暂停（关 FD）：这段时间的计数不代表前台体验，而且息屏后
        // 进程本来就不干活，开着只是白占 FD
        if pmu_deadline.elapsed() >= pmu::SAMPLE_WINDOW {
            pmu_deadline = Instant::now();
            if relax {
                pmu::pause();
            } else {
                match (&ebpf_state, &proc_state) {
                    (Some(es), _) => pmu::tick(&cfg, &es.cache),
                    (None, Some(ps)) => pmu::tick(&cfg, &ps.cache),
                    _ => {}
                }
            }
        }

        // 诊断快照：线程表回答「谁没绑住」，卡顿采样回答「绑了之后渲染线程还等不等 CPU」。
        // 两件事都只在被管理线程上做，enumerate 上限由 diag 内部兜住
        // 息屏不采卡顿：没有前台渲染，采到的全是 0，只会污染恢复后的第一次统计
        if !relax && jank_deadline.elapsed() >= Duration::from_secs(1) {
            jank_deadline = Instant::now();
            match (&ebpf_state, &proc_state) {
                (Some(es), _) => {
                    jank.sample(&es.cache);
                }
                (None, Some(ps)) => {
                    jank.sample(&ps.cache);
                }
                _ => {}
            }
        }
        if diag_deadline.elapsed() >= Duration::from_secs(5) {
            diag_deadline = Instant::now();
            match (&ebpf_state, &proc_state) {
                (Some(es), _) => diag::publish_threads(&es.cache),
                (None, Some(ps)) => diag::publish_threads(&ps.cache),
                _ => {}
            }
        }
        if summary_deadline.elapsed() >= diag::SUMMARY_GAP {
            summary_deadline = Instant::now();
            // 「无交集 / 组上限」的文案要跟当前模式走：respect 与 takeover
            // 下同一串计数该有不同的解释。传显式入参而不是函数内取全局配置，
            // 那样会形成 SINK → CONFIG 的锁序
            // 轮次跟着缓存走：组归属回读 vs 轮次的比值才说明问题出在
            // 「桶事件把轮次拉高」还是「同一轮里重复读」
            let round = match (&ebpf_state, &proc_state) {
                (Some(es), _) => es.cache.round(),
                (None, Some(ps)) => ps.cache.round(),
                _ => 0,
            };
            // 窗口轮次：分子是窗口回读、分母若是累计轮次，比值只会单调下降
            let d_round = round.saturating_sub(LAST_ROUND.swap(round, Ordering::Relaxed));
            diag::periodic_summary(
                &sched_state.snapshot(),
                cfg.sysgroup_respect,
                round,
                d_round,
            );
        }

        // web 状态统计，低频更新避免高频事件循环下的额外开销
        if WEB_ENABLED.load(Ordering::Relaxed)
            && web_stats_deadline.elapsed() >= Duration::from_secs(2)
        {
            web_stats_deadline = Instant::now();
            let (threads, hit_pkgs) = match (&ebpf_state, &proc_state) {
                (Some(es), _) => cache_stats(&es.cache),
                (None, Some(ps)) => cache_stats(&ps.cache),
                _ => (0, 0),
            };
            // 三簇占用：与 S7/PMU 都无关，任何配置下都能出数，状态页核带用它
            let load = load::util(&cfg.topo);
            *lock_ignore_poison(&WEB_STATS) = Some(WebStats {
                rules: cfg.rules.len(),
                pkgs: cfg.pkgs.len(),
                hit_pkgs,
                threads,
                ebpf: ebpf_state.is_some(),
                uptime: prog_start.elapsed().as_secs(),
                dropped: DROPPED_TOTAL.load(Ordering::Relaxed),
                q_drop: crate::ebpf_mode::Q_DROP.load(Ordering::Relaxed),
                q_inflight: crate::ebpf_mode::Q_INFLIGHT.load(Ordering::Relaxed),
                load,
            });
        }
    }
}

/// S7 迁移执行：只改亲和性，不写 cpuset 目录，保持原有归属。
///
/// 两种模式共用这一条路径。以前 eBPF 与 proc 各写一份，唯一的差别是拿哪本
/// 缓存，逻辑却要同步维护两遍——一次改动漏掉一边，S7 落点就在其中一个模式里
/// 不生效。写入与回读校验也统一到 `apply_and_verify`：`sched_setaffinity`
/// 返回 0 只代表内核收下了参数
fn apply_move(cache: &mut ProcCache, cfg: &AppConfig, m: &sched::Move) -> ApplyReport {
    let rep = apply_and_verify(
        m.tid,
        &m.cpus,
        None,
        &cfg.topo,
        ApplyReason::Sched,
        &m.comm,
        false,
    );
    match rep.outcome {
        AffinityOutcome::Set => {
            // 回读跑到目标之外：写入没生效（被系统改回去、或写进了不可调度的核）。
            // 记落点只会让下一轮按一个内核根本不接受的集合维持
            if rep.readback == Some(Readback::Stray) {
                return ApplyReport::failed(AffinityOutcome::Failed(
                    ApplyErrorKind::ReadbackMismatch,
                ));
            }
            // 被 cpuset 合法裁剪时按内核真正接受的子集维持：按目标维持会让
            // 每轮同步重写一次、再被裁一次，线程在两次写入之间反复迁移
            let applied = rep.actual.unwrap_or(m.cpus);
            // 同步缓存：affinity_sync 每 3*interval 秒会按 entry.cpus 重设，
            // 不改这里，迁移结果几秒后就被拉回规则值
            if let Some(e) = cache.tasks.get_mut(&m.tid) {
                e.cpus = applied;
                // 账本里的「最后写入」也要跟上：释放前拿它判断是否被外部改过，
                // 停在旧值会让一次正常的 S7 迁移被误判成外部改写
                crate::lifecycle::note_applied(m.tid, &applied, &e.cpuset_dir);
            }
            // 落点另存一份：缓存随时可能被全量重建，条目里的值活不过一次重扫
            cache.note_sched(m.tid, applied);
            rep
        }
        AffinityOutcome::Gone => {
            cache.task_gone(m.tid);
            rep
        }
        // 暂停期内没写：不记落点。记录等于宣称线程已经在新簇上
        AffinityOutcome::Stuck => rep,
        AffinityOutcome::Failed(_) => rep,
    }
}

/// 墙钟时间，只用在启动行。日志按追加写，同一文件里会有多段 `[+0.0s]`，
/// 没有一个绝对时间就无法判断哪一段是本次开机
fn wall_clock() -> String {
    // SAFETY: `time` 与 `localtime_r` 都只写调用方提供的结构体；
    // 返回的空指针在下面判掉，不会解引用。
    // 传空指针让 `time` 自己返回值，避免写 `libc::time_t`（musl 1.2 起该别名
    // 被标为 deprecated，写出来每次 release 构建都会刷一条警告）
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        if t == -1 {
            return "时间未知".to_string();
        }
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut tm).is_null() {
            return "时间未知".to_string();
        }
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 中毒的锁必须能继续用，且 poison 标志只报一次
    #[test]
    fn lock_ignore_poison_recovers_and_clears() {
        let m = Mutex::new(7u32);
        assert_eq!(*lock_ignore_poison(&m), 7);

        // 故意在持锁时 panic 把锁打成中毒态；静音 panic 输出，别刷测试日志
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _g = m.lock().unwrap();
            panic!("模拟持锁线程 panic");
        }));
        std::panic::set_hook(prev);
        assert!(r.is_err());

        // 中毒后照样拿到锁里的数据，而不是让调用方跟着 panic
        assert_eq!(*lock_ignore_poison(&m), 7);
        // 标志已清：下一次走正常加锁路径，不会每轮再打印一遍警告
        assert!(m.lock().is_ok());
    }
}
