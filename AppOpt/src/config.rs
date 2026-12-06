use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, UNIX_EPOCH};

use crate::cpuset::{CpuSet, CpuTopology, base_cpuset, create_cpuset_dir, parse_cpu_spec};
use crate::{CONFIG_UPDATED, MAX_PKG_LEN, MAX_THREAD_LEN, lock_ignore_poison};

pub static INOTIFY_SUPPORTED: AtomicBool = AtomicBool::new(false);
pub static INOTIFY_FD: AtomicI32 = AtomicI32::new(-1);
pub static INOTIFY_WD: AtomicI32 = AtomicI32::new(-1);

/// 运行时可调参数，web 端热更新
pub static CHECK_INTERVAL: AtomicU64 = AtomicU64::new(2);
pub static FORCE_RELOAD: AtomicBool = AtomicBool::new(false);
pub static CONFIG_FILE: Mutex<String> = Mutex::new(String::new());
/// 上一次真正生效的「内容 + 拓扑」指纹。一次保存往往触发两三个 CLOSE_WRITE
/// （编辑器先写临时文件再改名、WebUI 分两次落盘），mtime 每次都变，
/// 只靠 mtime 去重挡不住——真机上出现过 396 次写触发 99 次重解析、
/// 以及一次保存 2 秒内解析两遍的情况
static RELOAD_SIG: AtomicU64 = AtomicU64::new(0);
static RELOAD_SIG_SET: AtomicBool = AtomicBool::new(false);

/// 拓扑版本。热插拔只把版本号 +1，重解析时发现「版本没应用」就重新读一次
/// 在线核集合——规则是按在线核求交后落盘的，大簇下线时规则被丢掉，上线后
/// 不重新解析就永远不会回来。
///
/// 用版本号而不是 `AtomicBool` 是为了不丢事件：bool 版本要么清得太早
/// （读到旧拓扑），要么得配一个重试循环；比大小天然幂等
static TOPO_EPOCH: AtomicU64 = AtomicU64::new(0);
/// 配置发布代。每次成功发布 +1，发布用 CAS：从 `e0` 起跑的解析只有在
/// 期间没有更新的发布落地时才能写回。`RELOAD_LOCK` 目前让并发解析串行，
/// 这一层仍保留——锁一旦被拆（例如把解析挪出锁外），「后完成的旧解析覆盖
/// 新配置」就是现成的回归
static CONFIG_EPOCH: AtomicU64 = AtomicU64::new(0);
static TOPO_APPLIED: AtomicU64 = AtomicU64::new(0);

/// 「读文件 → 解析 → 发布」是三步，配置线程与 Web 的 `config_reload_now()`
/// 会并发进来（后者有 10 个调用点）。不串行化的话，两次重解析会交错发布，
/// 「拓扑已应用」的记账也跟着乱
static RELOAD_LOCK: Mutex<()> = Mutex::new(());

/// 热插拔：拓扑变了，下一次重解析必须重新读在线核集合
pub fn mark_topo_stale() {
    TOPO_EPOCH.fetch_add(1, Ordering::AcqRel);
}

/// 线程规则的匹配具体度。只由 pattern 形态决定、与线程名无关，
/// 因此可以在解析阶段预计算一次，匹配时不必比较字符串。
///
/// 顺序即优先级：精确 > 区间/字符类 > `?` 通配 > `*` 通配 > 包级兜底。
/// 同档仍按原有 OR 合并——档内多条规则写的是同一类线程，取并集是用户
/// 已经依赖的语义；跨档则只取最高档，否则「精确规则 + 通配规则」会被
/// 并成一个谁都没写的集合
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Default)]
pub enum MatchSpecificity {
    /// 包级规则（无线程名），永远最后一档
    #[default]
    PackageFallback = 0,
    StarWildcard = 1,
    QuestionWildcard = 2,
    /// 含 `[`：`Thread-[0-9]?` 的意图是「Thread- 加两位数字」，
    /// 比 `Thread-?` 更具体，所以 `[` 优先于 `?`
    Range = 3,
    Exact = 4,
}

impl MatchSpecificity {
    pub fn label(self) -> &'static str {
        match self {
            Self::Exact => "精确",
            Self::Range => "区间",
            Self::QuestionWildcard => "? 通配",
            Self::StarWildcard => "* 通配",
            Self::PackageFallback => "包级兜底",
        }
    }
}

/// 按 pattern 形态定档。判定顺序有讲究：先看 `[`，再看 `*`，最后 `?`。
/// `[0-9]*` 只算 `*` 通配（`*` 可以吞掉任意长度，具体度不再由字符类决定）
pub fn spec_of_pattern(pattern: &str) -> MatchSpecificity {
    if pattern.contains('*') {
        MatchSpecificity::StarWildcard
    } else if pattern.contains('[') {
        MatchSpecificity::Range
    } else if pattern.contains('?') {
        MatchSpecificity::QuestionWildcard
    } else {
        MatchSpecificity::Exact
    }
}

pub struct AffinityRule {
    pub pkg: String,
    pub thread: String,
    pub thread_pattern: CString,
    /// 解析期算好的匹配档位，匹配时只做枚举比较
    pub spec: MatchSpecificity,
    pub cpuset_dir: String,
    pub cpus: CpuSet,
}

/// 同一包的规则下标，决策时不再遍历全部规则
#[derive(Default)]
pub struct PkgRules {
    pub pkg_rules: Vec<usize>,
    pub thread_rules: Vec<usize>,
}

/// S7 三档模式。默认 off：不采样、不产生系统调用，与纯静态规则行为一致
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
#[repr(u8)]
pub enum SchedMode {
    #[default]
    Off = 0,
    /// 采样与判定，只记录不迁移
    Shadow = 1,
    /// 全部约束满足时提交 sched_setaffinity
    On = 2,
}

/// RT 全局模式。默认 off：升级后不改变任何现有设备的调度行为
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum RtScope {
    #[default]
    Off,
    /// 全部已管理应用按同一套规则启用
    Global,
    /// 只对显式启用的应用生效
    PerApp,
}

/// 单个应用（或 global 模式）的线程匹配方式
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub enum RtMatch {
    /// 角色为 Critical 且允许集合不超过 2 核
    #[default]
    Auto,
    /// 显式线程名，支持 fnmatch
    Names(Vec<String>),
}

impl RtMatch {
    fn label(&self) -> String {
        match self {
            RtMatch::Auto => "auto（仅 Critical，允许集合 ≤2 核）".to_string(),
            RtMatch::Names(v) => format!("{} 条线程名", v.len()),
        }
    }
}

/// 分应用配置。缺省即关闭，`@rt.app` 未出现的包不会获得 RT
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct AppRt {
    pub enabled: bool,
    pub mode: RtMatch,
    pub max_threads: u8,
}

/// 每进程 RT 线程上限的缺省值。2 个是经验值：再多就拿不到 CFS 的公平性
pub const RT_DEFAULT_MAX: u8 = 2;
/// 缺省 RR 时间片。内核默认 100 ms 对渲染线程过长
pub const RT_DEFAULT_TIMESLICE: u32 = 3;
/// 单进程 RT 线程上限的允许范围。超过 8 个等于放弃 CFS 公平性
pub const RT_MAX_LIMIT: u8 = 8;
/// 时间片允许范围（毫秒）
pub const RT_TIMESLICE_LIMIT: u32 = 100;

/// RT 总配置。`timeslice_ms` 是全局内核参数，不支持按应用设置，
/// 因此在任何应用启用时统一生效，全部关闭时还原
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct RtConfig {
    pub scope: RtScope,
    /// global 模式下使用的线程匹配方式
    pub global: RtMatch,
    /// global 与分应用条目的缺省上限
    pub max_per_app: u8,
    pub timeslice_ms: u32,
    pub apps: HashMap<String, AppRt>,
}

impl Default for RtConfig {
    fn default() -> Self {
        Self {
            scope: RtScope::Off,
            global: RtMatch::Auto,
            max_per_app: RT_DEFAULT_MAX,
            timeslice_ms: RT_DEFAULT_TIMESLICE,
            apps: HashMap::new(),
        }
    }
}

/// λmod 层配额的生效范围。与 RT 同构（off / global / per_app），
/// 但不需要匹配方式与线程上限——λmod 给的是「整层」，粒度由层定义决定
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum LambdaScope {
    /// 不采纳：模型照算、面板照显示，绑核仍由规则 / S7 / 降档决定
    #[default]
    Off,
    /// 全部受管应用
    Global,
    /// 只对 `@lambda.app` 里列出的包生效
    PerApp,
}

impl LambdaScope {
    pub fn name(self) -> &'static str {
        match self {
            LambdaScope::Off => "off",
            LambdaScope::Global => "global",
            LambdaScope::PerApp => "per_app",
        }
    }
}

/// λmod 分应用配置。只有「开 / 不开」两态：层与代价由模型自己算，
/// 用户唯一需要决定的是「这个包允许按建议改绑核吗」
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct LambdaConfig {
    pub scope: LambdaScope,
    /// per_app 模式下生效的包
    pub apps: HashSet<String>,
}

impl LambdaConfig {
    /// 这个包的线程是否允许按 λmod 建议改绑核。
    /// 逐包问而不是查全局布尔：全局开关一开就把所有包一起放开，
    /// 而用户往往只想让一两个游戏试水
    pub fn enabled(&self, pkg: &str) -> bool {
        match self.scope {
            LambdaScope::Off => false,
            LambdaScope::Global => true,
            LambdaScope::PerApp => self.apps.contains(pkg),
        }
    }

    pub fn is_off(&self) -> bool {
        self.scope == LambdaScope::Off
    }
}

impl RtConfig {
    pub fn is_off(&self) -> bool {
        self.scope == RtScope::Off
    }

    /// 该包是否有资格获得 RT，返回匹配方式与线程上限。
    /// 这只回答「配置允许」，实际能否提升还要看规则允许集合与当前调度策略
    pub fn policy(&self, pkg: &str) -> Option<(&RtMatch, u8)> {
        match self.scope {
            RtScope::Off => None,
            RtScope::Global => Some((&self.global, self.max_per_app)),
            RtScope::PerApp => self
                .apps
                .get(pkg)
                .filter(|a| a.enabled)
                .map(|a| (&a.mode, a.max_threads)),
        }
    }

    pub fn label(&self) -> String {
        match self.scope {
            RtScope::Off => "off".to_string(),
            RtScope::Global => format!("global（{}）", self.global.label()),
            RtScope::PerApp => {
                let n = self.apps.values().filter(|a| a.enabled).count();
                format!("per_app（{} 个应用启用）", n)
            }
        }
    }
}

pub struct AppConfig {
    pub rules: Vec<AffinityRule>,
    pub pkgs: HashSet<String>,
    pub has_thread_rules: HashSet<String>,
    /// 内核 comm 最多 15 字节，长包名只能按前/后 15 字节比较；
    /// 预建键表把 O(包数) 的线性前缀/后缀扫描降到 O(1)
    pub trunc_keys: HashSet<[u8; 15]>,
    /// 按包索引的规则下标表
    pub rule_index: HashMap<String, PkgRules>,
    /// 每个包当前规则的指纹，配置热更新时用于判断哪些包真正发生变化
    pub pkg_sig: HashMap<String, u64>,
    /// 影响所有包的全局策略指纹（当前为 @unmatched），单独比对才能发现这类变更
    pub policy_sig: u64,
    /// 线程未命中任何线程规则、且包无包级规则时的行为：
    /// false（默认 keep）保持原亲和性，true（all）沿用旧行为设为全部核心
    pub unmatched_all: bool,
    /// 是否尊重系统 cpuset 分组。为 true 时，线程被 Android 放在
    /// background / system-background / restricted 组且目标核不在该组
    /// 生效集合内，就不去硬绑——内核本来就会拒绝，硬试只会造成无效迁移。
    /// `@sysgroup=takeover` 关闭该行为，把线程从系统组里强行拉出来
    pub sysgroup_respect: bool,
    /// 跨簇规则统计，仅用于展示 S7 的潜在作用面
    pub sched_scope: SchedScope,
    /// 允许集合横跨多个核心层的包。S7 靠线程名判角色，这些包即使没有线程规则
    /// 也必须采集 comm，否则 S7 对「只有包级规则」的应用完全失效
    pub sched_pkgs: HashSet<String>,
    /// S7 模式，off 时运行期零开销
    pub sched: SchedMode,
    /// 息屏时放松周期复核：`@screen=relax` 打开。只降低「复查频率」，
    /// 不影响新线程的首次绑定；息屏判定本身不依赖该开关
    pub screen_relax: bool,
    /// 显式接管名单：`@pin=on` 打开后，命中 `@pin.app` 的线程不再受
    /// `@sysgroup=respect` 的后台例外约束，迁进 `/AppOpt/<目标>` 组。
    /// 组 `cpus` 就是目标集合，外部再加核会被内核求交吃掉——这是「屏蔽
    /// 外部 boost」的唯一不靠对攻的手段
    pub pin: bool,
    /// 接管名单：包名 + 可选线程名（`None` = 该包全部线程）
    pub pin_apps: Vec<(String, Option<String>)>,
    /// 跟随：pin 的线程被反复复位时，把目标并上外部集合（默认关，费电）
    pub follow: bool,
    /// `@log.level`：None 表示没写，运行期沿用环境变量 / 默认 inf
    pub log_level: Option<crate::log::Level>,
    /// 接管组归属：掩码已正确、但线程还在系统组里时补写一次 cpuset。
    /// `@group=mask` 可退回 2.6.1 的行为（只写 sched_setaffinity）。
    ///
    /// 与 `@sysgroup` 的区别：那个管「交集为空时要不要硬抬」，这个管
    /// 「交集够、但线程还没进自己的组」——后者才是「每分钟被系统重置」的根因
    pub group_own: bool,
    /// RT 配置。off 时运行期不查询任何线程的调度策略
    pub rt: RtConfig,
    /// 黑名单：完全不管理。即使写了规则也不参与匹配，不进 S7、不进 RT。
    /// 语义是「这个包交给系统的默认策略」，不是「少绑几个核」
    pub blacklist: HashSet<String>,
    /// 豁免名单：只写亲和性，不迁组、不补组、不参与 S7。
    /// 用于与 LKT / Uperf 这类同样管 cpuset 的模块共存——抢组归属只会
    /// 让两边互相覆盖
    pub exempt: HashSet<String>,
    /// 前后台降档：`@foreground_demote=on` 打开，默认关。
    /// 只作用于没有显式线程规则的线程
    pub foreground_demote: bool,
    /// Auto Assign 候选采集：`@auto_assign=on` 打开，默认关。
    /// 只写 `AppOpt.autocache.conf`，不改主配置
    pub auto_assign: bool,
    /// PMU 观察：`@pmu=observe` 打开，默认关。只读硬件计数器、
    /// 只写日志与 Web 面板，**不参与任何迁移决策**——这是 M3 第一阶段的
    /// 边界，执行路径上没有任何一行会因为本开关而改变
    pub pmu_observe: bool,
    /// PMU 配额 shadow：`@pmu_alloc=shadow` 打开，默认随 `@pmu` 走。
    /// 拿本窗口的采样算重/中/轻与各簇建议承载，**只算不执行**，
    /// 输出只有日志和诊断面板
    pub pmu_alloc: bool,
    /// λmod 层配额的生效范围：`@lambda=off|global|per_app`，默认 off。
    /// 方案 16.4 的验收没过之前不开：层配额会改写真实绑核，错了就是掉帧
    pub lambda: LambdaConfig,
    pub topo: CpuTopology,
}

impl AppConfig {
    /// 这个包是否完全不归本模块管
    pub fn is_blacklisted(&self, pkg: &str) -> bool {
        self.blacklist.contains(pkg)
    }

    /// 这个包是否只允许写亲和性（不迁组）
    pub fn is_exempt(&self, pkg: &str) -> bool {
        self.exempt.contains(pkg)
    }

    /// 是否命中显式接管名单。`@pin=off` 时一律 false（默认行为不变）；
    /// 线程名为空或写成 `*` 匹配该包全部线程
    pub fn pin_hit(&self, pkg: &str, comm: &str) -> bool {
        if !self.pin || self.pin_apps.is_empty() {
            return false;
        }
        self.pin_apps.iter().any(|(p, c)| {
            p == "*"
                || (p == pkg
                    && match c.as_deref() {
                        None => true,
                        Some("*") => true,
                        Some(name) => !comm.is_empty() && name == comm,
                    })
        })
    }
    /// 配置变更后可以被 GC 复用的「目录引用集」。
    ///
    /// 包级规则的目录在解析时就写进 `rule.cpuset_dir`；线程规则的目录是
    /// 命中时才按合并后的集合派生（见 `thread_affinity`），配置里没有任何
    /// 字段存它。只收集前者，会把「线程规则正在用、但此刻恰好没有线程
    /// 驻留」的目录判成无主而回收——下次命中有一次 ENOENT 抖动。
    ///
    /// 这里补两类近似：每条线程规则自己的集合（单条命中的结果）与该包
    /// 全部线程规则的并集（全命中的结果）。中间组合枚举不出来，但漏掉的
    /// 目录里只要还有线程，`rmdir` 本身就会失败，不会真的删掉
    pub fn referenced_cpuset_dirs(&self) -> HashSet<String> {
        let mut out: HashSet<String> = self
            .rules
            .iter()
            .filter(|r| !r.cpuset_dir.is_empty())
            .map(|r| r.cpuset_dir.clone())
            .collect();
        for pr in self.rule_index.values() {
            if pr.thread_rules.is_empty() {
                continue;
            }
            let mut all = CpuSet::new();
            for &i in &pr.thread_rules {
                let r = &self.rules[i];
                out.insert(r.cpus.to_range_string());
                all.or(&r.cpus);
            }
            if all.count() > 0 {
                out.insert(all.to_range_string());
            }
        }
        out
    }

    /// 该包是否需要读取线程名。三个消费方：线程规则匹配、S7 角色判定、RT 匹配。
    /// 只在任一成立时才读 `/proc/<tid>/comm`，不给无关应用增加开销；
    /// S7 关闭时跨簇包也不再采集，避免留下无意义的读取
    pub fn needs_comm(&self, pkg: &str) -> bool {
        self.has_thread_rules.contains(pkg)
            || (self.sched != SchedMode::Off && self.sched_pkgs.contains(pkg))
            || self.rt.policy(pkg).is_some()
            // Auto Assign 靠线程名判角色；不开这个开关就没有任何额外读取
            || (self.auto_assign && self.pkgs.contains(pkg))
            // PMU 的输出必须回答「这是谁的线程」：只写 tid 的采样表
            // 对排查没有用，用户没法把一行数字对应到具体线程
            || (self.pmu_observe && self.pkgs.contains(pkg))
    }

    /// 是否存在真正会被管理的 RT 应用。全局时间片是否改写以此为闸门：
    /// 光有 `@rt=global` 但列表里没有任何受管包时，一个线程都不会被提升，
    /// 这时改 `sched_rr_timeslice_ms` 只会影响别人的 RR 线程
    pub fn rt_active(&self) -> bool {
        match self.rt.scope {
            RtScope::Off => false,
            RtScope::Global => !self.pkgs.is_empty(),
            RtScope::PerApp => self
                .rt
                .apps
                .iter()
                .any(|(pkg, a)| a.enabled && self.pkgs.contains(pkg)),
        }
    }
}

#[cfg(test)]
impl AppConfig {
    /// 空配置。单元测试与 RT 退出路径使用，不代表任何真实规则
    pub fn empty() -> Self {
        Self {
            rules: Vec::new(),
            pkgs: HashSet::new(),
            has_thread_rules: HashSet::new(),
            trunc_keys: HashSet::new(),
            rule_index: HashMap::new(),
            pkg_sig: HashMap::new(),
            policy_sig: 0,
            unmatched_all: false,
            sysgroup_respect: true,
            pin: false,
            pin_apps: Vec::new(),
            follow: false,
            log_level: None,
            sched_scope: SchedScope::default(),
            sched_pkgs: HashSet::new(),
            sched: SchedMode::Off,
            screen_relax: false,
            group_own: true,
            rt: RtConfig::default(),
            blacklist: HashSet::new(),
            exempt: HashSet::new(),
            foreground_demote: false,
            auto_assign: false,
            pmu_observe: false,
            pmu_alloc: true,
            lambda: LambdaConfig::default(),
            topo: CpuTopology::empty(),
        }
    }
}

/// 构建按包索引。顺序有意义：包级规则是「后写覆盖前写」，线程规则是
/// 「同档取并集」，两种语义都依赖 `rules` 里的书写顺序
fn build_rule_index(rules: &[AffinityRule]) -> HashMap<String, PkgRules> {
    let mut index: HashMap<String, PkgRules> = HashMap::new();
    for (i, rule) in rules.iter().enumerate() {
        let entry = index.entry(rule.pkg.clone()).or_default();
        if rule.thread.is_empty() {
            entry.pkg_rules.push(i);
        } else {
            entry.thread_rules.push(i);
        }
    }
    index
}

fn rule_hash(rule: &AffinityRule) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    rule.thread.hash(&mut h);
    rule.cpus.to_range_string().hash(&mut h);
    h.finish()
}

/// 同一包的包级规则里，实际生效的是**第几条**（`idx` 内的位置，不是
/// `rules` 的下标）。
///
/// 语义是**后写覆盖前写**：配置文件从上往下读，最后一条就是用户最终的意思。
/// 核集合为空的规则（写的核全离线）跳过，退回上一条仍有效的——直接放空会
/// 让整包线程失去约束，比「用前一条」更让人意外。
///
/// 执行层与配置期告警共用这一处，避免两边各写一套「哪条生效」的推断。
pub fn effective_pkg_pos(rules: &[AffinityRule], idx: &[usize]) -> Option<usize> {
    idx.iter().rposition(|&i| rules[i].cpus.count() > 0)
}

pub fn effective_pkg_rule<'a>(rules: &'a [AffinityRule], idx: &[usize]) -> Option<&'a AffinityRule> {
    effective_pkg_pos(rules, idx).map(|pos| &rules[idx[pos]])
}

/// 逐包指纹。
///
/// 线程规则与书写顺序无关（同档取并集），哈希前排序；**包级规则按「后写
/// 覆盖前写」生效，顺序本身就是语义**，所以必须保序——否则用户把两行
/// 调个位置，指纹不变，已缓存的线程不会重算，改了什么也看不出来。
fn build_pkg_sig(rules: &[AffinityRule]) -> HashMap<String, u64> {
    let mut per: HashMap<String, (Vec<u64>, Vec<u64>)> = HashMap::new();
    for rule in rules {
        let entry = per.entry(rule.pkg.clone()).or_default();
        if rule.thread.is_empty() {
            entry.0.push(rule_hash(rule));
        } else {
            entry.1.push(rule_hash(rule));
        }
    }
    per.into_iter()
        .map(|(pkg, (pkg_hashes, mut thread_hashes))| {
            thread_hashes.sort_unstable();
            let mut h = std::collections::hash_map::DefaultHasher::new();
            pkg_hashes.hash(&mut h);
            thread_hashes.hash(&mut h);
            (pkg, h.finish())
        })
        .collect()
}

/// 全局策略指纹：逐包指纹只覆盖规则本身，@unmatched / @sched / @rt 这类
/// 影响所有包的开关变化不会体现在 pkg_sig 里，必须单独比对，
/// 否则已缓存线程不会重新应用，`on → off` 也回滚不了。
/// RT 的每一项都要进来：分应用开关、匹配方式、上限、时间片变化都要触发全量重扫
#[allow(clippy::too_many_arguments)]
fn build_policy_sig(
    unmatched_all: bool,
    sysgroup_respect: bool,
    sched: SchedMode,
    screen_relax: bool,
    group_own: bool,
    foreground_demote: bool,
    auto_assign: bool,
    pmu_observe: bool,
    pmu_alloc: bool,
    lambda: &LambdaConfig,
    blacklist: &HashSet<String>,
    exempt: &HashSet<String>,
    rt: &RtConfig,
    pin: bool,
    pin_apps: &[(String, Option<String>)],
    follow: bool,
) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    unmatched_all.hash(&mut h);
    sysgroup_respect.hash(&mut h);
    (sched as u8).hash(&mut h);
    // 息屏放松只影响复查节奏，但切换时要让主循环立即按新策略排下一次复查，
    // 所以也进指纹；否则改了这一行要等下一次规则变化才生效
    screen_relax.hash(&mut h);
    // 接管开关决定要不要补组，切换时必须整轮重扫，否则已绑的线程还留在
    // 系统组里，用户看不到任何变化
    group_own.hash(&mut h);
    // 降档开关同理：一开就要重算全部已绑线程，不能等规则变化
    foreground_demote.hash(&mut h);
    // 这三项不影响绑核，但都会改写启动块里那行「策略」。不进指纹的话，
    // 在 WebUI 里拨一下开关只会看到「规则未变」，等于没给反馈
    auto_assign.hash(&mut h);
    pmu_observe.hash(&mut h);
    pmu_alloc.hash(&mut h);
    // 生效范围一改就要重算全部已绑线程，不能等规则变化。
    // apps 是 HashSet，必须先排序再 hash——迭代顺序不稳定，
    // 直接 hash 会让同一份配置算出不同指纹，每次热载都触发全量重算
    lambda.scope.name().hash(&mut h);
    let mut lp: Vec<&String> = lambda.apps.iter().collect();
    lp.sort();
    lp.hash(&mut h);
    // 名单按排序后哈希，与书写顺序无关。新增黑名单要触发 release_unmanaged，
    // 新增豁免要让已迁组的线程退回「只写掩码」，两者都必须整轮重扫
    let mut bl: Vec<&String> = blacklist.iter().collect();
    bl.sort();
    bl.hash(&mut h);
    let mut ex: Vec<&String> = exempt.iter().collect();
    ex.sort();
    ex.hash(&mut h);
    (rt.scope as u8).hash(&mut h);
    match &rt.global {
        RtMatch::Auto => 0u8.hash(&mut h),
        RtMatch::Names(v) => {
            1u8.hash(&mut h);
            // 名字列表是 OR 语义，顺序无关，排序后再哈希避免误判变更
            let mut sorted: Vec<&str> = v.iter().map(|s| s.as_str()).collect();
            sorted.sort_unstable();
            sorted.hash(&mut h);
        }
    }
    rt.max_per_app.hash(&mut h);
    // 接管名单一改必须整轮重扫，否则已绑线程还留在系统组里
    pin.hash(&mut h);
    follow.hash(&mut h);
    let mut pa: Vec<String> = pin_apps
        .iter()
        .map(|(p, c)| format!("{p} {}", c.as_deref().unwrap_or("*")))
        .collect();
    pa.sort();
    pa.hash(&mut h);
    rt.timeslice_ms.hash(&mut h);
    // 分应用表按包名排序后逐项哈希，保证与书写顺序无关
    let mut apps: Vec<(&String, &AppRt)> = rt.apps.iter().collect();
    apps.sort_by(|a, b| a.0.cmp(b.0));
    for (pkg, a) in apps {
        pkg.hash(&mut h);
        a.enabled.hash(&mut h);
        a.max_threads.hash(&mut h);
        match &a.mode {
            RtMatch::Auto => 0u8.hash(&mut h),
            RtMatch::Names(v) => {
                1u8.hash(&mut h);
                let mut sorted: Vec<&str> = v.iter().map(|s| s.as_str()).collect();
                sorted.sort_unstable();
                sorted.hash(&mut h);
            }
        }
    }
    h.finish()
}

/// S7 收益面统计：动态分配只在「一条规则的允许集合横跨多个核心层」时才有作用面。
/// 解析期一次性计算，不参与运行期决策，也不产生系统调用。
#[derive(Clone, Copy, Default)]
pub struct SchedScope {
    /// 去重后的实际核心层数：降级拓扑下 e/p/hp 会指向同一集合，按语义名数会虚高
    pub levels: usize,
    /// 允许集合横跨两层及以上的规则数
    pub rules: usize,
    /// 上述规则涉及的包数，比规则条数更接近实际收益面
    pub pkgs: usize,
}

/// 两个 CPU 集合是否有交集
fn intersects(a: &CpuSet, b: &CpuSet) -> bool {
    a.bits.iter().zip(b.bits.iter()).any(|(x, y)| x & y != 0)
}

/// 统计跨簇规则。等于在线全集的规则视为「不限制」，不计入：
/// 写 0-7 的用户本来就没打算指定核心层，动态分配对他没有信息可加。
/// 同时返回涉及的包集合，供线程名采集判定使用（S7 判角色必须有 comm）
fn sched_scope(rules: &[AffinityRule], topo: &CpuTopology) -> (SchedScope, HashSet<String>) {
    let mut levels: Vec<CpuSet> = Vec::new();
    for s in [topo.e_core, topo.p_core, topo.hp_core] {
        if s.count() > 0 && !levels.contains(&s) {
            levels.push(s);
        }
    }
    let mut scope = SchedScope {
        levels: levels.len(),
        ..SchedScope::default()
    };
    let mut pkgs: HashSet<String> = HashSet::new();
    if levels.len() < 2 {
        return (scope, pkgs);
    }

    // 与 rule_match::thread_affinity 同口径：同一包内「相同线程模式」的多行
    // 规则会 OR 合并成一个集合。逐条统计会把
    //   com.a { Worker-*=p-core
    //           Worker-*=hp-core }
    // 判成「两条各占一个簇」，scope.rules 归零，S7 直接把采样关掉，
    // 而线程实际拿到的是 p-core ∪ hp-core —— 用户配的正是跨簇规则
    let mut merged: HashMap<(String, String), (CpuSet, usize)> = HashMap::new();
    for r in rules {
        if r.cpus.count() == 0 {
            continue;
        }
        let e = merged
            .entry((r.pkg.clone(), r.thread.clone()))
            .or_insert_with(|| (CpuSet::new(), 0));
        e.0.or(&r.cpus);
        e.1 += 1;
    }
    for ((pkg, _), (cpus, n)) in merged {
        // 合并后等于在线全集才视为「不限制」：单条写 0-7 与两条各写一半
        // 都要区分开，后者合起来仍可能是全集
        if cpus == topo.present_cpus {
            continue;
        }
        let hit = levels.iter().filter(|l| intersects(&cpus, l)).count();
        if hit > 1 {
            // 计的是原始规则条数，日志里的「跨簇 N/总条数」才对得上
            scope.rules += n;
            pkgs.insert(pkg);
        }
    }
    scope.pkgs = pkgs.len();
    (scope, pkgs)
}

/// 包名被截断到 15 字节时可能命中的键（前缀 + 后缀），与内核白名单同构
fn build_trunc_keys(pkgs: &HashSet<String>) -> HashSet<[u8; 15]> {
    let mut keys = HashSet::with_capacity(pkgs.len() * 2);
    for pkg in pkgs {
        let b = pkg.as_bytes();
        if b.len() < 15 {
            continue;
        }
        keys.insert(b[..15].try_into().expect("切片长度固定 15"));
        keys.insert(b[b.len() - 15..].try_into().expect("切片长度固定 15"));
    }
    keys
}

pub static CURRENT_CONFIG: Mutex<Option<Arc<AppConfig>>> = Mutex::new(None);

/// 当前生效配置的代（每发布一次 +1）。日志与测试用它判断「这次读到的
/// 配置是不是同一次发布」
pub fn epoch() -> u64 {
    CONFIG_EPOCH.load(Ordering::Acquire)
}

/// 从 `from` 起跑的那次发布抢代。抢到才允许写全局，抢不到说明期间
/// 已有更新的配置落地，本次结果作废（否则旧配置会盖掉新配置）
fn try_bump(cell: &AtomicU64, from: u64) -> bool {
    cell.compare_exchange(from, from + 1, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
}

pub static PARSE_FAILS: AtomicUsize = AtomicUsize::new(0);

/// 最近一次解析里被判为格式无效的行（行号 + 原文 + 原因，最多 5 条）。
///
/// 只报「1 行被跳过」等于让用户自己去四十多行配置里找，实际没人会找。
/// 只给行号不给原因同样要命：`com.a{UnityMain}=p-core` 到底是核名写错、
/// 线程名太长还是少了个括号，用户只能靠猜。原因必须跟着行走。
/// 原文要截断：一行写错可能带上整段规则，塞进日志会把别的行挤掉
#[derive(Clone, Default)]
pub struct FailLines(pub Vec<(usize, String, Cow<'static, str>)>);

static PARSE_FAIL_LINES: Mutex<FailLines> = Mutex::new(FailLines(Vec::new()));

/// 失败行的指纹，用来避免热重载把同一条错误反复打出来
static FAIL_SIG: AtomicU64 = AtomicU64::new(0);

/// 取最近一次解析的失败行样本，Web 状态页用
pub fn parse_fail_lines() -> Vec<(usize, String, Cow<'static, str>)> {
    lock_ignore_poison(&PARSE_FAIL_LINES).0.clone()
}

/// 线程名超过内核 comm 上限、被截断后仍然生效的行（行号 + 原文 + 提示）。
///
/// 与 `PARSE_FAIL_LINES` 分开：这些规则**是生效的**，只是实际匹配的名字
/// 比用户写的短。混进「格式无效」会让用户以为规则没起作用，去删掉一条
/// 本来能命中的规则
static PARSE_NOTES: Mutex<Vec<(usize, String, Cow<'static, str>)>> = Mutex::new(Vec::new());

/// 截断提示的指纹，避免热重载重复播报同一批行
static NOTE_SIG: AtomicU64 = AtomicU64::new(0);

/// 取最近一次解析的截断提示，Web 状态页用
pub fn parse_note_lines() -> Vec<(usize, String, Cow<'static, str>)> {
    lock_ignore_poison(&PARSE_NOTES).clone()
}

const MAX_FAIL_SAMPLES: usize = 5;
/// 单行原文最多保留这么多字节。UTF-8 边界由 `truncate_bytes` 兜住
const MAX_FAIL_LINE_BYTES: usize = 60;

/// 解析失败的收集器。`hit` 同时累加计数与样本，避免出现「计数加了、
/// 样本忘了记」这种只有一半信息的状态
#[derive(Default)]
struct Fails {
    n: usize,
    lines: Vec<(usize, String, Cow<'static, str>)>,
}

impl Fails {
    /// `why` 必须是「用户看了能改」的原因，不能是内部术语：
    /// 「add_rule 返回 false」这类说法等于没说
    fn hit(&mut self, no: usize, raw: &str, why: impl Into<Cow<'static, str>>) {
        self.n += 1;
        if self.lines.len() < MAX_FAIL_SAMPLES {
            self.lines.push((no, clip_line(raw), why.into()));
        }
    }
}

/// 按字节上限截断，且不切断 UTF-8 字符
fn clip_line(s: &str) -> String {
    let s = s.trim();
    if s.len() <= MAX_FAIL_LINE_BYTES {
        return s.to_string();
    }
    let mut end = MAX_FAIL_LINE_BYTES;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

/// `@render_guard` 的迁移提示只对用户说一次，热重载不再重复
static LEGACY_WARNED: AtomicBool = AtomicBool::new(false);

/// 校验 CPU 规格形态
pub fn spec_like(s: &str) -> bool {
    let mut any = false;
    for part in s.split(',') {
        let t = part.trim();
        if t.is_empty() {
            continue;
        }
        any = true;
        // 语义核心名与解析共用同一判据（含 `{e_core}` 写法）
        let ok = crate::cpuset::is_semantic_core(t)
            || t.bytes().all(|b| b.is_ascii_digit())
            || t.split_once('-').is_some_and(|(a, b)| {
                !a.is_empty()
                    && !b.is_empty()
                    && a.bytes().all(|b| b.is_ascii_digit())
                    && b.bytes().all(|b| b.is_ascii_digit())
            });
        if !ok {
            return false;
        }
    }
    any
}

pub fn comment_at(s: &str) -> Option<usize> {
    let mut prev_ws = false;
    for (i, c) in s.char_indices() {
        if prev_ws && (c == '#' || (c == '/' && s[i..].starts_with("//"))) {
            return Some(s[..i].trim_end().len());
        }
        prev_ws = c.is_whitespace();
    }
    None
}

pub fn strip_comment(s: &str) -> &str {
    &s[..comment_at(s).unwrap_or(s.len())]
}

pub fn split_rule_line(p: &str) -> Option<(&str, &str, bool)> {
    let p = strip_comment(p);
    fn kv(s: &str) -> Option<(&str, &str)> {
        s.rfind('=')
            .map(|eq| (s[..eq].trim(), s[eq + 1..].trim()))
            .filter(|(k, _)| !k.is_empty())
    }
    p.match_indices('}')
        .find_map(|(cb, _)| kv(&p[..cb]).map(|(k, v)| (k, v, true)))
        .or_else(|| kv(p).map(|(k, v)| (k, v, false)))
}

pub fn close_like(p: &str) -> bool {
    p.strip_prefix('}').is_some_and(|r| {
        r.is_empty()
            || r.starts_with(char::is_whitespace)
            || r.starts_with('#')
            || r.starts_with("//")
    })
}

pub fn split_single_line(body: &str) -> Option<(&str, &str, &str)> {
    // 两种写法都要认：
    //   `pkg{thread}=cpus`   —— 2.6 起一直有效的老写法，配置里到处都是
    //   `pkg { thread=cpus }` —— README 说明的块内联写法，`}` 落在行尾
    // 原来只在 `=` 左边找 `}`，等于把第二种判成「包名 pkg{thread、核 cpus}」，
    // 整行只留一条「格式无效」
    let body = body.trim_end();
    let body = body.strip_suffix('}').map(str::trim_end).unwrap_or(body);
    let eq = body.rfind('=')?;
    let cpus = body[eq + 1..].trim();
    let left = body[..eq].trim_end();
    let left = left.strip_suffix('}').map(str::trim_end).unwrap_or(left);
    let ob = left.find('{')?;
    let (pkg, thread) = (left[..ob].trim(), left[ob + 1..].trim());
    (!pkg.is_empty() && !thread.is_empty()).then_some((pkg, thread, cpus))
}

pub enum OuterLine<'a> {
    Rule {
        pkg: &'a str,
        cpus: &'a str,
        open: bool,
    },
    BareOpen {
        pkg: &'a str,
    },
    Pending {
        pkg: &'a str,
    },
    Single {
        pkg: &'a str,
        thread: &'a str,
        cpus: &'a str,
        open: bool,
    },
    /// 这一行不构成任何规则。带着原因走：只给行号，用户改不动
    Junk(&'static str),
}

pub fn parse_outer(p: &str) -> OuterLine<'_> {
    let p = strip_comment(p);
    // `pkg{}`：空块。以前只认结尾的 `{`，这种写法会把 `{}` 整个当成包名，
    // 白名单里多出一个永远匹配不到的键——真机日志里的 `app.komikku.beta{}`
    // 就是这么来的（旁边还有一行正常的 `app.komikku.beta`，等于白写一条）。
    // 单行规则 `pkg{thread=0-3}` 也以 `}` 结尾，但 `}` 前面不是 `{`，不会误判
    if let Some(head) = p.trim_end().strip_suffix('}')
        && head.trim_end().ends_with('{')
    {
        return OuterLine::Junk("空块 `{}`：块里至少要写一条 `线程=核集合`");
    }
    let (open, body) = match p.strip_suffix('{') {
        Some(b) => (true, b.trim_end()),
        None => (false, p),
    };
    if let Some((pkg, thread, cpus)) = split_single_line(body) {
        return OuterLine::Single {
            pkg,
            thread,
            cpus,
            open,
        };
    }
    if !open && close_like(body) {
        return OuterLine::Junk("多余的 `}`：上一个块已经闭合");
    }
    match body.rfind('=') {
        Some(eq) => {
            let (pkg, cpus) = (body[..eq].trim(), body[eq + 1..].trim());
            if cpus.is_empty() {
                return if open {
                    OuterLine::BareOpen { pkg }
                } else {
                    OuterLine::Pending { pkg }
                };
            }
            OuterLine::Rule { pkg, cpus, open }
        }
        None => {
            if open {
                OuterLine::BareOpen { pkg: body }
            } else {
                OuterLine::Pending { pkg: body }
            }
        }
    }
}

/// 规则被丢掉的原因。写成两种是因为下一步完全不同：写法错了要去改那一行，
/// 核不在线只能等它上电——把后者也说成「格式无效」，用户会去改一条本来
/// 正确的规则
enum RuleReject {
    /// 写法本身有问题，`why` 直接给用户看
    Bad(Cow<'static, str>),
    /// 写法没问题，但这些核此刻一个都用不上
    Unavailable(&'static str),
}

impl RuleReject {
    /// 块内行（`线程名=核集合`）报错时说清是哪个包的块：只给行号和原文，
    /// 用户看到的是一段没有包名的片段，根本不知道这条规则属于谁
    fn in_block(self, pkg: &str) -> Self {
        match self {
            RuleReject::Bad(w) => RuleReject::Bad(Cow::Owned(format!("在 `{pkg}` 块内：{w}"))),
            other => other,
        }
    }
}

/// 内核 `TASK_COMM_LEN` 是 16（含结尾 NUL），comm 最多 15 字节。
/// 超过 15 字节的部分内核直接丢掉——用户在应用里看到的名字再长，
/// `/proc/pid/task/tid/comm` 里也只有前 15 字节
fn comm_prefix(s: &str) -> &str {
    let mut end = 15.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// 返回 `Ok(Some(提示))` 表示规则加进去了，但线程名被按内核上限截断过：
/// 调用方要把这件事告诉用户，不能悄悄改
fn add_rule(
    rules: &mut Vec<AffinityRule>,
    topo: &CpuTopology,
    pkg: &str,
    thread: &str,
    cpus_spec: &str,
) -> Result<Option<Cow<'static, str>>, RuleReject> {
    if pkg.is_empty() {
        return Err(RuleReject::Bad("缺包名：`=` 左边只有一个线程名".into()));
    }
    if pkg.len() >= MAX_PKG_LEN {
        return Err(RuleReject::Bad("包名超过 127 字节".into()));
    }
    // `pkg{pkg}=cpus` 不是误写：安卓进程的主线程 comm 就是进程名，通常
    // 与包名一字不差（`com.tencent.mm`、`com.tencent.tim` 都是这样）。
    // 这类规则的作用是「只绑主线程、不动同进程其它线程」，与包级规则
    // `pkg=cpus`（整包所有线程）完全不同，必须按普通线程名处理。
    // 超过 15 字节时走下面的截断：主线程的 comm 同样被内核截过，截断后
    // 恰好是它真正的名字
    // `{` / `}` 只属于块语法。走到这里还带着它们，说明是一行没闭合或者
    // 写坏的单行块：`com.a{UnityMain=0-3` 会变成包名 `com.a{UnityMain`，
    // 永远匹配不到任何进程。明确判错好过留下一条垃圾规则
    if pkg.ends_with("{}") {
        // `pkg{}=cpus`：花括号里是空的。用户多半想写「整个应用的规则」，
        // 却照块语法多打了一对空括号
        return Err(RuleReject::Bad(
            "`{}` 里是空的：整个应用写 `包名=核集合`，单线程写 `包名{线程名}=核集合`".into(),
        ));
    }
    if pkg.bytes().any(|b| b == b'{' || b == b'}') {
        return Err(RuleReject::Bad(
            "包名里混进了 { 或 }：多半是块没闭合，或块内规则漏写了线程名".into(),
        ));
    }
    // 内核 comm 最长 15 字节（TASK_COMM_LEN - 1）。上限在核里，改不了：
    // 超过 15 字节的字面量永远匹配不到，但它的前 15 字节就是该线程在
    // `/proc` 里的真实 comm。直接丢弃等于让用户以为规则写错了（他看到的
    // 名字确实那么长），所以按 15 字节截断后继续生效，并把截断这件事
    // 作为提示带出去。带通配符的 pattern 不截：`*` 可以吃空串，长 pattern
    // 仍可能命中短线程名
    let mut note = None;
    let thread = if thread.len() > 15 && !thread.contains(['*', '?']) {
        let cut = comm_prefix(thread);
        note = Some(Cow::Owned(format!(
            "线程名 `{thread}` 有 {} 字节，内核 comm 只保留前 15 字节，已按 `{cut}` 生效",
            thread.len()
        )));
        cut
    } else {
        thread
    };
    if thread.len() >= MAX_THREAD_LEN {
        // 只有带通配符的 pattern 会走到这里：纯字面量下面会被截到 15 字节。
        // pattern 要在内核匹配器里逐字节比较，31 字节是缓冲区上限
        return Err(RuleReject::Bad(
            "线程名（含通配符）超过 31 字节：内核匹配缓冲区放不下".into(),
        ));
    }
    if pkg
        .bytes()
        .chain(thread.bytes())
        .any(|b| b < 0x20 || b == 0x7f)
    {
        return Err(RuleReject::Bad(
            "含控制字符或制表符，多半是从别处粘进来的".into(),
        ));
    }
    if !spec_like(cpus_spec) {
        return Err(RuleReject::Bad(
            "核集合写法无法识别（应为 0-3、4-6,7、p-core、e-core、all 这类）".into(),
        ));
    }
    let set = parse_cpu_spec(cpus_spec, topo);
    if set.count() == 0 {
        return Err(RuleReject::Unavailable(
            "目标核一个都用不上：本机没有这个编号的核，或该核心层此刻不在线（开机早期大簇常被 core_ctl 下电）",
        ));
    }
    let cpuset_dir = if thread.is_empty() {
        let dir_name = set.to_range_string();
        if topo.cpuset_enabled {
            let path = format!("{}/{}", base_cpuset(), dir_name);
            if create_cpuset_dir(&path, &dir_name, &topo.mems_str) {
                dir_name
            } else {
                Default::default()
            }
        } else {
            String::new()
        }
    } else {
        String::new()
    };
    rules.push(AffinityRule {
        pkg: pkg.to_string(),
        thread: thread.to_string(),
        thread_pattern: CString::new(thread).unwrap_or_default(),
        spec: spec_of_pattern(thread),
        cpuset_dir,
        cpus: set,
    });
    Ok(note)
}

/// 逗号或空白分隔的名字列表，供 `@rt`、`@rt.app`、`@blacklist`、`@exempt` 共用。
///
/// 空白也算分隔符是为了包容手写配置：`@blacklist=com.a com.b` 和
/// `@blacklist=com.a,com.b` 在用户眼里是一回事，只认逗号会让前者被当成
/// 一个名为 `com.a com.b` 的包，静默失效——名单类配置失效没有任何提示，
/// 用户只会觉得「这个开关没用」
///
/// `max` 必须由调用方给：这个函数同时解析线程名（32 字节）和包名
/// （128 字节）。以前统一按线程名长度截断，长度 32-127 的合法包名会被
/// 静默丢掉——黑名单少一项没有任何提示，用户只会觉得「这个开关没用」
fn split_names(s: &str, max: usize) -> Option<Vec<String>> {
    let names: Vec<String> = s
        .split([',', ' ', '\t'])
        .map(str::trim)
        .filter(|x| !x.is_empty() && x.len() < max)
        .map(str::to_string)
        .collect();
    if names.is_empty() { None } else { Some(names) }
}

/// 解析 `@rt.app=<包名> <模式> [上限]`。
/// 模式为 `auto` / `names:RenderThread,RHI*` / `off`，省略时按 auto 处理；
/// 上限省略时用 `@rt.max`，与配置行顺序无关
fn parse_rt_app(arg: &str, default_max: u8) -> Option<(String, AppRt)> {
    let toks: Vec<&str> = arg.split_whitespace().collect();
    let pkg = *toks.first()?;
    if pkg.is_empty() || pkg.len() >= MAX_PKG_LEN {
        return None;
    }
    let mut app = AppRt {
        enabled: true,
        mode: RtMatch::Auto,
        max_threads: default_max,
    };
    let mut rest = &toks[1..];

    // 可选的状态段。写 off 时保留后面的模式，用户再打开不必重填
    if let Some(&first) = rest.first() {
        match first {
            "on" | "true" | "1" => rest = &rest[1..],
            "off" | "false" | "0" => {
                app.enabled = false;
                rest = &rest[1..];
            }
            _ => {}
        }
    }

    // 模式段，省略时按 auto
    if let Some(&m) = rest.first() {
        if let Ok(n) = m.parse::<u8>() {
            if !(1..=RT_MAX_LIMIT).contains(&n) {
                return None;
            }
            app.max_threads = n;
            rest = &rest[1..];
        } else {
            match m {
                "auto" => {
                    app.mode = RtMatch::Auto;
                    rest = &rest[1..];
                }
                "names" => {
                    app.mode = RtMatch::Names(split_names(rest.get(1)?, MAX_THREAD_LEN)?);
                    rest = &rest[2..];
                }
                _ => {
                    app.mode = RtMatch::Names(split_names(m.strip_prefix("names:")?, MAX_THREAD_LEN)?);
                    rest = &rest[1..];
                }
            }
        }
    }

    // 剩下的唯一一个 token 是上限
    if let Some(&n) = rest.first() {
        let n = n.parse::<u8>().ok()?;
        if !(1..=RT_MAX_LIMIT).contains(&n) {
            return None;
        }
        app.max_threads = n;
        rest = &rest[1..];
    }
    if !rest.is_empty() {
        return None;
    }
    Some((pkg.to_string(), app))
}

/// 启动（或热重载）时检查规则里的核是否都在线。
///
/// 真机上「规则写 4-6、日志一直记裁剪 4-5」最常见的成因是中核簇被 core_ctl
/// 或 hotplug 下电：`sched_setaffinity` 的掩码会与在线集合求交，写进去的 bit
/// 静默消失，随后被校验判成「被裁剪」。启动行先说清楚，省得用户以为规则错了
/// 启动时把规则原文逐条摊开。
///
/// 日志后面每一句「期望 4-6」都是从这张表推出来的。不打印它，用户拿着
/// 自己写的配置去核对时只能靠记忆——真机上出现过「我写的是 4-7」与
/// 「日志说期望 4-6」对不上的争执，实际是规则里另有更窄的一条线程规则
///
/// 包级规则里「确实被后写覆盖」的包名（排序），用于判断提示要不要重打。
///
/// 判据与告警正文完全一致：必须有被盖掉且与生效值不同的集合。仅仅写了两条
/// 相同规则不算——覆盖与并集结果一样，说了也改变不了任何行为
fn multi_pkgs(rules: &[AffinityRule]) -> Vec<String> {
    let index = build_rule_index(rules);
    let mut out: Vec<String> = index
        .iter()
        .filter(|(_, v)| v.pkg_rules.len() > 1)
        .filter(|(_, v)| overridden_pkg_sets(rules, &v.pkg_rules).is_some())
        .map(|(k, _)| k.clone())
        .collect();
    out.sort();
    out
}

/// 一个包的包级规则里，被覆盖掉的集合与最终生效的集合。
///
/// 返回 `None` 表示没有「真的被改变」的规则：只有一条，或前几条写的集合
/// 与生效值相同（重复书写）。告警与重打判据共用这一处，避免一边说「有覆盖」
/// 一边又不上报。
fn overridden_pkg_sets(rules: &[AffinityRule], idx: &[usize]) -> Option<(String, Vec<String>)> {
    let pos = effective_pkg_pos(rules, idx)?;
    let eff = rules[idx[pos]].cpus.to_range_string();
    let mut dropped: Vec<String> = idx[..pos]
        .iter()
        .map(|&i| rules[i].cpus.to_range_string())
        .collect();
    dropped.sort();
    dropped.dedup();
    dropped.retain(|s| *s != eff);
    (!dropped.is_empty()).then_some((eff, dropped))
}

/// 规则落在哪几个核、进哪个组。热重载比较的就是这一串
fn rule_sig(r: &AffinityRule) -> String {
    let mut s = r.cpus.to_range_string();
    if !r.cpuset_dir.is_empty() {
        s.push_str(&format!(" 组 {}", r.cpuset_dir));
    }
    s
}

/// 新旧两份规则按「包名 + 线程」对齐，给出新增 / 修改 / 删除三类描述。
///
/// 同一个 key 可能对应多条规则（包级规则后写覆盖前写，线程规则同档并集），
/// 所以值用有序 join 比较：集合变了就算修改，不区分「换了一条」还是「多了一条」。
/// 包级规则的顺序变化也会体现为这一串的变化（`0-3 ＋ 0-7` → `0-7 ＋ 0-3`）
fn rule_diff(
    old: &[AffinityRule],
    new: &[AffinityRule],
) -> (Vec<String>, Vec<String>, Vec<String>) {
    use std::collections::BTreeMap;
    type Key = (String, String);
    let index = |rs: &[AffinityRule]| {
        let mut m: BTreeMap<Key, Vec<String>> = BTreeMap::new();
        for r in rs {
            m.entry((r.pkg.clone(), r.thread.clone()))
                .or_default()
                .push(rule_sig(r));
        }
        m
    };
    let before = index(old);
    let after = index(new);
    fn label(thread: &str) -> &str {
        if thread.is_empty() { "all" } else { thread }
    }

    let mut added: Vec<String> = Vec::new();
    let mut changed: Vec<String> = Vec::new();
    let mut removed: Vec<String> = Vec::new();
    for ((pkg, thread), v) in &after {
        let name = format!("{pkg} {}", label(thread));
        match before.get(&(pkg.clone(), thread.clone())) {
            None => added.push(format!("{name} → {}", v.join(" ＋ "))),
            Some(o) if o != v => {
                changed.push(format!("{name}  {} → {}", o.join(" ＋ "), v.join(" ＋ ")))
            }
            Some(_) => {}
        }
    }
    for ((pkg, thread), v) in &before {
        if !after.contains_key(&(pkg.clone(), thread.clone())) {
            removed.push(format!("{pkg} {}（原 {}）", label(thread), v.join(" ＋ ")));
        }
    }
    (added, changed, removed)
}

/// 热重载：只打印这一次改动的规则。
///
/// 之前每次保存都把「配置」「规则 ×12」「策略」整块重打一遍，真机上一次调
/// 三个开关就刷出五十多行，用户改的那一行反而要自己去找。这里按「包名 + 线程」
/// 对齐新旧两份配置，只报新增 / 修改 / 删除；策略行由 `policy_sig` 决定要不要重打
fn report_reload(config_file: &str, old: &AppConfig, rules: &[AffinityRule], pkgs: usize) {
    let (added, changed, removed) = rule_diff(&old.rules, rules);
    let mut head = format!(
        "{} 已重载 ｜ {} 条规则 ｜ {} 个包",
        config_file,
        rules.len(),
        pkgs
    );
    let total = added.len() + changed.len() + removed.len();
    if total == 0 {
        head.push_str(" ｜ 规则未变");
    } else {
        head.push_str(&format!(
            " ｜ 新增 {} 修改 {} 删除 {}",
            added.len(),
            changed.len(),
            removed.len()
        ));
    }
    crate::diag::tag("配置", &head);

    const SHOW: usize = 6;
    for (mark, list) in [("+", &added), ("~", &changed), ("-", &removed)] {
        for line in list.iter().take(SHOW) {
            crate::diag::tag("规则", &format!("{mark} {line}"));
        }
        if list.len() > SHOW {
            crate::diag::tag("规则", &format!("{mark} 另有 {} 条", list.len() - SHOW));
        }
    }
}

fn report_rule_list(rules: &[AffinityRule], topo: &CpuTopology) {
    const CAP: usize = 12;
    for r in rules.iter().take(CAP) {
        // 包名与线程名都是 ASCII，定宽填充能对齐成表格；核集合后面跟一档
        // 语义名（p-core 大核），不必每次回看「环境」那行去查数字
        let thread = if r.thread.is_empty() {
            "all"
        } else {
            r.thread.as_str()
        };
        let mut line = format!(
            "{:<26} {:<14} → {:<5}",
            r.pkg,
            thread,
            r.cpus.to_range_string()
        );
        if !r.cpuset_dir.is_empty() {
            line.push_str(&format!(" 组 {}", r.cpuset_dir));
        }
        let kind = core_class(&r.cpus, topo);
        if !kind.is_empty() {
            line.push_str(&format!("  {}", kind));
        }
        crate::diag::tag("规则", line.trim_end());
    }
    if rules.len() > CAP {
        crate::diag::tag("规则", &format!("另有 {} 条未列出", rules.len() - CAP));
    }
    // 带冒号的是 Android 的子进程名（`com.tencent.mobileqq:MSF`），cmdline 的第一段
    // 就是它，按进程名能精确命中。以前这里逐条报「不是合法包名」，真机日志里
    // 一边报警告、一边又按这条规则绑到了 0-3，等于让用户去怀疑一个没发生的问题
    let mut subs: Vec<&str> = rules
        .iter()
        .filter(|r| r.thread.is_empty() && r.pkg.contains(':'))
        .map(|r| r.pkg.as_str())
        .collect();
    subs.sort_unstable();
    subs.dedup();
    if !subs.is_empty() {
        let sample = subs.iter().take(3).copied().collect::<Vec<_>>().join("、");
        crate::diag::tag(
            "规则",
            &format!(
                "{} 个包名带子进程后缀（{}），只作用于该子进程，不含主进程",
                subs.len(),
                sample
            ),
        );
    }
}

/// 规则集合落在哪一档核心上。启动块已给出 e/p/hp 各是哪几个核，
/// 这里只负责回答「4-6 到底是大核还是小核」——这是读规则表时第一个问题
fn core_class(cpus: &CpuSet, topo: &CpuTopology) -> &'static str {
    if cpus.count() == 0 {
        return "空集合";
    }
    // 没分层时三档是同一个集合，任何「p-core/大核」的标注都是编的
    if topo.topo_degraded {
        return "";
    }
    if topo.hp_core.count() > 0 && *cpus == topo.hp_core {
        return "hp-core 超大核";
    }
    if topo.p_core.count() > 0 && *cpus == topo.p_core {
        return "p-core 大核";
    }
    if topo.e_core.count() > 0 && *cpus == topo.e_core {
        return "e-core 小核";
    }
    if cpus.subset_of(&topo.hp_core) || cpus.subset_of(&topo.p_core) || cpus.subset_of(&topo.e_core)
    {
        // 只取了某一档的一部分：贴档名但标明「部分」，避免被当成整档
        return "某档部分核";
    }
    "跨簇"
}

/// 规则没加进去时把两种原因分开。目标核当前全离线不是「写法错了」，
/// 按格式无效报出去，用户会去改一条本来就正确的规则
///
/// 真机上这条路径对应「开机早期大簇被 core_ctl/thermal 下电」：规则
/// `AndroidMain=4-7` 在解析阶段与在线集求交得到空集，整行被丢
fn note_rule_fail(
    fails: &mut Fails,
    offline: &mut usize,
    samples: &mut Vec<String>,
    no: usize,
    line: &str,
    why: RuleReject,
) {
    match why {
        RuleReject::Unavailable(w) => {
            *offline += 1;
            if samples.len() < 3 {
                samples.push(format!("第 {no} 行 `{}`（{w}）", clip_line(line)));
            }
        }
        RuleReject::Bad(w) => fails.hit(no, line, w),
    }
}

fn report_offline_rules(rules: &[AffinityRule], topo: &CpuTopology) {
    // 优先现读：热重载时 topo 是启动快照，中间可能发生过热插拔
    let online = crate::cpuset::online_cpus().unwrap_or(topo.present_cpus);
    let mut reported: Vec<String> = Vec::new();
    for r in rules {
        let mut off = r.cpus;
        off.and_not(&online);
        if off.count() == 0 {
            continue;
        }
        let want = r.cpus.to_range_string();
        // 报的是「哪几条规则受影响」，不是「哪个集合缺核」：只说 4-6 里缺 5，
        // 用户还得自己去配置里找哪条规则写了 4-6
        let who = if r.thread.is_empty() {
            r.pkg.clone()
        } else {
            format!("{}:{}", r.pkg, r.thread)
        };
        if reported.iter().any(|x| x == &who) {
            continue;
        }
        reported.push(who.clone());
        crate::diag::tag(
            "警告",
            &format!(
                "规则 {who} 要的 {want} 里 CPU {} 当前不在线（在线 {}）；这些核会被内核静默扣掉、\
                 回读变小，日志随后记成「裁剪」。核上线后下一轮自动恢复，不是规则写错",
                off.to_range_string(),
                online.to_range_string()
            ),
        );
    }
}

/// 加载配置文件，返回 None 表示未变化或解析失败
pub fn load_config(
    config_file: &str,
    topo: &CpuTopology,
    last_mtime: &mut i64,
) -> Option<AppConfig> {
    load_config_with(config_file, topo, last_mtime, None)
}

/// 热重载入口。带上一份配置，只为算出「这次到底改了什么」——
/// 把四十几条规则重打一遍，用户真正想看的「我改的那一行生效了没有」反而被埋掉
pub fn reload_config(
    config_file: &str,
    topo: &CpuTopology,
    last_mtime: &mut i64,
    prev: &AppConfig,
) -> Option<AppConfig> {
    load_config_with(config_file, topo, last_mtime, Some(prev))
}

fn load_config_with(
    config_file: &str,
    topo: &CpuTopology,
    last_mtime: &mut i64,
    prev: Option<&AppConfig>,
) -> Option<AppConfig> {
    let metadata = fs::metadata(config_file).ok()?;
    let mtime = metadata
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos() as i64;

    if *last_mtime == mtime && *last_mtime != -1 {
        return None;
    }

    let content = fs::read_to_string(config_file).ok()?;

    let mut rules: Vec<AffinityRule> = Vec::new();
    let mut fails = Fails::default();
    // 目标核全离线被跳过的规则：与「格式无效」分开统计，两者的下一步不同
    let mut offline = 0usize;
    let mut offline_samples: Vec<String> = Vec::new();
    // 线程名超长被按 15 字节截断、但规则仍然生效的行。不算失败：卡片
    // 上和日志里都要出现，否则用户不知道「我写的名字」和「实际匹配的名字」不一样
    let mut notes: Vec<(usize, String, Cow<'static, str>)> = Vec::new();
    let mut cur_pkg = String::new();
    let mut pending_pkg = String::new();
    let mut in_block = false;
    // 保守默认：未匹配线程保持原有亲和性，不再主动设为全部核心
    let mut unmatched_all = false;
    // 默认尊重系统分组：后面的应用在后台组时本来就不许上大核
    let mut sysgroup_respect = true;
    let mut pin = false;
    let mut pin_apps: Vec<String> = Vec::new();
    let mut follow = false;
    // 日志门槛：None = 沿用环境变量（`APPOPT_LOG_LEVEL`）或默认 inf
    let mut log_level: Option<crate::log::Level> = None;
    // 动态调度默认全关，配置里不写就与 2.3.0 行为一致
    let mut sched = SchedMode::Off;
    // 息屏放松默认关：默认行为必须与 2.6.1 完全一致
    let mut screen_relax = false;
    // 补组默认开：这是修接管语义的缺口，不是可选增强。出问题时用
    // `@group=mask` 退回「只写掩码」的 2.6.1 行为
    let mut group_own = true;
    // `@render_guard` 在 2.7.0-beta5 移除（判据长期无有效命中）。用户是通过
    // WebUI 打开的，配置文件里还留着这一行；直接判「格式无效」等于把一个
    // 官方功能的下线变成他的错误，所以这里只吞掉并提示一次
    let mut legacy_render_guard = false;
    // 名单默认空；`@blacklist=` 可写多行，逐行累加
    let mut blacklist: HashSet<String> = HashSet::new();
    let mut exempt: HashSet<String> = HashSet::new();
    // 两个新增策略默认关：默认配置的绑核结果必须与 2.6.1 一致
    let mut foreground_demote = false;
    let mut auto_assign = false;
    // PMU 只采样、不迁移，默认关；关掉时运行期一次 perf 系统调用都不发
    let mut pmu_observe = false;
    // 配额 shadow 默认开：它只是把已采到的数据算一遍，不发任何写操作。
    // 显式写 @pmu_alloc=off 才关
    let mut pmu_alloc = true;
    // λmod 生效范围默认 off：模型照算、结论不采纳
    let mut lambda_scope = LambdaScope::Off;
    let mut lambda_apps: Vec<String> = Vec::new();
    let mut rt = RtConfig::default();
    // 分应用条目先收集原文，等 @rt.max 解析完再统一构造，避免配置行顺序影响缺省上限
    let mut rt_apps: Vec<String> = Vec::new();

    for (idx, line) in content.lines().enumerate() {
        // 行号从 1 起，与编辑器里看到的一致
        let no = idx + 1;
        // 注释剥离必须与规则行共用一套。不剥的话 `@rt=off  # 先关掉` 里的
        // `off   # 先关掉` 不命中任何已知取值，会落到「rt = 线程名列表」的
        // 兜底分支，把 off 和 # 一起当名字——RT 从关变成全线开启，而且
        // 计数为 0，用户看不到任何告警
        let p = strip_comment(line).trim();
        if p.is_empty() || p.starts_with('#') || p.starts_with("//") {
            continue;
        }

        // 指令行：@unmatched=keep|all，与规则行互不影响
        if let Some(rest) = p.strip_prefix('@') {
            if in_block {
                fails.hit(no, line, "`@` 指令不能写在块内：先补上块的 `}`");
                continue;
            }
            let (key, val) = match rest.split_once('=') {
                Some((k, v)) => (k.trim(), v.trim()),
                None => {
                    let mut it = rest.split_whitespace();
                    (it.next().unwrap_or(""), it.next().unwrap_or(""))
                }
            };
            match (key, val) {
                ("unmatched", "keep") => unmatched_all = false,
                ("unmatched", "all") => unmatched_all = true,
                ("pin", "on") => pin = true,
                ("pin", "off") => pin = false,
                ("pin.app", v) if !v.is_empty() => pin_apps.push(v.to_string()),
                ("follow", "on") => follow = true,
                ("follow", "off") => follow = false,
                // 日志门槛：没写这个键时用环境变量，写了就以文件为准
                ("log.level", v) => {
                    if let Some(l) = crate::log::Level::parse(v) {
                        log_level = Some(l);
                    } else {
                        fails.hit(no, line, "`@log.level` 只能是 err/wrn/inf/dbg/trc");
                    }
                }
                ("sysgroup", "respect" | "keep") => sysgroup_respect = true,
                ("sysgroup", "takeover" | "ignore" | "force") => sysgroup_respect = false,
                ("sched", "off") => sched = SchedMode::Off,
                ("sched", "shadow") => sched = SchedMode::Shadow,
                ("sched", "on") => sched = SchedMode::On,
                ("screen", "off") => screen_relax = false,
                ("screen", "relax") => screen_relax = true,
                // 已下线的开关：不报格式错误，只置位等构建完统一提示
                ("render_guard", _) => legacy_render_guard = true,
                ("group", "own") => group_own = true,
                ("group", "mask") => group_own = false,
                ("foreground_demote", "on") => foreground_demote = true,
                ("foreground_demote", "off") => foreground_demote = false,
                ("auto_assign", "on") => auto_assign = true,
                ("auto_assign", "off") => auto_assign = false,
                ("pmu", "observe" | "on") => pmu_observe = true,
                ("pmu", "off") => pmu_observe = false,
                ("pmu_alloc", "shadow" | "on") => pmu_alloc = true,
                ("pmu_alloc", "off") => pmu_alloc = false,
                ("lambda", "apply" | "on" | "global") => lambda_scope = LambdaScope::Global,
                ("lambda", "shadow" | "off") => lambda_scope = LambdaScope::Off,
                ("lambda", "per_app" | "per-app" | "perapp") => lambda_scope = LambdaScope::PerApp,
                // 分应用名单可写多行，累加；`@lambda=per_app` 才真正生效，
                // 名单先写好再切模式，避免切过去的一瞬间全部包都被放开
                ("lambda.app", v) if !v.is_empty() => match split_names(v, MAX_PKG_LEN) {
                    Some(names) => lambda_apps.extend(names),
                    None => fails.hit(no, line, "`@lambda.app` 后面要跟至少一个包名（逗号或空格分隔）"),
                },
                // 名单可写多行、逗号或空格分隔；空值不算错误，等价于本行无效
                ("blacklist", v) | ("exempt", v) if v.is_empty() => {}
                ("blacklist", v) | ("exempt", v) => match split_names(v, MAX_PKG_LEN) {
                    Some(names) => {
                        let dest = if key == "blacklist" {
                            &mut blacklist
                        } else {
                            &mut exempt
                        };
                        for n in names {
                            dest.insert(n);
                        }
                    }
                    None => fails.hit(
                        no,
                        line,
                        "名单里的包名为空或超过 127 字节：逗号分隔，别带引号",
                    ),
                },
                ("rt", "off") => rt.scope = RtScope::Off,
                ("rt", "global") => rt.scope = RtScope::Global,
                ("rt", "per_app" | "per-app" | "perapp") => rt.scope = RtScope::PerApp,
                // 兼容旧写法：@rt=auto / @rt=Name1,Name2 等价于 global 模式
                ("rt", "auto") => {
                    rt.scope = RtScope::Global;
                    rt.global = RtMatch::Auto;
                }
                ("rt.max", v) => match v.parse::<u8>() {
                    Ok(n) if (1..=RT_MAX_LIMIT).contains(&n) => rt.max_per_app = n,
                    _ => fails.hit(
                        no,
                        line,
                        format!("`@rt.max` 只接受 1-{RT_MAX_LIMIT} 的整数（当前写的是 `{v}`）"),
                    ),
                },
                ("rt.timeslice", v) => match v.parse::<u32>() {
                    Ok(n) if (1..=RT_TIMESLICE_LIMIT).contains(&n) => rt.timeslice_ms = n,
                    _ => fails.hit(
                        no,
                        line,
                        format!(
                            "`@rt.timeslice` 只接受 1-{RT_TIMESLICE_LIMIT} 的毫秒数（当前写的是 `{v}`）"
                        ),
                    ),
                },
                // 分应用条目：@rt.app=com.x auto 2 / names:RenderThread,RHI* / off
                ("rt.app", v) if !v.is_empty() => rt_apps.push(v.to_string()),
                ("rt", v) if !v.is_empty() => match split_names(v, MAX_THREAD_LEN) {
                    Some(names) => {
                        rt.scope = RtScope::Global;
                        rt.global = RtMatch::Names(names);
                    }
                    None => fails.hit(no, line, "`@rt=` 后面是空列表，或线程名超过 31 字节"),
                },
                _ => fails.hit(
                    no,
                    line,
                    "不认识的 `@` 指令，或取值不在允许范围内（可用取值见 README 的指令表）",
                ),
            }
            continue;
        }

        if in_block {
            if close_like(p) {
                in_block = false;
                cur_pkg.clear();
                continue;
            }
            match split_rule_line(p) {
                Some((thread, cpus, closed)) => {
                    match add_rule(&mut rules, topo, &cur_pkg, thread, cpus) {
                        Ok(Some(note)) => notes.push((no, line.trim().to_string(), note)),
                        Ok(None) => {}
                        Err(why) => note_rule_fail(
                            &mut fails,
                            &mut offline,
                            &mut offline_samples,
                            no,
                            line,
                            why.in_block(&cur_pkg),
                        ),
                    }
                    if closed {
                        in_block = false;
                        cur_pkg.clear();
                    }
                }
                None => {
                    fails.hit(
                        no,
                        line,
                        "块内每一行都要写成 `线程名=核集合`，这一行既没有 `=` 也无法识别",
                    );
                    if p.contains('}') {
                        in_block = false;
                        cur_pkg.clear();
                    }
                }
            }
            continue;
        }

        match parse_outer(p) {
            OuterLine::Single {
                pkg,
                thread,
                cpus,
                open,
            } => {
                if !pending_pkg.is_empty() {
                    fails.hit(
                        no,
                        line,
                        format!(
                            "上一行 `{}` 只写了包名没写核集合，这一行又开了新规则",
                            pending_pkg
                        ),
                    );
                }
                pending_pkg.clear();
                match add_rule(&mut rules, topo, pkg, thread, cpus) {
                    Ok(Some(note)) => notes.push((no, line.trim().to_string(), note)),
                    Ok(None) => {}
                    Err(why) => note_rule_fail(
                        &mut fails,
                        &mut offline,
                        &mut offline_samples,
                        no,
                        line,
                        why,
                    ),
                }
                if open {
                    cur_pkg = pkg.to_string();
                    in_block = true;
                }
            }
            OuterLine::Rule { pkg, cpus, open } => {
                if !pending_pkg.is_empty() {
                    fails.hit(
                        no,
                        line,
                        format!(
                            "上一行 `{}` 只写了包名没写核集合，这一行又开了新规则",
                            pending_pkg
                        ),
                    );
                }
                if let Err(why) = add_rule(&mut rules, topo, pkg, "", cpus) {
                    note_rule_fail(
                        &mut fails,
                        &mut offline,
                        &mut offline_samples,
                        no,
                        line,
                        why,
                    );
                }
                if open {
                    cur_pkg = pkg.to_string();
                    in_block = true;
                }
                pending_pkg.clear();
            }
            OuterLine::BareOpen { pkg } => {
                let owner = if !pkg.is_empty() {
                    if !pending_pkg.is_empty() {
                        fails.hit(
                            no,
                            line,
                            format!(
                                "上一行 `{}` 只写了包名没写核集合，这一行又开了新块",
                                pending_pkg
                            ),
                        );
                    }
                    pkg.to_string()
                } else {
                    pending_pkg.clone()
                };
                if owner.is_empty() {
                    fails.hit(no, line, "块前没有包名：写成 `com.a{` 或在上一行单独写包名");
                    continue;
                }
                cur_pkg = owner;
                pending_pkg.clear();
                in_block = true;
            }
            OuterLine::Pending { pkg } => {
                if !pending_pkg.is_empty() {
                    fails.hit(
                        no,
                        line,
                        format!("`{pkg}` 前面那个包名 `{}` 没有跟着核集合", pending_pkg),
                    );
                }
                pending_pkg = pkg.to_string();
            }
            OuterLine::Junk(why) => {
                fails.hit(no, line, why);
                pending_pkg.clear();
            }
        }
    }

    if in_block || !pending_pkg.is_empty() {
        let why = if in_block {
            Cow::Borrowed("配置文件结尾的块没有闭合：补上 `}`")
        } else {
            Cow::Owned(format!("配置文件结尾的包名 `{pending_pkg}` 没写核集合"))
        };
        fails.hit(0, "配置结尾有未闭合的规则块", why);
    }

    // 分应用条目此时构造：@rt.max 已解析完，缺省上限与书写顺序无关
    for arg in &rt_apps {
        match parse_rt_app(arg, rt.max_per_app) {
            Some((pkg, app)) => {
                rt.apps.insert(pkg, app);
            }
            None => fails.hit(
                0,
                arg,
                "`@rt.app` 的写法是「包名 [on|off] [auto|names:名字] [上限]」，这里多了一项或取值越界",
            ),
        }
    }

    *last_mtime = mtime;
    PARSE_FAILS.store(fails.n, Ordering::Relaxed);
    // 失败行本身也要进指纹：只在「哪些行错」变化时播报。改一行业务规则
    // 就把同一条拼写错误再打一遍，等于每次保存都提醒一次已经知道的事
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    fails.n.hash(&mut hasher);
    for (no, text, why) in &fails.lines {
        no.hash(&mut hasher);
        text.hash(&mut hasher);
        why.hash(&mut hasher);
    }
    let sig = hasher.finish();
    let fail_changed = fails.n == 0 || FAIL_SIG.swap(sig, Ordering::Relaxed) != sig;
    *lock_ignore_poison(&PARSE_FAIL_LINES) = FailLines(fails.lines.clone());

    // 截断提示同样按内容去指纹：改一行业务规则不该把旧提示再播一遍
    let mut nh = std::collections::hash_map::DefaultHasher::new();
    for (no, text, why) in &notes {
        no.hash(&mut nh);
        text.hash(&mut nh);
        why.hash(&mut nh);
    }
    let note_sig = nh.finish();
    let note_changed = notes.is_empty() || NOTE_SIG.swap(note_sig, Ordering::Relaxed) != note_sig;
    *lock_ignore_poison(&PARSE_NOTES) = notes.clone();

    // 不静默吞掉：用户得知道这行已经不起作用，否则会以为护栏还开着
    if legacy_render_guard && !LEGACY_WARNED.swap(true, Ordering::Relaxed) {
        // 每次热重载都打一遍没有信息量：用户改一行业务规则就被这条
        // 与改动无关的旧配置刷一次屏
        crate::diag::tag(
            "配置",
            "@render_guard 已在 2.7.0 移除（判据长期无有效命中），本行忽略，可以从配置里删掉",
        );
    }

    // 黑名单在构建索引前剔除：`pkgs` 是所有扫描/匹配入口的唯一闸门，
    // 剔在这里意味着「不读 cmdline、不读 comm、不写内核」一次到位。
    // 规则本身保留在 `rules` 里：Web 要能显示它们，用户改回白名单时
    // 不需要重写配置
    // `@pin.app=com.x` / `@pin.app=com.x RenderThread`：第一段包名，
    // 其余并成线程名。非法项必须报错，静默丢弃会让用户以为已经生效
    let mut pin_list: Vec<(String, Option<String>)> = Vec::new();
    for raw in &pin_apps {
        let mut it = raw.split_whitespace();
        let Some(pkg) = it.next() else {
            fails.hit(0, &format!("@pin.app={raw}"), "缺少包名");
            continue;
        };
        if !pkg.contains('.') {
            fails.hit(0, &format!("@pin.app={raw}"), "包名不合法");
            continue;
        }
        let rest: Vec<&str> = it.collect();
        let comm = if rest.is_empty() {
            None
        } else {
            Some(rest.join(" "))
        };
        pin_list.push((pkg.to_string(), comm));
    }
    let pkgs: HashSet<String> = rules
        .iter()
        .map(|r| r.pkg.clone())
        .filter(|p| !blacklist.contains(p))
        .collect();
    let has_thread_rules: HashSet<String> = rules
        .iter()
        .filter(|r| !r.thread.is_empty())
        .map(|r| r.pkg.clone())
        .collect();
    let num_rules = rules.len();
    let trunc_keys = build_trunc_keys(&pkgs);
    let rule_index = build_rule_index(&rules);
    let pkg_sig = build_pkg_sig(&rules);
    // 名单去重后定型：`@lambda.app` 允许多行、允许同一包写两次，
    // 指纹只认集合，重复项不该改变指纹
    let lambda = LambdaConfig {
        scope: lambda_scope,
        apps: lambda_apps.iter().cloned().collect(),
    };
    let policy_sig = build_policy_sig(
        unmatched_all,
        sysgroup_respect,
        sched,
        screen_relax,
        group_own,
        foreground_demote,
        auto_assign,
        pmu_observe,
        pmu_alloc,
        &lambda,
        &blacklist,
        &exempt,
        &rt,
        pin,
        &pin_list,
        follow,
    );

    // 同一包多条包级规则：**后写的覆盖前面的**，只有最后一条生效。
    // 热重载时这条结论没变就不再重复——它是配置的性质，不是这次改动。
    // 光列包名用户没法动手：真正要改的是那几条规则，所以把被盖掉的集合和
    // 实际生效的集合并排给出（「0-7 + 0-3 → 只有 0-3 生效」）
    let mut multi: Vec<(&str, String)> = rule_index
        .iter()
        .filter_map(|(k, v)| {
            let (eff, dropped) = overridden_pkg_sets(&rules, &v.pkg_rules)?;
            Some((
                k.as_str(),
                format!("{k}（{} → 只有 {eff} 生效）", dropped.join(" + ")),
            ))
        })
        .collect();
    multi.sort_by(|a, b| a.0.cmp(b.0));
    let multi_names: Vec<&str> = multi.iter().map(|(k, _)| *k).collect();
    let multi_before: Vec<String> = match prev {
        Some(p) => multi_pkgs(&p.rules),
        None => Vec::new(),
    };
    let multi_before: Vec<&str> = multi_before.iter().map(|s| s.as_str()).collect();
    if !multi.is_empty() && multi_names != multi_before {
        let sample = multi
            .iter()
            .take(3)
            .map(|(_, d)| d.as_str())
            .collect::<Vec<_>>()
            .join("；");
        crate::diag::tag(
            "警告",
            &format!(
                "{} 个应用写了多条包级规则，只有最后一条生效（前面的会被覆盖）：{}{}；\
                 要改就删掉多余的那几条",
                multi.len(),
                sample,
                if multi.len() > 3 { " 等" } else { "" }
            ),
        );
    }

    // 启动块第一行就是「读的是哪个文件」。真机上「改了没生效」十次有九次
    // 是改的不是这个路径，日志里不给路径就只能靠猜
    let mut pkg_list: Vec<&str> = pkgs.iter().map(|s| s.as_str()).collect();
    pkg_list.sort_unstable();
    let shown = if pkg_list.len() > 6 {
        format!("{} 等", pkg_list[..6].join("、"))
    } else {
        pkg_list.join("、")
    };
    match prev {
        None => {
            crate::diag::tag(
                "配置",
                &format!(
                    "{} ｜ {} 条规则 ｜ {} 个包：{} ｜ 只处理这些包的线程（cmdline+属主双校验），其余进程不读不写",
                    config_file,
                    num_rules,
                    pkg_list.len(),
                    shown
                ),
            );
            report_rule_list(&rules, topo);
        }
        // 热重载只说「改了什么」：四十几条规则重打一遍，用户改的那一行会被埋掉
        Some(old) => report_reload(config_file, old, &rules, pkgs.len()),
    }
    report_offline_rules(&rules, topo);
    if offline > 0 {
        let online = crate::cpuset::online_cpus().unwrap_or(topo.present_cpus);
        crate::diag::tag(
            "警告",
            &format!(
                "{} 条规则的目标核当前都不在线（在线 {}），已跳过：{} ｜ 常见于开机早期大簇被 \
                 core_ctl 下电；簇上电后需重新加载配置（改一下配置或重启模块）才生效",
                offline,
                online.to_range_string(),
                offline_samples.join("；")
            ),
        );
    }
    if fails.n > 0 && fail_changed {
        // 指令写错也走这条路（`@screen=dim` 之类），只说「规则」会让人回头
        // 去翻规则行，实际该看的是指令拼写。必须给出具体行：只说「1 行被
        // 跳过」，用户面对四十多行配置根本无从找起
        // 三要素一起给：第几行、原文、为什么。少任何一项用户都得回到
        // 四十多行配置里对照着猜——「格式无效」四个字本身不构成提示
        let samples: Vec<String> = fails
            .lines
            .iter()
            .map(|(no, text, why)| {
                if *no == 0 {
                    format!("`{text}`（{why}）")
                } else {
                    format!("第 {no} 行 `{text}`（{why}）")
                }
            })
            .collect();
        let more = if fails.n > samples.len() {
            format!("，另有 {} 条未列出", fails.n - samples.len())
        } else {
            String::new()
        };
        crate::diag::tag(
            "警告",
            &format!(
                "{} 行因格式无效被跳过（规则或指令）：{}{} ｜ 写法见 README",
                fails.n,
                samples.join("；"),
                more
            ),
        );
    }
    // 线程名被截断的行：规则是生效的，但匹配的名字与用户写的不一样。
    // 不报出来，用户会以为 `UnityGfxDeviceW10` 整串匹配上了
    if !notes.is_empty() && note_changed {
        let samples: Vec<String> = notes
            .iter()
            .map(|(no, text, why)| {
                if *no == 0 {
                    format!("`{text}`（{why}）")
                } else {
                    format!("第 {no} 行 `{text}`（{why}）")
                }
            })
            .collect();
        crate::diag::tag(
            "警告",
            &format!(
                "{} 行线程名超出内核 comm 上限（15 字节），已按前 15 字节截断后生效：{} ｜ \
                 内核 TASK_COMM_LEN 固定 16 字节（含结尾 NUL），这个上限在核里，改不了；\
                 要区分同前缀的线程只能在前 15 字节内写够，或用 `*` 放宽",
                notes.len(),
                samples.join("；")
            ),
        );
    }
    let (scope, sched_pkgs) = sched_scope(&rules, topo);
    // 策略压成一行：这几项都是静态开关，逐项一行会把启动块拉长到看不清
    // 主线。哪一项与默认值不同，就多给一句为什么
    // 未分层时三档是同一个集合，「跨簇 0/4」会被读成「规则都没跨簇」，
    // 实际是根本没有簇可分——两种结论指向的下一步完全不同
    let scope_desc = if topo.topo_degraded {
        "跨簇 不适用（未分层）".to_string()
    } else if scope.levels < 2 {
        format!("跨簇 0（只识别到 {} 个核心层）", scope.levels)
    } else {
        format!(
            "跨簇 {}/{} 条（{} 个包）",
            scope.rules, num_rules, scope.pkgs
        )
    };
    let sched_desc = match sched {
        SchedMode::Off => "S7 off（不采样）".to_string(),
        SchedMode::Shadow => "S7 shadow（只采样不改）".to_string(),
        SchedMode::On if topo.topo_degraded => "S7 on 但未分层，不会生效".to_string(),
        SchedMode::On if scope.levels < 2 => {
            format!("S7 on 但只有 {} 个核心层，不会生效", scope.levels)
        }
        SchedMode::On if scope.rules == 0 => {
            "S7 on 但规则无跨簇，没有可让位目标，不会采样".to_string()
        }
        SchedMode::On => "S7 on（Worker/Background 让位，每秒最多迁 1 个）".to_string(),
    };
    // 非默认开关必须自证：开了 `@screen=relax` 却在启动块里看不到任何变化，
    // 用户只能靠「息屏后日志变安静」去推断，等于让他猜。默认值不出现，
    // 因此默认配置下的启动块与 2.6.1 逐字一致
    let mut extra: Vec<String> = Vec::new();
    if screen_relax {
        extra.push("息屏=relax（复核降到 60 秒）".to_string());
    }
    if !group_own {
        extra.push("接管组=mask（只写掩码，退回 2.6.1）".to_string());
    }
    if foreground_demote {
        extra.push("前后台降档=on（后台线程压到 e-core）".to_string());
    }
    if auto_assign {
        extra.push("Auto Assign=on（只写候选文件）".to_string());
    }
    if pmu_observe {
        extra.push("PMU 观察=on".to_string());
        if pmu_alloc {
            extra.push("PMU 配额=on".to_string());
        }
    }
    if !lambda.is_off() {
        let n = match lambda.scope {
            LambdaScope::Global => "全部应用".to_string(),
            LambdaScope::PerApp => format!("按应用 {} 个", lambda.apps.len()),
            LambdaScope::Off => String::new(),
        };
        extra.push(format!("λmod 执行={}（{}）", n, "层配额参与绑核"));
    }
    if !blacklist.is_empty() {
        extra.push(format!("黑名单 {} 个包（完全不管理）", blacklist.len()));
    }
    if !exempt.is_empty() {
        extra.push(format!("豁免 {} 个包（只写亲和性，不抢组）", exempt.len()));
    }
    let extra_desc = if extra.is_empty() {
        String::new()
    } else {
        format!(" ｜ {}", extra.join(" ｜ "))
    };
    // 策略没变就不重念一遍：热重载时用户只想知道自己刚改的那一项生效了没有
    let policy_changed = prev.is_none_or(|p| p.policy_sig != policy_sig);
    if policy_changed {
        crate::diag::tag(
            "策略",
            &format!(
                "未匹配={} ｜ 系统分组={} ｜ {} ｜ {}{}",
                if unmatched_all {
                    "all（设为全核）"
                } else {
                    "keep（保持原样）"
                },
                if sysgroup_respect {
                    "respect（后台组不硬抢）"
                } else {
                    "takeover（拉进 AppOpt 组，费电）"
                },
                scope_desc,
                sched_desc,
                extra_desc
            ),
        );
        if !rt.is_off() {
            crate::diag::tag(
                "策略",
                &format!(
                    "RT {} ｜ 每应用上限 {} ｜ RR 时间片 {} ms",
                    rt.label(),
                    rt.max_per_app,
                    rt.timeslice_ms
                ),
            );
            // per_app 里配了但没有任何亲和性规则的包不会进入决策路径，提前说明比事后排查省事
            if rt.scope == RtScope::PerApp {
                let mut orphan: Vec<&str> = rt
                    .apps
                    .iter()
                    .filter(|(p, a)| a.enabled && !pkgs.contains(*p))
                    .map(|(p, _)| p.as_str())
                    .collect();
                if !orphan.is_empty() {
                    orphan.sort_unstable();
                    let sample = orphan
                        .iter()
                        .take(3)
                        .copied()
                        .collect::<Vec<_>>()
                        .join(", ");
                    crate::diag::tag(
                        "警告",
                        &format!(
                            "{} 个应用配置了 RT 但没有亲和性规则，不会生效：{}{}",
                            orphan.len(),
                            sample,
                            if orphan.len() > 3 { " 等" } else { "" }
                        ),
                    );
                }
            }
        }
    }

    Some(AppConfig {
        rules,
        pkgs,
        has_thread_rules,
        trunc_keys,
        rule_index,
        pkg_sig,
        policy_sig,
        unmatched_all,
        sysgroup_respect,
        pin,
        pin_apps: pin_list,
        follow,
        log_level,
        sched_scope: scope,
        sched_pkgs,
        sched,
        screen_relax,
        group_own,
        rt,
        blacklist,
        exempt,
        foreground_demote,
        auto_assign,
        pmu_observe,
        pmu_alloc,
        lambda,
        topo: topo.clone(),
    })
}

pub fn config_loader() {
    let name = CString::new("ConfigLoader").unwrap();
    unsafe {
        libc::pthread_setname_np(libc::pthread_self(), name.as_ptr());
    }

    let mut last_mtime: i64 = -1;

    loop {
        let interval = CHECK_INTERVAL.load(Ordering::Relaxed).max(1);
        if FORCE_RELOAD.swap(false, Ordering::AcqRel) {
            last_mtime = -1;
            if INOTIFY_SUPPORTED.load(Ordering::Acquire) {
                let fd = INOTIFY_FD.load(Ordering::Acquire);
                inotify_rewatch(fd);
            }
            config_reload(&mut last_mtime);
        }
        if INOTIFY_SUPPORTED.load(Ordering::Acquire) {
            inotify_handle(interval, &mut last_mtime);
        } else {
            config_reload(&mut last_mtime);
            thread::sleep(Duration::from_secs(interval));
        }
    }
}

pub fn init_inotify(config_file: &str) {
    let inotify_fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
    if inotify_fd < 0 {
        crate::diag::tag("组件", "inotify 初始化失败，改用轮询监听配置");
        return;
    }
    let cfg_cstr = match CString::new(config_file) {
        Ok(c) => c,
        Err(_) => {
            crate::diag::tag("警告", "配置文件路径含非法字符，inotify 不可用，改用轮询");
            unsafe {
                libc::close(inotify_fd);
            }
            return;
        }
    };
    let wd = unsafe {
        libc::inotify_add_watch(
            inotify_fd,
            cfg_cstr.as_ptr(),
            libc::IN_CLOSE_WRITE | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF,
        )
    };
    if wd >= 0 {
        INOTIFY_SUPPORTED.store(true, Ordering::Release);
        INOTIFY_FD.store(inotify_fd, Ordering::Release);
        INOTIFY_WD.store(wd, Ordering::Release);
        crate::diag::tag("组件", "inotify 监听配置文件变更");
    } else {
        unsafe {
            libc::close(inotify_fd);
        }
        crate::diag::tag("组件", "inotify 初始化失败，改用轮询监听配置");
    }
}

fn disable_inotify(inotify_fd: i32) {
    INOTIFY_SUPPORTED.store(false, Ordering::Release);
    unsafe {
        libc::close(inotify_fd);
    }
    INOTIFY_FD.store(-1, Ordering::Release);
    INOTIFY_WD.store(-1, Ordering::Release);
}

/// 文件内容 + 拓扑的指纹。拓扑变了必须重解析（热插拔会改变核心层映射），
/// 内容没变则不解析：重解析除了刷出十几行日志、让 S7 与 RT 各重建一遍状态，
/// 不会带来任何变化
fn content_sig(file: &str, topo: &CpuTopology) -> Option<u64> {
    let content = fs::read_to_string(file).ok()?;
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in content
        .as_bytes()
        .iter()
        .copied()
        .chain(topo.present_str.bytes())
        .chain(topo.mems_str.bytes())
    {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    Some(h)
}

/// 发布配置时同步「不进策略指纹、也不影响绑核」的全局运行参数。
///
/// 日志门槛最容易漏：它只在「读不到内容」那条兜底分支里被应用过，
/// 而 Web 点一下日志级别走的是正常内容变更路径——解析出的 `log_level`
/// 从此没进过 `log::LEVEL`。现象是：toast 说「已切换」，日志档位没变，
/// 紧接着回读 `/api/config` 拿到的还是旧值，按钮又被重画回原档
/// （真机现场：点「调试」闪一下又回「常规」，来源一直显示「默认」）
pub fn apply_runtime_globals(cfg: &AppConfig) {
    match cfg.log_level {
        Some(l) => crate::log::set_level(l),
        None => crate::log::fallback_to_env(),
    }
}

fn config_reload(last_mtime: &mut i64) {
    // 串行化：配置线程与 Web 的十来个调用点会并发进来，交错发布会让下面
    // 「拓扑已应用」的记账与实际生效的配置对不上
    let _serial = lock_ignore_poison(&RELOAD_LOCK);
    let Some(cfg) = lock_ignore_poison(&CURRENT_CONFIG).clone() else {
        return;
    };
    // 解析起点拿一次代：解析完成后必须还是这一代才允许发布
    let epoch_before = CONFIG_EPOCH.load(Ordering::Acquire);
    let file = lock_ignore_poison(&CONFIG_FILE).clone();
    // 热插拔过：重新读在线核集合。`init_cpu_topo` 只用一次系统调用级别的
    // 代价，而热插拔本来就是低频事件；沿用旧拓扑会让「大簇上线」这件事
    // 永远反映不到规则里
    let epoch = TOPO_EPOCH.load(Ordering::Acquire);
    let topo = if epoch != TOPO_APPLIED.load(Ordering::Acquire) {
        crate::cpuset::init_cpu_topo()
    } else {
        cfg.topo.clone()
    };
    if let Some(sig) = content_sig(&file, &topo) {
        // 内容与拓扑都没变：这次事件只是同一次保存的余波，重解析毫无收益。
        // 指纹里含在线核集合，指纹相等就说明刚读到的新拓扑与生效的那份等价，
        // 可以放心把版本记成已应用（否则每次配置变更都要白读一次拓扑）
        if RELOAD_SIG_SET.load(Ordering::Acquire) && RELOAD_SIG.load(Ordering::Relaxed) == sig {
            TOPO_APPLIED.store(epoch, Ordering::Release);
            return;
        }
        // 内容确实变了：绕过 mtime 门。两次写入落在同一时间戳精度内时，
        // mtime 会相等，光靠它会把真实修改挡在门外
        *last_mtime = -1;
        let Some(new_cfg) = reload_config(&file, &topo, last_mtime, cfg.as_ref()) else {
            return;
        };
        RELOAD_SIG.store(sig, Ordering::Relaxed);
        RELOAD_SIG_SET.store(true, Ordering::Release);
        {
            // 先应用全局参数再发布：两条发布路径必须做同一件事，
            // 少做一处就是「配置生效了、日志档位没生效」
            apply_runtime_globals(&new_cfg);
            let mut guard = lock_ignore_poison(&CURRENT_CONFIG);
            *guard = Some(Arc::new(new_cfg));
        }
        // 只确认本次真正发布出去的版本；发布失败时不记，
        // 下一次事件（或下次热插拔）会再试一遍
        TOPO_APPLIED.store(epoch, Ordering::Release);
        CONFIG_UPDATED.store(true, Ordering::Release);
        return;
    }
    // 读不到内容（正在被写、被删）：按老路走一次，失败就等下一次事件
    let Some(new_cfg) = reload_config(&file, &topo, last_mtime, cfg.as_ref()) else {
        return;
    };
    if !try_bump(&CONFIG_EPOCH, epoch_before) {
        // 解析期间已有更新的配置发布（例如 Web 保存与配置文件写入撞在一起）。
        // 本次读到的内容更旧或相同，丢掉；新配置的发布者已经置了 CONFIG_UPDATED
        crate::diag::tag("配置", "丢弃一份并发重载：解析期间已有更新的配置生效");
        return;
    }
    {
        // 日志门槛跟配置走：配置里写了就是权威，删掉该键回落到环境变量。
        // 放在发布点而不是解析点，避免「解析了但配置被判无效」时也改了全局状态
        apply_runtime_globals(&new_cfg);
        let mut guard = lock_ignore_poison(&CURRENT_CONFIG);
        *guard = Some(Arc::new(new_cfg));
    }
    TOPO_APPLIED.store(epoch, Ordering::Release);
    CONFIG_UPDATED.store(true, Ordering::Release);
}

pub fn config_reload_now() {
    let mut mtime: i64 = -1;
    config_reload(&mut mtime);
}

fn inotify_handle(interval: u64, last_mtime: &mut i64) {
    let inotify_fd = INOTIFY_FD.load(Ordering::Acquire);

    let mut pfd = libc::pollfd {
        fd: inotify_fd,
        events: libc::POLLIN,
        revents: 0,
    };

    let ret = unsafe { libc::poll(&mut pfd, 1, (interval as libc::c_int) * 1000) };

    if ret < 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR) {
            return;
        }
        disable_inotify(inotify_fd);
        return;
    } else if ret == 0 {
        return;
    }

    #[repr(align(8))]
    struct InotifyBuf([u8; 4096]);
    let mut buf = InotifyBuf([0u8; 4096]);
    let mut reload_needed = false;
    let mut needs_rewatch = false;
    let hdr = std::mem::size_of::<libc::inotify_event>();

    loop {
        let len = unsafe {
            libc::read(
                inotify_fd,
                buf.0.as_mut_ptr() as *mut libc::c_void,
                buf.0.len(),
            )
        };
        if len <= 0 {
            let err = io::Error::last_os_error();
            let errno = err.raw_os_error();
            if errno == Some(libc::EAGAIN)
                || errno == Some(libc::EWOULDBLOCK)
                || errno == Some(libc::EINTR)
            {
                break;
            }
            disable_inotify(inotify_fd);
            return;
        }

        let mut offset = 0;
        while offset + hdr <= len as usize {
            let event = unsafe { &*(buf.0.as_ptr().add(offset) as *const libc::inotify_event) };
            if event.mask & (libc::IN_CLOSE_WRITE | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF) != 0
            {
                reload_needed = true;
                // 只对「换了 inode」的事件作废 mtime：改名/删除后路径指向的已不是
                // 原文件，mtime 不可比。普通 CLOSE_WRITE 交给 config_reload 的
                // 内容指纹判断——这里无脑置 -1，等于每次保存都强制重解析，
                // 而一次保存往往触发两三个事件
                if event.mask & (libc::IN_DELETE_SELF | libc::IN_MOVE_SELF) != 0 {
                    *last_mtime = -1;
                    needs_rewatch = true;
                }
            }
            offset += hdr + event.len as usize;
        }
    }

    if needs_rewatch {
        thread::sleep(Duration::from_secs(interval));
        if !inotify_rewatch(inotify_fd) {
            return;
        }
    }

    if reload_needed {
        config_reload(last_mtime);
    }
}

fn inotify_rewatch(inotify_fd: i32) -> bool {
    let inotify_wd = INOTIFY_WD.load(Ordering::Acquire);
    unsafe {
        libc::inotify_rm_watch(inotify_fd, inotify_wd);
    }
    let cfg_cstr = match CString::new(lock_ignore_poison(&CONFIG_FILE).clone()) {
        Ok(c) => c,
        Err(_) => {
            crate::diag::tag("警告", "配置文件路径含非法字符，降级为轮询");
            disable_inotify(inotify_fd);
            return false;
        }
    };
    let new_wd = unsafe {
        libc::inotify_add_watch(
            inotify_fd,
            cfg_cstr.as_ptr(),
            libc::IN_CLOSE_WRITE | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF,
        )
    };

    if new_wd < 0 {
        disable_inotify(inotify_fd);
        return false;
    }
    INOTIFY_WD.store(new_wd, Ordering::Release);
    true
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

    fn topo_of(e: &[usize], p: &[usize], h: &[usize]) -> CpuTopology {
        let mut present = CpuSet::new();
        for group in [e, p, h] {
            present.or(&set(group));
        }
        // 测试拓扑：三档就是三层，空层不进 all_tiers（真实检测也不会产出空层）
        let mut tiers = Vec::new();
        for group in [e, p, h] {
            if !group.is_empty() {
                tiers.push(set(group));
            }
        }
        CpuTopology {
            present_cpus: present,
            present_str: present.to_range_string(),
            mems_str: "0".to_string(),
            cpuset_enabled: false,
            e_core: set(e),
            p_core: set(p),
            hp_core: set(h),
            all_tiers: tiers,
            topo_source: "capacity",
            topo_degraded: false,
        }
    }

    fn scope_of(name: &str, conf: &str, topo: &CpuTopology) -> SchedScope {
        let path = format!("/tmp/appopt_scope_{}.conf", name);
        fs::write(&path, conf).unwrap();
        let mut mtime = -1i64;
        let cfg = load_config(&path, topo, &mut mtime).expect("配置应能加载");
        let _ = fs::remove_file(&path);
        cfg.sched_scope
    }

    /// `pkg{}` 是空块，不该变成包名的一部分。真机日志里出现的
    /// `app.komikku.beta{}` 就是这个：旁边还有正常的 `app.komikku.beta`，
    /// 等于多带一个永远匹配不到的键
    #[test]
    fn empty_block_does_not_pollute_package_name() {
        let t = topo_of(&[0, 1, 2, 3], &[4, 5, 6], &[7]);
        let p = "/tmp/appopt_empty_block.conf";
        fs::write(p, "app.komikku.beta{}\napp.komikku.beta=4-6\n").unwrap();
        let mut mtime = -1i64;
        let cfg = load_config(p, &t, &mut mtime).expect("配置应能加载");
        let _ = fs::remove_file(p);
        assert!(cfg.pkgs.contains("app.komikku.beta"));
        assert!(!cfg.pkgs.iter().any(|x| x.contains('{')));
        assert_eq!(cfg.rules.len(), 1);
    }

    /// 单行块 `pkg{thread}=cpus` 与空块只差一个 `}` 的位置，不能一起被吞掉
    #[test]
    fn single_line_block_still_parses() {
        let t = topo_of(&[0, 1, 2, 3], &[4, 5, 6], &[7]);
        let p = "/tmp/appopt_single_block.conf";
        fs::write(p, "com.x{RenderThread}=4-6\n").unwrap();
        let mut mtime = -1i64;
        let cfg = load_config(p, &t, &mut mtime).expect("配置应能加载");
        let _ = fs::remove_file(p);
        assert_eq!(cfg.rules.len(), 1);
        assert!(cfg.rules.iter().any(|r| r.thread == "RenderThread"));
    }

    /// 内容指纹：同一次保存的多个事件必须同值（否则每次都重解析），
    /// 内容或拓扑一变必须不同值（否则真实修改被挡在门外）
    /// 热插拔只加版本号；重解析发现版本没应用才重新读拓扑。
    /// 这一跳断了，规则在大簇下线时就永久丢掉了
    #[test]
    fn hotplug_bumps_topo_epoch() {
        let before = TOPO_EPOCH.load(Ordering::Relaxed);
        mark_topo_stale();
        assert_eq!(TOPO_EPOCH.load(Ordering::Relaxed), before + 1);
    }

    #[test]
    fn content_sig_dedupes_only_identical_reloads() {
        let t = topo_of(&[0, 1, 2, 3], &[4, 5, 6], &[7]);
        let p = "/tmp/appopt_sig_a.conf";
        fs::write(p, "com.a=4-6\n").unwrap();
        let a = content_sig(p, &t).unwrap();
        // 同样的内容 + 同样的拓扑：命中，跳过重解析
        assert_eq!(a, content_sig(p, &t).unwrap());

        // 只改一个字符也必须重新解析
        fs::write(p, "com.a=4-6\ncom.b=7\n").unwrap();
        assert_ne!(a, content_sig(p, &t).unwrap());

        // 内容没变但拓扑变了（热插拔换掉了一个簇）：必须重新解析
        fs::write(p, "com.a=4-6\n").unwrap();
        let t2 = topo_of(&[0, 1, 2, 3], &[4, 5], &[6]);
        assert_ne!(a, content_sig(p, &t2).unwrap());
        let _ = fs::remove_file(p);
    }


    /// 3.3.11：日志级别这条链以前只在「读不到内容」的兜底分支里落地，
    /// 正常内容变更（Web 改日志级别就走这条）发布配置时从不碰 log::LEVEL，
    /// 于是界面显示「已切换」、档位没变，回读又把按钮打回原档
    #[test]
    fn apply_runtime_globals_sets_log_level() {
        let t = topo_of(&[0, 1, 2, 3], &[4, 5, 6], &[7]);
        let p = format!("/tmp/appopt_lvl_{}.conf", std::process::id());
        fs::write(&p, "@log.level=dbg\ncom.a=4-6\n").unwrap();
        let mut m: i64 = -1;
        let cfg = load_config(&p, &t, &mut m).expect("带 @log.level 的配置要能解析");
        assert_eq!(cfg.log_level, Some(crate::log::Level::Debug));
        apply_runtime_globals(&cfg);
        assert_eq!(
            crate::log::current(),
            crate::log::Level::Debug,
            "发布配置时必须把解析出的档位推进 log::LEVEL"
        );
        // 复位，别把并行测试的日志一起关掉
        crate::log::set_level(crate::log::Level::Info);
        let _ = fs::remove_file(&p);
    }

    #[test]
    fn full_set_rule_is_not_cross_cluster() {
        // 写 0-7 表示不限制，不代表跨簇意图
        let topo = topo_of(&[0, 1, 2, 3], &[4, 5], &[6, 7]);
        let s = scope_of("full", "com.a=0-7\n", &topo);
        assert_eq!((s.levels, s.rules, s.pkgs), (3, 0, 0));
    }

    /// 线程规则的 cpuset 目录是命中时按合并集合派生的，配置里没有字段存它。
    /// GC 的引用集必须把它算进去，否则「线程规则正在用、此刻恰好空闲」的
    /// 目录会被当成无主回收，下次命中要重建一次
    #[test]
    fn gc_references_cover_thread_rule_dirs() {
        let topo = topo_of(&[0, 1, 2, 3], &[4, 5, 6], &[7]);
        let p = "/tmp/appopt_gc_ref.conf";
        fs::write(p, "com.a {\n  RenderThread=2-5\n  Worker*=4-6\n}\n").unwrap();
        let mut mtime = -1i64;
        let cfg = load_config(p, &topo, &mut mtime).expect("配置应能加载");
        let _ = fs::remove_file(p);

        let r = cfg.referenced_cpuset_dirs();
        assert!(r.contains("2-5"), "单条命中派生目录：{:?}", r);
        assert!(r.contains("4-6"), "单条命中派生目录：{:?}", r);
        assert!(r.contains("2-6"), "两条都命中时的合并目录：{:?}", r);
    }

    #[test]
    fn rule_spanning_two_layers_is_counted() {
        let topo = topo_of(&[0, 1, 2, 3], &[4, 5], &[6, 7]);
        let conf = "com.a {\n  RenderThread=2-5\n}\ncom.b=6-7\n";
        let s = scope_of("span", conf, &topo);
        // 2-5 同时命中 e-core 与 p-core；6-7 只在 hp-core
        assert_eq!((s.levels, s.rules, s.pkgs), (3, 1, 1));
    }

    #[test]
    fn cross_pkgs_dedups_rules_in_same_package() {
        let topo = topo_of(&[0, 1, 2, 3], &[4, 5], &[6, 7]);
        let conf = "com.a {\n  A=2-5\n  B=3-6\n}\n";
        let s = scope_of("dedup", conf, &topo);
        assert_eq!((s.levels, s.rules, s.pkgs), (3, 2, 1));
    }

    /// 同一条线程规则拆成两行时，线程拿到的是并集；逐条统计会把 S7 关掉
    #[test]
    fn same_thread_pattern_rules_merge_before_scope_check() {
        let topo = topo_of(&[0, 1, 2, 3], &[4, 5], &[6, 7]);
        let conf = "com.a {\n  Worker-*=p-core\n  Worker-*=hp-core\n}\n";
        let s = scope_of("merge", conf, &topo);
        // 合并后 4-7 跨 p/hp 两层；rules 仍按原始两条计，便于与总条数对齐
        assert_eq!((s.levels, s.rules, s.pkgs), (3, 2, 1));

        // 不同线程名各自单簇：没有任何线程会同时命中，仍不算跨簇
        let conf = "com.a {\n  Worker-1=p-core\n  Worker-2=hp-core\n}\n";
        let s = scope_of("merge2", conf, &topo);
        assert_eq!((s.levels, s.rules, s.pkgs), (3, 0, 0));
    }

    #[test]
    fn two_cluster_topo_merges_pcore_and_hpcore() {
        // 两簇设备 p-core 与 hp-core 是同一批核，跨它俩没有收益面
        let topo = topo_of(&[0, 1, 2, 3], &[4, 5, 6, 7], &[4, 5, 6, 7]);
        let s = scope_of("two", "com.a {\n  A=p-core,hp-core\n}\n", &topo);
        assert_eq!((s.levels, s.rules, s.pkgs), (2, 0, 0));
    }

    #[test]
    fn degraded_topo_reports_no_scope() {
        // 单簇/降级拓扑下三个语义名同集合，动态分配无意义
        let topo = topo_of(&[0, 1, 2, 3], &[0, 1, 2, 3], &[0, 1, 2, 3]);
        let s = scope_of("degraded", "com.a=0-1\n", &topo);
        assert_eq!((s.levels, s.rules, s.pkgs), (1, 0, 0));
    }

    /// 失败样本必须带行号且封顶：四十多行配置里报「1 行被跳过」等于没说
    #[test]
    fn fail_samples_keep_line_numbers_and_cap_at_five() {
        let mut f = Fails::default();
        f.hit(3, "com.a 4-5", "核集合写法无法识别");
        assert_eq!(f.n, 1);
        assert_eq!(f.lines[0].0, 3);
        assert_eq!(f.lines[0].1, "com.a 4-5");
        assert_eq!(f.lines[0].2, "核集合写法无法识别");
        for no in 4..=20 {
            f.hit(no, "x", "别的原因");
        }
        assert_eq!(f.n, 18);
        assert_eq!(f.lines.len(), MAX_FAIL_SAMPLES);
    }

    /// 截断不能切断 UTF-8：切在半截字符上会让整行日志变成乱码
    #[test]
    fn long_fail_line_is_clipped_on_char_boundary() {
        let s = "规则".repeat(40);
        let c = clip_line(&s);
        assert!(c.ends_with('…'));
        assert!(c.len() <= MAX_FAIL_LINE_BYTES + '…'.len_utf8());
        assert!(!c.contains('\u{FFFD}'));
    }

    /// U8：pin 名单匹配——`*`/无线程名匹配整包，指定线程名只匹配该线程
    #[test]
    fn pin_hit_matches_pkg_and_comm() {
        let mut c = AppConfig::empty();
        assert!(!c.pin_hit("com.x", "RenderThread"), "默认关");
        c.pin = true;
        c.pin_apps = vec![
            ("com.x".to_string(), None),
            ("com.y".to_string(), Some("RenderThread".to_string())),
        ];
        assert!(c.pin_hit("com.x", "anything"), "包名 + 无线程名 = 整包");
        assert!(c.pin_hit("com.y", "RenderThread"));
        assert!(!c.pin_hit("com.y", "main"), "指定线程名只匹配该线程");
        assert!(!c.pin_hit("com.z", "RenderThread"));
        c.pin_apps = vec![("*".to_string(), None)];
        assert!(c.pin_hit("com.z", "main"), "* 匹配所有包");
    }

    fn cfg_of(name: &str, conf: &str) -> AppConfig {
        let path = format!("/tmp/appopt_cfg_{}.conf", name);
        fs::write(&path, conf).unwrap();
        let topo = topo_of(&[0, 1, 2, 3], &[4, 5], &[6, 7]);
        let mut mtime = -1i64;
        load_config(&path, &topo, &mut mtime).expect("配置应能加载")
    }

    #[test]
    fn reload_diff_reports_only_what_changed() {
        let old = cfg_of("rd_old", "com.a=4-5\ncom.a{RenderThread}=6\ncom.b=0-1\n");
        let new = cfg_of("rd_new", "com.a=4-5\ncom.a{RenderThread}=6-7\ncom.c=0-1\n");
        let (added, changed, removed) = rule_diff(&old.rules, &new.rules);
        assert_eq!(added, vec!["com.c all → 0-1".to_string()]);
        assert_eq!(changed.len(), 1);
        assert!(changed[0].contains("com.a RenderThread"), "{changed:?}");
        assert!(changed[0].contains("6 → 6-7"), "{changed:?}");
        assert_eq!(removed, vec!["com.b all（原 0-1）".to_string()]);
        // 没动的规则一条都不该出现
        assert!(
            !added
                .iter()
                .chain(&changed)
                .any(|l| l.contains("com.a all"))
        );
    }

    #[test]
    fn reload_diff_is_empty_for_identical_rules() {
        let a = cfg_of("rd_same1", "com.a=4-5\ncom.a{RenderThread}=6\n");
        let b = cfg_of("rd_same2", "com.a=4-5\ncom.a{RenderThread}=6\n");
        let (added, changed, removed) = rule_diff(&a.rules, &b.rules);
        assert!(added.is_empty() && changed.is_empty() && removed.is_empty());
    }

    /// 子进程名带冒号（`com.x:sub`）是 Android 的正常写法，cmdline 第一段就是它。
    /// 以前启动时逐条警告「不是合法包名，永远匹配不到」，真机上却明明绑上了
    #[test]
    fn subprocess_package_rules_are_applied() {
        let cfg = cfg_of("subproc", "com.a:remote=0-1\ncom.a=4-5\n");
        assert!(cfg.pkgs.contains("com.a:remote"));
        let r = crate::rule_match::thread_affinity("com.a:remote", "binder:1_1", &cfg)
            .expect("子进程规则应命中");
        assert_eq!(r.cpus, set(&[0, 1]));
        // 主进程不能被子进程规则影响
        let main = crate::rule_match::thread_affinity("com.a", "binder:1_1", &cfg).unwrap();
        assert_eq!(main.cpus, set(&[4, 5]));
    }

    #[test]
    fn sched_directive_parses_all_levels() {
        assert_eq!(
            cfg_of("s_off", "@sched=off\ncom.a=0-1\n").sched,
            SchedMode::Off
        );
        assert_eq!(
            cfg_of("s_sh", "@sched=shadow\ncom.a=0-1\n").sched,
            SchedMode::Shadow
        );
        assert_eq!(
            cfg_of("s_on", "@sched=on\ncom.a=0-1\n").sched,
            SchedMode::On
        );
        // 非法值回退 off，但不能牵连规则
        let bad = cfg_of("s_bad", "@sched=turbo\ncom.a=0-1\n");
        assert_eq!(bad.sched, SchedMode::Off);
        assert_eq!(bad.rules.len(), 1);
    }

    /// `@render_guard` 已下线，但用户的配置里可能还留着（当初是从 WebUI 开的）。
    /// 必须吞掉而不是判格式错误，否则功能下线会变成用户配置里的红字
    #[test]
    fn removed_render_guard_directive_is_ignored() {
        let c = cfg_of(
            "rg_legacy",
            "@render_guard=observe\ncom.a {\n  UnityMain=7\n}\n",
        );
        assert_eq!(c.rules.len(), 1, "块里那条线程规则照常解析");
        assert!(c.pkgs.contains("com.a"));
        // 不断言 PARSE_FAILS：它是进程级全局量，测试并行跑时会被其他用例
        // 改写。这里要证明的是「该行没有吃掉后面的规则」，规则数已经足够
    }

    /// 补组默认开（修接管语义），`@group=mask` 是逃生口。
    /// 三种情况都要明确：默认、显式关、非法值
    #[test]
    fn group_own_defaults_on_and_can_fall_back() {
        let base = cfg_of("gt_def", "com.a=0-1\n");
        assert!(base.group_own, "不写 @group 必须默认补组");
        let mask = cfg_of("gt_mask", "@group=mask\ncom.a=0-1\n");
        assert!(!mask.group_own, "@group=mask 必须退回只写掩码");
        assert_eq!(mask.rules.len(), 1, "指令不能吞掉规则");
        assert_ne!(base.policy_sig, mask.policy_sig, "开关变化要触发重扫");

        // 非法值按默认处理，不牵连规则
        let bad = cfg_of("gt_bad", "@group=maybe\ncom.a=0-1\n");
        assert!(bad.group_own);
        assert_eq!(bad.rules.len(), 1);
    }

    #[test]
    fn screen_directive_defaults_off_and_tracks_sig() {
        let base = cfg_of("sc_off", "com.a=0-1\n");
        assert!(!base.screen_relax, "不写 @screen 必须保持关");
        let relax = cfg_of("sc_relax", "@screen=relax\ncom.a=0-1\n");
        assert!(relax.screen_relax);
        assert_eq!(relax.rules.len(), 1, "指令不能吞掉规则");
        // 只改这一行也必须换指纹，否则主循环不会立即按新节奏排复查
        assert_ne!(base.policy_sig, relax.policy_sig);

        // 非法值不生效、不牵连规则
        let bad = cfg_of("sc_bad", "@screen=dim\ncom.a=0-1\n");
        assert!(!bad.screen_relax);
        assert_eq!(bad.rules.len(), 1);
    }

    #[test]
    fn rt_directive_parses_auto_and_names() {
        assert!(cfg_of("r_off", "@rt=off\ncom.a=0-1\n").rt.is_off());
        let auto = cfg_of("r_auto", "@rt=auto\ncom.a=0-1\n");
        assert_eq!(auto.rt.scope, RtScope::Global);
        assert_eq!(auto.rt.global, RtMatch::Auto);
        // 旧写法 @rt=名字列表 等价于 global + names
        let named = cfg_of("r_names", "@rt=RenderThread,RHI*\ncom.a=0-1\n");
        assert_eq!(named.rt.scope, RtScope::Global);
        match named.rt.global {
            RtMatch::Names(v) => {
                assert_eq!(v, vec!["RenderThread".to_string(), "RHI*".to_string()])
            }
            other => panic!("期望名字列表，得到 {:?}", other),
        }
    }

    /// 指令行必须和规则行一样剥注释。不剥的话 `@rt=off  # 先关掉` 的值不命中
    /// "off"，落到「rt = 名字列表」的兜底分支，RT 从关变成全线开启，
    /// 而且 `fails` 计数为 0——用户看不到任何异常
    #[test]
    fn at_directive_strips_trailing_comment() {
        let off = cfg_of("at_off", "@rt=off  # 先关掉，等验证完再开\ncom.a=0-1\n");
        assert!(off.rt.is_off(), "带注释的 off 必须仍是 off");
        let off2 = cfg_of("at_off2", "@rt=off // 先关掉\ncom.a=0-1\n");
        assert!(off2.rt.is_off());

        // 同根因的其它表现：`@group=mask` 被注释带成「接管」，语义正好反过来
        let g = cfg_of("at_group", "@group=mask  # 退回 2.6.1\ncom.a=0-1\n");
        assert!(!g.group_own, "带注释的 mask 不能反转成接管组");

        let b = cfg_of("at_bl", "@blacklist=com.b  # IM\ncom.a=0-1\n");
        assert_eq!(b.blacklist.len(), 1, "注释不能被当成第二个包名");
        assert!(b.blacklist.contains("com.b"));
    }

    /// README 文档化的单行块写法 `pkg { thread=cpus }` 必须能解析
    #[test]
    fn single_line_block_is_accepted() {
        let cfg = cfg_of("sl_block", "com.a { UnityMain=hp-core }\n");
        assert_eq!(cfg.rules.len(), 1);
        assert_eq!(cfg.rules[0].pkg, "com.a");
        assert_eq!(cfg.rules[0].thread, "UnityMain");
        assert_eq!(cfg.rules[0].cpus.to_range_string(), "6-7");

        // 不带空格也得能过
        let tight = cfg_of("sl_tight", "com.b{UnityMain=4-5}\n");
        assert_eq!(tight.rules.len(), 1);
        assert_eq!(tight.rules[0].cpus.to_range_string(), "4-5");

        // 未闭合：不能退化成一条叫 `com.c{UnityMain` 的垃圾规则
        let bad = cfg_of("sl_bad", "com.c{UnityMain=4-5\n");
        assert!(
            bad.rules.iter().all(|r| !r.pkg.contains('{')),
            "带 `{{` 的包名必须判成格式错误"
        );
    }

    /// 内核 comm 最长 15 字节（TASK_COMM_LEN 16 含结尾 NUL），这个上限在核里，
    /// 加宽不了。超长字面量的前 15 字节就是该线程真实的 comm，所以按 15 字节
    /// 截断后继续生效——直接丢弃会让用户以为规则写错了
    #[test]
    fn overlong_thread_name_is_truncated_not_dropped() {
        let long = cfg_of("thr_long", "com.a{VeryLongThreadName16=4-5\n");
        assert_eq!(long.rules.len(), 1, "超长线程名应按 15 字节截断后生效");
        assert_eq!(long.rules[0].thread, "VeryLongThreadN");
        assert_eq!(
            long.rules[0].cpus.to_range_string(),
            "4-5",
            "截断只改名字，核集合不受影响"
        );

        // 通配符可以吃空串，长 pattern 原样保留、不截断
        let glob = cfg_of("thr_glob", "com.a{VeryLongThreadNam*=4-5\n");
        assert_eq!(glob.rules.len(), 1);
        assert_eq!(glob.rules[0].thread, "VeryLongThreadNam*");

        // 花括号里写包名不是误写：安卓主线程 comm 就是进程名，通常与包名
        // 相同。这条规则只绑主线程，不能当成包级规则，也不能判错
        let mut rules = Vec::new();
        let r = add_rule(
            &mut rules,
            &topo_of(&[0, 1, 2, 3, 4, 5, 6, 7], &[0, 1, 2, 3], &[4, 5, 6]),
            "com.tencent.mm",
            "com.tencent.mm",
            "p-core",
        );
        match r {
            Ok(None) => {}
            _ => panic!("括号里写包名是合法的主线程规则"),
        }
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].thread, "com.tencent.mm");
        assert_eq!(rules[0].pkg, "com.tencent.mm");

        // 超过 15 字节的包名同理：主线程 comm 也被截断，截断后才是真名
        let mut long = Vec::new();
        let r = add_rule(
            &mut long,
            &topo_of(&[0, 1, 2, 3, 4, 5, 6, 7], &[0, 1, 2, 3], &[4, 5, 6]),
            "com.tencent.mf.uam",
            "com.tencent.mf.uam",
            "p-core",
        );
        assert!(matches!(r, Ok(Some(_))), "超长的主线程名同样走截断");
        assert_eq!(long[0].thread, "com.tencent.mf.");
    }

    /// 截断要沿字符边界走：6 个汉字 18 字节，不能截出半个字
    #[test]
    fn comm_prefix_never_splits_a_char() {
        assert_eq!(comm_prefix("线程名字测试用例"), "线程名字测");
        assert_eq!(comm_prefix("abc"), "abc");
        assert_eq!(comm_prefix(""), "");
    }

    /// 截断必须回传给调用方：日志和 Web 都要用它说明「实际匹配的是哪个名字」
    #[test]
    fn truncation_is_reported_back() {
        let mut rules = Vec::new();
        let r = add_rule(
            &mut rules,
            &topo_of(&[0, 1, 2, 3, 4, 5, 6, 7], &[], &[]),
            "com.a",
            "UnityGfxDeviceW10",
            "4-5",
        );
        match r {
            Ok(Some(note)) => {
                assert!(note.contains("17 字节"), "提示要给出原始长度：{note}");
                assert!(
                    note.contains("已按 `UnityGfxDeviceW` 生效"),
                    "提示要给出实际匹配的名字：{note}"
                );
            }
            _ => panic!("超长线程名应截断并返回提示"),
        }
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].thread, "UnityGfxDeviceW");
    }

    /// 目标核全离线被跳过的规则不能算「格式无效」：用户会去改一条本来就
    /// 写对的规则，而真正的原因是大簇被下电
    #[test]
    fn offline_only_rule_is_not_a_format_error() {
        let topo = topo_of(&[0, 1, 2, 3], &[], &[]);
        let mut fails = Fails::default();
        let mut offline = 0usize;
        let mut samples = Vec::new();
        let mut rules = Vec::new();

        match add_rule(&mut rules, &topo, "com.a", "", "4-7") {
            Err(why) => note_rule_fail(&mut fails, &mut offline, &mut samples, 3, "com.a=4-7", why),
            Ok(_) => panic!("4-7 全不在线，不该加进去"),
        }
        assert_eq!(offline, 1, "4-7 全离线应单独计数");
        assert_eq!(fails.n, 0, "这不是格式错误");
        assert!(samples[0].contains("4-7"), "离线样本要能指到具体那一行");

        // 语法坏掉的仍然走格式错误，而且原因要写清楚是核集合写法
        match add_rule(&mut rules, &topo, "com.a", "", "abc") {
            Err(why) => note_rule_fail(&mut fails, &mut offline, &mut samples, 4, "com.a=abc", why),
            Ok(_) => panic!("abc 不是核集合"),
        }
        assert_eq!(fails.n, 1);
        assert_eq!(offline, 1);
        assert!(
            fails.lines[0].2.contains("核集合"),
            "原因要能告诉用户改哪里：{:?}",
            fails.lines[0].2
        );
    }

    /// 每条格式错误都要带一句能照着改的原因。只给行号 + 原文时，
    /// 真机日志里那条 `pkg{}=e-core` 用户根本看不出是「花括号里空了」。
    ///
    /// 直接调 `add_rule` 而不走整份解析：`PARSE_FAIL_LINES` 是全局，
    /// 并行跑的其它解析用例会把样本覆盖掉
    #[test]
    fn every_rule_rejection_carries_a_reason() {
        let topo = topo_of(&[0, 1, 2, 3, 4, 5, 6, 7], &[0, 1, 2, 3], &[4, 5, 6]);
        let cases = [
            ("com.a", "", "abc", "核集合"),
            ("com.a", "a\tb", "4-5", "控制字符"),
            ("com.a{}", "", "4-5", "里是空的"),
            (&"c".repeat(128), "", "4-5", "127"),
        ];
        for (pkg, thread, spec, want) in cases {
            let mut rules = Vec::new();
            let err = match add_rule(&mut rules, &topo, pkg, thread, spec) {
                Ok(_) => panic!("`{pkg}` 应被拒"),
                Err(e) => e,
            };
            let why = match err {
                RuleReject::Bad(w) => w,
                RuleReject::Unavailable(w) => Cow::Borrowed(w),
            };
            assert!(why.contains(want), "`{pkg}` 的原因没说到「{want}」：{why}");
            assert!(rules.is_empty());
        }

        // 空块与多余 `}` 由 parse_outer 判，原因同样要跟着行返回
        assert!(matches!(
            parse_outer("com.a{}"),
            OuterLine::Junk(w) if w.contains("空块")
        ));
        assert!(matches!(
            parse_outer("}"),
            OuterLine::Junk(w) if w.contains("多余")
        ));
    }

    /// λmod 的三档范围与分应用名单
    #[test]
    fn lambda_scope_parses_and_defaults_off() {
        // 默认 off：不写任何指令时一个包都不放开
        let d = cfg_of("l_def", "com.a=0-1\n");
        assert!(d.lambda.is_off());
        assert!(!d.lambda.enabled("com.a"));

        // 旧写法兼容：apply / on 等同 global
        let g = cfg_of("l_apply", "@lambda=apply\ncom.a=0-1\n");
        assert_eq!(g.lambda.scope, LambdaScope::Global);
        assert!(g.lambda.enabled("com.a"));
        assert!(g.lambda.enabled("com.never"));
        // shadow 等同 off
        let sh = cfg_of("l_shadow", "@lambda=shadow\ncom.a=0-1\n");
        assert!(sh.lambda.is_off());

        // per_app：多行名单累加，未列出的包不生效
        let p = cfg_of(
            "l_per",
            "@lambda=per_app\n@lambda.app=com.a,com.b\n@lambda.app=com.c\ncom.a=0-1\n",
        );
        assert_eq!(p.lambda.scope, LambdaScope::PerApp);
        assert!(p.lambda.enabled("com.a"));
        assert!(p.lambda.enabled("com.c"));
        assert!(!p.lambda.enabled("com.d"));
        // 名单里的包即使没有规则也算「启用」：规则后加时不必再勾一次
        assert!(p.lambda.enabled("com.b"));
    }

    #[test]
    fn rt_per_app_parses_entries() {
        let cfg = cfg_of(
            "r_perapp",
            "@rt=per_app\n@rt.max=1\n@rt.app=com.a auto 2\n@rt.app=com.b names:RenderThread,RHI* 1\n@rt.app=com.c off\n@rt.app=com.d\ncom.a=0-1\n",
        );
        assert_eq!(cfg.rt.scope, RtScope::PerApp);
        assert_eq!(cfg.rt.apps.len(), 4);
        let a = &cfg.rt.apps["com.a"];
        assert!(a.enabled);
        assert_eq!(a.mode, RtMatch::Auto);
        assert_eq!(a.max_threads, 2);
        let b = &cfg.rt.apps["com.b"];
        assert_eq!(
            b.mode,
            RtMatch::Names(vec!["RenderThread".to_string(), "RHI*".to_string()])
        );
        assert_eq!(b.max_threads, 1);
        assert!(!cfg.rt.apps["com.c"].enabled);
        // 省略模式按 auto，省略上限取 @rt.max
        let d = &cfg.rt.apps["com.d"];
        assert!(d.enabled);
        assert_eq!(d.mode, RtMatch::Auto);
        assert_eq!(d.max_threads, 1);
    }

    #[test]
    fn rt_app_entry_is_order_independent_of_max() {
        // @rt.max 写在条目之后，缺省上限仍应取 4
        let cfg = cfg_of(
            "r_order",
            "@rt=per_app\n@rt.app=com.a\n@rt.max=4\ncom.a=0-1\n",
        );
        assert_eq!(cfg.rt.apps["com.a"].max_threads, 4);
    }

    #[test]
    fn rt_disabled_entry_keeps_mode() {
        // 关闭时保留模式，再打开不必重填
        let cfg = cfg_of(
            "r_keep",
            "@rt=per_app\n@rt.app=com.a off names:RenderThread,RHI* 3\ncom.a=0-1\n",
        );
        let a = &cfg.rt.apps["com.a"];
        assert!(!a.enabled);
        assert_eq!(
            a.mode,
            RtMatch::Names(vec!["RenderThread".to_string(), "RHI*".to_string()])
        );
        assert_eq!(a.max_threads, 3);
        assert!(cfg.rt.policy("com.a").is_none());
    }

    #[test]
    fn rt_bad_entry_counts_as_failure() {
        let cfg = cfg_of("r_bad", "@rt=per_app\n@rt.app=com.a turbo\ncom.a=0-1\n");
        assert!(cfg.rt.apps.is_empty());
    }

    #[test]
    fn needs_comm_follows_consumers() {
        // 测试拓扑：e=0-3、p=4-5、hp=6-7。3-4 横跨 e 与 p
        let plain = cfg_of("comm_plain", "com.a=0-1\n");
        assert!(!plain.needs_comm("com.a"));

        // 线程规则：必须读
        let thread = cfg_of("comm_thread", "com.a {\n  RenderThread=0-1\n}\n");
        assert!(thread.needs_comm("com.a"));

        // S7 开启且规则跨簇：必须读，否则判不出角色
        let sched = cfg_of("comm_sched", "@sched=on\ncom.a=3-4\n");
        assert!(sched.needs_comm("com.a"));
        // 关掉 S7 后不再有理由读
        let off = cfg_of("comm_sched_off", "@sched=off\ncom.a=3-4\n");
        assert!(!off.needs_comm("com.a"));
        // 单簇规则即使开了 S7 也不需要线程名
        let single = cfg_of("comm_single", "@sched=on\ncom.a=0-1\n");
        assert!(!single.needs_comm("com.a"));

        // RT 需要线程名做角色/名字匹配
        let rt = cfg_of("comm_rt", "@rt=auto\ncom.a=0-1\n");
        assert!(rt.needs_comm("com.a"));
        // per_app 只影响列表里的包
        let per = cfg_of(
            "comm_rt_per",
            "@rt=per_app\n@rt.app=com.b\ncom.a=0-1\ncom.b=0-1\n",
        );
        assert!(!per.needs_comm("com.a"));
        assert!(per.needs_comm("com.b"));
    }

    #[test]
    fn policy_sig_covers_sched_and_rt() {
        let base = cfg_of("sig_base", "com.a=0-1\n");
        let s = cfg_of("sig_sched", "@sched=shadow\ncom.a=0-1\n");
        let r = cfg_of("sig_rt", "@rt=auto\ncom.a=0-1\n");
        // 不纳入 policy_sig 的话，改配置不会触发重建，on -> off 无法回滚
        assert_ne!(base.policy_sig, s.policy_sig);
        assert_ne!(base.policy_sig, r.policy_sig);
        // 名字列表是 OR 语义，顺序不影响
        let n1 = cfg_of("sig_n1", "@rt=A,B\ncom.a=0-1\n");
        let n2 = cfg_of("sig_n2", "@rt=B,A\ncom.a=0-1\n");
        assert_eq!(n1.policy_sig, n2.policy_sig);
        // 分应用开关、上限、时间片都要触发重建
        let p1 = cfg_of("sig_p1", "@rt=per_app\n@rt.app=com.a on\ncom.a=0-1\n");
        let p2 = cfg_of("sig_p2", "@rt=per_app\n@rt.app=com.a off\ncom.a=0-1\n");
        let p3 = cfg_of("sig_p3", "@rt=per_app\n@rt.app=com.a on 3\ncom.a=0-1\n");
        let t = cfg_of("sig_t", "@rt=global\n@rt.timeslice=5\ncom.a=0-1\n");
        let g = cfg_of("sig_g", "@rt=global\ncom.a=0-1\n");
        assert_ne!(p1.policy_sig, p2.policy_sig);
        assert_ne!(p1.policy_sig, p3.policy_sig);
        assert_ne!(g.policy_sig, t.policy_sig);
    }

    /// 名单既接受逗号也接受空白。只认逗号时，`@blacklist=com.a com.b`
    /// 会被当成一个名为 `com.a com.b` 的包——名单失效没有任何提示，
    /// 用户只会觉得开关坏了
    #[test]
    fn name_lists_accept_space_and_comma() {
        let c = cfg_of("bl_space", "@blacklist=com.a com.b,com.c\ncom.x=0-1\n");
        assert!(c.is_blacklisted("com.a"));
        assert!(c.is_blacklisted("com.b"));
        assert!(c.is_blacklisted("com.c"));
        assert!(!c.is_blacklisted("com.a com.b"));

        let e = cfg_of("ex_space", "@exempt=com.a\tcom.b\ncom.x=0-1\n");
        assert!(e.is_exempt("com.a"));
        assert!(e.is_exempt("com.b"));
        assert!(!e.is_exempt("com.c"));
    }

    /// 仓库自带的默认规则必须能完整解析：这是新装用户看到的第一个配置，
    /// 写坏了只会在真机上表现成「模块没反应」，本地没人会去点开看。
    /// 同时钉住游戏包级兜底指向 p-core——真机上「小核挤满、中核空转」
    /// 的修法就在这里，改回去要有测试拦一下
    #[test]
    fn bundled_default_rules_parse() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../module/applist.conf");
        let t = topo_of(&[0, 1, 2, 3], &[4, 5, 6], &[7]);
        let mut mtime = -1i64;
        let cfg = load_config(path, &t, &mut mtime).expect("默认规则应能加载");
        assert!(
            cfg.rules.len() >= 40,
            "规则条数明显偏少：{}",
            cfg.rules.len()
        );
        for pkg in [
            "com.tencent.tmgp.sgame",
            "com.tencent.tmgp.pubgmhd",
            "com.miHoYo.Yuanshen",
            "com.netease.dwrg",
            "com.tencent.jkchess",
        ] {
            let got = crate::rule_match::thread_affinity(pkg, "", &cfg)
                .unwrap_or_else(|| panic!("{pkg} 应命中包级规则"));
            assert_eq!(
                got.cpus,
                set(&[4, 5, 6]),
                "{pkg} 包级兜底应落在 p-core（4-6），实得 {}",
                got.cpus.to_range_string()
            );
        }
        // 微信仍走跨簇：IM 场景下轻线程下放小核是省电的，不该跟着游戏一起改
        let mm = crate::rule_match::thread_affinity("com.tencent.mm", "", &cfg).unwrap();
        assert_eq!(mm.cpus, set(&[0, 1, 2, 3, 4, 5, 6]));
    }

    /// 名单解析的长度上限必须按「这条名单装的是什么」来定。
    /// 以前统一用线程名的 32 字节，长度 32-127 的合法包名被静默丢弃，
    /// 黑名单少一项没有任何提示
    #[test]
    fn name_list_limit_depends_on_kind() {
        let pkg32 = "com.".to_string() + &"a".repeat(28); // 恰好 32 字节
        assert_eq!(pkg32.len(), 32);
        let pkg127 = "p".repeat(127);
        let pkg128 = "p".repeat(128);
        let thr31 = "t".repeat(31);
        let thr32 = "t".repeat(32);

        // 包名：32 与 127 都要留下，128 才超限
        assert!(split_names(&pkg32, MAX_PKG_LEN).is_some());
        assert!(split_names(&pkg127, MAX_PKG_LEN).is_some());
        assert!(split_names(&pkg128, MAX_PKG_LEN).is_none());

        // 线程名：31 通过，32 超限
        assert!(split_names(&thr31, MAX_THREAD_LEN).is_some());
        assert!(split_names(&thr32, MAX_THREAD_LEN).is_none());

        // 混合名单不能因为长包名把整行吞掉，也不能把短名字一起丢
        let mixed = split_names(&format!("com.short,{pkg32}"), MAX_PKG_LEN).unwrap();
        assert_eq!(mixed.len(), 2, "混合名单必须两项都在：{:?}", mixed);
    }
    #[test]
    fn config_epoch_rejects_stale_publish() {
        let cell = AtomicU64::new(7);
        assert!(try_bump(&cell, 7), "同代第一次抢必须成功");
        assert_eq!(cell.load(Ordering::Acquire), 8);
        assert!(!try_bump(&cell, 7), "同一代第二次抢必须失败：旧解析不能盖新配置");
        assert!(try_bump(&cell, 8), "新一代必须能发布");
    }

}
