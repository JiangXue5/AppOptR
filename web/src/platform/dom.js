      /*! act: 动作表 + 容器级委托 */
      /* 渲染出来的 HTML 里只放动作名（data-act），不放闭包：
         - 整段 innerHTML 可以被快照、被 diff、被测试离线断言；
         - 一次重绘不会重新挂 N 个监听器（原来每个按钮一个 onclick）；
         - 动作表是唯一入口，找「这个按钮干了什么」只查一处。 */
      const $ = (id) => document.getElementById(id);

      const ACT = new Map();

      function onAct(name, fn) {
        ACT.set(name, fn);
      }
      /* 委托挂在 document 上：页面本身就是容器，多挂一层反而要在每次重绘后重绑。
         [data-morebar] 有自己的委托（列表收纳条），那边先吃掉，避免一个点击被处理两次。 */
      document.addEventListener("click", (e) => {
        const el = e.target.closest && e.target.closest("[data-act]");
        if (!el || el.disabled || el.hasAttribute("data-morebar")) return;
        const fn = ACT.get(el.dataset.act);
        if (!fn) return;
        fn(el, e);
      });

      /* 「拉完数据顺手改一堆 id」的替代品：一次给出 id → 文本 的表。
         表是数据，不是控制流；缺元素就跳过（弹层没挂时不必 if 满天飞）。 */

      function fill(map) {
        for (const id in map) {
          const el = $(id);
          if (el) el.textContent = map[id];
        }
      }
      /* 需要在闭包里带回调的场景（toast 的「撤销」、确认框的「确定」），
         回调存在模块变量里，HTML 侧仍然只有 data-act 名字。 */

      let TOAST_ACT = null;

      let CM_OK = null;
      onAct("toast-act", () => {
        const f = TOAST_ACT;
        TOAST_ACT = null;
        hideToast();
        if (f) f();
      });
      onAct("cm-ok", () => {
        const f = CM_OK;
        CM_OK = null;
        closeConfirm();
        if (f) f();
      });
      onAct("cm-cancel", () => {
        CM_OK = null;
        closeConfirm();
      });
      onAct("toast-x", () => hideToast());
      onAct("sheet-close", () => closeSheet());

      function mount(el, html, sig) {
        if (!el) return;
        const s = sig === undefined ? html : sig;
        if (el.__sig === s) return;
        /* 用户正在这块里选文本（多半在抄线程名去写规则），这一轮先不重绘：
           innerHTML 一换选区就没了。下一轮数据再变时若已取消选择，自然补上 */
        const sel = window.getSelection && window.getSelection();
        if (sel && !sel.isCollapsed && sel.anchorNode && el.contains(sel.anchorNode)) return;
        el.__sig = s;
        el.innerHTML = html;
      }
      /* 分段控件与过滤 chip 的选中态只体现在 class 上，读屏需要 aria-pressed。
         用一个观察器统一同步，省得每条切换路径都手动补一遍 */
      (function segA11y() {
        const sync = (root) =>
          root.querySelectorAll("button").forEach((b) => {
            const on = b.classList.contains("on") ? "true" : "false";
            if (b.getAttribute("aria-pressed") !== on) b.setAttribute("aria-pressed", on);
          });
        [".seg", "#rq-f", "#d-tf"].forEach((sel) =>
          document.querySelectorAll(sel).forEach((r) => {
            sync(r);
            if (window.MutationObserver)
              new MutationObserver(() => sync(r)).observe(r, {
                attributes: true,
                attributeFilter: ["class"],
                subtree: true,
              });
          }),
        );
      })();

      function setDot(ok) {
        const d = $("dot");
        d.className = "dot " + (ok ? "ok" : "err");
        d.title = ok ? "守护进程连通" : "守护进程无响应";
        $("banner").hidden = ok;
        if (ok) S.statusTs = Date.now();
        if (S.online !== ok) {
          S.online = ok;
          paintOffline();
        }
      }
      /* 断线时把概览整块置灰，并把「运行 3 天」换成「离线 · 数据 12 秒前」：
         继续显示运行时长会让人以为数字是刚采的 */

      function busy(btn, on, label) {
        if (!btn) return;
        if (on) {
          btn.__t = btn.textContent;
          btn.disabled = true;
          btn.textContent = label || "保存中…";
        } else {
          btn.disabled = false;
          btn.textContent = btn.__t || btn.textContent;
        }
      }
