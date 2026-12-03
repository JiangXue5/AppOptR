//! RT（实时调度）提升：`SCHED_RR | SCHED_RESET_ON_FORK`，优先级 1。
//!
//! 与 AsoulOpt 的差异是有意的：
//!
//! - **只改 `sched_rr_timeslice_ms`，不动 `sched_rt_runtime_us` / `sched_rt_period_us`**。
//!   改 RT 预算是整机行为，音频与显示合成的 RT 线程一起受影响，收益与代价都在本模块
//!   可控范围之外。时间片必须改，否则 RR 线程 100 ms 才让位一次，比 CFS 更糟。
//! - **原值落盘**。模块被 `kill -9` 或断电时无法执行恢复，下次启动先读备份文件还原，
//!   避免"装过一次 RT，整机一直 3 ms 时间片"这种隐蔽残留。
//! - **只接管自己提升的线程**。外部模块、系统服务设置的 RR/FIFO 线程一律不入表，
//!   因此关闭 RT 时不会把它们降级。

use std::collections::HashMap;
use std::env;
use std::ffi::CString;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::cache::{ProcCache, TaskEntry};
use crate::config::{AppConfig, RtMatch};
use crate::cpuset::CpuSet;
use crate::lifecycle::{
    RtRecord, TaskIdentity, clear_rt, identity_of, mark_rt_pending, note_rt, rt_count,
    rt_owned_raw, rt_records,
};
use crate::roles::role_of;

const RR_TIMESLICE_PATH: &str = "/proc/sys/kernel/sched_rr_timeslice_ms";
/// Linux 专有位，libc 未导出
const SCHED_RESET_ON_FORK: libc::c_int = 0x4000_0000;

pub struct RtState {
    /// 全局闸门。权限类失败会触发熔断并清理残留，本次进程内不再尝试：
    /// 配置重载也不会自动重置，避免每次热更新都重试一遍必然失败的调用
    enabled: bool,
    /// 被改写的原时间片，`None` 表示当前没有改写
    pending_restore: Option<String>,
    /// 已经写进内核的时间片值，用于判断配置是否真的变了
    applied_ms: Option<u32>,
    /// 累计回滚线程数，仅用于日志与展示
    demoted: u64,
}

impl Default for RtState {
    fn default() -> Self {
        Self::new()
    }
}

impl RtState {
    /// 启动时先恢复上次异常退出留下的时间片
    pub fn new() -> Self {
        restore_stale();
        Self {
            enabled: true,
            pending_restore: None,
            applied_ms: None,
            demoted: 0,
        }
    }

    /// 配置加载后调用。只有存在实际启用的应用时才改写全局时间片，
    /// 全部关闭时还原；已有备份的情况下只改值，绝不重新读取"原值"
    pub fn prepare(&mut self, cfg: &AppConfig) {
        if !cfg.rt_active() {
            // 线程由 `prune` 统一收回（配置变更时先于本函数调用），
            // 这里只剩时间片。RT 记录现在存在账本里，退出时也由
            // `release_unmanaged(force)` 一并处理，不再需要单独遍历
            self.restore_timeslice();
            return;
        }
        if !self.enabled {
            return;
        }
        self.ensure_timeslice(cfg.rt.timeslice_ms);
    }

    /// 配置热更新后复核所有权：不再符合新规则的线程放回 CFS，
    /// 仍符合的保留 RT，避免无意义的降级与重新提升。
    ///
    /// 只看策略与配额，不核对线程是否还在——配置变更不改变存活状态，
    /// 下一轮全量扫描会补上（否则每条记录要多两次 open）
    pub fn prune(&mut self, cfg: &AppConfig) {
        let recs = rt_records();
        if recs.is_empty() {
            return;
        }
        let mut drop: Vec<i32> = Vec::new();
        // 同应用同名只留一条（与 `note` 同口径）。保留 tid 最小的：进程创建
        // 的第一个线程才是主循环，fork 出来的副本 tid 一定更大。先做这层
        // 去重再做配额，免得两个同名线程把两个名额都吃满
        let mut name_keep: HashMap<(i32, String, String), &RtRecord> = HashMap::new();
        let mut kept: Vec<&RtRecord> = Vec::new();
        for r in &recs {
            let Some((mode, _)) = cfg.rt.policy(&r.pkg) else {
                drop.push(r.tid);
                continue;
            };
            if !eligible(mode, &r.comm, &r.tag.allowed) {
                drop.push(r.tid);
                continue;
            }
            let key = (r.identity.tgid, r.pkg.clone(), r.comm.clone());
            match name_keep.get(&key).copied() {
                Some(prev) if prev.tid < r.tid => drop.push(r.tid),
                Some(prev) => {
                    drop.push(prev.tid);
                    kept.retain(|k| k.tid != prev.tid);
                    name_keep.insert(key, r);
                    kept.push(r);
                }
                None => {
                    name_keep.insert(key, r);
                    kept.push(r);
                }
            }
        }
        let mut quota: HashMap<(i32, String), Vec<i32>> = HashMap::new();
        for r in kept {
            quota
                .entry((r.identity.tgid, r.pkg.clone()))
                .or_default()
                .push(r.tid);
        }
        // 上限下调时按 tid 升序保留前 max 个，保证结果与遍历顺序无关
        for ((_, pkg), mut tids) in quota {
            let Some((_, max)) = cfg.rt.policy(&pkg) else {
                drop.extend(tids);
                continue;
            };
            if tids.len() > max as usize {
                tids.sort_unstable();
                drop.extend(tids.split_off(max as usize));
            }
        }
        let n = self.drop_threads(&drop).0;
        if n > 0 {
            crate::diag_say!("RT 配置变更后回滚 {} 个线程到 SCHED_OTHER", n);
        }
    }

    /// 规则命中后调用。返回 true 表示本次真正设置了 RT
    pub fn note(
        &mut self,
        tid: i32,
        pid: i32,
        pkg: &str,
        comm: &str,
        allowed: &CpuSet,
        cfg: &AppConfig,
    ) -> bool {
        if !self.enabled {
            return false;
        }

        // 拿一次线程身份。`pid` 由上游给的是进程号（TGID），stat 里读不到，
        // 这里补进身份里供配额与进程退出清账使用；starttime 只能从内核拿
        let Some(start) = identity_of(tid) else {
            // 线程在事件到达与这次调用之间退出：整条账都该作废。
            // 亲和性也无从还原（线程都没了），留着只会一直占配额
            crate::lifecycle::forget(tid);
            return false;
        };
        let identity = TaskIdentity {
            tid,
            tgid: pid,
            start_time: start.start_time,
        };

        // 号被复用：账本里这条是上一条线程的，整条作废。必须排在策略检查
        // 和任何降级之前——否则复用了该 tid 的新线程会顶着别人的记录
        // 被 drop_threads 降级
        let (stale, owned_tag) = crate::lifecycle::rt_lookup(tid, &identity);
        if stale {
            crate::lifecycle::forget(tid);
        }

        let Some((mode, max)) = cfg.rt.policy(pkg) else {
            // 新配置里这个包已无 RT 资格：只收回自己提升过的线程。
            // 走到这里记录若还在，身份已核对一致，确实属于当前线程
            if owned_tag.is_some() {
                self.drop_threads(&[tid]);
            }
            return false;
        };

        // 一次 getscheduler（+ 命中时一次 getparam）同时回答两个问题：
        // 1) 记录里的线程是否还是**我们**设的那份 RT（被外部改回 CFS、
        //    或被别人换成了自己的 FIFO/RR）
        // 2) 还没接管的线程是否已被系统或其他模块设成 RR/FIFO
        let owner = owner_of(tid);
        let mut owned = owned_tag.is_some();
        if owned && owner != Owner::Ours {
            // 记录已经失效。直接丢弃，避免把复用了该 tid 的新线程当成自己提升过的；
            // 也不对它调 setscheduler——那不是我们的策略，降级等于覆盖别人
            clear_rt(tid);
            owned = false;
        }

        let qualified = eligible(mode, comm, allowed);
        let used = rt_count(pid);
        // 同应用同名只留一条。判断放在 `action` 之前而不是写进 `eligible`：
        // 已接管的记录仍要按配额收敛（`owned` 分支），重复只在「新提升」时拦
        let dup =
            qualified && !owned && crate::lifecycle::rt_named_by_other(pkg, comm, tid, pid);
        match action(owned, qualified, owner == Owner::Foreign, used, max, dup) {
            Action::Keep => {
                // 线程名会因 rename 变化，规则集合也会随配置变化，记录跟着
                // 更新，prune 才不会按旧名字旧集合误判。`note_rt` 同时清掉
                // pending：配置又允许它了，别在重试里把它降下去。
                // 无条件调用（幂等）：省掉「先比较再决定」反而少一次读写
                note_rt(identity, pkg, comm, allowed);
                false
            }
            Action::Drop => {
                self.drop_threads(&[tid]);
                false
            }
            Action::Adopt => self.apply(identity, pkg, comm, allowed),
            // 外部 RT（不接管）或不符合策略/配额已满
            Action::Foreign | Action::Skip => false,
        }
    }

    /// 全量重扫后的对账：只处理自己提升过的线程。
    /// 仍在缓存里且符合当前策略的保留，其余（线程/进程已退出、包被移出配置、
    /// 规则变化后不再符合）放回 CFS。覆盖事件丢失与扫描窗口内的进程消失
    pub fn reconcile(&mut self, cfg: &AppConfig, cache: &ProcCache) {
        let recs = rt_records();
        if recs.is_empty() {
            return;
        }
        let mut demote: Vec<i32> = Vec::new();
        let mut forget: Vec<i32> = Vec::new();
        // 被外部打回 CFS、但配置仍要求 RT：重新提升（P2-2 的核心）
        let mut reapply: Vec<TaskIdentity> = Vec::new();
        // 别人设的 RT：只清自己的记录，不对内核做任何操作
        let mut release: Vec<i32> = Vec::new();
        // 同应用同名只留一条：`note` 已经不会新提第二个，但旧版本留下的
        // 账（以及 eBPF 事件与全量扫描并发时的竞态）可能已经两条都在跑。
        // 这里按 tid 最小保留，剩下的放回 CFS——只清账不够，它们还是 RR
        let mut name_keep: HashMap<(i32, String, String), i32> = HashMap::new();
        let mut dup: Vec<i32> = Vec::new();
        for r in &recs {
            let key = (r.identity.tgid, r.pkg.clone(), r.comm.clone());
            match name_keep.get(&key).copied() {
                Some(prev) if prev < r.tid => dup.push(r.tid),
                Some(prev) => {
                    dup.push(prev);
                    name_keep.insert(key, r.tid);
                }
                None => {
                    name_keep.insert(key, r.tid);
                }
            }
        }
        for r in &recs {
            if dup.contains(&r.tid) {
                demote.push(r.tid);
                continue;
            }
            // 每条自有记录一次 stat：只有几十条，换掉「TID 复用无法识别」
            // 这个缺口是值得的。读不到 = 线程已退出
            let now = identity_of(r.tid);
            match verdict(plan(cfg, r, cache.tasks.get(&r.tid), now), owner_of(r.tid)) {
                Verdict::Idle => {}
                Verdict::Demote => demote.push(r.tid),
                Verdict::Forget => forget.push(r.tid),
                // 只清 RT 那一格：亲和性记录还可能是我们的，不能整条丢
                Verdict::Release => release.push(r.tid),
                // 身份与资格都过了才谈得上重升，`now` 一定在
                Verdict::Reapply => {
                    if let Some(id) = now {
                        reapply.push(id);
                    }
                }
            }
        }
        for tid in forget {
            // 号已被复用或线程没了：整条账作废。这里不能只清 rt——
            // 一条被复用的 tid 上的亲和性记录同样是别人的
            crate::lifecycle::forget(tid);
        }
        for tid in release {
            clear_rt(tid);
        }
        let mut retaken = 0usize;
        for id in reapply {
            // 上一条触发熔断（EPERM/ENOSYS）后整条 RT 已关闸，再试只会刷屏
            if !self.enabled {
                break;
            }
            // 复用 `apply`：EPERM/EACCES 熔断、ESRCH 跳过、失败节流都在里面，
            // 另写一份 `sched_setscheduler` 只会让两条路径的解释慢慢分叉
            let Some(e) = cache.tasks.get(&id.tid) else {
                continue;
            };
            if self.apply(id, &e.pkg, &e.comm, &e.cpus) {
                retaken += 1;
            }
        }
        if retaken > 0 {
            say_retaken(retaken);
        }
        let n = self.drop_threads(&demote).0;
        if n > 0 {
            crate::diag_say!("RT 全量重扫后回滚 {} 个不再符合条件的线程", n);
        }
    }

    /// 进程正常退出：线程由 `release_unmanaged(force)` 一并收回
    /// （账本现在是唯一所有权来源），这里只剩时间片
    pub fn shutdown(&mut self) {
        self.restore_timeslice();
    }

    /// 环境不再支持 RT 时的统一退出路径：先把自己提升的线程放回 CFS，
    /// 再按所有权检查恢复时间片，最后关闸门。只关闸门不清理会留下
    /// 「功能已停用、线程还是 RR、整机时间片还是 3 ms」的残留
    fn fuse(&mut self, why: &str) {
        crate::diag_warn!("RT {}，RT 已全局关闭", why);
        self.enabled = false;
        let tids: Vec<i32> = rt_records().iter().map(|r| r.tid).collect();
        if !tids.is_empty() {
            self.drop_threads(&tids);
        }
        self.restore_timeslice();
    }

    /// 移除并降级。返回（成功降级数, 失败数）。
    ///
    /// 失败时保留记录并打上待重试标记：线程可能只是暂时改不动（权限、
    /// SELinux 瞬态），直接清掉就等于永远失去它的所有权。成功或线程已退出才删
    fn drop_threads(&mut self, tids: &[i32]) -> (usize, usize) {
        let mut n = 0;
        let mut failed = 0;
        let mut last_err = 0;
        for tid in tids {
            // 调用方给的列表可能含已经被别人降过的号：账本里没有 RT 记录
            // 就不该再对内核调一次 setscheduler
            if rt_owned_raw(*tid).is_none() {
                continue;
            }
            match demote(*tid) {
                Demote::Done => {
                    clear_rt(*tid);
                    n += 1;
                }
                // 线程已经不在：整条账都没意义了，亲和性也无从还原
                Demote::Gone => {
                    crate::lifecycle::forget(*tid);
                }
                Demote::Failed(errno) => {
                    mark_rt_pending(*tid);
                    failed += 1;
                    last_err = errno;
                }
            }
        }
        self.demoted += n as u64;
        if failed > 0 {
            // 一次一条：几十个线程因为同一个原因降不下去时，逐条播报只会刷屏
            warn_demote_fail(failed, last_err);
        } else {
            *crate::lock_ignore_poison(&LAST_DEMOTE_FAIL) = None;
        }
        (n, failed)
    }

    fn apply(&mut self, identity: TaskIdentity, pkg: &str, comm: &str, allowed: &CpuSet) -> bool {
        let tid = identity.tid;
        // 用零初始化再赋优先级：aarch64-musl 的 sched_param 带 SCHED_DEADLINE 字段，
        // 结构体字面量在部分 target 上无法编译
        let mut param: libc::sched_param = unsafe { std::mem::zeroed() };
        param.sched_priority = 1;
        let ret = sys_setsched(tid, libc::SCHED_RR | SCHED_RESET_ON_FORK, &param);
        if ret != 0 {
            let e = io::Error::last_os_error();
            match e.raw_os_error() {
                // 线程在取到 tid 之后、调用之前退出：正常的竞态，不是环境不支持，
                // 只跳过这一个线程（否则 RT 会莫名其妙整体失效）
                Some(libc::ESRCH) => {}
                // 权限 / 安全策略拒绝：本进程后面每一次都会失败，熔断并清理
                Some(libc::EPERM) | Some(libc::EACCES) => {
                    self.fuse(&format!("sched_setscheduler({}) 被拒绝（{}）", tid, e));
                }
                // 系统调用本身不可用（内核裁剪或 seccomp 拦截）。这不是单个线程的
                // 参数问题，后面每个线程都会一样失败，继续重试只会刷屏
                Some(libc::ENOSYS) => {
                    self.fuse(&format!("内核或安全策略不提供 sched_setscheduler（{}）", e));
                }
                // 其余（EINVAL 等）多半是单个线程的参数或状态问题，
                // 不能据此认定整个环境不可用：记录 errno，跳过该线程
                _ => {
                    crate::diag_warn!("RT sched_setscheduler({}) 失败（{}），跳过该线程", tid, e);
                }
            }
            return false;
        }
        note_rt(identity, pkg, comm, allowed);
        true
    }

    /// 备份原值并写入配置值。已有备份时只更新值，不覆盖原值；
    /// 若外部在两次配置之间改过这个全局参数，把现值当作新的原值再写
    fn ensure_timeslice(&mut self, ms: u32) {
        let current = read_timeslice();
        if let Some(old) = self.pending_restore.clone() {
            if self.applied_ms == Some(ms) && current == Some(ms) {
                return;
            }
            // 外部改过：以现值为原值，恢复时还给它，而不是用我们记的旧值覆盖
            if current != self.applied_ms
                && let Some(c) = current
            {
                let cur = c.to_string();
                if let Some(p) = backup_path() {
                    let _ = fs::write(&p, format!("{}\n", cur));
                }
                self.pending_restore = Some(cur);
                crate::diag_say!("时间片被外部改为 {} ms，作为新的原值记录", c);
            }
            // 原值只在第一次保存，这里只改当前值；失败则放弃后续尝试
            if fs::write(RR_TIMESLICE_PATH, format!("{}\n", ms)).is_err() {
                self.fuse(&format!("写入 {} 失败", RR_TIMESLICE_PATH));
                return;
            }
            self.applied_ms = Some(ms);
            crate::diag_say!(
                "时间片调整为 {} ms（原值 {} ms 保持不变）",
                ms,
                self.pending_restore.as_deref().unwrap_or(&old)
            );
            return;
        }
        let Some(path) = backup_path() else {
            self.fuse("无法定位可执行文件目录，时间片无法保证恢复");
            return;
        };
        let Ok(old) = fs::read_to_string(RR_TIMESLICE_PATH) else {
            self.fuse(&format!("读取 {} 失败", RR_TIMESLICE_PATH));
            return;
        };
        let old = old.trim().to_string();
        // 先落盘再改：顺序反了会留下一个「内核已改、备份没写」的窗口
        if fs::write(&path, format!("{}\n", old)).is_err() {
            self.fuse(&format!(
                "无法写入备份 {}，避免卸载后时间片残留",
                path.display()
            ));
            return;
        }
        if fs::write(RR_TIMESLICE_PATH, format!("{}\n", ms)).is_err() {
            let _ = fs::remove_file(&path);
            self.fuse(&format!("写入 {} 失败", RR_TIMESLICE_PATH));
            return;
        }
        self.pending_restore = Some(old.clone());
        self.applied_ms = Some(ms);
        crate::diag_say!(
            "时间片 {} ms → {} ms（原值已备份，退出或关闭时恢复）",
            old.trim(),
            ms
        );
    }

    /// 恢复全局时间片。**写成功才清记录、才删备份**：
    ///
    /// 这是整机参数，我们是唯一知道原值的一方。以前写失败也照样删备份，
    /// 下一次启动的 `restore_stale()` 就无从恢复，全机的 RR 线程会一直
    /// 跑在 3 ms 上直到用户手动改回——一次 SELinux 瞬态拒绝就够了
    fn restore_timeslice(&mut self) {
        // 不 take：失败时要留着它让下次（或下次启动）还能再试
        let Some(old) = self.pending_restore.clone() else {
            self.applied_ms = None;
            return;
        };
        // 读不到当前值：既不能确认是自己的，也不能确认已被别人改过。
        // 既不能覆盖也不能丢证据，保持现状等下次
        let Some(cur) = read_timeslice() else {
            crate::diag_warn!(
                "读不到 {}，时间片未恢复，备份保留（原值 {} ms）",
                RR_TIMESLICE_PATH,
                old.trim()
            );
            return;
        };
        if owned_value(Some(cur), self.applied_ms) {
            if let Err(why) = write_timeslice(RR_TIMESLICE_PATH, old.trim()) {
                crate::diag_warn!(
                    "恢复时间片失败（{}），备份保留，下次启动再试（原值 {} ms）",
                    why,
                    old.trim()
                );
                return;
            }
            crate::diag_say!("时间片已恢复为 {} ms", old.trim());
        } else {
            // 外部已经把参数改成别的值：不覆盖别人的配置，但内核值已不是
            // 我们写进去的那个，备份也就没有意义了
            crate::diag_warn!(
                "时间片已被外部修改，保留现值不覆盖（原值 {} ms）",
                old.trim()
            );
        }
        self.clear_restore();
    }

    /// 确认恢复完成：清记录 + 删备份。只有「内核值已经不是我们的」或
    /// 「恢复写入并回读成功」两种情况才允许走到这里
    fn clear_restore(&mut self) {
        self.pending_restore = None;
        self.applied_ms = None;
        if let Some(p) = backup_path() {
            let _ = fs::remove_file(&p);
        }
    }
}

/// 单个候选线程的处理结论。抽成纯函数，所有权与配额语义可以脱离系统调用验证
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Action {
    /// 本模块提升过且仍符合策略：保留
    Keep,
    /// 本模块提升过但不再符合策略：撤销
    Drop,
    /// 外部设置的 RR/FIFO：不接管、不记录、不降级
    Foreign,
    /// 符合策略且有名额：提升
    Adopt,
    /// 不符合策略或配额已满
    Skip,
}

/// `owned` 表示记录在本模块表里，`foreign` 表示内核里已经是 RR/FIFO 但不是本模块设的；
/// `dup` 表示同应用里已有另一个同名线程占着 RT 名额
fn action(owned: bool, eligible: bool, foreign: bool, used: usize, max: u8, dup: bool) -> Action {
    if owned {
        // 配额同理：上限下调后由 prune 收敛，这里只防止记录与配置长期不一致
        return if eligible && used <= max as usize {
            Action::Keep
        } else {
            Action::Drop
        };
    }
    if foreign {
        return Action::Foreign;
    }
    // 同名重复不占第二个名额：Unity 的 fork 子进程会继承 `UnityMain`，
    // SDK 也会复制主的线程名。它们没有独立的渲染循环，提上去只会和
    // 真正的主线程抢同一份时间片
    if dup {
        return Action::Skip;
    }
    if eligible && used < max as usize {
        Action::Adopt
    } else {
        Action::Skip
    }
}

/// 线程在给定匹配方式下是否具备 RT 资格。`note` / `prune` / `reconcile`
/// 都调这一个函数，三处不会各自解释一次 `RtMatch`。
/// Auto 用允许集合限制核数：超过 2 核说明线程本来就能跑大核，不需要 RT
fn eligible(mode: &RtMatch, comm: &str, allowed: &CpuSet) -> bool {
    match mode {
        RtMatch::Auto => allowed.count() <= 2 && role_of(comm).rt_candidate(),
        RtMatch::Names(patterns) => patterns.iter().any(|p| fnmatch(p, comm)),
    }
}

/// 对账时一条自有记录的三种去向
enum Plan {
    Keep,
    /// 还是我们设的 RT，但已不符合策略：放回 CFS
    Demote,
    /// 记录对应的线程已经不在了（tid 被别的进程复用）：只丢记录，不碰现承租人
    Forget,
}

/// `plan()` 的结论再叠一层「内核里现在是谁的策略」，才是真正要执行的动作
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Verdict {
    /// 什么都不用做
    Idle,
    /// 配置仍要求 RT，但线程已经不在 RT 上：重新提升
    Reapply,
    /// 不符合策略了：放回 CFS（只对确实是我们设的那条线程做）
    Demote,
    /// 别人的 RT：只清账，不动内核
    Release,
    /// 线程没了 / tid 被复用：整条账作废
    Forget,
}

/// 纯函数：把「配置怎么要求」和「内核里现在是什么」合起来判一次。
/// 抽出来是因为这一跳的三种组合（自有/外部/被打回）都要能用单测钉住
fn verdict(p: Plan, owner: Owner) -> Verdict {
    match p {
        Plan::Forget => Verdict::Forget,
        // 别人的 RT：配置不再要求时也不能替它降级，只把记录还回去
        _ if owner == Owner::Foreign => Verdict::Release,
        // 配置还要求 RT，内核里却不是 RT 了：系统在 fork/exec、thermal 或
        // 第三方调度器切换时确实会重置。以前这里返回 Keep 就永远不管了
        Plan::Keep if owner == Owner::None => Verdict::Reapply,
        Plan::Keep => Verdict::Idle,
        Plan::Demote => Verdict::Demote,
    }
}

/// `None` 说明线程已经不存在：只丢记录，不对一个不存在的号调
/// `sched_setscheduler`。缓存里没有但线程还在，才是「包被移出配置」，
/// 必须真的撤销
fn plan(
    cfg: &AppConfig,
    r: &RtRecord,
    entry: Option<&TaskEntry>,
    now: Option<TaskIdentity>,
) -> Plan {
    let Some(now) = now else {
        return Plan::Forget;
    };
    // 同进程内复用 TID 也会被这里拦住：tgid 相同、starttime 不同
    if !r.identity.same_thread(&now) {
        return Plan::Forget;
    }
    match entry {
        Some(e) if e.pid != r.identity.tgid => Plan::Forget,
        Some(e) => {
            let ok = e.pkg == r.pkg
                && cfg
                    .rt
                    .policy(&e.pkg)
                    .is_some_and(|(mode, _)| eligible(mode, &e.comm, &e.cpus));
            if ok { Plan::Keep } else { Plan::Demote }
        }
        None => Plan::Demote,
    }
}

fn fnmatch(pattern: &str, name: &str) -> bool {
    let (Ok(p), Ok(n)) = (CString::new(pattern), CString::new(name)) else {
        return false;
    };
    unsafe { libc::fnmatch(p.as_ptr(), n.as_ptr(), libc::FNM_NOESCAPE) == 0 }
}

/// 直接走 syscall 设置调度策略。
///
/// 不能调 `libc::sched_setscheduler`：Rust 自带的 musl 静态库
/// （`rustlib/<target>/lib/self-contained/libc.a`）把 `sched_setscheduler`、
/// `sched_setparam`、`sched_getscheduler` 编成了「直接返回 -ENOSYS」的桩，
/// 反汇编里就是 `mov x0, #-0x26; ret`。静态链接后这些桩会顶替真正的实现，
/// 于是设备上每次提升都失败，而且桩不设 errno，只能看到一堆 `os error 38`
/// （"Function not implemented"），看起来像内核不支持实时调度。
fn sys_setsched(tid: i32, policy: libc::c_int, param: &libc::sched_param) -> libc::c_int {
    unsafe {
        libc::syscall(
            libc::SYS_sched_setscheduler as libc::c_long,
            tid as libc::c_long,
            policy as libc::c_long,
            param as *const libc::sched_param,
        ) as libc::c_int
    }
}

fn sys_getsched(tid: i32) -> libc::c_int {
    unsafe {
        libc::syscall(
            libc::SYS_sched_getscheduler as libc::c_long,
            tid as libc::c_long,
        ) as libc::c_int
    }
}

fn sys_getparam(tid: i32) -> Option<libc::sched_param> {
    let mut pa: libc::sched_param = unsafe { std::mem::zeroed() };
    let r = unsafe {
        libc::syscall(
            libc::SYS_sched_getparam as libc::c_long,
            tid as libc::c_long,
            &mut pa as *mut libc::sched_param,
        )
    };
    if r == 0 { Some(pa) } else { None }
}

/// `sched_getscheduler` 会把 `SCHED_RESET_ON_FORK` 原样带回策略值里。
///
/// 本模块提升时写的正是 `SCHED_RR | SCHED_RESET_ON_FORK`，回读得到
/// `0x4000_0002`：不剥这一位，自己提升的每一条线程都会被判成「不是 RT」，
/// 于是每轮扫描先清账再重新提升（配额、日志、判重全部空转），而一旦线程
/// 失去 RT 资格（规则放宽到 3 核、改名、包移出名单）就只剩 `Skip`——
/// 线程顶着 SCHED_RR 继续跑，账本里已经没有它，`shutdown` / `prune` /
/// `drop_threads` 都只遍历账本，收不回来，只有重启才解开
fn policy_is_realtime(policy: libc::c_int) -> bool {
    let p = policy & !SCHED_RESET_ON_FORK;
    p == libc::SCHED_FIFO || p == libc::SCHED_RR
}

/// 本模块写入的 RR 优先级。`apply()` 里固定是 1，是「这条线程归我」的
/// 第二个特征（第一个是 `SCHED_RESET_ON_FORK` 标志）
const OUR_PRIO: libc::c_int = 1;

/// 一条线程在内核里此刻的策略归属。
///
/// 以前只有「是不是 RT」一个布尔量，把外部设的 FIFO 也算成自己的：配置一旦
/// 撤销 RT，`Demote` 会把它压成 `SCHED_OTHER`，等于替别人关掉了策略。
/// 拆成三态之后，「别人的 RT」只清账、不碰内核
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Owner {
    /// 我们提升的：RR + `SCHED_RESET_ON_FORK` + 优先级 1
    Ours,
    /// 别人设的 RT：FIFO，或 RR 但标志/优先级与我们不同
    Foreign,
    /// 不是 RT：被外部打回 CFS，或本来就没提升过
    None,
}

fn owner_of(tid: i32) -> Owner {
    let p = sys_getsched(tid);
    if !policy_is_realtime(p) {
        return Owner::None;
    }
    let ours = p & !SCHED_RESET_ON_FORK == libc::SCHED_RR
        && p & SCHED_RESET_ON_FORK != 0
        && sys_getparam(tid).map(|pa| pa.sched_priority) == Some(OUR_PRIO);
    if ours { Owner::Ours } else { Owner::Foreign }
}

fn read_timeslice() -> Option<u32> {
    fs::read_to_string(RR_TIMESLICE_PATH)
        .ok()?
        .trim()
        .parse::<u32>()
        .ok()
}

/// 写入并回读确认。内核可能把值 clamp 掉（或写进一个只读挂载被静默吞掉），
/// 只看 `fs::write` 的返回值会把「以为写成功」当成成功，备份随即被删
fn write_timeslice(path: &str, val: &str) -> Result<(), String> {
    fs::write(path, format!("{val}\n")).map_err(|e| format!("写入失败（{e}）"))?;
    let got = fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string());
    if got.as_deref() != Some(val) {
        return Err(format!("回读为 {}", got.unwrap_or_else(|| "空".into())));
    }
    Ok(())
}

/// 当前内核值是否仍是本模块写入的那个。外部改过就说明所有权已不属于我们，
/// 恢复时不能无脑覆盖
fn owned_value(current: Option<u32>, applied: Option<u32>) -> bool {
    current.is_some() && current == applied
}

/// 一次降级调用的三种结果。必须区分「线程没了」与「这次没改成」：
/// 前者要清记录，后者要留着记录等重试
enum Demote {
    Done,
    /// ESRCH
    Gone,
    Failed(i32),
}

fn demote(tid: i32) -> Demote {
    let mut param: libc::sched_param = unsafe { std::mem::zeroed() };
    param.sched_priority = 0;
    if sys_setsched(tid, libc::SCHED_OTHER, &param) == 0 {
        return Demote::Done;
    }
    let errno = io::Error::last_os_error().raw_os_error().unwrap_or(0);
    if errno == libc::ESRCH {
        Demote::Gone
    } else {
        Demote::Failed(errno)
    }
}

/// 单条撤销。给生命周期账本的恢复流程用：那里已经核对过身份，
/// 只要一个纯内核操作的结果，失败原因交给调用方翻译成文案。
///
/// ESRCH 视为成功——线程都没了，RR 自然也不存在，没必要让账本为它
/// 进一次恢复失败的重试
pub fn demote_one(tid: i32) -> Result<(), i32> {
    match demote(tid) {
        Demote::Done | Demote::Gone => Ok(()),
        Demote::Failed(e) => Err(e),
    }
}

fn backup_path() -> Option<PathBuf> {
    let dir = env::current_exe().ok()?.parent()?.to_path_buf();
    Some(dir.join(".AppOpt.rt.bak"))
}

/// 上次进程未能正常退出时，内核里的时间片仍是配置值，这里还原。
///
/// 写失败或回读不符时**保留备份**：这是最后一次自动恢复的机会，
/// 删了就只能等用户手动 `sysctl` 改回来
fn restore_stale() {
    let Some(path) = backup_path() else { return };
    let Ok(s) = fs::read_to_string(&path) else {
        return;
    };
    let old = s.trim();
    if old.parse::<u32>().is_err() {
        // 内容损坏，删掉避免每次启动都读到脏数据
        let _ = fs::remove_file(&path);
        return;
    }
    match write_timeslice(RR_TIMESLICE_PATH, old) {
        Ok(()) => crate::diag_warn!("RT 检测到上次异常退出的残留，时间片已恢复为 {} ms", old),
        Err(why) => {
            crate::diag_warn!(
                "上次残留的时间片恢复失败（{}），备份保留在 {}（原值 {} ms）",
                why,
                path.display(),
                old
            );
            return;
        }
    }
    let _ = fs::remove_file(&path);
}

/// 上一次降级失败播报的签名。失败记录会按全量扫描周期重试，同一个原因
/// 每分钟一条会把别的行挤掉；状态没变就不再重复
static LAST_DEMOTE_FAIL: Mutex<Option<(usize, i32)>> = Mutex::new(None);

fn warn_demote_fail(failed: usize, errno: i32) {
    let mut g = crate::lock_ignore_poison(&LAST_DEMOTE_FAIL);
    if *g == Some((failed, errno)) {
        return;
    }
    *g = Some((failed, errno));
    drop(g);
    crate::diag_warn!(
        "RT 有 {} 个线程降级失败（errno {}），保留所有权，等下次全量扫描重试",
        failed,
        errno
    );
}

/// 重升播报的节流。系统若每秒把同一条线程打回 CFS，每轮一行会把日志刷满；
/// 只影响文案，不影响重升本身
static LAST_RETAKE_LOG: Mutex<Option<Instant>> = Mutex::new(None);
const RETAKE_LOG_GAP: Duration = Duration::from_secs(60);

fn say_retaken(n: usize) {
    let mut g = crate::lock_ignore_poison(&LAST_RETAKE_LOG);
    if let Some(t) = *g
        && t.elapsed() < RETAKE_LOG_GAP
    {
        return;
    }
    *g = Some(Instant::now());
    drop(g);
    crate::diag_say!("RT 有 {} 个线程被外部打回 CFS，已重新提升", n);
}

/// 全局实例。RT 调用只发生在新线程或配置重扫时，不在热路径上，
/// 用互斥锁换取「不必给每个调用点都加一个参数」的简洁
pub static RT: Mutex<Option<RtState>> = Mutex::new(None);

pub fn init() {
    *crate::lock_ignore_poison(&RT) = Some(RtState::new());
}

pub fn prepare(cfg: &AppConfig) {
    if let Some(s) = crate::lock_ignore_poison(&RT).as_mut() {
        s.prepare(cfg);
    }
}

pub fn prune(cfg: &AppConfig) {
    if let Some(s) = crate::lock_ignore_poison(&RT).as_mut() {
        s.prune(cfg);
    }
}

/// 全量扫描后调用。缓存是唯一可信的「还活着的受管线程」来源
pub fn reconcile(cfg: &AppConfig, cache: &ProcCache) {
    if let Some(s) = crate::lock_ignore_poison(&RT).as_mut() {
        s.reconcile(cfg, cache);
    }
}

/// 规则命中、亲和性写入成功后调用
pub fn note(tid: i32, pid: i32, pkg: &str, comm: &str, allowed: &CpuSet, cfg: &AppConfig) {
    if cfg.rt.is_off() {
        return;
    }
    // RT 提升的代价比绑核更大：改名冒充就能拿到 SCHED_RR，这里必须复核身份。
    // 上游已按 uid 过滤过，这道是兜底——rt 也可能被 eBPF 路径直接调用
    if !crate::apply_affinity::pkg_owned(pid, pkg) {
        return;
    }
    if let Some(s) = crate::lock_ignore_poison(&RT).as_mut() {
        s.note(tid, pid, pkg, comm, allowed, cfg);
    }
}

/// 进程正常退出前调用，把线程与时间片都还原
pub fn shutdown() {
    if let Some(s) = crate::lock_ignore_poison(&RT).as_mut() {
        s.shutdown();
    }
}

/// Web 展示用的快照：当前有多少线程、属于哪个应用、时间片是否被改写
pub struct RtSnapshot {
    pub enabled: bool,
    /// (包名, TID, TGID, 线程名)。带上 TGID：同应用多进程时，两个同名线程
    /// 靠 PID 才能看出它们不是同一条被认了两遍
    pub threads: Vec<(String, i32, i32, String)>,
    pub timeslice_applied: Option<u32>,
    pub timeslice_current: Option<u32>,
    pub demoted: u64,
}

pub fn snapshot() -> RtSnapshot {
    let current = fs::read_to_string(RR_TIMESLICE_PATH)
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok());
    match crate::lock_ignore_poison(&RT).as_ref() {
        Some(s) => RtSnapshot {
            enabled: s.enabled,
            // 账本是唯一所有权来源。锁顺序固定为「RT → 账本」，
            // 与 `note` 一致，反向获取会死锁
            threads: rt_records()
                .iter()
                .map(|r| (r.pkg.clone(), r.tid, r.identity.tgid, r.comm.clone()))
                .collect(),
            timeslice_applied: s.applied_ms,
            timeslice_current: current,
            demoted: s.demoted,
        },
        None => RtSnapshot {
            enabled: false,
            threads: Vec::new(),
            timeslice_applied: None,
            timeslice_current: current,
            demoted: 0,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::TaskEntry;
    use crate::config::{RtConfig, RtScope};

    /// 内核 pid_max 上限 4194304，用更大的 tid 保证不存在，
    /// 既验证失败路径，也不会误改测试机上的真实线程
    const GHOST: i32 = 2_000_000_000;
    const GHOST2: i32 = 2_000_000_001;
    /// 小号 tid 在真机上是内核线程：对它们调 `sched_setscheduler` 拿到的是
    /// EPERM 而不是 ESRCH，记录会保留下来，断言随环境失败。用例一律用
    /// 必然不存在的号，「降级失败」才只有一种解释
    const G10: i32 = 2_000_000_010;
    const G11: i32 = 2_000_000_011;
    const G12: i32 = 2_000_000_012;
    const G20: i32 = 2_000_000_020;

    fn cpus(n: usize) -> CpuSet {
        let mut s = CpuSet::new();
        for i in 0..n {
            s.set(i);
        }
        s
    }

    fn cfg_of(rt: RtConfig, pkgs: &[&str]) -> AppConfig {
        let mut cfg = AppConfig::empty();
        cfg.rt = rt;
        for p in pkgs {
            cfg.pkgs.insert((*p).to_string());
        }
        cfg
    }

    /// prune / reconcile 的取策略方式，测试里复用同一路径
    fn eligible_in(cfg: &AppConfig, pkg: &str, comm: &str, allowed: &CpuSet) -> bool {
        cfg.rt
            .policy(pkg)
            .is_some_and(|(mode, _)| eligible(mode, comm, allowed))
    }

    fn names(v: &[&str]) -> RtMatch {
        RtMatch::Names(v.iter().map(|s| (*s).to_string()).collect())
    }

    /// 不走系统调用的状态，测试只验证账本内容与配额，不验证内核行为
    fn state() -> RtState {
        RtState {
            enabled: true,
            pending_restore: None,
            applied_ms: None,
            demoted: 0,
        }
    }

    /// 账本是全局单例：先抢串行锁再清空，避免并行用例互相清账
    fn guard() -> std::sync::MutexGuard<'static, ()> {
        let g = crate::lifecycle::LEDGER_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::lifecycle::ledger_clear();
        g
    }

    fn id_of(tid: i32, tgid: i32, start_time: u64) -> TaskIdentity {
        TaskIdentity {
            tid,
            tgid,
            start_time,
        }
    }

    fn adopt(tid: i32, tgid: i32, pkg: &str, comm: &str, allowed: CpuSet) {
        adopt_at(tid, tgid, 1, pkg, comm, allowed);
    }

    /// 指定 starttime：模拟「同一个号、上一条线程」
    fn adopt_at(tid: i32, tgid: i32, start_time: u64, pkg: &str, comm: &str, allowed: CpuSet) {
        crate::lifecycle::seed_rt(tid, tgid, start_time, pkg, comm, &allowed);
    }

    fn rtrec(
        tid: i32,
        tgid: i32,
        start_time: u64,
        pkg: &str,
        comm: &str,
        cores: usize,
    ) -> RtRecord {
        RtRecord {
            tid,
            identity: id_of(tid, tgid, start_time),
            pkg: pkg.to_string(),
            comm: comm.to_string(),
            tag: crate::lifecycle::RtTag {
                allowed: cpus(cores),
                pending_demote: false,
            },
        }
    }
    fn entry(pid: i32, pkg: &str, comm: &str, cores: usize) -> TaskEntry {
        TaskEntry {
            pid,
            pkg: pkg.to_string(),
            want: cpus(cores),
            cpus: cpus(cores),
            cpuset_dir: String::new(),
            is_thread_rule: false,
            unmatched: false,
            comm: comm.to_string(),
            applied: true,
            group: crate::cpuset::SysGroup::Unknown,
            group_eff: None,
            blocked: false,
            source: crate::policy::PolicySource::UserRule,
            cap_hint: None,
            follow: None,
        }
    }

    #[test]
    fn default_is_off() {
        let rt = RtConfig::default();
        assert!(rt.is_off());
        assert!(rt.policy("com.a").is_none());
        assert!(!cfg_of(rt, &["com.a"]).rt_active());
    }

    #[test]
    fn global_enables_every_managed_pkg() {
        let rt = RtConfig {
            scope: RtScope::Global,
            ..RtConfig::default()
        };
        assert!(rt.policy("com.a").is_some());
        assert!(rt.policy("com.not.installed").is_some());
        assert!(cfg_of(rt.clone(), &["com.a"]).rt_active());
        // 一个受管包都没有时没有线程会被提升，不该改写全局时间片
        assert!(!cfg_of(rt, &[]).rt_active());
    }

    #[test]
    fn per_app_only_enables_listed() {
        let mut rt = RtConfig {
            scope: RtScope::PerApp,
            ..RtConfig::default()
        };
        rt.apps.insert(
            "com.a".into(),
            crate::config::AppRt {
                enabled: true,
                mode: RtMatch::Auto,
                max_threads: 1,
            },
        );
        assert!(rt.policy("com.a").is_some());
        assert!(rt.policy("com.b").is_none());
        assert!(cfg_of(rt.clone(), &["com.a"]).rt_active());
        // 应用启用了但没写进规则文件：没有受管线程，同样不碰时间片
        assert!(!cfg_of(rt, &["com.b"]).rt_active());
    }

    #[test]
    fn per_app_all_disabled_does_not_touch_timeslice() {
        let mut rt = RtConfig {
            scope: RtScope::PerApp,
            ..RtConfig::default()
        };
        rt.apps.insert(
            "com.a".into(),
            crate::config::AppRt {
                enabled: false,
                mode: RtMatch::Auto,
                max_threads: 2,
            },
        );
        assert!(!cfg_of(rt, &["com.a"]).rt_active());
    }

    #[test]
    fn auto_requires_critical_and_small_set() {
        assert!(eligible(&RtMatch::Auto, "RenderThread", &cpus(2)));
        // 允许集合超过 2 核，线程本来就能跑大核，不需要 RT
        assert!(!eligible(&RtMatch::Auto, "RenderThread", &cpus(3)));
        // Worker 变 RT 会挤掉 CFS
        assert!(!eligible(&RtMatch::Auto, "Thread-9", &cpus(1)));
    }

    #[test]
    fn names_use_fnmatch() {
        let m = names(&["RenderThread", "RHI*"]);
        assert!(eligible(&m, "RenderThread", &cpus(8)));
        assert!(eligible(&m, "RHIThread", &cpus(8)));
        assert!(!eligible(&m, "Thread-3", &cpus(8)));
    }

    #[test]
    fn quota_counts_only_adopted_threads() {
        let _g = guard();
        adopt(G10, 100, "com.a", "RenderThread", cpus(2));
        adopt(G11, 100, "com.a", "RenderThread", cpus(2));
        adopt(G12, 200, "com.b", "RenderThread", cpus(2));
        assert_eq!(rt_count(100), 2);
        assert_eq!(rt_count(200), 1);
        assert_eq!(rt_count(300), 0);
    }

    #[test]
    fn forget_releases_quota() {
        let _g = guard();
        adopt(G10, 100, "com.a", "RenderThread", cpus(2));
        adopt(G11, 100, "com.a", "RenderThread", cpus(2));
        // 线程退出：配额立即回落到 1，新线程可以占用释放的名额
        crate::lifecycle::forget(G10);
        assert_eq!(rt_count(100), 1);
        assert!(crate::lifecycle::ledger_has(G11));
    }

    #[test]
    fn forget_pid_clears_all_its_threads() {
        let _g = guard();
        adopt(G10, 100, "com.a", "RenderThread", cpus(2));
        adopt(G11, 100, "com.a", "GLThread", cpus(2));
        adopt(G12, 200, "com.b", "RenderThread", cpus(2));
        crate::lifecycle::forget_pid(100);
        assert_eq!(rt_count(100), 0);
        assert_eq!(rt_count(200), 1);
    }

    #[test]
    fn prune_demotes_pkg_disabled_by_switch() {
        let _g = guard();
        let mut rt = RtConfig {
            scope: RtScope::PerApp,
            ..RtConfig::default()
        };
        for p in ["com.a", "com.b"] {
            rt.apps.insert(
                p.into(),
                crate::config::AppRt {
                    enabled: true,
                    mode: RtMatch::Auto,
                    max_threads: 2,
                },
            );
        }
        adopt(G10, 100, "com.a", "RenderThread", cpus(2));
        adopt(G20, 200, "com.b", "RenderThread", cpus(2));

        rt.apps.get_mut("com.a").unwrap().enabled = false;
        let cfg = cfg_of(rt, &["com.a", "com.b"]);
        let mut s = state();
        s.prune(&cfg);
        // 假 tid 降级拿到 ESRCH，整条账作废；com.b 仍符合策略，原样保留
        assert!(
            !crate::lifecycle::ledger_pkgs().iter().any(|p| p == "com.a"),
            "包被关闭后不能留下 RT 所有权"
        );
        assert_eq!(rt_count(200), 1);
    }

    /// 熔断只清理自己提升过的线程，外部 RR/FIFO 不在账本里，碰不到
    #[test]
    fn fuse_only_touches_own_threads() {
        let _g = guard();
        adopt(G10, 100, "com.a", "RenderThread", cpus(2));
        let mut s = state();
        s.fuse("测试");
        assert!(!s.enabled);
        assert!(
            !crate::lifecycle::ledger_has(G10),
            "熔断必须回滚已提升的线程"
        );
        // 假 tid 的降级系统调用返回 ESRCH，不算一次成功回滚
        assert_eq!(s.demoted, 0);
    }

    #[test]
    fn quota_slot_reopens_after_exit() {
        let _g = guard();
        adopt(G10, 100, "com.a", "RenderThread", cpus(2));
        adopt(G11, 100, "com.a", "GLThread", cpus(2));
        assert_eq!(rt_count(100), 2);
        crate::lifecycle::forget(G10);
        // 释放后同 PID 的新线程可以重新占用配额
        assert!(rt_count(100) < 2);
    }

    /// 上限下调：真实走一遍 prune，验证最终账本
    #[test]
    fn prune_enforces_lowered_quota() {
        let _g = guard();
        let mut rt = RtConfig {
            scope: RtScope::Global,
            ..RtConfig::default()
        };
        rt.max_per_app = 1;
        let cfg = cfg_of(rt, &["com.a"]);
        adopt(G10, 100, "com.a", "RenderThread", cpus(2));
        adopt(G11, 100, "com.a", "RHIThread", cpus(2));
        adopt(G12, 200, "com.a", "RenderThread", cpus(2));

        let mut s = state();
        s.prune(&cfg);
        // 每个 pid 各留 1 个，pid 100 按 tid 升序保留 10
        assert_eq!(rt_count(100), 1);
        assert!(rt_owned_raw(G10).is_some());
        assert!(rt_owned_raw(G11).is_none());
        // 另一个 pid 的线程不受影响
        assert!(rt_owned_raw(G12).is_some());
        assert_eq!(rt_count(200), 1);
    }

    /// 配额没变时 prune 不能顺手降级
    #[test]
    fn prune_keeps_compliant_threads() {
        let _g = guard();
        let cfg = cfg_of(
            RtConfig {
                scope: RtScope::Global,
                ..RtConfig::default()
            },
            &["com.a"],
        );
        adopt(G10, 100, "com.a", "RenderThread", cpus(2));
        let mut s = state();
        s.prune(&cfg);
        assert!(rt_owned_raw(G10).is_some());
        assert_eq!(rt_count(100), 1);
    }

    #[test]
    fn mode_switch_invalidates_old_match() {
        let mut rt = RtConfig {
            scope: RtScope::Global,
            global: RtMatch::Auto,
            ..RtConfig::default()
        };
        let auto = cfg_of(rt.clone(), &["com.a"]);
        assert!(eligible_in(&auto, "com.a", "RenderThread", &cpus(2)));

        // auto → names：不在列表里的线程失去资格，列表内的保留
        rt.global = names(&["GLThread"]);
        let named = cfg_of(rt, &["com.a"]);
        assert!(!eligible_in(&named, "com.a", "RenderThread", &cpus(2)));
        assert!(eligible_in(&named, "com.a", "GLThread", &cpus(8)));
    }

    /// 外部 RR/FIFO 线程不会进账本，因而配额里也数不到
    #[test]
    fn foreign_rt_is_not_recorded() {
        let _g = guard();
        assert_eq!(rt_count(1), 0);
    }

    /// 外部已有的 RR/FIFO 一律 Foreign：不接管、不入账、不降级
    #[test]
    fn foreign_threads_are_never_adopted() {
        assert_eq!(action(false, true, true, 0, 2, false), Action::Foreign);
        // 配额已满、或者不符合策略时，外部线程同样不能被改写
        assert_eq!(action(false, false, true, 2, 2, false), Action::Foreign);
    }

    #[test]
    fn adoption_respects_quota_and_policy() {
        assert_eq!(action(false, true, false, 0, 2, false), Action::Adopt);
        assert_eq!(action(false, true, false, 1, 2, false), Action::Adopt);
        assert_eq!(action(false, true, false, 2, 2, false), Action::Skip);
        assert_eq!(action(false, false, false, 0, 2, false), Action::Skip);
    }

    /// 同应用同名的第二个线程不占名额：Unity 的 fork 子进程会继承
    /// `UnityMain`，两条 RR 线程只会互相轮转，把一份时间片劈成两半
    #[test]
    fn duplicate_name_takes_no_slot() {
        assert_eq!(action(false, true, false, 0, 2, true), Action::Skip);
        // 已经提过的那条不受影响，收敛交给 prune，避免在事件里来回抖
        assert_eq!(action(true, true, false, 1, 2, true), Action::Keep);
    }

    /// 账本查询只按「同包 + 同名 + 另一个 tid」，改名或换包立即放开
    #[test]
    fn duplicate_name_lookup_is_scoped() {
        let _g = guard();
        assert!(!crate::lifecycle::rt_named_by_other(
            "com.a",
            "UnityMain",
            20,
            100
        ));
        adopt(20, 100, "com.a", "UnityMain", cpus(2));
        assert!(crate::lifecycle::rt_named_by_other(
            "com.a",
            "UnityMain",
            21,
            100
        ));
        // 自己不算重复；别的名字、别的包也不算
        assert!(!crate::lifecycle::rt_named_by_other(
            "com.a",
            "UnityMain",
            20,
            100
        ));
        assert!(!crate::lifecycle::rt_named_by_other(
            "com.a",
            "RenderThread",
            21,
            100
        ));
        assert!(!crate::lifecycle::rt_named_by_other(
            "com.b",
            "UnityMain",
            21,
            100
        ));
        // 跨进程同名不是重复：配置里每个进程各有一条主循环
        assert!(!crate::lifecycle::rt_named_by_other(
            "com.a",
            "UnityMain",
            21,
            900
        ));
        crate::lifecycle::forget(20);
    }

    /// 旧版本已经提了两条同名线程：prune 收回 tid 大的那条
    #[test]
    fn prune_collapses_duplicate_names() {
        let _g = guard();
        let cfg = cfg_of(
            RtConfig {
                scope: RtScope::Global,
                global: names(&["UnityMain"]),
                ..RtConfig::default()
            },
            &["com.a"],
        );
        adopt(G11, 100, "com.a", "UnityMain", cpus(2));
        adopt(G10, 100, "com.a", "UnityMain", cpus(2));

        let mut s = state();
        s.prune(&cfg);
        // 主循环先创建，tid 更小
        assert!(rt_owned_raw(G10).is_some());
        assert!(rt_owned_raw(G11).is_none());
        assert_eq!(rt_count(100), 1);
        crate::lifecycle::forget(G10);
    }

    #[test]
    fn owned_threads_are_kept_or_dropped_by_policy() {
        assert_eq!(action(true, true, false, 1, 2, false), Action::Keep);
        // 模式改成 names 后名字不再命中：立刻撤销自己设的 RT
        assert_eq!(action(true, false, false, 1, 2, false), Action::Drop);
        // 上限下调到低于当前数量
        assert_eq!(action(true, true, false, 3, 2, false), Action::Drop);
    }

    /// 提升失败不能留下任何所有权记录
    #[test]
    fn failed_promotion_is_not_recorded() {
        let _g = guard();
        let mut s = state();
        let ok = s.apply(id_of(GHOST, 100, 1), "com.a", "RenderThread", &cpus(2));
        assert!(!ok);
        assert!(rt_owned_raw(GHOST).is_none());
        assert_eq!(rt_count(100), 0);
        // ESRCH 只是线程刚好退出，不能把 RT 全局闸门关掉
        assert!(s.enabled);
    }

    /// 全量重扫后：仍符合条件的保留，已消失的收回
    #[test]
    fn reconcile_keeps_live_and_drops_missing() {
        let _g = guard();
        let (handle, tid) = spawn_named("RenderThread");
        let id = identity_of(tid).expect("读线程身份");
        let mypid = std::process::id() as i32;
        let cfg = cfg_of(
            RtConfig {
                scope: RtScope::Global,
                ..RtConfig::default()
            },
            &["com.a"],
        );
        crate::lifecycle::seed_rt(tid, mypid, id.start_time, "com.a", "RenderThread", &cpus(2));
        adopt(GHOST, 100, "com.a", "RenderThread", cpus(2));
        let mut cache = crate::cache::ProcCache::new();
        cache
            .tasks
            .insert(tid, entry(mypid, "com.a", "RenderThread", 2));

        let mut s = state();
        s.reconcile(&cfg, &cache);
        // 缓存里没有的线程必须收回，与权限无关
        assert!(
            !crate::lifecycle::ledger_has(GHOST),
            "缓存里没有的线程必须收回"
        );
        // 这条线程内核里其实是 CFS（测试进程没有 CAP_SYS_NICE，`seed_rt` 只写账本），
        // 所以本轮走的是重升分支。容器里重升会 EPERM 并熔断整条 RT，此时账本被
        // 整体清空是预期行为；有权限的环境（真机）才谈得上「保留记录」
        if s.enabled {
            assert!(rt_owned_raw(tid).is_some(), "仍符合条件的线程不能被降级");
            assert_eq!(rt_count(mypid), 1);
        }
        handle.thread().unpark();
        let _ = handle.join();
    }

    /// 全量扫描时包被移出配置：只收 RT，亲和性记录不能连带删掉
    #[test]
    fn reconcile_demotes_pkg_removed_from_config() {
        let _g = guard();
        let (handle, tid) = spawn_named("RenderThread");
        let id = identity_of(tid).expect("读线程身份");
        let mypid = std::process::id() as i32;
        crate::lifecycle::seed_rt(
            tid,
            mypid,
            id.start_time,
            "com.gone",
            "RenderThread",
            &cpus(2),
        );
        let mut cache = crate::cache::ProcCache::new();
        cache
            .tasks
            .insert(tid, entry(mypid, "com.gone", "RenderThread", 2));
        let cfg = cfg_of(RtConfig::default(), &[]);

        let mut s = state();
        s.reconcile(&cfg, &cache);
        assert!(
            crate::lifecycle::ledger_has(tid),
            "线程还活着，绑核记录必须留着"
        );
        // 降级成功则 rt 清空；失败（EPERM 等）则进待重试，两种环境都算对
        let left = rt_owned_raw(tid);
        assert!(
            left.is_none() || left.unwrap().pending_demote,
            "撤销后的状态只能是「已清」或「待重试」"
        );
        handle.thread().unpark();
        let _ = handle.join();
    }

    /// tid 被复用：旧账作废，新线程不继承旧所有权
    #[test]
    fn reused_tid_does_not_inherit_ownership() {
        let _g = guard();
        let cfg = cfg_of(
            RtConfig {
                scope: RtScope::Global,
                ..RtConfig::default()
            },
            &["com.a"],
        );
        adopt_at(GHOST2, 100, 1, "com.a", "RenderThread", cpus(2));
        // 同一个 tid，现在属于 pid 200：note 读不到这个号，整条账作废
        let mut s = state();
        let ok = s.note(GHOST2, 200, "com.a", "RenderThread", &cpus(2), &cfg);
        assert!(!ok);
        assert!(
            !crate::lifecycle::ledger_has(GHOST2),
            "旧 tid 的所有权不能交给新线程"
        );
    }

    /// 对账时缓存里的 pid 对不上：走 Forget，不对现承租人调 sched_setscheduler
    #[test]
    fn reconcile_forgets_reused_tid() {
        let _g = guard();
        let (handle, tid) = spawn_named("RenderThread");
        let id = identity_of(tid).expect("读线程身份");
        let mypid = std::process::id() as i32;
        let cfg = cfg_of(
            RtConfig {
                scope: RtScope::Global,
                ..RtConfig::default()
            },
            &["com.a"],
        );
        crate::lifecycle::seed_rt(tid, mypid, id.start_time, "com.a", "RenderThread", &cpus(2));
        let mut cache = ProcCache::new();
        // 缓存里同一个 tid 属于另一个进程，包与线程名仍然符合规则
        cache
            .tasks
            .insert(tid, entry(200, "com.a", "RenderThread", 2));

        let p = plan(
            &cfg,
            &rtrec(tid, mypid, id.start_time, "com.a", "RenderThread", 2),
            cache.tasks.get(&tid),
            Some(id),
        );
        assert!(matches!(p, Plan::Forget));

        let mut s = state();
        s.reconcile(&cfg, &cache);
        assert!(!crate::lifecycle::ledger_has(tid));
        handle.thread().unpark();
        let _ = handle.join();
    }

    /// 降级失败必须进 RecoveryRequired，由 30 秒通道重试。
    /// 以前 RT 自己有一个 pending_demote 和「等下次全量扫描」，
    /// 与账本的恢复重试是同一件事的两份实现
    #[test]
    fn pending_demote_enters_recovery_and_is_retried() {
        let _g = guard();
        adopt(GHOST, 100, "com.a", "RenderThread", cpus(2));
        crate::lifecycle::mark_rt_pending(GHOST);
        assert_eq!(
            crate::lifecycle::ledger_state(GHOST),
            Some(crate::lifecycle::ManagedState::RecoveryRequired)
        );
        assert_eq!(crate::lifecycle::recovery_required(), 1);

        // 线程不存在：重试时身份检查直接清账，不会留一条永远重试的记录
        let cfg = cfg_of(RtConfig::default(), &[]);
        crate::lifecycle::retry_recovery(&cfg);
        assert!(!crate::lifecycle::ledger_has(GHOST));
    }

    /// 缓存缺失仍按撤销处理：包被移出配置时必须真的降级
    #[test]
    fn reconcile_demotes_when_entry_missing() {
        let cfg = cfg_of(RtConfig::default(), &[]);
        let p = plan(
            &cfg,
            &rtrec(10, 100, 1, "com.a", "RenderThread", 2),
            None,
            Some(id_of(10, 100, 1)),
        );
        assert!(matches!(p, Plan::Demote));
    }

    /// 起一个真实线程并命名。RT 的成败取决于进程权限，用例按实际结果分支断言，
    /// 两种环境下都必须成立
    fn spawn_named(name: &str) -> (std::thread::JoinHandle<()>, i32) {
        let (tx, rx) = std::sync::mpsc::channel();
        let name = name.to_string();
        let handle = std::thread::spawn(move || {
            let c_name = std::ffi::CString::new(name).unwrap();
            unsafe {
                libc::pthread_setname_np(libc::pthread_self(), c_name.as_ptr());
            }
            let tid = unsafe { libc::syscall(libc::SYS_gettid) as i32 };
            tx.send(tid).unwrap();
            std::thread::park();
        });
        let tid = rx.recv().expect("线程未启动");
        (handle, tid)
    }

    /// syscall 包装的号必须与 libc 一致。号写错时内核返回 -ENOSYS，
    /// 而 libc 在宿主机上是真实实现，正好用来对拍
    #[test]
    fn raw_sched_syscall_matches_libc() {
        let me = unsafe { libc::syscall(libc::SYS_gettid) as i32 };
        let raw = sys_getsched(me);
        assert!(raw >= 0, "sys_getsched 未返回调度策略: {}", raw);
        assert_eq!(raw, unsafe { libc::sched_getscheduler(me) });
    }

    /// 提升时写的是 `RR | RESET_ON_FORK`，回读必须仍被认成 RT。
    /// 这条不需要权限：它锁的是「怎么解释内核返回值」，而把
    /// `0x40000000` 一起返回来是内核 ABI，不是环境差异
    #[test]
    fn realtime_policy_ignores_reset_on_fork() {
        assert!(
            policy_is_realtime(libc::SCHED_RR | SCHED_RESET_ON_FORK),
            "自己写进去的位，自己必须认识"
        );
        assert!(policy_is_realtime(libc::SCHED_FIFO | SCHED_RESET_ON_FORK));
        assert!(policy_is_realtime(libc::SCHED_RR));
        assert!(policy_is_realtime(libc::SCHED_FIFO));
        assert!(!policy_is_realtime(libc::SCHED_OTHER));
        assert!(!policy_is_realtime(libc::SCHED_BATCH));
        // getsched 失败返回 -1：不能被当成 RT
        assert!(!policy_is_realtime(-1));
    }

    /// 失去资格必须 Drop，不能 Skip——Skip 就是「线程留在 RR 上，
    /// 账本里却没有它」的那条泄漏路径
    #[test]
    fn qualified_loss_demotes_instead_of_leaking() {
        assert!(matches!(
            action(true, true, false, 1, 2, false),
            Action::Keep
        ));
        assert!(matches!(
            action(true, false, false, 1, 2, false),
            Action::Drop
        ));
    }

    /// 真实线程走一遍：成功则进账本并可回滚，失败则不留记录、不改策略
    #[test]
    fn promotion_outcome_matches_kernel_state() {
        let _g = guard();
        let (handle, tid) = spawn_named("RenderThread");
        let before = sys_getsched(tid);
        let cfg = cfg_of(
            RtConfig {
                scope: RtScope::Global,
                ..RtConfig::default()
            },
            &["com.a"],
        );
        let target = cpus(2);
        let mut s = state();
        let ok = s.note(tid, 100, "com.a", "RenderThread", &target, &cfg);

        if ok {
            // 有 CAP_SYS_NICE：必须进账本，且能被单独回滚。
            // 断言必须剥掉 RESET_ON_FORK：内核把这一位带回来，直接比
            // SCHED_RR 会在任何真有权限的环境里失败——上游这条用例因此
            // 一直只在 EPERM 分支「通过」，提升成功的路径从未被覆盖
            assert!(rt_owned_raw(tid).is_some());
            assert_eq!(
                sys_getsched(tid) & !SCHED_RESET_ON_FORK,
                libc::SCHED_RR,
                "内核策略应是我们写的 RR（低 8 位）"
            );
            s.drop_threads(&[tid]);
            assert!(rt_owned_raw(tid).is_none());
            assert_eq!(sys_getsched(tid) & !SCHED_RESET_ON_FORK, libc::SCHED_OTHER);
        } else {
            // EPERM：不能留记录，线程策略保持原样
            assert!(rt_owned_raw(tid).is_none(), "失败的提升不能留下所有权记录");
            assert_eq!(sys_getsched(tid), before);
        }

        handle.thread().unpark();
        handle.join().unwrap();
    }

    /// EPERM / EACCES 触发熔断时，自有记录必须一起清掉；
    /// 其他 errno 只跳过当前线程。两种环境的断言都成立
    #[test]
    fn promotion_failure_clears_or_keeps_by_errno() {
        let _g = guard();
        let tid = unsafe { libc::syscall(libc::SYS_gettid) as i32 };
        let mut s = state();
        // 熔断前已经提升过一个线程：熔断必须把它放回 CFS。用不存在的 tid，
        // 避免测试真去改沙箱里 pid 1 的调度策略
        adopt(GHOST, 100, "com.a", "RenderThread", cpus(2));

        let ok = s.apply(id_of(tid, 200, 1), "com.a", "RenderThread", &cpus(2));
        if ok {
            // 有 CAP_SYS_NICE 的环境：用例不适用，把自己改回去
            s.drop_threads(&[tid]);
            return;
        }
        if s.enabled {
            // 非权限类错误：只跳过该线程，不动已有所有权
            assert!(rt_owned_raw(GHOST).is_some());
        } else {
            // 熔断：闸门关闭且残留清零
            assert!(
                !crate::lifecycle::ledger_has(GHOST),
                "熔断必须回滚已提升的线程"
            );
        }
    }

    /// TID 复用：旧记录与新线程身份不符时，必须在任何降级之前丢弃。
    /// 只比 tid 抓不住这里：同一个进程里 TID 也会被复用
    #[test]
    fn note_drops_stale_record_before_policy_check() {
        let _g = guard();
        let (handle, tid) = spawn_named("Worker");
        let mypid = std::process::id() as i32;
        // 旧记录：同一个 tid、同一个 pid，starttime 是上一条线程的
        adopt_at(tid, mypid, 1, "com.old", "RenderThread", cpus(2));
        // 新线程所属包没有任何 RT 策略
        let cfg = cfg_of(RtConfig::default(), &[]);

        let mut s = state();
        assert!(!s.note(tid, mypid, "com.new", "Worker", &cpus(2), &cfg));

        assert!(!crate::lifecycle::ledger_has(tid), "旧记录必须被清除");
        assert_eq!(s.demoted, 0, "号被复用的旧记录不能触发降级");
        // 新线程没有策略，不能被提升，也不该被改成别的调度策略
        assert_eq!(sys_getsched(tid), libc::SCHED_OTHER);

        handle.thread().unpark();
        handle.join().unwrap();
    }

    /// 只有内核值仍是自己写的才恢复，外部改过就保留现值
    #[test]
    fn timeslice_is_only_restored_when_still_ours() {
        assert!(owned_value(Some(3), Some(3)));
        assert!(!owned_value(Some(5), Some(3)));
        assert!(!owned_value(None, Some(3)));
        assert!(!owned_value(Some(3), None));
    }

    /// 写失败必须当场被看见。以前只判 `fs::write` 的返回值，
    /// 内核把值 clamp 掉、或只读挂载静默吞掉，都会当成恢复成功
    #[test]
    fn write_timeslice_reports_failure() {
        let dir = format!("/tmp/appopt_ts_{}", std::process::id());
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // 目标是目录：写入必然失败，也不可能被回读误判为成功
        assert!(write_timeslice(&dir, "100").is_err());

        let f = format!("{dir}/ts");
        fs::write(&f, "3\n").unwrap();
        assert!(write_timeslice(&f, "100").is_ok());
        assert_eq!(fs::read_to_string(&f).unwrap().trim(), "100");
        let _ = fs::remove_dir_all(&dir);
    }

    /// 配置要求与内核状态的全部组合。「配置要 RT、内核已不是 RT」
    /// 以前落到 Keep（什么都不做），线程就此永久掉回 CFS
    #[test]
    fn verdict_covers_every_combination() {
        use Verdict::*;
        assert_eq!(verdict(Plan::Keep, Owner::Ours), Idle);
        assert_eq!(verdict(Plan::Keep, Owner::None), Reapply);
        assert_eq!(verdict(Plan::Keep, Owner::Foreign), Release);
        assert_eq!(verdict(Plan::Demote, Owner::Ours), Demote);
        assert_eq!(verdict(Plan::Demote, Owner::Foreign), Release);
        assert_eq!(verdict(Plan::Forget, Owner::None), Forget);
        assert_eq!(verdict(Plan::Forget, Owner::Foreign), Forget);
    }

    /// 不存在的 tid：getscheduler 返回 -1，必须当成「不是 RT」而不是「别人的 RT」
    #[test]
    fn owner_of_missing_thread_is_none() {
        assert_eq!(owner_of(GHOST), Owner::None);
        // 跑测试的主线程是 CFS，同样不是 RT
        let me = unsafe { libc::syscall(libc::SYS_gettid) } as i32;
        assert_eq!(owner_of(me), Owner::None);
    }
}
