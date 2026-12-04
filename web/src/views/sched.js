      /*! pages js: sched */
      const RTX = new Set();
      job("schedcfg", "sched", 5e3, async () => {
        await Promise.all([loadCfg(true), loadRt(true)]);
        renderSched();
      });

      async function loadRt(quiet) {
        try {
          const d = await api("/api/rt");
          setS({ rt: d });
          return d;
        } catch (e) {
          if (!quiet) toast(e.message, { type: "err" });
          throw e;
        }
      }

      function renderSched() {
        renderRt();
        renderS7();
        renderLambdaApps();
        /* 模型详情跟 status 同源，切过来先用手上这份渲染，下一轮轮询补新的 */
        renderLambda(S.status && S.status.lambda);
        renderSg();
      }

      /* λmod 与 RT 同构（off / global / per_app），但没有匹配方式与上限：
         用户只需要决定「这个包允许按建议改绑核吗」。名单由规则页的「λ」按钮维护，
         这一页只列已经开着的，点一下即可关掉 */

      function renderLambdaApps() {
        const c = S.cfg;
        if (!c) return;
        const L = c.lambda || { mode: "off", apps: [] };
        document
          .querySelectorAll("#seg-lm button")
          .forEach((b) => b.classList.toggle("on", b.dataset.lm === L.mode));
        const list = (L.apps || []).filter((a) => a.enabled);
        $("lm-state").textContent =
          {
            off: "关闭：只计算建议，不改绑核",
            global: "全部应用：所有受管应用都按建议改绑核",
            per_app: list.length ? "按应用开启：" + list.length + " 个应用生效" : "按应用开启：还没有应用开启",
          }[L.mode] || "—";
        if (L.mode !== "per_app") {
          mount($("lm-apps"), "", "hidden");
          return;
        }
        if (!list.length) {
          mount(
            $("lm-apps"),
            '<div class="sub ph">还没有应用开启 λmod。到规则页打开应用，在「缓存亲和分核」里开启。</div>',
            "0",
          );
          return;
        }
        const html = list
          .map(
            (a) =>
              '<div class="rtrow" data-lmp="' +
              esc(a.pkg) +
              '"><div class="m"><span class="pk mono">' +
              esc(a.pkg) +
              '</span><span class="chip">已开启</span>' +
              '<button class="rtc on" aria-pressed="true" aria-label="' +
              esc(a.pkg) +
              ' λmod 已开启，点击关闭" data-lmon="' +
              esc(a.pkg) +
              '">λ</button></div></div>',
          )
          .join("");
        mount($("lm-apps"), html, html);
      }

      function renderRt() {
        const d = S.rt,
          c = S.cfg;
        if (d) {
          document
            .querySelectorAll("#seg-rt button")
            .forEach((b) => b.classList.toggle("on", b.dataset.rt === d.mode));
          const apps = (d.apps || []).filter((a) => a.enabled).length;
          const th = (d.threads || []).length;
          const cur = d.timeslice_current == null ? "—" : d.timeslice_current + " ms";
          const app = d.timeslice_applied == null ? "" : d.timeslice_applied + " ms";
          let txt =
            apps +
            " 个应用 · " +
            th +
            " 个线程 · 时间片 " +
            cur +
            (d.timeslice_applied != null ? "（配置 " + app + "）" : "");
          if (
            d.timeslice_current != null &&
            d.timeslice_applied != null &&
            d.timeslice_current !== d.timeslice_applied
          )
            txt += " · 内核值与配置不一致（可能被别的模块改回，重新选一次模式即会重写）";
          if (d.gate_open === false) txt += " · 闸门关闭";
          if (num(d.demoted) > 0) txt += " · 已降级 " + num(d.demoted);
          $("rt-state").textContent = txt;
          $("rt-state").style.color =
            d.gate_open === false ||
            (d.timeslice_current != null &&
              d.timeslice_applied != null &&
              d.timeslice_current !== d.timeslice_applied)
              ? "var(--warn-t)"
              : "";
          renderRtApps(d);
          $("rt-th-n").textContent = th;
          const list = d.threads || [];
          mount(
            $("rt-th"),
            list.length
              ? '<div class="h">线程</div><div class="h tar">TID</div>' +
                  list
                    .map(
                      (t) =>
                        '<div class="g1"><div class="ell">' +
                        esc(t.comm || "?") +
                        '</div><div class="sub ell">' +
                        esc(t.pkg || "") +
                        (t.pid ? " · 进程 " + num(t.pid) : "") +
                        '</div></div><div class="tar mono">' +
                        num(t.tid) +
                        "</div>",
                    )
                    .join("")
              : '<div class="sub gfull">当前没有线程使用实时优先级</div>',
            JSON.stringify(list),
          );
        }
        if (c) {
          document
            .querySelectorAll("#seg-unm button")
            .forEach((b) => b.classList.toggle("on", b.dataset.u === c.unmatched));
          /* 上限只在「全部应用」下有意义：按规则开启时每个应用各自一份，
             这个全局值改了不起作用，藏起来免得两处数字打架 */
          $("adv-rtmax-row").hidden = !(d && d.mode === "global");
          setVal($("v-rtmax"), c.rt_max);
          setVal($("v-rtts"), c.rt_timeslice);
          syncAdv();
        }
      }
      /* 应用级 RT 参数一律在规则页的应用编辑里改，调度页只读；
         这里只留一个按包名取当前配置的小工具 */

      function rtApp(pkg) {
        return ((S.rt && S.rt.apps) || []).find((x) => x.pkg === pkg);
      }

      function renderRtApps(d) {
        const mode = d.mode || "off";
        if (mode !== "per_app") {
          mount(
            $("rt-apps"),
            mode === "global"
              ? '<div class="sub ph">全部应用：命中规则的关键线程都会提升，不用逐个应用设置。</div>'
              : "",
            mode,
          );
          return;
        }
        const list = (d.apps || []).filter((a) => a.enabled);
        if (!list.length) {
          mount(
            $("rt-apps"),
            '<div class="sub ph">还没有应用开启 RT。到规则页打开应用，在「实时优先级」里开启。</div>',
            "0",
          );
          return;
        }
        const html = list
          .map((a) => {
            const open = RTX.has(a.pkg);
            /* 这一页只做状态：开没开、什么模式、上限多少。参数全在规则页的
               应用编辑里改，行本身就是展开入口，右侧箭头跟着它转 */
            return (
              '<div class="rtrow" data-rtp="' +
              esc(a.pkg) +
              '" role="button" tabindex="0" aria-expanded="' +
              (open ? "true" : "false") +
              '">' +
              '<div class="m"><span class="pk mono">' +
              esc(a.pkg) +
              "</span>" +
              /* 这一页只做状态：列出来的就是已经开了 RT 的应用，
                 行里再放一个「RT」开关等于自己跟自己重复，点关了还得回
                 规则页重新配。开/关统一在规则页的应用弹层里做 */
              '<span class="chip">' +
              (a.mode === "auto" ? "自动" : "点名 " + (a.patterns || []).length) +
              '</span><span class="chev" aria-hidden="true"></span></div>' +
              (open
                ? '<div class="sub2 gap6"><span class="sub">上限</span><span class="mono">' +
                  num(a.max) +
                  '</span><span class="sub">· 每进程</span></div>' +
                  '<div class="sub2"><span class="sub ell">' +
                  (a.mode === "auto"
                    ? "自动选择关键线程"
                    : "点名：" + (a.patterns || []).join("、")) +
                  '</span><button class="btn sm ghost mla" data-rtgo="' +
                  esc(a.pkg) +
                  '">去规则页配置</button></div>'
                : "") +
              "</div>"
            );
          })
          .join("");
        mount($("rt-apps"), html, html);
      }
      $("rt-apps").addEventListener("click", (e) => {
        const go = e.target.closest("[data-rtgo]");
        /* 上限、点名、自动都在规则页的应用编辑里，这一步只是跳过去 */
        if (go) {
          switchTab("rules");
          return openApp(go.dataset.rtgo);
        }
        /* 点行本身展开/收起参数；行内已没有开关，剩下「去规则页配置」这一个按钮 */
        if (e.target.closest("button")) return;
        const row = e.target.closest("[data-rtp]");
        if (!row) return;
        const p = row.dataset.rtp;
        if (RTX.has(p)) RTX.delete(p);
        else RTX.add(p);
        renderRtApps(S.rt || { apps: [] });
      });
      $("seg-lm").addEventListener("click", async (e) => {
        const b = e.target.closest("[data-lm]");
        if (!b) return;
        try {
          markSeg("seg-lm", "data-lm", b.dataset.lm);
          await api("/api/lambda", { mode: b.dataset.lm });
          toast("已切换");
          await loadCfg(true);
          renderLambdaApps();
          recheckCfg();
        } catch (err) {
          toast(err.message, { type: "err" });
          /* 失败要拉回服务端现状，别让分段停在没写进配置的那一档 */
          await loadCfg(true).catch(() => {});
          renderLambdaApps();
        }
      });
      $("lm-apps").addEventListener("click", async (e) => {
        const b = e.target.closest("[data-lmon]");
        if (!b) return;
        const pkg = b.dataset.lmon;
        /* 列表只列开着的行，点一下就是关；先落界面再发请求，失败回滚 */
        b.classList.remove("on");
        b.setAttribute("aria-pressed", "false");
        try {
          await api("/api/lambda/app", { pkg: pkg, enabled: false });
          await loadCfg(true);
          renderLambdaApps();
        } catch (err) {
          toast(err.message, { type: "err" });
          await loadCfg(true).catch(() => {});
          renderLambdaApps();
        }
      });
      $("seg-rt").addEventListener("click", async (e) => {
        const b = e.target.closest("[data-rt]");
        if (!b) return;
        try {
          markSeg("seg-rt", "data-rt", b.dataset.rt);
          await api("/api/rt", { mode: b.dataset.rt });
          toast("已切换");
          await loadRt(true);
          await loadCfg(true);
          /* RT 状态来自 /api/rt，与配置不是同一份数据，校正也要读那个口 */
          setTimeout(() => loadRt(true).catch(() => {}), 600);
          kick("rules");
        } catch (err) {
          toast(err.message, { type: "err" });
        }
      });

      function renderS7() {
        const c = S.cfg;
        if (!c) return;
        const mode = ["off", "shadow", "on"][num(c.sched_mode)] || "off";
        document.querySelectorAll("#seg-s7 button").forEach((b) => b.classList.toggle("on", b.dataset.s7 === mode));
        /* 档位含义写在控件下面：折叠说明里那句话没人会主动展开 */
        $("s7-mean").textContent =
          {
            off: "关闭：不做跨层迁移，线程停在哪一层就一直在那一层。",
            shadow: "观察：只记录「本该迁走」的线程，不执行迁移，用来验证判断准不准。",
            on: "开启：某层过载时把非关键线程迁到较空闲的一层，过载解除后迁回。",
          }[mode] || "—";
        $("s7-tip").hidden = !(mode !== "off" && num(c.cluster_levels) < 2);
        const kv = [
          ["轮次", c.sched_ticks],
          ["候选", c.sched_would],
          ["已迁移", c.sched_moved],
          ["失败", c.sched_failed],
          ["拦回", c.sched_bounced],
          ["冻结", c.sched_frozen],
          ["阻塞", c.sched_blocked],
        ];
        mount(
          $("s7-kv"),
          kv
            .map(([k, v]) => {
              const bad = (k === "失败" || k === "阻塞") && num(v) > 0;
              return (
                "<div" +
                (bad ? ' class="bad"' : "") +
                "><b>" +
                num(v) +
                "</b><span>" +
                k +
                "</span></div>"
              );
            })
            .join(""),
          JSON.stringify(kv),
        );
        const load = Array.isArray(c.sched_load) ? c.sched_load : [-1, -1, -1];
        /* 顺序按 README：e-core 小核 / p-core 大核 / hp-core 超大核 */
        const names = [
          ["小核", "e"],
          ["大核", "p"],
          ["超大核", "hp"],
        ];
        mount(
          $("s7-bars"),
          names
            .map(([n, k], i) => {
              const v = num(load[i]);
              const w = v < 0 ? 0 : Math.max(0, Math.min(100, v / 10));
              return (
                '<div class="b"><span class="n">' +
                n +
                '</span><span class="t"><i style="width:' +
                w +
                "%;background:var(--" +
                k +
                ')"></i></span>' +
                '<span class="v">' +
                (v < 0 ? "—" : v / 10 + "%") +
                "</span></div>"
              );
            })
            .join(""),
          load.join(","),
        );
        const skip = c.sched_skip || [],
          labels = c.sched_skip_labels || [];
        const chips = skip.map((v, i) => (num(v) ? (labels[i] || "?") + " " + num(v) : "")).filter(Boolean);
        mount(
          $("s7-skip"),
          chips.length ? chips.map((t) => '<span class="chip">' + esc(t) + "</span>").join("") : "",
          chips.join("|"),
        );
        $("s7-last").textContent =
          mode === "off" ? "已关闭" : (c.sched_state || "—") + (c.sched_last ? " · " + c.sched_last : "");
        $("s7-last").hidden = mode === "off";
      }
      $("seg-s7").addEventListener("click", async (e) => {
        const b = e.target.closest("[data-s7]");
        if (!b) return;
        try {
          markSeg("seg-s7", "data-s7", b.dataset.s7);
          const r = await api("/api/sched", { mode: b.dataset.s7 });
          toast(r.inactive ? "已写入，但当前只有 1 个核心层，不会生效" : "已切换");
          await loadCfg(true);
          renderS7();
          recheckCfg();
        } catch (err) {
          toast(err.message, { type: "err" });
        }
      });

      function renderSg() {
        const c = S.cfg;
        if (!c) return;
        const tk = c.sysgroup === "takeover";
        setSw($("sw-takeover"), tk);
        $("sg-state").textContent = tk ? "规则优先，系统分组不再限制绑核" : "沿用系统分组，冲突时跳过该线程";
        const own = c.group !== "mask";
        document
          .querySelectorAll("#seg-group button")
          .forEach((b) => b.classList.toggle("on", (b.dataset.g === "own") === own));
      }
      $("sw-takeover").onclick = () => {
        const c = S.cfg || {};
        const on = c.sysgroup !== "takeover";
        const go = async (v) => {
          try {
            await api("/api/adv", { sysgroup: v ? "takeover" : "respect" });
            toast(v ? "已改为由本模块接管分组" : "已改为遵循系统分组");
            await loadCfg(true);
            renderSg();
          } catch (e) {
            toast(e.message, { type: "err" });
          }
        };
        if (!on) return go(false);
        confirmSheet({
          title: "强制绑核",
          msg: "开启后后台应用也会占用大核，待机功耗会上升。确定开启？",
          ok: "开启",
          onOk: () => go(true),
        });
      };
      /* 3.3.6 名单编辑：标签点一下即移除，回车/按钮新增。
         走的是 rule_edit 的累加语义，配置文件里其它行一字节不动 */

      const NAME_ED = [
        { list: "set-pin-list", inp: "set-pin-in", add: "set-pin-add", ep: "/api/pin/app" },
        { list: "set-bl-list", inp: "set-bl-in", add: "set-bl-add", ep: "/api/names", key: "blacklist" },
        { list: "set-ex-list", inp: "set-ex-in", add: "set-ex-add", ep: "/api/names", key: "exempt" },
      ];

      function renderNames() {
        const c = S.cfg || {};
        NAME_ED.forEach((ed) => {
          const el = $(ed.list);
          if (!el) return;
          const items = ed.key
            ? c[ed.key] || []
            : (c.pin_apps || []).slice().sort((a, b) => String(a).localeCompare(String(b)));
          el.innerHTML = items.length
            ? items
                .map(
                  (n) =>
                    '<button class="chip" data-n="' +
                    esc(n) +
                    '" title="点击移除">' +
                    esc(n) +
                    "</button>",
                )
                .join("")
            : '<span class="sub">（空）</span>';
        });
        const lv = c.log_level || "inf";
        document.querySelectorAll("#seg-log button").forEach((b) => b.classList.toggle("on", b.dataset.ll === lv));
        $("log-src").textContent = "当前来自" + (c.log_source || "默认") + "；改这里会写 @log.level";
      }

      const PIN_IN = $("set-pin-in");

      function pinBody(raw) {
        const parts = String(raw || "").trim().split(/[ 	]+/);
        const pkg = parts[0] || "";
        const thread = parts.slice(1).join(" ");
        const bad = pkgErr(pkg);
        if (bad) return { err: bad };
        if (thread && threadErr(thread)) return { err: threadErr(thread) };
        return { pkg: pkg, thread: thread };
      }

      async function namesWrite(ed, body) {
        try {
          await api(ed.ep, body);
          await loadCfg(true);
          renderNames();
          const inp = $(ed.inp);
          if (inp) inp.value = "";
          toast("已更新");
        } catch (e) {
          toast(e.message, { type: "err" });
        }
      }
      NAME_ED.forEach((ed) => {
        const inp = $(ed.inp);
        const run = () => {
          const raw = String(inp.value || "").trim();
          if (!raw) return toast("请输入包名", { type: "err" });
          if (ed.key) {
            const bad = pkgErr(raw);
            if (bad) return toast(bad, { type: "err" });
            return namesWrite(ed, { key: ed.key, pkg: raw, on: true });
          }
          const b = pinBody(raw);
          if (b.err) return toast(b.err, { type: "err" });
          return namesWrite(ed, { pkg: b.pkg, thread: b.thread, on: true });
        };
        $(ed.add).onclick = run;
        inp.addEventListener("keydown", (e) => {
          if (e.key !== "Enter") return;
          e.preventDefault();
          run();
        });
        $(ed.list).addEventListener("click", (e) => {
          const chip = e.target.closest("[data-n]");
          if (!chip) return;
          const raw = chip.dataset.n;
          if (ed.key) return namesWrite(ed, { key: ed.key, pkg: raw, on: false });
          const b = pinBody(raw);
          if (b.err) return toast(b.err, { type: "err" });
          return namesWrite(ed, { pkg: b.pkg, thread: b.thread, on: false });
        });
      });
      $("seg-log").addEventListener("click", async (e) => {
        const b = e.target.closest("[data-ll]");
        if (!b) return;
        try {
          markSeg("seg-log", "data-ll", b.dataset.ll);
          await api("/api/log", { level: b.dataset.ll });
          toast("已切换日志级别");
          await loadCfg(true);
          renderNames();
          /* 日志门槛是全局原子量，重解析晚一拍时上面的重画会退回旧档；
             再校正一次，用户点的那一档才算真正落到界面上 */
          recheckCfg();
        } catch (err) {
          toast(err.message, { type: "err" });
        }
      });
      $("seg-group").addEventListener("click", async (e) => {
        const b = e.target.closest("[data-g]");
        if (!b) return;
        try {
          markSeg("seg-group", "data-g", b.dataset.g);
          await api("/api/behavior", { key: "group", on: b.dataset.g === "own" });
          toast("已更新");
          await loadCfg(true);
          renderSg();
          recheckCfg();
        } catch (err) {
          toast(err.message, { type: "err" });
        }
      });
      /* 未匹配线程是二选一，属于「点了就该生效」的那类，不再等保存按钮 */
      $("seg-unm").addEventListener("click", async (e) => {
        const b = e.target.closest("[data-u]");
        if (!b) return;
        const want = b.dataset.u;
        if (want === (S.cfg || {}).unmatched) return;
        try {
          markSeg("seg-unm", "data-u", want);
          await api("/api/adv", { unmatched: want });
          toast(want === "all" ? "已放开全核" : "已改为保持原样");
          await loadCfg(true);
          renderRt();
          recheckCfg();
        } catch (err) {
          toast(err.message, { type: "err" });
        }
      });
      /* 两个步进器只是候选值：改完才冒出「保存」，也才写配置。
         每个字段一个按钮（与设置页同一套规则），卡片标题与折叠条上只挂一个汇总提示 */

      function advDirty(k) {
        const c = S.cfg || {};
        return k === "rtmax"
          ? num($("v-rtmax").value) !== num(c.rt_max)
          : num($("v-rtts").value) !== num(c.rt_timeslice);
      }

      function syncAdv() {
        const a = advDirty("rtmax"),
          b = advDirty("rtts");
        document.querySelectorAll("[data-adv]").forEach((btn) => {
          btn.hidden = !advDirty(btn.dataset.adv);
        });
        $("v-rtmax-d").hidden = !a;
        $("v-rtts-d").hidden = !b;
        $("adv-dirty").hidden = !(a || b);
        $("adv-badge").hidden = !(a || b);
      }
      document.querySelectorAll("[data-adv]").forEach((btn) => {
        btn.onclick = async () => {
          const k = btn.dataset.adv;
          const v = num(k === "rtmax" ? $("v-rtmax").value : $("v-rtts").value);
          const hi = k === "rtmax" ? 8 : 100;
          if (v < 1 || v > hi)
            return toast(
              k === "rtmax" ? "每应用上限需在 1-8 之间" : "时间片需在 1-100 ms 之间",
              { type: "err" },
            );
          const body = k === "rtmax" ? { rt_max: v } : { rt_timeslice: v };
          busy(btn, true);
          try {
            await api("/api/adv", body);
            toast("已保存");
            await loadCfg(true);
            renderRt();
          } catch (e) {
            toast(e.message, { type: "err" });
          } finally {
            busy(btn, false);
          }
        };
      });
      ["v-rtmax", "v-rtts"].forEach((id) => {
        $(id).addEventListener("input", syncAdv);
        $(id).addEventListener("blur", () => {
          const hi = id === "v-rtmax" ? 8 : 100;
          $(id).value = Math.max(1, Math.min(hi, num($(id).value)));
          syncAdv();
        });
      });
      document.querySelectorAll("[data-st]").forEach((b) => {
        b.onclick = () => {
          const [k, d] = b.dataset.st.split(":");
          const el = k === "rtmax" ? $("v-rtmax") : $("v-rtts");
          const hi = k === "rtmax" ? 8 : 100;
          el.value = Math.max(1, Math.min(hi, num(el.value) + +d));
          syncAdv();
        };
      });
