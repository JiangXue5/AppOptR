      /*! pages js: settings */
      function applyTheme() {
        const auto = S.theme === "auto";
        const dark =
          S.theme === "dark" || (auto && window.matchMedia && matchMedia("(prefers-color-scheme:dark)").matches);
        document.documentElement.dataset.theme = dark ? "dark" : "light";
        const m = $("mtc");
        if (m) m.content = dark ? "#000000" : "#f7f7f7";
        document
          .querySelectorAll("#seg-theme button")
          .forEach((b) => b.classList.toggle("on", b.dataset.th === S.theme));
      }
      /* 液态玻璃开关：关掉就把底栏/顶栏切成实色，窗口背景仍然保留 */

      function applyGlass() {
        const on = S.glass !== false;
        document.documentElement.classList.toggle("noglass", !on);
        const b = $("sw-glass");
        if (b) {
          b.classList.toggle("on", on);
          b.setAttribute("aria-checked", String(on));
        }
      }
      /* 记住的是「上次选的样子」，所以两项都在改动后立刻落盘；
         写失败不提示：样式已经生效，下次打开退回默认又不影响任何功能 */
      function applyUiPrefs() {
        applyTheme();
        applyGlass();
      }
      $("sw-glass").addEventListener("click", () => {
        S.glass = S.glass === false;

        applyGlass();
        saveUi({ glass: S.glass }).catch(() => {});
        toast(S.glass ? "已开启磨砂玻璃" : "已改为实色底板");
      });
      S.glass = true;
      applyGlass();
      if (window.matchMedia) {
        const mq = matchMedia("(prefers-color-scheme:dark)");
        const fn = () => {
          if (S.theme === "auto") applyTheme();
        };
        mq.addEventListener ? mq.addEventListener("change", fn) : mq.addListener(fn);
      }
      $("seg-theme").addEventListener("click", (e) => {
        const b = e.target.closest("[data-th]");
        if (!b) return;
        if (S.theme === b.dataset.th) return;
        S.theme = b.dataset.th;

        applyTheme();
        saveUi({ theme: S.theme }).catch(() => {});
        toast(S.theme === "auto" ? "已跟随系统" : S.theme === "dark" ? "已切换为深色" : "已切换为浅色");
      });
      job("cfgset", "set", 1e4, async () => {
        await loadCfg(true);
        renderCfg();
      });
      /* 配置变了要就地刷新控件，不能只在设置页重画。
         开关散落在设置页与调度页（高级设置：显式接管 / 跟随 / 强制绑核），
         以前 loadCfg 只在 S.tab==="set" 时调 renderCfg，调度页那几颗开关
         点了以后 toast 说「已开启」，界面还是一颗关着的开关 */

      /* 分段控件（.seg）：选中格由一个 on 类决定。
         写回后靠「再拉一次 /api/config 然后重画」会有个时间差：POST 只保证
         文件写成功，内存里的生效配置由主循环重解析，慢一拍时立刻 GET 到的
         还是旧值——按旧值重画等于把用户刚点的选择抹回去。日志级别就卡在
         这一步：点了「调试」，900 毫秒后还是停在「常规」。
         所以分两步：点下去先就地翻面（不依赖任何网络往返），落地后再用
         服务端值校正。校正放在 paintSegs 里，任何一次 loadCfg 都会带上 */
      function markSeg(id, attr, val) {
        const el = $(id);
        if (!el || val == null) return;
        el.querySelectorAll("[" + attr + "]").forEach((b) =>
          b.classList.toggle("on", b.getAttribute(attr) === String(val)),
        );
      }
      function paintSegs() {
        const c = S.cfg;
        if (!c) return;
        markSeg("seg-log", "data-ll", c.log_level || "inf");
        markSeg("seg-group", "data-g", c.group === "mask" ? "mask" : "own");
        markSeg("seg-unm", "data-u", c.unmatched || "keep");
        markSeg("seg-s7", "data-s7", ["off", "shadow", "on"][num(c.sched_mode)] || "off");
        markSeg("seg-mode", "data-mode", c.mode);
      }
      /* 「文件已写、内存还没换」的那一拍：600 毫秒后再拉一次配置。
         拉到的值服务端已经落地，paintSegs 随之把乐观翻面校正成真相 */
      function recheckCfg(ms) {
        setTimeout(() => {
          loadCfg(true).catch(() => {});
        }, ms || 600);
      }

      function paintCfg() {
        document.querySelectorAll("[data-bk]").forEach((b) => setSw(b, bkState(b.dataset.bk)));
        paintSegs();
      }

      async function loadCfg(quiet) {
        try {
          const d = await api("/api/config");
          begin("cfg");
          setS({ cfg: d });
          settle("cfg");
          return d;
        } catch (e) {
          settle("cfg", e);
          if (!quiet) toast(e.message, { type: "err" });
          throw e;
        }
      }

      function setVal(el, v) {
        if (el && document.activeElement !== el) el.value = v == null ? "" : String(v);
      }

      function renderCfg() {
        const d = S.cfg;
        if (!d) return;
        document
          .querySelectorAll("#seg-mode button")
          .forEach((b) => b.classList.toggle("on", num(b.dataset.mode) === num(d.mode)));
        $("set-mode-sub").textContent =
          "当前生效：" + modeLabel(d.mode_active) + (d.ebpf_available ? "" : "（此设备不支持事件模式）");
        document.querySelectorAll('#seg-mode button[data-mode="1"]').forEach((b) => {
          b.style.opacity = d.ebpf_available ? "" : "0.45";
          b.title = d.ebpf_available ? "" : "该设备不支持 eBPF";
        });
        setVal($("set-int"), d.interval);
        setVal($("set-cp"), d.cpuset_name);
        setVal($("set-cf"), d.config_file);
        Object.keys(SAVE_FIELDS).forEach(syncField);
        $("set-cp-sub").textContent = d.cpuset_enabled ? "已启用" : "不可用，只写亲和性";
        document.querySelectorAll("[data-bk]").forEach((b) => setSw(b, bkState(b.dataset.bk)));
        renderNames();
      }

      function bkState(k) {
        const c = S.cfg || {};
        if (k === "screen") return c.screen === "relax";
        if (k === "foreground_demote") return !!c.demote;
        if (k === "auto_assign") return !!c.auto_assign;
        if (k === "pmu") return !!c.pmu;
        if (k === "pin") return !!c.pin;
        if (k === "follow") return !!c.follow;
        return !!c.pmu_alloc;
      }
      document.querySelectorAll("[data-bk]").forEach((b) => {
        b.onclick = async () => {
          const k = b.dataset.bk,
            on = !bkState(k);
          const put = async () => {
            /* 先翻界面再发请求：开关这种二态控件，等网络回来才动会让人以为没点上。
               失败时 loadCfg 会把真实现状拉回来 */
            setSw(b, on);
            try {
              await api("/api/behavior", { key: k, on: on });
              toast(on ? "已开启" : "已关闭");
              await loadCfg(true);
            } catch (e) {
              toast(e.message, { type: "err" });
              await loadCfg(true).catch(() => {});
              renderNames();
            }
          };
          /* 显式接管是危险项：它会把名单里的线程搬进本模块组，外部加核被削 */
          if (k === "pin" && on) {
            if (!(S.cfg && (S.cfg.pin_apps || []).length))
              return toast("先在下面把应用加进接管名单", { type: "err" });
            return confirmSheet({
              title: "显式接管",
              msg: "开启后名单内的线程会被搬进本模块的组，组上限会削掉外部加核；后台限制仍然生效。确定开启？",
              ok: "开启",
              danger: true,
              onOk: put,
            });
          }
          return put();
        };
      });
      $("seg-mode").addEventListener("click", async (e) => {
        const b = e.target.closest("[data-mode]");
        if (!b) return;
        try {
          markSeg("seg-mode", "data-mode", b.dataset.mode);
          await api("/api/config", { mode: num(b.dataset.mode) });
          toast("已切换");
          await loadCfg(true);
          recheckCfg();
          kick("sched");
        } catch (err) {
          toast(err.message, { type: "err" });
        }
      });
      /* 三个文本/数值项共用一套「改了才出现保存按钮」的规则：
         输回原值就自动收起来，避免用户以为还有未保存的东西 */

      const SAVE_FIELDS = { interval: 1, cpuset: 1, file: 1 };

      function fieldDirty(k) {
        const c = S.cfg || {};
        if (k === "interval") return num($("set-int").value) !== num(c.interval);
        if (k === "cpuset") return $("set-cp").value.trim() !== String(c.cpuset_name || "");
        return $("set-cf").value.trim() !== String(c.config_file || "");
      }

      function syncField(k) {
        const d = fieldDirty(k);
        const btn = document.querySelector('[data-save="' + k + '"]');
        const hint = $("set-" + (k === "interval" ? "int" : k === "cpuset" ? "cp" : "cf") + "-d");
        if (btn) btn.hidden = !d;
        if (hint) hint.hidden = !d;
        return d;
      }
      Object.keys(SAVE_FIELDS).forEach((k) => {
        const inp = $("set-" + (k === "interval" ? "int" : k === "cpuset" ? "cp" : "cf"));
        inp.addEventListener("input", () => syncField(k));
        inp.addEventListener("keydown", (e) => {
          if (e.key !== "Enter") return;
          e.preventDefault();
          const b = document.querySelector('[data-save="' + k + '"]');
          if (b && !b.hidden) b.click();
        });
      });
      document.querySelectorAll("[data-save]").forEach((b) => {
        b.onclick = async () => {
          const k = b.dataset.save;
          let body;
          if (k === "interval") {
            const n = num($("set-int").value);
            if (n < 1 || n > 3600) return toast("间隔需在 1-3600 秒之间", { type: "err" });
            body = { interval: n };
          } else if (k === "cpuset") {
            const v = $("set-cp").value.trim();
            if (!v) return toast("请输入目录名", { type: "err" });
            body = { cpuset_name: v };
          } else {
            const v = $("set-cf").value.trim();
            if (!v) return toast("请输入配置文件路径", { type: "err" });
            body = { config_file: v };
          }
          busy(b, true);
          try {
            await api("/api/config", body);
            toast("已保存");
            await loadCfg(true);
            syncField(k);
            kick("sched");
          } catch (e) {
            toast(e.message, { type: "err" });
          } finally {
            busy(b, false);
          }
        };
      });
      $("set-token").onclick = () => showGate();
      $("set-tokclr").onclick = () => {
        ls.del(TOK_KEY);
        TOKEN = "";
        authTried = 0;
        authWait = null;
        toast("已清除本地令牌");
        showGate();
      };
      $("go-about").onclick = () => $("p-about").classList.add("on");
      $("go-donate").onclick = () => $("p-donate").classList.add("on");
      document
        .querySelectorAll("[data-back]")
        .forEach((b) => (b.onclick = () => b.closest(".page2").classList.remove("on")));
      $("donate-ali").onclick = () => {
        location.href = "https://qr.alipay.com/tsx183072iwa3igjxm5fjb6";
      };
