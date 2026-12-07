#!/usr/bin/env node
/*
 * 视图渲染冒烟：把 8 个 render* 各喂一份固定 fixture 跑一遍。
 *
 * 为什么要有它：`check_web.mjs` 只把整包初始化跑一遍，`renderDiag` 这类
 * 懒路径只有真渲染才走到——3.3.13 拆分层时漏了 `agoTxt`，初始化不报错，
 * 真机上却只在「有失败明细」时白屏。fixture 里 `affinity.fails` 必须非空，
 * 那正是崩溃分支；`fails` 空着跑这个测试就白跑。
 *
 *   node tools/test_views.mjs
 */
import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import vm from "node:vm";
import { loadBundle } from "./dom-stub.mjs";

const ROOT = join(dirname(fileURLToPath(import.meta.url)), "..");
/* 可选第一个参数指定别的 index.html：用来验证「去掉一个函数时这个测试确实会红」 */
const HTML = process.argv[2] || join(ROOT, "web", "index.html");
const html = readFileSync(HTML, "utf8");
const script = html.slice(html.lastIndexOf("<script>") + 8, html.lastIndexOf("</script>"));

process.on("unhandledRejection", () => {});
const sandbox = loadBundle(script, "index.html");

const fails = [];
function check(what, fn) {
  try {
    fn();
  } catch (e) {
    fails.push(`${what}: ${e && e.stack ? e.stack.split("\n").slice(0, 3).join(" | ") : e}`);
  }
}
const apply = (patch) => {
  sandbox.__patch = patch;
  vm.runInContext("Object.assign(S, __patch)", sandbox);
};
const run = (code) => vm.runInContext(code, sandbox);
const el = (id) => sandbox.document.getElementById(id);

/* 固定 fixture：形状与 /api/* 的真实响应一致，只保留渲染会读到的字段。
   `affinity.fails` 同时给一条「新鲜」和一条「过期」明细，覆盖 N9 的过滤 */
const status = {
  version: "3.4.0-beta2",
  mode: "ebpf",
  uptime: 900,
  threads: 3,
  rules: 2,
  pkgs: 1,
  hit_pkgs: 1,
  cores: 8,
  total_procs: 240,
  interval: 60,
  e_core: "0-3",
  p_core: "4-6",
  hp_core: "7",
  topo_source: "capacity",
  cpuset_enabled: true,
  topo_degraded: false,
  parse_fail: 1,
  parse_note: 0,
  parse_fail_lines: [{ line: 3, text: "com.example bad line", why: "缺少目标集合" }],
  lambda: {
    state: "收敛中",
    tiers: [
      { cpus: "0-3", rho: 0.5 },
      { cpus: "4-7", rho: 0.5 },
    ],
    lambda: [1.0, 1.0],
    share: [0.6, 0.4],
    err: 0.12,
    threads: 10,
    fixed: 0,
    rounds: 3,
    stable: 1,
    picks: [],
  },
};

const affinity = {
  calls: 120,
  writes: 30,
  noop: 80,
  failed: 9,
  eperm: 0,
  einval: 2,
  enosys: 0,
  other: 0,
  gone: 3,
  fails: [
    { tid: 24544, comm: "tia", want: "4-6", errno: 22, note: "线程在后台组", age: 12 },
    { tid: 22645, comm: "OldThread", want: "4-6", errno: 22, note: "", age: 9309 },
  ],
  failed_fresh: 1,
  cpuset_fail: 0,
  cpuset_paused: false,
  clip: 4,
  widen_heal: 2,
  widen_residual: 1,
  reset: 0,
  bucket_reset: 3,
  shifted: 1,
  ineffective: 1,
  ineffective_race: 0,
  boost: 0,
  boost_suspect: 0,
  external_widen: 2,
  external_narrow: 1,
  pin_writes: 0,
  follow_merges: 2,
  stuck_skip: 0,
  sysgroup_skip: 1,
  unreachable: 1,
  retarget: 2,
  stuck: 0,
  rule: 20,
  sync: 10,
  sched: 0,
  line: "调用 120 · 真写 30 · 短路 80 · 失败 9（EINVAL 2） · 已退出 3",
  errno_line: "EINVAL 2",
};

const diag = {
  affinity,
  jank: [{ comm: "RenderThread", wait_ms: 6, switches: 3, affinity: "4-6", cpu: 5 }],
  pressure: 12.5,
  events: ["[+900.0s] INF 周期  受管 3 ｜ 一致 3"],
  threads: [
    { tid: 100, comm: "main", pkg: "com.example", expect: "4-6", actual: "4-6", ok: true, bg: false },
    { tid: 101, comm: "tia", pkg: "com.example", expect: "4-6", actual: "0-3", ok: false, bg: true },
  ],
  ledger: { managed: 3, consistent: 2, stuck: 0, known: true },
};

const cfg = {
  mode: 1,
  mode_active: "ebpf",
  ebpf_available: true,
  interval: 60,
  cpuset_name: "AppOpt",
  config_file: "/data/adb/AppOpt/AppOpt.conf",
  cpuset_enabled: true,
  screen: "on",
  demote: true,
  auto_assign: true,
  pmu: true,
  pin: false,
  follow: true,
  pmu_alloc: true,
  unmatched: "standard",
  rt_max: 95,
  rt_timeslice: 2,
  sched_mode: 0,
  cluster_levels: 3,
  sched_ticks: 12,
  sched_would: 1,
  sched_moved: 0,
  sched_failed: 0,
  sched_bounced: 0,
  sched_frozen: 0,
  sched_blocked: 0,
  sched_load: [20, 40, 10],
  sysgroup: "respect",
  group: "own",
  lambda: { mode: "off", apps: [] },
  pin_apps: [],
  blacklist: [],
  exempt: [],
};

const rt = {
  mode: "off",
  apps: [],
  threads: [],
  timeslice_current: null,
  timeslice_applied: null,
  demoted: 0,
  gate_open: true,
};

const rules = { rules: [] };

/* 名单/数值检查：这几个名字丢了就是白屏或静默失败（N8 那次） */
for (const name of ["fmtAgo", "agoTxt", "paintOffline", "fmtUp", "renderDiag", "renderOver"]) {
  check(`缺函数 ${name}`, () => {
    const t = run(`typeof ${name}`);
    if (t !== "function") throw new Error(`${name} 是 ${t}`);
  });
}

apply({ status, cfg, diag, rt, rules });
check("renderOver", () => run("renderOver()"));
check("renderDiag", () => run("renderDiag()"));
check("diag 只平铺 12 格", () => {
  const h = String(el("d-stats").innerHTML);
  const head = h.split('<details class="dm">')[0];
  const cells = head.match(/class="stat\b/g) || [];
  if (cells.length !== 12) throw new Error(`首屏 ${cells.length} 格，应为 12 格`);
  if (!h.includes('class="dm"')) throw new Error("明细没有折叠");
  if (!h.includes("概览")) throw new Error("缺概览分组");
  if (!h.includes("最近失败的线程")) throw new Error("折叠里的失败明细丢了");
});
check("renderThreads", () => run("renderThreads()"));
check("renderLambda", () => run("renderLambda(S.status.lambda)"));
check("renderRules", () => run("renderRules()"));
check("renderEditRows", () => {
  run("edit = { rows: [], rtOn: false };");
  run("renderEditRows()");
});
check("renderSched", () => run("renderSched()"));
check("renderCfg", () => run("renderCfg()"));
check("renderNames", () => run("renderNames()"));

/* 崩溃分支必须真的被走到：失败明细非空时诊断页要有「最近失败的线程」 */
check("renderDiag 没渲染失败明细", () => {
  const got = el("d-stats").innerHTML || "";
  if (!got.includes("最近失败的线程")) throw new Error("d-stats 里没有失败明细区块");
  if (!got.includes("tia")) throw new Error("失败明细里没有 fixture 线程");
});

/* N9：首页「需注意」跟新鲜失败走，累计失败不该永远挂着警告 */
const issuesHTML = () => el("o-att").innerHTML || "";
check("renderOver 用累计失败挂警告", () => {
  const got = issuesHTML();
  if (got.includes("写入失败 9")) throw new Error("用的是累计 failed，旧失败会永远挂警告");
  if (!got.includes("写入失败 1")) throw new Error("fresh=1 时没有显示近 10 分钟失败");
});

const staleFirst = run("S.diag.affinity.failed_fresh = 0; S.diag.affinity.fails = S.diag.affinity.fails.filter((f) => f.age < 600); S.diag");
apply({ diag: staleFirst });
check("过期明细重渲染", () => run("renderOver(); renderDiag();"));
check("无新鲜失败仍显示警告", () => {
  const got = issuesHTML();
  if (got.includes("写入失败")) throw new Error("failed_fresh=0 时仍在报写入失败");
});

/* N21：自愈类不进首页。只给「无交集 / 退避 / 组未知 / 事件丢弃 / 名字截断」，
   issues() 必须为空——这些都由我方下一轮自动恢复，不需要用户动作 */
apply({
  status: Object.assign({}, status, { dropped: 12, parse_note: 1, parse_fail: 0 }),
  diag: Object.assign({}, diag, {
    affinity: Object.assign({}, diag.affinity, {
      failed: 0,
      failed_fresh: 0,
      unreachable: 3,
      stuck: 2,
      clip_unknown: 1,
      cpuset_fail: 0,
    }),
  }),
});
check("自愈类不进首页", () => {
  const got = run("JSON.stringify(issues())");
  if (got !== "[]") throw new Error("只有自愈计数时首页仍有条目: " + got);
});

if (fails.length) {
  console.error("视图渲染冒烟失败：");
  for (const f of fails) console.error("  ✗ " + f);
  process.exit(1);
}
console.log("视图渲染冒烟通过：9 个视图，fixture 含失败明细；自愈类不进首页");
