use std::ffi::CString;

use crate::MAX_THREAD_LEN;
use crate::apply_affinity::{pkg_owned, read_cmdline};
use crate::config::{AppConfig, MatchSpecificity};
use crate::cpuset::CpuSet;

/// 线程亲和性计算结果
pub struct AffinityResult<'a> {
    pub cpus: CpuSet,
    pub cpuset_dir: String,
    pub is_thread_rule: bool,
    /// 命中的最高档位。无命中、或只命中包级规则时为 `PackageFallback`
    pub spec: MatchSpecificity,
    /// 该档位命中了几条规则。>1 说明发生了同档 OR 合并，日志要写明
    pub hits: usize,
    /// 命中的最高档里第一条规则的原 pattern，仅用于日志。
    /// 指向 `cfg.rules`，不额外分配
    pub hit_pattern: Option<&'a str>,
    /// `@unmatched=all` 兜出来的「没规则、放开全核」。这类线程没有归属诉求，
    /// 迁组只会和系统反复对攻，所以只写掩码
    pub unmatched: bool,
}

/// 线程规则匹配：先取最高具体度，再在**同档内**取并集。
///
/// 旧实现把所有命中规则无条件 OR。冲突配置下（`RenderThread=6-7` 与
/// `Render*=0-3`）会得到 0-7——谁都没写过的集合，而且还把用户明确指定
/// 的 6-7 稀释掉了。分档之后：
/// - 精确命中就只认精确规则；
/// - 只有同档多条规则才合并，这是用户已经依赖的语义，不能动；
/// - 全部不命中才落到包级兜底。
pub fn thread_affinity<'a>(
    pkg: &str,
    thread: &str,
    cfg: &'a AppConfig,
) -> Option<AffinityResult<'a>> {
    let pkg_rules = cfg.rule_index.get(pkg)?;

    let mut cpus = CpuSet::new();
    let mut cpuset_dir = String::new();
    let mut best: Option<MatchSpecificity> = None;
    let mut hits = 0usize;
    let mut hit_pattern: Option<&str> = None;

    if !thread.is_empty() {
        // 只遍历该包的线程规则，不再线性扫描全部规则
        for &i in &pkg_rules.thread_rules {
            let rule = &cfg.rules[i];
            if !fnmatch_c(&rule.thread_pattern, thread) {
                continue;
            }
            match best {
                // 更具体的档位出现：丢掉低档已经累积的集合，重新开始
                Some(b) if rule.spec > b => {
                    cpus = rule.cpus;
                    best = Some(rule.spec);
                    hits = 1;
                    hit_pattern = Some(&rule.thread);
                }
                Some(b) if rule.spec == b => {
                    cpus.or(&rule.cpus);
                    hits += 1;
                }
                Some(_) => {}
                None => {
                    cpus = rule.cpus;
                    best = Some(rule.spec);
                    hits = 1;
                    hit_pattern = Some(&rule.thread);
                }
            }
        }
        // 目录名按合并后的 CPU 集合派生，保证与亲和性一致；
        // 真正建目录由执行层负责，决策路径不产生文件系统副作用
        if best.is_some() && cfg.topo.cpuset_enabled {
            cpuset_dir = cpus.to_range_string();
        }
    }

    let matched = best.is_some();
    if !matched {
        // 包级规则：**后写的覆盖前面的**，只取最后一条有效规则。
        //
        // 旧实现是全部 or 起来。并集看着「都能生效」，实际是把用户后来的
        // 窄化作废：先写 `com.a=0-7` 再补一条 `com.a=0-3`（想收窄到小核），
        // 得到的是 0-7——第二条等于没写，且没有任何提示能让人看出这一点。
        // 覆盖语义与配置文件「后写优先」的通用直觉一致，也让「删掉多余的那
        // 几条」这条建议真的能改变行为。
        //
        // 从后往前找第一条核集合非空的规则：最后一条若因为核全离线被解析
        // 成空集合，退回上一条仍然有效，比直接放空更接近用户意图
        if let Some(rule) = crate::config::effective_pkg_rule(&cfg.rules, &pkg_rules.pkg_rules) {
            cpus = rule.cpus;
            cpuset_dir = rule.cpuset_dir.clone();
            // 生效的只有一条，不再记「同档多条取并集」
            hits = 1;
        }
    }
    let spec = best.unwrap_or(MatchSpecificity::PackageFallback);

    if cpus.count() == 0 {
        // 包内存在线程规则但本线程未命中，且无包级规则：
        // keep 保持原亲和性不干预，all 沿用旧行为设为全部核心
        if cfg.has_thread_rules.contains(pkg) && cfg.unmatched_all {
            return Some(AffinityResult {
                cpus: cfg.topo.present_cpus,
                cpuset_dir: String::new(),
                is_thread_rule: false,
                spec: MatchSpecificity::PackageFallback,
                hits: 0,
                hit_pattern: None,
                unmatched: true,
            });
        }
        None
    } else {
        Some(AffinityResult {
            cpus,
            cpuset_dir,
            is_thread_rule: matched,
            spec,
            hits,
            hit_pattern,
            unmatched: false,
        })
    }
}

/// 单条 pattern 是否命中某个线程名。供 Auto Assign 判断「这条线程是否
/// 已被某条规则覆盖」——只比字符串相等会漏掉 `Render*` 这类通配规则，
/// 于是界面一直建议一个用户其实早就配过的线程
pub fn pattern_hits(pattern: &str, name: &str) -> bool {
    match CString::new(pattern) {
        Ok(p) => fnmatch_c(&p, name),
        Err(_) => false,
    }
}

/// POSIX fnmatch 封装，需预转换为 CString
fn fnmatch_c(pattern: &CString, string: &str) -> bool {
    if string.len() >= MAX_THREAD_LEN {
        return false;
    }
    let mut buf = [0u8; MAX_THREAD_LEN];
    buf[..string.len()].copy_from_slice(string.as_bytes());
    unsafe {
        libc::fnmatch(
            pattern.as_ptr(),
            buf.as_ptr() as *const _,
            libc::FNM_NOESCAPE,
        ) == 0
    }
}

/// 通过内核 comm 匹配配置包名
pub fn comm_to_pkg(pid: i32, comm: &str, cfg: &AppConfig) -> Option<String> {
    if cfg.pkgs.contains(comm) {
        return Some(comm.to_string());
    }
    // comm 不到 15 字节说明未被截断，精确匹配未命中即无候选
    if comm.len() < 15 {
        return None;
    }
    let key: [u8; 15] = comm.as_bytes()[..15].try_into().ok()?;
    if !cfg.trunc_keys.contains(&key) {
        return None;
    }
    // 键只表示“某包名的前/后 15 字节与之相同”，仍需 cmdline 确认是本进程，
    // 再用目录属主确认这个包名不是自己改出来的
    read_cmdline(pid).filter(|name| cfg.pkgs.contains(name) && pkg_owned(pid, name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpuset::init_cpu_topo;

    /// 每个用例独占配置文件，避免并行测试互相覆盖
    fn cfg_with(name: &str, conf: &str) -> AppConfig {
        let p = format!("/tmp/appopt_test_{}.conf", name);
        std::fs::write(&p, conf).unwrap();
        let topo = init_cpu_topo();
        let mut m = -1i64;
        crate::config::load_config(&p, &topo, &mut m).unwrap()
    }

    #[test]
    fn exact_match_wins() {
        let cfg = cfg_with("exact", "com.test.applications=0-1\n");
        assert_eq!(
            comm_to_pkg(1, "com.test.applications", &cfg).as_deref(),
            Some("com.test.applications")
        );
    }

    #[test]
    fn short_comm_without_truncation_returns_none() {
        let cfg = cfg_with("short", "com.test.applications=0-1\n");
        // 不到 15 字节说明 comm 未被截断，精确未命中即无候选，不读 cmdline
        assert_eq!(comm_to_pkg(1, "workerthread-01", &cfg), None);
    }

    #[test]
    fn truncated_key_miss_returns_none() {
        let cfg = cfg_with("miss", "com.test.applications=0-1\n");
        let cfg2 = cfg_with("miss2", "com.tencent.tmgp.sgame=0-1\n");
        // 21 字节包名：前缀 15 与后缀 15 各一键
        assert_eq!(cfg.trunc_keys.len(), 2);
        // 15 字节但既非任何包名前缀也非后缀
        assert_eq!(comm_to_pkg(1, "com.other.applic", &cfg), None);
        // 前缀键与后缀键都要建
        assert!(cfg2.trunc_keys.contains(b"cent.tmgp.sgame"));
        assert!(cfg2.trunc_keys.contains(b"com.tencent.tmg"));
    }

    #[test]
    fn truncated_key_hit_still_verified_by_cmdline() {
        let cfg = cfg_with("verify", "com.test.applications=0-1\n");
        // 键命中，但 pid 1 的 cmdline 不是目标包，必须被否决
        assert_eq!(comm_to_pkg(1, "com.test.applic", &cfg), None);
    }

    /// 在 CI 上也要能读到自己进程的 cmdline：能读到说明 /proc 的读取
    /// 通道没问题，那条被 ignore 的用例失败只可能是「执行临时文件」这一环
    #[test]
    fn read_cmdline_sees_self() {
        let name = crate::apply_affinity::read_cmdline(std::process::id() as i32)
            .expect("读不到自己的 cmdline");
        assert!(!name.is_empty());
        assert!(!name.contains('/'), "cmdline 应已取到 basename：{}", name);
    }

    /// 截断键命中后必须用 cmdline 确认真身。
    ///
    /// 这条要真的执行 `/tmp` 下的临时可执行文件。CI 的 runner 上进程一起来
    /// 就以 1 退出（临时目录的执行限制），拿不到 cmdline，所以标 ignore：
    /// 本地与真机跑 `cargo test -- --ignored` 验证。「命中但被 cmdline 否决」
    /// 那条（`truncated_key_hit_still_verified_by_cmdline`）在 CI 里一直跑
    #[test]
    #[ignore = "需要能执行临时文件的环境，CI runner 上进程秒退"]
    fn truncated_key_hit_real_process() {
        let cfg = cfg_with("real", "com.test.applications=0-1\n");
        let bin = "/tmp/com.test.applications";
        std::fs::copy("/bin/sleep", bin).expect("复制测试进程失败");
        let mut child = std::process::Command::new(bin)
            .arg("30")
            .spawn()
            .expect("启动测试进程失败");
        std::thread::sleep(std::time::Duration::from_millis(300));
        // comm 为首 15 字节，cmdline 可确认真实包名
        let pid = child.id() as i32;
        let got = comm_to_pkg(pid, "com.test.applic", &cfg);
        if got.is_none() {
            // 这条在本地一直过、CI 上挂过两次。失败时把判据摊开，省得下次
            // 只看到 None 又去猜：是进程已经没了、cmdline 读不到、
            // 属主校验拦了，还是配置里根本没这个包
            let alive = child.try_wait().ok().flatten();
            eprintln!(
                "诊断 pid={} 已退出={:?} comm={:?} cmdline={:?} uid={:?} pkgs={:?}",
                pid,
                alive,
                crate::apply_affinity::tid_comm(pid),
                crate::apply_affinity::read_cmdline(pid),
                crate::apply_affinity::proc_uid(pid),
                cfg.pkgs
            );
        }
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(got.as_deref(), Some("com.test.applications"));
    }

    #[test]
    fn unmatched_thread_keeps_affinity_by_default() {
        let cfg = cfg_with("keep", "com.test.game {\n  RenderThread=0-1\n}\n");
        // 未命中任何线程规则，包内也没有包级规则：默认 keep 不返回任何目标
        assert!(thread_affinity("com.test.game", "Worker-9", &cfg).is_none());
        assert!(!cfg.unmatched_all);
    }

    #[test]
    fn unmatched_all_directive_restores_old_behavior() {
        let cfg = cfg_with(
            "all",
            "@unmatched=all\ncom.test.game {\n  RenderThread=0-1\n}\n",
        );
        let got = thread_affinity("com.test.game", "Worker-9", &cfg).expect("all 应返回全部核心");
        assert!(cfg.unmatched_all);
        assert_eq!(got.cpus, cfg.topo.present_cpus);
        assert!(!got.is_thread_rule);
    }

    #[test]
    fn unknown_directive_does_not_drop_rules() {
        // PARSE_FAILS 是进程级全局量，并行测试下不可断言，这里只校验规则仍能加载
        let cfg = cfg_with("baddir", "@unknown=1\ncom.test.game=0-1\n");
        assert_eq!(cfg.rules.len(), 1);
        assert!(!cfg.unmatched_all);
    }

    #[test]
    fn rule_index_limits_rules_to_same_pkg() {
        let cfg = cfg_with(
            "index",
            "com.a {\n  RenderThread=0-1\n}\ncom.b {\n  RenderThread=2-3\n}\n",
        );
        let a = thread_affinity("com.a", "RenderThread", &cfg).unwrap();
        assert_eq!(a.cpus.to_range_string(), "0-1");
        let b = thread_affinity("com.b", "RenderThread", &cfg).unwrap();
        assert_eq!(b.cpus.to_range_string(), "2-3");
        assert_eq!(cfg.rule_index["com.a"].thread_rules.len(), 1);
        assert_eq!(cfg.rule_index["com.a"].pkg_rules.len(), 0);
    }

    #[test]
    fn pkg_signature_ignores_rule_order_but_detects_changes() {
        let cfg1 = cfg_with("sig1", "com.a {\n  A=0-1\n  B=2-3\n}\n");
        let cfg2 = cfg_with("sig2", "com.a {\n  B=2-3\n  A=0-1\n}\n");
        // 0-3 而不是 2-4：4 核机器上 4 会被裁掉，归一化后与 2-3 相同，
        // 这条「签名能感知变化」的断言就永远不成立
        let cfg3 = cfg_with("sig3", "com.a {\n  A=0-1\n  B=0-3\n}\n");
        assert_eq!(cfg1.pkg_sig["com.a"], cfg2.pkg_sig["com.a"]);
        assert_ne!(cfg1.pkg_sig["com.a"], cfg3.pkg_sig["com.a"]);
    }

    /// 包级规则多条时**后写覆盖前写**：最后一条是用户最终的意思。
    /// 旧实现取并集，先写 `0-7` 再补 `0-3` 得到的仍是 `0-7`，第二条静默失效
    #[test]
    fn pkg_rules_last_one_wins() {
        let cfg = cfg_with("pkgorder", "com.test.game=0-7\ncom.test.game=0-3\n");
        let got = thread_affinity("com.test.game", "Worker-1", &cfg).unwrap();
        assert_eq!(got.cpus.to_range_string(), "0-3");
        assert_eq!(got.hits, 1, "只有一条生效，不该记成同档并集");

        // 反过来写：后一条更宽，就按更宽的来——语义只看顺序，不看宽窄
        let cfg = cfg_with("pkgorder2", "com.test.game=0-3\ncom.test.game=0-7\n");
        let got = thread_affinity("com.test.game", "Worker-1", &cfg).unwrap();
        assert_eq!(got.cpus.to_range_string(), "0-7");
    }

    /// 顺序变化必须改变逐包指纹，否则热重载认为「规则未变」，已缓存的
    /// 线程不会按新顺序重算——用户调了两行位置却看不到任何变化
    #[test]
    fn pkg_rule_order_changes_signature() {
        let a = cfg_with("sigord1", "com.test.game=0-3\ncom.test.game=0-7\n");
        let b = cfg_with("sigord2", "com.test.game=0-7\ncom.test.game=0-3\n");
        assert_ne!(a.pkg_sig["com.test.game"], b.pkg_sig["com.test.game"]);
    }

    /// 回归基准：这里刻意用最朴素、逐条扫描的写法重算一遍，与
    /// `thread_affinity` 的分档实现对照——两者在「无跨档冲突」的配置上必须
    /// 给出同一个集合。分档、索引、缓存优化改坏了，这条会立刻红。
    ///
    /// 语义与现行实现一致：线程规则同档并集、包级规则后写覆盖。
    fn baseline_cpus(pkg: &str, thread: &str, cfg: &AppConfig) -> Option<CpuSet> {
        let pr = cfg.rule_index.get(pkg)?;
        let mut cpus = CpuSet::new();
        if !thread.is_empty() {
            for &i in &pr.thread_rules {
                let r = &cfg.rules[i];
                if fnmatch_c(&r.thread_pattern, thread) {
                    cpus.or(&r.cpus);
                }
            }
        }
        if cpus.count() == 0 {
            if let Some(rule) = crate::config::effective_pkg_rule(&cfg.rules, &pr.pkg_rules) {
                cpus = rule.cpus;
            }
        }
        (cpus.count() > 0).then_some(cpus)
    }

    /// 把 glob 变成一个能命中它的具体线程名：`*`→`1`、`?`→`7`、
    /// `[0-9]`→`1`。用于给样本配置生成「真实会出现的线程名」
    fn sample_of(pattern: &str) -> String {
        let bytes: Vec<char> = pattern.chars().collect();
        let mut out = String::new();
        let mut i = 0;
        while i < bytes.len() {
            match bytes[i] {
                '*' => out.push('1'),
                '?' => out.push('7'),
                '[' => {
                    // 找到字符类结尾，取第一个可用字符。`[!a]`/`[^a]`
                    // 这类否定类不能取被排除的字符，取 'z' 避开常见排除集
                    let mut j = i + 1;
                    while j < bytes.len() && bytes[j] != ']' {
                        j += 1;
                    }
                    if j >= bytes.len() {
                        out.push('['); // 未闭合，原样保留
                        i += 1;
                        continue;
                    }
                    let body: String = bytes[i + 1..j].iter().collect();
                    let negated = body.starts_with('!') || body.starts_with('^');
                    if negated {
                        out.push('z');
                    } else if let Some(c) = body.chars().next() {
                        // `a-z` 取 'a'；单字符类取它自己
                        out.push(c);
                    }
                    i = j + 1;
                    continue;
                }
                c => out.push(c),
            }
            i += 1;
        }
        out
    }

    /// 方案 9.3 的硬要求：用现有配置样本对照，无跨档冲突时结果必须完全一致。
    ///
    /// 两个样本都来自仓库实际分发的配置（`module/`），覆盖「包级 + 线程规则」、
    /// `Thread-[0-9]?` / `Thread-?` / `RenderThread*` 这些真实写法
    #[test]
    fn shipped_samples_match_baseline() {
        let topo = init_cpu_topo();
        for path in ["../module/applist.conf", "../module/applist.asoulopt.conf"] {
            let mut mtime = -1i64;
            let Some(cfg) = crate::config::load_config(path, &topo, &mut mtime) else {
                panic!("{} 应能解析", path);
            };

            let mut checked = 0usize;
            let mut diffs: Vec<String> = Vec::new();
            for (pkg, pr) in &cfg.rule_index {
                let mut names: Vec<String> = pr
                    .thread_rules
                    .iter()
                    .map(|&i| sample_of(&cfg.rules[i].thread))
                    .collect();
                names.push("main".to_string());
                names.push("Worker-1".to_string());
                for name in names {
                    checked += 1;
                    let old = baseline_cpus(pkg, &name, &cfg);
                    let new = thread_affinity(pkg, &name, &cfg).map(|r| r.cpus);
                    if old != new {
                        diffs.push(format!(
                            "{}:{} 基准 {:?} 实际 {:?}",
                            pkg,
                            name,
                            old.map(|s| s.to_range_string()),
                            new.map(|s| s.to_range_string())
                        ));
                    }
                }
            }
            assert!(checked > 50, "{} 样本太小：{}", path, checked);
            assert!(
                diffs.is_empty(),
                "{}：{} 处结果改变，前 5 条 {:?}",
                path,
                diffs.len(),
                &diffs[..diffs.len().min(5)]
            );
        }
    }

    /// 跨档冲突时的预期行为：精确规则胜出，不再被通配规则稀释。
    ///
    /// 核号只用 0-3：CI 的构建机是 4 核，写 `6-7` 会被当成离线核裁掉，
    /// 规则变成空掩码后「精确优先」根本没机会被验证——本地 32 核能过、
    /// CI 上挂掉的就是这个
    #[test]
    fn exact_rule_beats_star_rule_instead_of_union() {
        let cfg = cfg_with(
            "spec_conflict",
            "com.x {\n  RenderThread=2-3\n  Render*=0-1\n}\n",
        );
        let r = thread_affinity("com.x", "RenderThread", &cfg).unwrap();
        assert_eq!(r.cpus.to_range_string(), "2-3", "精确规则必须独占");
        assert_eq!(r.spec, crate::config::MatchSpecificity::Exact);
        assert_eq!(r.hits, 1);
        assert_eq!(r.hit_pattern, Some("RenderThread"));

        // 只命中通配的线程仍按通配走
        let r = thread_affinity("com.x", "RenderFoo", &cfg).unwrap();
        assert_eq!(r.cpus.to_range_string(), "0-1");
        assert_eq!(r.spec, crate::config::MatchSpecificity::StarWildcard);
    }

    /// 同档多条规则继续 OR：这是用户已经依赖的语义，不能被优先级改掉
    #[test]
    fn same_tier_rules_still_union() {
        let cfg = cfg_with("spec_same", "com.x {\n  Unity*=0-1\n  Unity*=2-3\n}\n");
        let r = thread_affinity("com.x", "UnityMain", &cfg).unwrap();
        assert_eq!(r.cpus.to_range_string(), "0-3");
        assert_eq!(r.hits, 2, "两条同档规则都应参与");
        assert_eq!(r.spec, crate::config::MatchSpecificity::StarWildcard);
    }

    /// 分档判定的边界：`[...]` 比 `?` 具体，`*` 一出现就压到最低档
    #[test]
    fn spec_of_pattern_orders_by_shape() {
        use crate::config::MatchSpecificity as S;
        assert_eq!(crate::config::spec_of_pattern("RenderThread"), S::Exact);
        assert_eq!(crate::config::spec_of_pattern("Thread-[0-9]?"), S::Range);
        assert_eq!(
            crate::config::spec_of_pattern("Thread-?"),
            S::QuestionWildcard
        );
        assert_eq!(crate::config::spec_of_pattern("Thread-*"), S::StarWildcard);
        // `*` 能吞掉任意长度，字符类具体度不再成立
        assert_eq!(crate::config::spec_of_pattern("[0-9]*"), S::StarWildcard);

        assert!(S::Exact > S::Range);
        assert!(S::Range > S::QuestionWildcard);
        assert!(S::QuestionWildcard > S::StarWildcard);
        assert!(S::StarWildcard > S::PackageFallback);
    }

    #[test]
    #[ignore = "性能测量，手动运行：cargo test bench_rule_decision -- --ignored --nocapture"]
    fn bench_rule_decision_200_rules() {
        // 20 个包 × 11 条线程规则 = 220 条
        let mut conf = String::new();
        for p in 0..20 {
            conf.push_str(&format!("com.bench.p{:02} {{\n", p));
            for t in 0..10 {
                conf.push_str(&format!("  Thread-{}=0-7\n", t));
            }
            conf.push_str("}\n");
        }
        let cfg = cfg_with("bench", &conf);
        assert!(cfg.rules.len() >= 200);
        const N: u32 = 200_000;

        let t0 = std::time::Instant::now();
        for _ in 0..N {
            std::hint::black_box(thread_affinity("com.bench.p10", "Thread-3", &cfg));
        }
        let hit = t0.elapsed().as_nanos() as f64 / N as f64;

        let t1 = std::time::Instant::now();
        for _ in 0..N {
            std::hint::black_box(thread_affinity("com.bench.p10", "Worker-9", &cfg));
        }
        let miss = t1.elapsed().as_nanos() as f64 / N as f64;

        println!(
            "{} 条规则：命中线程 {:.0} ns/次，未命中线程 {:.0} ns/次",
            cfg.rules.len(),
            hit,
            miss
        );
    }
}
