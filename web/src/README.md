# web/src — 前端源文件

`web/index.html` 是**产物**，不要直接改它：Rust 侧用 `include_str!` 把它编译进二进制，
运行时只有这一个文件，没有打包器、没有 npm 依赖。

```
node tools/build.mjs              # 拼回 web/index.html
node tools/build.mjs --check      # 只校验是否同步（打包脚本会自动跑）
node tools/check_web.mjs          # 分层禁令 / innerHTML 白名单 / px 棘轮 / 冒烟加载
node tools/test_web.mjs           # 从产物里抠函数跑纯逻辑（113 项）
node tools/test_model.mjs         # 直接跑 model 层：性质 + 快照（20 项）
```

片段顺序由 `tools/build.mjs` 里的 `MANIFEST` 固定，不按目录遍历顺序拼接；
`build.mjs` 会断言层序（model → platform → api → store → ui → views），
顺序错一格在浏览器里只表现为白屏，所以必须在构建期拦住。

## 五层 + 一条横切

依赖只能向下。**model 是纯函数**，不碰 `document` / `fetch` / `localStorage`；
`fetch(` 只允许出现在 `platform/http.js`，`localStorage` 只允许出现在 `platform/storage.js`。
这三条由 `tools/check_web.mjs` 强制，违反即构建失败。

| 层 | 文件 | 职责 |
|---|---|---|
| model（纯） | `model/text.js` `model/cpu.js` `model/markup.js` | 转义、数字/时间格式化、区间与规格解析、标记片段生成 |
| platform | `platform/dom.js` `storage.js` `http.js` `clock.js` | 动作表与委托、`$`、localStorage 包装、唯一 fetch 出口、定时器与前后台分档 |
| api | `api/auth.js` | 令牌闸门、`token.js`、ksu 取令牌 |
| store | `store/state.js` | `S` 唯一状态、`setS()` 唯一写入口、`sub()` 按 key 订阅、`begin/settle` 异步三态 |
| ui | `ui/toast.js` `sheet.js` `confirm.js` `controls.js` | 无业务的通用部件：toast、底部弹层、确认框、开关与选择器 |
| views | `views/overlay.js` `overview.js` `settings.js` `rules.js` `rules-edit.js` `sched.js` `diag.js` `chrome.js` `boot.js` | 六个页签 + 弹层栈 + 顶栏/底栏；`boot.js` 必须最后（它订阅并首绘） |
| styles（横切） | `styles/tokens.css` `base.css` `primitives.css` `pages.css` `overlay.css` | 顺序即层叠顺序，tokens 最先；只有 tokens 允许写颜色/圆角常量 |

## 约定

- 改状态只走 `setS({...})`；重绘由 `sub("key", fn)` 触发，取数函数里不要再 `if (S.tab === …) render…()`。
- 渲染出的 HTML 里只放 `data-act="名字"`，动作在 `onAct("名字", fn)` 里注册；不要在模板里塞闭包。
- 只有访问令牌进 `localStorage`（`appopt_token`）。主题、玻璃、页签位置都在内存里，
  刷新后回到系统主题与概览页——要持久化就得先在 Rust 侧 `Settings` 加字段。
- `innerHTML` 的处数有白名单，`styles/` 里的字面量 `px` 有棘轮上限，都只允许往下走；
  `check_web.mjs` 会把「可以调低了」打在提示里。
