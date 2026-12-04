      /*! miuix chrome: dock indicator, collapsing title */
      const TAB_NAMES = { over: "概览", rules: "规则", sched: "调度", diag: "诊断", set: "设置" };

      function syncTop() {
        const p = document.querySelector(".page.on");
        /* 阈值必须很小：大标题从 top-h（52px）开始，滚过 4px 就会钻进顶栏，
           等到 36px 才加玻璃会看到两行标题叠在一起 */
        $("topbar").classList.toggle("sc", !!p && p.scrollTop > 4);
        /* 大标题跟着滚出去时淡出：顶栏玻璃只盖到 52px，硬切会在下沿留半个字 */
        const lt = p && p.querySelector(".lt");
        if (lt) {
          const k = Math.min(1, (p.scrollTop || 0) / 52);
          /* 斜率而非线性：滚到 30px 时就该基本看不见，否则下沿一直挂着半个字 */
          lt.style.opacity = k < 0.02 ? "" : String(Math.max(0, 1 - k * 1.7));
        }
      }

      function uiTab(t) {
        const bar = $("tabbar");
        const first = !bar.classList.contains("rdy");
        bar.style.setProperty("--i", TABS.indexOf(t));
        $("t-pg").textContent = TAB_NAMES[t] || "";
        if (first) requestAnimationFrame(() => requestAnimationFrame(() => bar.classList.add("rdy")));
        else {
          /* 连点时上一段动画可能还没结束，先摘掉再强制重排，否则新动画不会播 */
          bar.classList.remove("mv");
          void bar.offsetWidth;
          bar.classList.add("mv");
        }
        requestAnimationFrame(() => requestAnimationFrame(syncTop));
      }
      (function () {
        let raf = 0;
        document.querySelector(".main").addEventListener(
          "scroll",
          () => {
            if (!raf)
              raf = requestAnimationFrame(() => {
                raf = 0;
                syncTop();
              });
          },
          { capture: true, passive: true },
        );
        const bar = $("tabbar");
        bar.addEventListener("pointerdown", (e) => {
          if (e.target.closest(".tab")) bar.classList.add("press");
        });
        ["pointerup", "pointercancel", "pointerleave"].forEach((n) =>
          bar.addEventListener(n, () => bar.classList.remove("press")),
        );
        bar.addEventListener("animationend", () => bar.classList.remove("mv"));
      })();
      $("tabbar").addEventListener("click", (e) => {
        const b = e.target.closest("[data-tab]");
        if (b) switchTab(b.dataset.tab);
      });
      /* role=tablist 要配方向键，否则键盘用户被卡在当前标签上出不去 */
      $("tabbar").addEventListener("keydown", (e) => {
        const step = { ArrowLeft: -1, ArrowUp: -1, ArrowRight: 1, ArrowDown: 1 };
        const tabs = [...document.querySelectorAll(".tab")];
        const i = tabs.indexOf(document.activeElement);
        if (i < 0) return;
        let n = i;
        if (e.key === "Home") n = 0;
        else if (e.key === "End") n = tabs.length - 1;
        else if (step[e.key]) n = (i + step[e.key] + tabs.length) % tabs.length;
        else return;
        e.preventDefault();
        tabs[n].focus();
        switchTab(tabs[n].dataset.tab);
      });
      $("tok-ok").onclick = async () => {
        const el = $("tok");
        const err = $("tok-err");
        const btn = $("tok-ok");
        const v = el.value.trim().toLowerCase();
        const bad = (m) => {
          err.textContent = m;
          err.hidden = false;
          el.classList.add("bad");
          el.focus();
        };
        err.hidden = true;
        el.classList.remove("bad");
        if (!TOK_RE.test(v)) return bad("应为 32 位十六进制字符");
        busy(btn, true, "验证中…");
        let ok = false,
          netErr = "";
        try {
          ok = await probeStatus(v);
        } catch (e) {
          netErr = e && e.name === "AbortError" ? "验证超时，请重试" : "无法连接本机服务";
        }
        busy(btn, false);
        if (!ok) return bad(netErr || "令牌无效，请核对后重试");
        setToken(v);
        authTried = false;
        authWait = null;
        for (const j of JOBS) j.due = 0;
        toast("已保存令牌");
        kick(S.tab);
        try {
          await refreshStatus();
        } catch (e) {}
        if (S.tab !== "over") switchTab(S.tab);
      };
      $("tok").addEventListener("input", () => {
        $("tok").classList.remove("bad");
        $("tok-err").hidden = true;
      });
      $("tok").addEventListener("keydown", (e) => {
        if (e.key === "Enter") $("tok-ok").click();
      });
      document.addEventListener("visibilitychange", () => {
        if (!document.hidden) kick(S.tab);
      });
      /* 主题与玻璃存在服务端 AppOpt.json，首帧先按 auto 画，收到 status 后校正 */
      applyTheme();
      /* 软件渲染（模拟器、关掉硬件加速的 WebView）下 backdrop-filter 每帧重算，
         滚动会从 60 帧掉到十几帧，而且常常渲染不出模糊。从 WebGL renderer 认出来，
         直接切实色，宁可没有玻璃也不要卡 */
      (function () {
        try {
          const c = document.createElement("canvas");
          const gl = c.getContext("webgl") || c.getContext("experimental-webgl");
          /* 拿不到 WebGL 不等于没有合成器：KernelSU 的 WebView 里 getContext('webgl')
             经常返回 null，而 backdrop-filter 照样能渲染。按这个条件降级会把好机器
             也切成实色，所以这里只认明确的软件光栅 renderer */
          if (!gl) return;
          const ext = gl.getExtension("WEBGL_debug_renderer_info");
          const r = ext ? String(gl.getParameter(ext.UNMASKED_RENDERER_WEBGL) || "") : "";
          if (/swiftshader|llvmpipe|softwarerasterizer/i.test(r))
            document.documentElement.classList.add("noblur");
          const lose = gl.getExtension("WEBGL_lose_context");
          if (lose) lose.loseContext();
        } catch (e) {}
      })();

      const qtab = new URLSearchParams(location.search).get("tab");
      (async () => {
        tokenReady = initToken();
        try {
          await tokenReady;
        } catch (e) {}
        booted = true;
        switchTab(qtab || "over");
        kick("*");
        try {
          await refreshStatus();
        } catch (e) {}
        if (!S.cfg) loadCfg(true).catch(() => {});
      })();
