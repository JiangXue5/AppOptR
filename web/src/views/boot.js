      /*! boot */
      /* 每个 .page 自己是滚动容器，display:none 一上一下就把 scrollTop 丢了。
         切走前记一笔，切回来再放回去，翻长列表不用重新滚 */
      const TABS = ["over", "rules", "sched", "diag", "set"];

      /* 订阅：取数函数只管把结果写进 S，谁重绘由这里决定。
         把「改数据」和「改 DOM」分开后，loadXxx 可以被任意后台任务复用，
         不会再出现「同一个取数函数里顺手 if (S.tab === ...) render...」的交叉 */
      sub("status", () => {
        if (S.tab === "over") renderOver();
        if (S.tab === "rules") renderRules();
        if (S.tab === "sched" && S.status) renderLambda(S.status.lambda);
      });
      sub("diag", () => {
        if (S.tab === "over") renderOver();
        if (S.tab === "diag") renderDiag();
      });
      sub("cfg", () => {
        paintCfg();
        if (S.tab === "set") renderCfg();
        if (S.tab === "sched") renderSg();
      });
      sub("rules", () => {
        if (S.tab === "rules") renderRules();
      });
      sub("rt", () => {
        if (S.tab === "sched") renderSched();
      });

      function switchTab(t) {
        if (!TABS.includes(t)) t = "over";
        const prev = document.querySelector(".page.on");
        if (prev) prev.__st = prev.scrollTop;
        S.tab = t;
        uiTab(t);

        document.querySelectorAll(".tab").forEach((b) => {
          const on = b.dataset.tab === t;
          b.classList.toggle("on", on);
          b.setAttribute("aria-selected", on ? "true" : "false");
          // roving tabindex：Tab 只停在当前项，其余靠方向键
          b.tabIndex = on ? 0 : -1;
        });
        document.querySelectorAll(".page").forEach((p) => p.classList.toggle("on", p.dataset.pg === t));
        const next = document.querySelector('.page[data-pg="' + t + '"]');
        if (next && next.__st) requestAnimationFrame(() => (next.scrollTop = next.__st));
        $("r-add").hidden = t !== "rules";
        if (t === "over") renderOver();
        if (t === "rules") loadCand();
        if (t === "sched") renderSched();
        if (t === "diag") renderDiag();
        kick(t);
      }
