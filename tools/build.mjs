#!/usr/bin/env node
// 把 web/src 拼回 web/index.html。
//
// index.html 是产物：Rust 侧 include_str! 编译期嵌入，运行时只有这一个文件。
// 维护时改 web/src/{shell,styles,js}，再跑一次本脚本。
//
//   node tools/build_web.mjs          生成 web/index.html
//   node tools/build_web.mjs --check  只校验是否与 src 同步（不写盘），不同步返回 1
//
// 拼装顺序由 MANIFEST 固定，不依赖目录遍历顺序；拼出来必须与源逐字节一致，
// 否则说明有人直接改了 index.html 而没改 src（--check 会拦住）。

import { readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = join(dirname(fileURLToPath(import.meta.url)), "..");
const SRC = join(ROOT, "web", "src");
const OUT = join(ROOT, "web", "index.html");

const MANIFEST = [
  "shell/00-head.html",
  /* 横切：样式。顺序即层叠顺序，tokens 必须最先 */
  "styles/tokens.css",
  "styles/base.css",
  "styles/primitives.css",
  "styles/pages.css",
  "styles/overlay.css",
  "shell/20-mid.html",
  /* 五层：依赖只能向下。model 是纯函数，platform 才碰 DOM/存储/网络/时钟 */
  "model/text.js",
  "model/cpu.js",
  "model/markup.js",
  "platform/storage.js",
  "platform/http.js",
  "platform/dom.js",
  "platform/clock.js",
  "api/auth.js",
  "store/state.js",
  "ui/toast.js",
  "ui/sheet.js",
  "ui/confirm.js",
  "ui/controls.js",
  "views/overlay.js",
  "views/overview.js",
  "views/settings.js",
  "views/rules.js",
  "views/rules-edit.js",
  "views/sched.js",
  "views/diag.js",
  "views/chrome.js",
  "views/boot.js",
  "shell/90-tail.html",
];

/* 层序断言：拼装顺序错一格就会出 TDZ（const 在定义前被读），
   而这种错在浏览器里只表现为「整页白屏」，很难定位，所以在构建期拦住 */
const LAYERS = ["model/", "platform/", "api/", "store/", "ui/", "views/"];
{
  let last = -1;
  for (const rel of MANIFEST) {
    const at = LAYERS.findIndex((l) => rel.startsWith(l));
    if (at < 0) continue;
    if (at < last) throw new Error("MANIFEST 层序错乱：" + rel + " 出现在更低的层之后");
    last = at;
  }
  const lastView = MANIFEST.filter((r) => r.startsWith("views/")).pop();
  if (lastView !== "views/boot.js") throw new Error("views/boot.js 必须是最后一个视图片段（它接线并首绘）");
}

const built = MANIFEST.map((rel) => readFileSync(join(SRC, rel), "utf8")).join("");
const check = process.argv.includes("--check");
let current = "";
try {
  current = readFileSync(OUT, "utf8");
} catch {
  current = "";
}

if (check) {
  if (current === built) {
    console.log("web: index.html 与 web/src 同步（" + built.length + " 字节）");
    process.exit(0);
  }
  console.error("web: index.html 与 web/src 不同步，先跑 node tools/build_web.mjs");
  process.exit(1);
}

writeFileSync(OUT, built);
console.log("web: 已生成 web/index.html（" + built.length + " 字节，" + MANIFEST.length + " 个片段）");
