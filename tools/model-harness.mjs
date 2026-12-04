/*
 * 把 model 层（纯函数）当模块用：node 里没有浏览器模块系统，
 * 直接用 vm 跑一遍源码，再把导出的名字挂到一个对象上。
 *
 * 好处是测试面对的是「源文件」而不是构建产物：改 src 立刻被测到，
 * 不用先 build；build 的产物另有 `test_web.mjs` 从 index.html 里抠函数兜底。
 */
import { readFileSync, readdirSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import vm from "node:vm";

const ROOT = join(dirname(fileURLToPath(import.meta.url)), "..");
const DIR = join(ROOT, "web", "src", "model");

const NAMES = [
  "esc",
  "num",
  "fmtUp",
  "modeLabel",
  "modeShort",
  "parseRanges",
  "fmtRanges",
  "parseSpec",
  "specSet",
  "semanticVisible",
  "coreOf",
  "mkRow",
  "specOf",
  "unionSpec",
  "btnHTML",
  "moreBarHTML",
  "stripHTML",
  "statHTML",
  "pkgHTML",
  "threadRows",
  "pkgErr",
  "threadErr",
  "specErr",
];

export function loadModel(extra = "", env = "") {
  const src = readdirSync(DIR)
    .filter((f) => f.endsWith(".js"))
    .sort()
    .map((f) => readFileSync(join(DIR, f), "utf8"))
    .join("\n");
  const sandbox = vm.createContext({ console, Set, Map, Math, Date, JSON, String, Number, Array, Object });
  /* const/let 是词法声明，不会挂到 context 上；显式收集一次 */
  const tail = "\nglobalThis.__M = {" + NAMES.join(",") + "};\n" + extra;
  vm.runInContext(env + src + tail, sandbox, { filename: "model" });
  const out = {};
  for (const n of NAMES) {
    const v = sandbox.__M[n];
    if (v === undefined) throw new Error("model 里没有导出 " + n);
    out[n] = v;
  }
  return out;
}
