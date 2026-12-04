      /*! components js */
      /* 带 action 的 toast 默认给 6 秒：1.6 秒根本来不及点「撤销」。
         悬停或键盘聚焦时暂停倒计时，移开再按剩余时间继续 */
      function toast(msg, opt) {
        const o = opt || {};
        const t = $("toast");
        t.className = "toast show" + (o.type === "err" ? " err" : "");
        t.textContent = "";
        const m = document.createElement("span");
        m.className = "msg";
        m.textContent = msg;
        t.appendChild(m);
        if (o.action) {
          const b = document.createElement("button");
          b.className = "act";
          b.textContent = o.action.label;
          b.setAttribute("data-act", "toast-act");
          TOAST_ACT = o.action.fn || null;
          t.appendChild(b);
        }
        const x = document.createElement("button");
        x.className = "x";
        x.textContent = "✕";
        x.setAttribute("data-act", "toast-x");
        x.setAttribute("aria-label", "关闭");
        if (o.type === "err" || o.ms || o.action) t.appendChild(x);

        const total = o.ms || (o.action ? 6e3 : o.type === "err" ? 5e3 : 1600);
        let left = total;
        let t0 = Date.now();
        const arm = () => {
          clearTimeout(toast._tm);
          t0 = Date.now();
          toast._tm = setTimeout(hideToast, left);
        };
        const pause = () => {
          clearTimeout(toast._tm);
          left = Math.max(0, left - (Date.now() - t0));
        };
        t.onmouseenter = pause;
        t.onmouseleave = arm;
        t.onfocusin = pause;
        t.onfocusout = arm;
        arm();
      }

      function hideToast() {
        $("toast").className = "toast";
      }
      /* 按钮唯一拼装入口：语义 × 尺寸 × 布局。
         新增按钮走这里；静态模板里的按钮是历史存量，预算见 tools/test_web.mjs */
