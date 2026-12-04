#!/usr/bin/env node
/*
 * model 层（纯函数）的性质测试 + 快照测试。
 *
 * 与 test_web.mjs 分工：
 *   test_web.mjs  从构建产物 index.html 里抠函数，验「打包出去的东西」；
 *   这个文件      直接跑源文件，验「逻辑本身」。
 * 两者都跑：重构期间最常见的两种事故正好各被一个抓住。
 *
 *   node tools/test_model.mjs            跑测试
 *   node tools/test_model.mjs --update   更新快照（确认行为变化是有意的之后）
 */
import { readFileSync, writeFileSync, existsSync, mkdirSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { loadModel } from "./model-harness.mjs";

const ROOT = join(dirname(fileURLToPath(import.meta.url)), "..");
const GOLDEN = join(ROOT, "tools", "golden", "model.json");

/* CORE 属于 store，纯函数里只读它；测试给一份固定的拓扑 */
const ENV = "var CORE = { e: new Set([0,1,2,3]), p: new Set([4,5,6]), hp: new Set([4,7]), all: new Set([0,1,2,3,4,5,6,7]) };\n";
const m = loadModel("", ENV);

let pass = 0;
const fails = [];
const eq = (name, got, want) => {
  const a = JSON.stringify(got);
  const b = JSON.stringify(want);
  if (a === b) pass++;
  else fails.push(`${name}\n    得到 ${a}\n    期望 ${b}`);
};

/* 一、解析与格式化互逆；非法输入返回 null 而不是抛错 */
for (const s of ["0", "0-3", "0-3,6-7", "7", "0-7,4-6"]) {
  const set = m.parseRanges(s);
  if (!set) {
    fails.push(`parseRanges("${s}") 返回 null`);
    continue;
  }
  eq(`往返 ${s}`, m.fmtRanges(m.parseRanges(m.fmtRanges(set))), m.fmtRanges(set));
}
/* 空串是「没有约束」，返回空集合；其余写法错误一律 null，调用方靠 null 拦住 */
eq("空串=无约束", m.parseRanges("") && m.parseRanges("").size, 0);
for (const bad of ["a", "3-1", "0-256", "1,,2"]) eq(`拒绝 ${JSON.stringify(bad)}`, m.parseRanges(bad), null);
eq("合并区间", m.fmtRanges(m.parseRanges("6-7,0-3")), "0-3,6-7");

/* 二、转义必须吃掉全部危险字符 */
eq("esc 全字符", m.esc("<a & b \" ' >"), "&lt;a &amp; b &quot; &#39; &gt;");
/* 非数字一律 0：这些值都来自服务端 JSON，缺字段时按 0 画比显示 NaN 强 */
eq("num 容错", [m.num("3"), m.num(""), m.num(null), m.num("x", 9)], [3, 0, 0, 0]);

/* 三、核心标签的可见性：单簇拓扑不该出现多簇说明 */
eq("多簇可见", m.semanticVisible(), ["e-core", "p-core", "hp-core"]);

/* 四、快照：这几段标记被到处复用，改动必须在 diff 里被看见 */
const snap = {
  btn: m.btnHTML({ label: "保存", kind: "primary", size: "md", layout: "grow" }),
  btnSm: m.btnHTML({ label: "删", kind: "danger", size: "sm", layout: "block" }),
  morebar: m.moreBarHTML({ id: "d-more", total: 30, shown: 10, unit: "条", pg: "diag" }),
  stat: m.statHTML("受管线程", 1122),
  pkg: m.pkgHTML("com.example.game"),
  strip: m.stripHTML(m.parseRanges("0-7"), m.parseRanges("0-3")),
};
if (process.argv.includes("--update") || !existsSync(GOLDEN)) {
  mkdirSync(dirname(GOLDEN), { recursive: true });
  writeFileSync(GOLDEN, JSON.stringify(snap, null, 2) + "\n");
  console.log("已写入快照 " + GOLDEN);
  pass++;
} else {
  const want = JSON.parse(readFileSync(GOLDEN, "utf8"));
  for (const k of Object.keys(want)) eq(`快照 ${k}`, snap[k], want[k]);
}

if (fails.length) {
  console.error(`失败 ${fails.length} 项，通过 ${pass} 项\n`);
  for (const f of fails) console.error("  ✗ " + f);
  process.exit(1);
}
console.log(`model 性质与快照测试通过：${pass} 项`);
