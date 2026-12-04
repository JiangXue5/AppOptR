#!/usr/bin/env node
/*
 * web/index.html 里几个纯逻辑函数的回归测试。
 *
 * 前端是单文件、没有构建步骤，也没有测试框架。这里不引入依赖：
 * 直接从 index.html 里把函数源码抠出来，在 vm 里跑，避免为测试再复制一份
 * 实现（复制的那份迟早和产品代码走样）。
 *
 * 用法：node tools/test_web.mjs
 */
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { dirname, join } from "node:path";
import vm from "node:vm";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const html = readFileSync(join(root, "web/index.html"), "utf8");

/* 从 "function name(" 起按花括号配平，截到函数结束。
   正则做不到——函数体里有对象字面量、字符串、正则字面量 */
function grab(name) {
  const at = html.indexOf("function " + name + "(");
  if (at < 0) throw new Error("index.html 里找不到 function " + name);
  const open = html.indexOf("{", at);
  let depth = 0;
  let i = open;
  let inStr = null;
  for (; i < html.length; i++) {
    const c = html[i];
    if (inStr) {
      if (c === "\\") i++;
      else if (c === inStr) inStr = null;
      continue;
    }
    if (c === '"' || c === "'" || c === "`") inStr = c;
    else if (c === "/" && html[i + 1] === "/") {
      i = html.indexOf("\n", i);
    } else if (c === "/" && html[i + 1] === "*") {
      i = html.indexOf("*/", i) + 1;
    } else if (c === "{") depth++;
    else if (c === "}") {
      depth--;
      if (depth === 0) return html.slice(at, i + 1);
    }
  }
  throw new Error("function " + name + " 花括号没配平");
}

const names = ["parseRanges", "fmtRanges", "semanticVisible", "parseSpec", "specSet", "btnHTML", "moreBarHTML"];
const src = names.map(grab).join("\n");

/* 8 核三簇拓扑：0-3 小核、4-5 中核、6-7 大核 */
const ctx = {
  CORE: {
    e: new Set([0, 1, 2, 3]),
    p: new Set([4, 5]),
    hp: new Set([6, 7]),
    all: new Set([0, 1, 2, 3, 4, 5, 6, 7]),
  },
  Set,
  String,
  Number,
};
vm.createContext(ctx);
vm.runInContext(src, ctx);
const { parseRanges, fmtRanges, parseSpec, specSet, btnHTML, moreBarHTML } = ctx;

let pass = 0;
const fails = [];
function eq(label, got, want) {
  const g = JSON.stringify(got);
  const w = JSON.stringify(want);
  if (g === w) pass++;
  else fails.push(label + "\n    得到 " + g + "\n    期望 " + w);
}
const setStr = (s) => (s ? [...s].sort((a, b) => a - b).join(",") : s === null ? "null" : "");

/* parseRanges */
eq("空串返回空集", setStr(parseRanges("")), "");
eq("空白也当空", setStr(parseRanges("   ")), "");
eq("单值", setStr(parseRanges("5")), "5");
eq("区间", setStr(parseRanges("0-3")), "0,1,2,3");
eq("混合与空格", setStr(parseRanges(" 1 , 3-4 ")), "1,3,4");
eq("重复值只留一个", setStr(parseRanges("2,2,3")), "2,3");
eq("倒序区间非法", setStr(parseRanges("3-1")), "null");
eq("超过 255 非法", setStr(parseRanges("0-256")), "null");
eq("空段非法", setStr(parseRanges("0,,2")), "null");
eq("非数字非法", setStr(parseRanges("a")), "null");
eq("三位数上限", setStr(parseRanges("255")), "255");

/* fmtRanges */
eq("连续区间合并", fmtRanges(new Set([0, 1, 2, 4])), "0-2,4");
eq("空集合空串", fmtRanges(new Set()), "");
eq("乱序输入先排序", fmtRanges(new Set([5, 1, 2])), "1-2,5");
eq("单点不加横线", fmtRanges(new Set([7])), "7");

/* 往返一致 */
for (const s of ["0-3,6", "0,2,4,6", "1", "0-255"]) {
  eq("往返 " + s, fmtRanges(parseRanges(s)), s);
}

/* parseSpec：三簇都可见时语义名才生效 */
eq("语义 e-core", parseSpec("e-core"), { sem: ["e-core"] });
eq("语义组合", parseSpec("e-core,hp-core"), { sem: ["e-core", "hp-core"] });
eq("all-core 单独处理", parseSpec("all-core"), { sem: ["e-core", "p-core", "hp-core"], all: true });
eq("裸数字走自定义", parseSpec("1-3").custom, true);
eq("未知语义名走自定义", parseSpec("x-core").custom, true);
eq("混语义与数字走自定义", parseSpec("e-core,6").custom, true);

/* specSet：把语义名展开成 CPU 集合 */
eq("e-core 展开", setStr(specSet("e-core")), "0,1,2,3");
eq("p-core 展开", setStr(specSet("p-core")), "4,5");
eq("hp-core 展开", setStr(specSet("hp-core")), "6,7");
eq("all-core 展开", setStr(specSet("all-core")), "0,1,2,3,4,5,6,7");
eq("自定义区间展开", setStr(specSet("6-7")), "6,7");
eq("语义组合展开", setStr(specSet("e-core,hp-core")), "0,1,2,3,6,7");

/* 三簇退化成两簇（没有 p-core）时，p-core 不该再被当成语义名 */
const ctx2 = {
  CORE: { e: new Set([0, 1, 2, 3]), p: new Set(), hp: new Set([6, 7]), all: new Set([0, 1, 2, 3, 6, 7]) },
  Set,
  String,
  Number,
};
vm.createContext(ctx2);
vm.runInContext(src, ctx2);
eq("两簇时 p-core 不当语义名", ctx2.parseSpec("p-core").custom, true);
eq("两簇时 e-core 仍是语义名", JSON.stringify(ctx2.parseSpec("e-core")), '{"sem":["e-core"]}');

/* 深色 token 写了两份：显式选深色一份、系统深色兜底一份。
   两份必须逐项一致，否则「跟着系统」和「手动切深色」会长得不一样。
   靠注释提醒靠不住，这里直接比对 */
function cssBlocks(anchor) {
  const out = [];
  let start = 0;
  for (;;) {
    const i = html.indexOf(anchor, start);
    if (i < 0) break;
    const j = html.indexOf("{", i);
    let depth = 0;
    for (let k = j; k < html.length; k++) {
      if (html[k] === "{") depth++;
      else if (html[k] === "}") {
        depth--;
        if (depth === 0) {
          out.push(html.slice(j, k + 1));
          start = k;
          break;
        }
      }
    }
  }
  return out;
}
function cssVars(text) {
  const clean = text.replace(/\/\*[\s\S]*?\*\//g, "");
  const out = {};
  for (const m of clean.matchAll(/(--[\w-]+)\s*:\s*([^;]+);/g)) out[m[1]] = m[2].trim();
  return out;
}
/* RT 配置已合并到规则页：调度页不能再出现线程名手输框，否则两处能改
   同一项，迟早出现「这页写着 2、那页写着 3」 */
eq("调度页不再手输 RT 线程名", html.includes("data-rtnm"), false);
eq("线程行有 RT 徽章", html.includes('class="rtc'), true);
eq("规则保存时同步 RT", html.includes('"/api/rt/app"') && html.includes("rtNames"), true);
eq("调度页有去规则页入口", html.includes("data-rtgo"), true);

const darkBlocks = cssBlocks(':root[data-theme="dark"]');
const big = darkBlocks.reduce((a, b) => (b.length > a.length ? b : a), "");
const fallback = cssBlocks("@media (prefers-color-scheme: dark)")
  .reduce((a, b) => (b.length > a.length ? b : a), "");
const vDark = cssVars(big);
const vMedia = cssVars(fallback);
eq("深色变量个数一致", Object.keys(vDark).length, Object.keys(vMedia).length);
eq("深色变量名一致", Object.keys(vDark).sort(), Object.keys(vMedia).sort());
for (const k of Object.keys(vDark)) {
  if (k in vMedia) eq("深色变量 " + k + " 取值一致", vDark[k], vMedia[k]);
}


/* btnHTML：语义 × 尺寸 × 布局，类名顺序固定，别让各处再手写 */
eq("btn 默认", btnHTML({ label: "确定" }).includes('class="btn"'), true);
eq("btn secondary+md+block", btnHTML({ label: "收起", kind: "secondary", size: "md", layout: "block" }).includes('class="btn ghost md block"'), true);
eq("btn danger+sm+grow", btnHTML({ label: "删", kind: "danger", size: "sm", layout: "grow" }).includes('class="btn danger sm grow"'), true);
eq("btn 带 id 与 data", btnHTML({ label: "x", id: "b1", attrs: 'data-act="more"' }).includes('id="b1" data-act="more"'), true);
eq("btn 禁用语", btnHTML({ label: "x", disabled: true }).includes(" disabled"), true);

/* 收纳条：只有 4 种状态，任何一种多出按钮都是回归 */
eq("没有更多也不展开 → 不显示", moreBarHTML({ id: "x", total: 5, shown: 5 }), "");
eq("空列表 → 不显示", moreBarHTML({ id: "x", total: 0, shown: 0 }), "");
const collapsed = moreBarHTML({ id: "diag", total: 9, shown: 6, unit: "条" });
eq("折叠态只有“显示更多”", collapsed.includes("显示更多（还有 3 条）") && !collapsed.includes("收起"), true);
eq("折叠态用统一 morebar", collapsed.includes('class="morebar"'), true);
const expanded = moreBarHTML({ id: "diag", total: 9, shown: 6, unit: "条", expanded: true });
eq("展开且还有更多 → 两个按钮", expanded.includes("显示更多（还有 3 条）") && expanded.includes("收起"), true);
eq("展开态两个按钮都带 data-morebar", (expanded.match(/data-morebar="diag"/g) || []).length, 2);
const onlyLess = moreBarHTML({ id: "diag", total: 6, shown: 6, unit: "条", expanded: true });
eq("展开且没有更多 → 只有收起", onlyLess.includes("收起") && !onlyLess.includes("显示更多"), true);
eq("同一套样式不再区分 row/block", moreBarHTML({ id: "rules", total: 8, shown: 3, unit: "个" }).includes('class="morebar"'), true);
/* 收纳条与候选底栏都归到 .btn.md 这一档：42 高、卡片圆角、13.5 号字。
   档位只写在 .btn.md 里，别在两处再各写一遍 */
eq("收纳条按钮走 md 档", collapsed.includes('class="btn ghost md grow"'), true);
eq(".morebar 不再自带尺寸档", /\.morebar \.btn \{[^}]*min-height/.test(html), false);
eq("候选底栏与收纳条同列（8px 侧缝）", html.includes(".cand-foot { display: flex; gap: 8px; margin: 0 8px 12px; }"), true);

/* 静态护栏：这四类写法一律不许再出现，出现即失败，不靠人眼 */
const btnClasses = [...html.matchAll(/class="([^"]*)"/g)]
  .map((m) => m[1].split(/\s+/))
  .filter((cs) => cs.includes("btn"));
eq("没有 wide 与 mb* 同现", btnClasses.some((cs) => cs.includes("wide") && cs.some((c) => c.startsWith("mb"))), false);
eq("手写 class=btn 数量不超过预算", (html.match(/class="btn/g) || []).length <= 16, true);
eq("诊断底栏是容器不是按钮", html.includes('<div id="d-more"></div>'), true);
/* 容器自己不能再挂 .morebar：moreBarHTML 渲染出来的就是一条 .morebar，
   两层套起来内层按 min-content 收缩，nowrap 长文案会从按钮两边溢出去（3.3.10 首包事故） */
eq("诊断容器不挂 morebar 类", html.includes('<div class="morebar" id="d-more">'), false);
eq("三处列表都走 data-morebar", ["diag", "rules", "cand"].every((id) => html.includes('MORE.' + id)), true);
eq("旧的 data-more 分页分支已删除", html.includes('closest("[data-more]")'), false);
eq(".mb12 这类“宽度 100%+外边距”的旧工具类已删除", html.includes(".mb12 {"), false);

/* 配置写入后必须就地重画：loadCfg 以前只在设置页调 renderCfg，
   调度页的开关点了「已开启」但界面不动 */
/* 取数函数只写状态，重绘由订阅触发：这样 loadCfg 不再到处 if (S.tab === ...) */
eq("loadCfg 只写状态", /async function loadCfg\(quiet\)[\s\S]{0,240}setS\(\{ cfg: d \}\)/.test(html), true);
eq("cfg 变化由订阅重画开关", /sub\("cfg",\s*\(\)\s*=>\s*\{[\s\S]{0,80}paintCfg\(\)/.test(html), true);
eq("status 变化由订阅重画", /sub\("status",[\s\S]{0,160}renderOver\(\)/.test(html), true);
eq("paintCfg 无条件刷新开关", /function paintCfg\(\)[\s\S]{0,160}data-bk/.test(html), true);
eq("开关先翻界面再发请求", html.includes("setSw(b, on);"), true);
/* 分段控件：点下去先翻面，别等一次可能读到旧值的 GET。
   七个写回口都要挂 markSeg，且 paintCfg 必须带上分段校正 */
eq("markSeg 存在", html.includes("function markSeg(id, attr, val)"), true);
eq("paintCfg 校正分段", /function paintCfg\(\)[\s\S]{0,200}paintSegs\(\)/.test(html), true);
eq("paintSegs 覆盖日志级别", html.includes('markSeg("seg-log", "data-ll"'), true);
for (const [id, attr] of [["seg-mode", "data-mode"], ["seg-lm", "data-lm"], ["seg-s7", "data-s7"],
  ["seg-log", "data-ll"], ["seg-group", "data-g"], ["seg-unm", "data-u"], ["seg-rt", "data-rt"]]) {
  eq(id + " 点下去先翻面", html.includes(`markSeg("${id}", "${attr}",`), true);
}

/* 前后端字段绑定：面板读的键必须两端都在。后端改名或删字段时，前端拿到
   undefined 只会静默显示空，不看代码发现不了 */
const webRs = readFileSync(join(root, "AppOpt/src/web.rs"), "utf8");
const BOUND = [
  "pin_writes", "follow_merges", "external_widen", "external_narrow",
  "boost", "boost_suspect", "bucket_reset", "widen_heal", "widen_residual",
];
for (const f of BOUND) {
  eq("字段 " + f + "：后端有输出", webRs.includes('"' + f + '":'), true);
  eq("字段 " + f + "：前端有读取", html.includes(f), true);
}

if (fails.length) {
  console.error("失败 " + fails.length + " 项，通过 " + pass + " 项\n");
  for (const f of fails) console.error("  ✗ " + f);
  process.exit(1);
}
console.log("web 纯函数测试通过：" + pass + " 项");
