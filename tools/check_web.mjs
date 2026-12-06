#!/usr/bin/env node
/*
 * 把「分层禁令 / innerHTML 白名单 / CSS 不许字面量像素」变成可执行检查。
 *
 * 前两条是硬规则，违反即失败；后两条是棘轮（ratchet）：只允许往下走。
 * 全部通过才能打包——这些约束靠 review 是守不住的，一个月就散了。
 *
 *   node tools/check_web.mjs
 */
import { readFileSync, readdirSync, statSync } from "node:fs";
import { dirname, join, relative } from "node:path";
import { fileURLToPath } from "node:url";
import { loadBundle } from "./dom-stub.mjs";

const ROOT = join(dirname(fileURLToPath(import.meta.url)), "..");
const SRC = join(ROOT, "web", "src");
const layers = ["model", "platform", "api", "store", "ui", "views"];
const files = [];
for (const dir of layers) {
  const abs = join(SRC, dir);
  for (const f of readdirSync(abs)) {
    const p = join(abs, f);
    if (statSync(p).isFile() && f.endsWith(".js")) files.push({ rel: dir + "/" + f, text: readFileSync(p, "utf8") });
  }
}

const fails = [];
const warn = [];

/* 一、分层禁令：依赖只能向下。违反者通常是「顺手在 model 里读了 document」 */
const BANS = [
  { dir: "model/", res: [/document\./, /window\./, /localStorage/, /fetch\(/, /setTimeout\(/, /innerHTML/], why: "model 必须是纯函数" },
  { dir: "store/", res: [/document\./, /window\./, /localStorage/, /fetch\(/, /innerHTML/], why: "store 只管状态" },
  { dir: "api/", res: [/document\./, /innerHTML/], why: "api 只发请求，不碰 DOM" },
  { dir: "ui/", res: [/localStorage/, /fetch\(/], why: "ui 拿 props 出事件" },
  { dir: "views/", res: [/localStorage/, /fetch\(/], why: "views 不直连网络与存储" },
];
for (const f of files)
  for (const b of BANS)
    if (f.rel.startsWith(b.dir))
      for (const re of b.res)
        if (re.test(f.text)) fails.push(`${f.rel}: 出现 ${re.source}（${b.why}）`);

/* 二、唯一出口：抓取与落盘只能在 platform 里各有一个门 */
for (const f of files) {
  if (f.rel !== "platform/http.js" && /fetch\(/.test(f.text)) fails.push(`${f.rel}: fetch( 只能出现在 platform/http.js`);
  if (f.rel !== "platform/storage.js" && /localStorage/.test(f.text)) fails.push(`${f.rel}: localStorage 只能出现在 platform/storage.js`);
}

/* 三、innerHTML 白名单：数量只降不升。新增一处就得在这里登记，并想清楚为什么 */
const INNERHTML_MAX = {
  "platform/dom.js": 3,
  "ui/sheet.js": 3,
  "ui/confirm.js": 2,
  "ui/controls.js": 2,
  "views/rules.js": 1,
  "views/rules-edit.js": 3,
  "views/sched.js": 1,
  "views/diag.js": 1,
};
for (const f of files) {
  const n = (f.text.match(/innerHTML/g) || []).length;
  const max = INNERHTML_MAX[f.rel] ?? 0;
  if (n > max) fails.push(`${f.rel}: innerHTML ${n} 处，超出白名单 ${max} 处`);
  if (n < max) warn.push(`${f.rel}: innerHTML 已降到 ${n} 处，把白名单从 ${max} 调到 ${n}`);
}

/* 四、CSS 字面量像素：棘轮。写死 px 是视觉漂移的源头，新代码一律用 token */
const PX_MAX = 613;
let px = 0;
const pxBy = [];
for (const f of readdirSync(join(SRC, "styles"))) {
  if (!f.endsWith(".css") || f === "tokens.css") continue;
  const n = (readFileSync(join(SRC, "styles", f), "utf8").match(/[0-9]+px/g) || []).length;
  px += n;
  pxBy.push(`${f} ${n}`);
}
if (px > PX_MAX) fails.push(`styles: 字面量 px 共 ${px} 处，超出上限 ${PX_MAX}（${pxBy.join("，")}）`);
if (px < PX_MAX) warn.push(`styles: 字面量 px 已降到 ${px} 处，把上限从 ${PX_MAX} 调到 ${px}`);

/* 五、冒烟加载：整包在 DOM 替身里跑一遍，抓 TDZ / 初始化 null */
const html = readFileSync(join(ROOT, "web", "index.html"), "utf8");
const script = html.slice(html.lastIndexOf("<script>") + 8, html.lastIndexOf("</script>"));
process.on("unhandledRejection", () => {});
try {
  loadBundle(script, "index.html");
} catch (e) {
  fails.push(`冒烟加载失败：${e.message}`);
}

/* 六、片段行数：单文件过长说明这一层还没拆干净 */
for (const f of files) {
  const n = f.text.split("\n").length;
  if (n > 620) warn.push(`${f.rel}: ${n} 行，建议再拆（阈值 620）`);
}

/* 七、顶层声明集合：3.3.13 拆文件时整块漏搬了 agoTxt / fmtAgo，诊断页白屏。
   基线只许加不许减；确实改名或删除，就同步改 tools/web-decls.txt。 */
const declared = new Set();
for (const f of files) {
  const lines = f.text.split("\n").filter((l) => l.trim());
  const top = Math.min(...lines.map((l) => l.match(/^\s*/)[0].length));
  for (const l of lines) {
    const m = l.match(/^(\s*)(?:function|const|let|var|class)\s+([A-Za-z_$][\w$]*)/);
    if (m && m[1].length === top) declared.add(m[2]);
  }
}
const baseline = readFileSync(join(ROOT, "tools", "web-decls.txt"), "utf8")
  .split("\n")
  .map((s) => s.trim())
  .filter((s) => s && !s.startsWith("#"));
for (const name of baseline)
  if (!declared.has(name)) fails.push(`顶层声明 ${name} 不见了（拆文件漏搬？确认后从 tools/web-decls.txt 删除）`);
for (const name of declared)
  if (!baseline.includes(name)) warn.push(`新顶层声明 ${name}：请加进 tools/web-decls.txt`);

/* 八、动作名闭环：`onAct("x")` 注册的名字必须在模板里有对应 `data-act="x"`。
   `#sh-x` 这类静态壳里的按钮不经过 mount，漏掉 data-act 后点了没反应，
   这类坏法没有报错、没有日志，只能靠结构检查兜住。
   名字也可能由 `setAttribute("data-act", "x")` 在脚本里挂上，两种写法都要算。 */
const registered = new Set();
const used = new Set();
const all = [...files.map((f) => f.text), readFileSync(join(SRC, "shell", "20-mid.html"), "utf8")];
for (const f of files) {
  for (const m of f.text.matchAll(/onAct\(\s*"([^"]+)"/g)) registered.add(m[1]);
  for (const m of f.text.matchAll(/data-act="([^"]+)"/g)) used.add(m[1]);
  for (const m of f.text.matchAll(/setAttribute\(\s*"data-act"\s*,\s*"([^"]+)"/g)) used.add(m[1]);
}
/* 静态壳只做反查：壳里的每个 data-act 都必须有 onAct 注册。
   动态模板不同——`data-act="add"` 这类由各自的委派监听器处理，
   按名字注册表反查会误报，所以只对 shell/*.html 生效 */
const shellUsed = new Set();
for (const f of readdirSync(join(SRC, "shell")).filter((f) => f.endsWith(".html"))) {
  const html = readFileSync(join(SRC, "shell", f), "utf8");
  for (const m of html.matchAll(/data-act="([^"]+)"/g)) {
    used.add(m[1]);
    shellUsed.add(m[1]);
  }
}
for (const name of shellUsed)
  if (!registered.has(name))
    fails.push(`静态壳里的 data-act="${name}" 没有对应的 onAct 注册（点了不会有反应，动作名打错也是这个症状）`);
for (const name of registered)
  if (!used.has(name))
    fails.push(`动作 ${name} 注册了 onAct，但没有任何模板元素带 data-act="${name}"（点了不会有反应）`);

if (warn.length) for (const w of warn) console.log("可以更好：" + w);
if (fails.length) {
  for (const f of fails) console.error("✗ " + f);
  console.error(`web 约束检查失败：${fails.length} 项`);
  process.exit(1);
}
console.log(`web 约束检查通过：${files.length} 个片段，innerHTML 白名单与 px 棘轮均在范围内`);
