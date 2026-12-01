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

const names = ["parseRanges", "fmtRanges", "semanticVisible", "parseSpec", "specSet"];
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
const { parseRanges, fmtRanges, parseSpec, specSet } = ctx;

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

if (fails.length) {
  console.error("失败 " + fails.length + " 项，通过 " + pass + " 项\n");
  for (const f of fails) console.error("  ✗ " + f);
  process.exit(1);
}
console.log("web 纯函数测试通过：" + pass + " 项");
