      /*! pages js: rules */
      /* limit 是当前已渲染的条数：规则上千条时一次性拼字符串会卡住主线程，
         先铺 60 条，剩下的按「显示更多」增量加 */
      const PAGE = 60;

      const F = { q: "", ff: "all", limit: PAGE };
      MORE.rules = {
        more() { F.limit += PAGE; renderRules(); },
        less() { F.limit = PAGE; renderRules(); },
      };

      async function loadRules() {
        try {
          const d = await api("/api/rules");
          setS({ rules: d });
          if (!S.status)
            try {
              const st = await api("/api/status");
              setS({ status: st });
              setTopo(st);
            } catch (e) {}
        } catch (e) {
          toast(e.message, { type: "err" });
        }
      }
      job("rules", "rules", 3e4, loadRules);

      function filteredGroups() {
        const gs = (S.rules && S.rules.rules) || [];
        const q = F.q.trim().toLowerCase();
        return gs.filter((g) => {
          /* 搜索同时匹配线程名：想看「谁绑了 RenderThread」时不必先记住包名 */
          if (q && !String(g.pkg).toLowerCase().includes(q) && !g.items.some((it) => String(it.thread || "").toLowerCase().includes(q)))
            return false;
          if (F.ff === "rt") return !!g.rt;
          if (F.ff === "thread") return g.items.some((it) => it.thread);
          if (F.ff === "pkg") return !g.items.some((it) => it.thread);
          return true;
        });
      }
      /* 格式无效的行要能让用户当场看到「哪一行、错在哪」。
         后端只给前 3 条样本（横幅一行放不下），其余只报总数 */

      function renderBadRules() {
        const st = S.status || {};
        const n = num(st.parse_fail);
        const box = $("r-bad");
        if (!(n > 0)) {
          box.hidden = true;
          mount(box, "", "0");
          return;
        }
        box.hidden = false;
        const rows = st.parse_fail_lines || [];
        const rest = n - rows.length;
        const head =
          '<div class="card pad mb10"><div class="h2 mt0">' +
          esc(n + " 行没有生效") +
          '</div><div class="sub">下面这些行没被解析成规则或指令，改好或删掉后保存即会重新加载。' +
          esc(rest > 0 ? "只列前 " + rows.length + " 行，其余 " + rest + " 行按同样方式检查。" : "") +
          '</div><div class="rbad mt10">' +
          rows
            .map(
              (x) =>
                '<div class="brow"><div class="hd"><span class="no">' +
                esc(x.line ? "第 " + x.line + " 行" : "配置结尾") +
                '</span><span class="code">' +
                esc(x.text || "") +
                '</span></div><div class="why">' +
                esc(x.why || "格式无效（原因未记录）") +
                "</div></div>",
            )
            .join("") +
          "</div></div>";
        mount(box, head, n + "|" + rows.map((x) => x.line + x.text + x.why).join("|"));
      }
      /* 线程名超长被截断、但规则仍然生效的行。
         不能混进上面那张「没有生效」的卡片：卡片写着「删掉」，用户照做就
         把一条本来能命中的规则删了。标题必须点明「已生效」和截断后的名字 */

      function renderNoteRules() {
        const st = S.status || {};
        const n = num(st.parse_note);
        const box = $("r-note");
        if (!(n > 0)) {
          box.hidden = true;
          mount(box, "", "0");
          return;
        }
        box.hidden = false;
        const rows = st.parse_note_lines || [];
        const rest = n - rows.length;
        const head =
          '<div class="card pad mb10"><div class="h2 mt0">' +
          esc(n + " 行线程名超长，已截断生效") +
          '</div><div class="sub">内核 comm 最多 15 字节（TASK_COMM_LEN 固定，AppOpt 改不了），' +
          '再长的名字在 /proc 里也只存前 15 字节。下面这些规则的线程名更长，已按前 15 字节匹配，规则照常工作。' +
          esc(rest > 0 ? "只列前 " + rows.length + " 行，其余 " + rest + " 行按同样方式处理。" : "") +
          '</div><div class="rbad rnote mt10">' +
          rows
            .map(
              (x) =>
                '<div class="brow"><div class="hd"><span class="no">' +
                esc(x.line ? "第 " + x.line + " 行" : "配置结尾") +
                '</span><span class="code">' +
                esc(x.text || "") +
                '</span></div><div class="why">' +
                esc(x.why || "线程名超出内核上限，已截断") +
                "</div></div>",
            )
            .join("") +
          "</div></div>";
        mount(box, head, n + "|" + rows.map((x) => x.line + x.text + x.why).join("|"));
      }

      function renderRules() {
        renderNoteRules();
        renderBadRules();
        const all = (S.rules && S.rules.rules) || [];
        const gs = filteredGroups();
        $("rq").placeholder = F.q
          ? "匹配 " + gs.length + "/" + all.length + " 个应用"
          : "共 " + all.length + " 个应用";
        $("rq-x").hidden = !F.q;
        const box = $("r-list");
        if (!gs.length) {
          mount(
            box,
            all.length
              ? '<div class="empty"><svg viewBox="0 0 24 24"><circle cx="11" cy="11" r="7"/><path d="M20 20l-3.5-3.5"/></svg><div>没有匹配的应用</div></div>'
              : '<div class="empty"><svg viewBox="0 0 24 24"><path d="M4 7h16M4 12h10M4 17h7"/><path d="M18 14v6M15 17h6"/></svg><div>还没有规则</div>' +
                  '<button class="btn" data-act="add">添加第一个应用</button></div>',
            all.length ? "0" : "empty",
          );
          return;
        }
        const shown = gs.slice(0, F.limit);
        const html = shown
          .map((g) => {
            const pkgIt = g.items.find((it) => !it.thread);
            const set = pkgIt ? specSet(pkgIt.spec) : unionSpec(g.items);
            const nt = g.items.filter((it) => it.thread).length;
            /* 靠线程名命中时把命中的名字写出来，否则用户看不出这行为什么在结果里 */
            const q = F.q.trim().toLowerCase();
            const hitTh =
              q && !String(g.pkg).toLowerCase().includes(q)
                ? (g.items.find((it) => String(it.thread || "").toLowerCase().includes(q)) || {}).thread || ""
                : "";
            /* 行内不再放开关：RT 与 λmod 都收进应用编辑里，列表只做浏览，
               一行一个包名 + 范围条，扫起来更快，也不会误触 */
            return (
              '<div class="rrow" data-pkg="' +
              esc(g.pkg) +
              '" role="button" tabindex="0">' +
              '<div class="l1"><span class="pk">' +
              pkgHTML(g.pkg) +
              (g.bl ? ' <span class="chip">黑名单</span>' : "") +
              (g.ex ? ' <span class="chip">不接管</span>' : "") +
              "</span></div>" +
              '<div class="l2"><span class="strip">' +
              stripHTML(set) +
              "</span>" +
              '<span class="c">' +
              (hitTh ? "线程 " + esc(hitTh) : nt ? nt + " 条线程规则" : "仅包级") +
              "</span></div></div>"
            );
          })
          .join("");
        const more = moreBarHTML({
          id: "rules",
          total: gs.length,
          shown: shown.length,
          unit: "个",
          expanded: F.limit > PAGE,
          controls: "r-list",
        });
        mount(box, html + more, html + more);
      }
      /* 搜索防抖：逐字重排上百行会在低端机上掉帧，120ms 内只渲染最后那次 */

      let rqT = null;
      $("rq").addEventListener("input", () => {
        F.q = $("rq").value;
        $("rq-x").hidden = !F.q;
        clearTimeout(rqT);
        rqT = setTimeout(() => {
          F.limit = PAGE;
          renderRules();
        }, 120);
      });
      $("rq-x").onclick = () => {
        F.q = "";
        F.limit = PAGE;
        $("rq").value = "";
        renderRules();
      };
      $("rq-f").addEventListener("click", (e) => {
        const b = e.target.closest("[data-f]");
        if (!b) return;
        F.ff = b.dataset.f;
        F.limit = PAGE;
        document.querySelectorAll("#rq-f .fchip").forEach((x) => x.classList.toggle("on", x === b));
        renderRules();
      });
      $("r-list").addEventListener("click", async (e) => {
        if (e.target.closest('[data-act="add"]')) {
          openApp(null);
          return;
        }
        const row = e.target.closest("[data-pkg]");
        if (row) openApp(row.dataset.pkg);
      });
      /* 行本身可聚焦：键盘用 Enter/空格 打开编辑面板 */
      $("r-list").addEventListener("keydown", (e) => {
        if (e.key !== "Enter" && e.key !== " ") return;
        const row = e.target.closest("[data-pkg]");
        if (!row) return;
        e.preventDefault();
        openApp(row.dataset.pkg);
      });
      $("r-add").onclick = () => openApp(null);

      let edit = null;

      async function ensureTopo() {
        if (CORE.all.size) return;
        try {
          if (!S.status) setS({ status: await api("/api/status") });
          setTopo(S.status);
        } catch (e) {}
      }

      async function openApp(pkg) {
        await ensureTopo();
        /* RT 与规则写在同一张表里，打开前必须拿到当前 RT 配置，
           否则线程行的 RT 徽章会全部显示成「未开启」 */
        await loadRt(true).catch(() => {});
        /* 从调度页「去规则页配置」直接跳过来时，规则可能还没加载完
           （切页的 loadRules 是异步的），此时按包名找不到就直接返回，
           弹层会停在空壳上。缺这一条就补一次，找不到才真返回 */
        const find = () => (pkg ? ((S.rules && S.rules.rules) || []).find((x) => x.pkg === pkg) : null);
        let g = find();
        if (pkg && !g) {
          await loadRules().catch(() => {});
          g = find();
        }
        if (pkg && !g) return;
        const pkgIt = g ? g.items.find((it) => !it.thread) : null;
        const rta = pkg ? rtApp(pkg) : null;
        const rtNamed = new Set(rta && rta.mode === "names" ? rta.patterns || [] : []);
        edit = {
          oldPkg: g ? g.pkg : "",
          oldThreads: new Set(g ? g.items.filter((it) => it.thread).map((it) => it.thread) : []),
          hadPkg: !!pkgIt,
          rows: (g ? g.items.filter((it) => it.thread) : []).map((it) => ({
            thread: it.thread,
            spec: it.spec,
            picker: null,
            open: false,
            rt: rtNamed.has(it.thread),
          })),
          pkgSpec: pkgIt ? pkgIt.spec : "",
          pkgPicker: null,
          /* RT 三种状态：自动 / 点名（勾了线程）/ 关。放在同一张表里，
             保存时一起提交，用户不用再去调度页配一遍 */
          rtAuto: !!(rta && rta.mode === "auto"),
          rtMax: rta ? num(rta.max) : num((S.rt && S.rt.default_max) || 2),
          rtHad: !!(rta && rta.enabled),
          /* 应用级 RT / λmod 开关只在对应模式为「按应用」时才有意义，
             模式不对就整块不显示，避免改了半天的值根本不生效 */
          rtShow: (S.rules && S.rules.rt_scope) === "per_app",
          rtOn: (S.rules && S.rules.rt_scope) === "per_app" && !!(rta && rta.enabled),
          lmShow: ((S.cfg && S.cfg.lambda && S.cfg.lambda.mode) || "off") === "per_app",
          lmHad: !!(
            S.cfg &&
            S.cfg.lambda &&
            (S.cfg.lambda.apps || []).some((a) => a.pkg === pkg && a.enabled)
          ),
          lmOn: !!(
            S.cfg &&
            S.cfg.lambda &&
            (S.cfg.lambda.apps || []).some((a) => a.pkg === pkg && a.enabled)
          ),
        };
        const body = document.createElement("div");
        body.innerHTML =
          '<div class="h2 edh">应用包名</div>' +
          '<div class="sg-wrap"><input class="pk-in mono" id="e-pkg" spellcheck="false" autocomplete="off" placeholder="com.example.app"></div>' +
          '<div class="h2">包级默认<small class="sub fw400"> · 可选，全部线程</small></div>' +
          '<div id="e-pkgpick"></div>' +
          (edit.rtShow
            ? '<div class="h2">实时优先级（RT）<small class="sub fw400"> · 按规则开启</small></div>' +
              '<div class="gi gip bt0"><div class="lb">为这个应用提升关键线程' +
              '<small>开启后可在线程行点「RT」。关掉会同时清掉该应用的 RT 配置。</small></div>' +
              '<div class="rt2"><span class="sw"><button id="e-rton" role="switch" aria-checked="false" aria-label="为这个应用开启实时优先级"></button></span></div></div>'
            : "") +
          (edit.lmShow
            ? '<div class="h2">缓存亲和分核（λmod）<small class="sub fw400"> · 按应用开启</small></div>' +
              '<div class="gi gip bt0"><div class="lb">按模型建议改绑核' +
              '<small>只影响这个应用。模型收敛且连续稳定后才动。</small></div>' +
              '<div class="rt2"><span class="sw"><button id="e-lmon" role="switch" aria-checked="false" aria-label="为这个应用开启 λmod"></button></span></div></div>'
            : "") +
          '<div class="h2">线程规则<span class="sub fw400" id="e-nt"></span></div>' +
          '<div class="rtbar" id="e-rtbar">' +
          '<span class="sub">RT 上限</span>' +
          '<span class="step"><button type="button" data-rtadj="-1" aria-label="减少 RT 上限">−</button>' +
          '<input class="w36" id="e-rtmax" inputmode="numeric" aria-label="RT 上限"><button type="button" data-rtadj="1" aria-label="增加 RT 上限">＋</button></span>' +
          '<label class="rtauto"><input type="checkbox" id="e-rtauto">自动选择关键线程</label>' +
          "</div>" +
          '<div class="sub rtnote" id="e-rtnote">点线程右侧的「RT」即可提升到实时优先级，保存后生效；勾选「自动」则交给模块挑关键线程。</div>' +
          '<div class="col8" id="e-rows"></div>' +
          '<div class="sp8"></div>' +
          '<button class="addline" id="e-add"><svg viewBox="0 0 24 24"><path d="M12 5v14M5 12h14"/></svg>添加线程规则</button>';
        const delBtn = document.createElement("button");
        delBtn.className = "btn ghost";
        delBtn.textContent = "删除应用";
        delBtn.hidden = !g;
        delBtn.onclick = () => delApp(edit.oldPkg, delBtn);
        const save = document.createElement("button");
        save.className = "btn";
        save.textContent = "保存";
        openSheet({
          title: g ? "编辑应用" : "添加应用",
          body: body,
          footer: [delBtn, save],
          after: () => {
            const pi = $("e-pkg");
            pi.value = edit.oldPkg;
            attachSuggest(pi, {
              onpick: (v) => {
                pi.value = v;
              },
            });
            pi.addEventListener("input", () => {
              pi.classList.remove("bad");
              sheetDirty = true;
            });
            edit.pkgPicker = picker(edit.pkgSpec, { allowEmpty: true });
            edit.pkgPicker.el.addEventListener("click", () => {
              sheetDirty = true;
            });
            $("e-pkgpick").appendChild(edit.pkgPicker.el);
            /* RT 的应用级参数也在这张表里配完，调度页只做状态展示 */
            const mx = $("e-rtmax");
            mx.value = String(Math.max(1, Math.min(8, num(edit.rtMax) || 2)));
            /* 上限决定能点几个线程：调低时把超出的取消掉，否则界面上亮着
               4 个而配置只允许 2 个，保存后必然对不上 */
            const applyMax = (v) => {
              edit.rtMax = v;
              sheetDirty = true;
              const on = edit.rows.filter((r) => r.rt);
              if (on.length > v) {
                on.slice(v).forEach((r) => {
                  r.rt = false;
                });
                renderEditRows();
                toast("RT 上限为 " + v + "，已取消多出的 " + (on.length - v) + " 个线程", { ms: 4e3 });
              }
            };
            mx.oninput = () => applyMax(Math.max(1, Math.min(8, num(mx.value) || 2)));
            body.querySelectorAll("[data-rtadj]").forEach((b) => {
              b.onclick = () => {
                const v = Math.max(1, Math.min(8, (num(mx.value) || 2) + +b.dataset.rtadj));
                mx.value = String(v);
                applyMax(v);
              };
            });
            const auto = $("e-rtauto");
            auto.checked = !!edit.rtAuto;
            auto.onchange = () => {
              edit.rtAuto = auto.checked;
              /* 自动与点名互斥：勾了自动就清掉逐线程勾选，
                 避免保存时两个条件同时成立、结果取决于判断顺序 */
              if (auto.checked) {
                edit.rows.forEach((r) => {
                  r.rt = false;
                });
                renderEditRows();
              }
              sheetDirty = true;
            };
            /* 应用级 RT 开关：没开时线程行不出现「RT」，先开再选，
               路径只有一条，也不会出现「勾了线程但应用 RT 是关的」这种半成品 */
            const rton = $("e-rton");
            const syncRt = () => {
              if (rton) {
                rton.classList.toggle("on", !!edit.rtOn);
                rton.setAttribute("aria-checked", edit.rtOn ? "true" : "false");
              }
              const bar = $("e-rtbar"),
                note = $("e-rtnote");
              if (bar) bar.hidden = !edit.rtShow || !edit.rtOn;
              if (note) note.hidden = !edit.rtShow || !edit.rtOn;
            };
            if (rton)
              rton.onclick = () => {
                edit.rtOn = !edit.rtOn;
                sheetDirty = true;
                syncRt();
                renderEditRows();
              };
            syncRt();
            const lmon = $("e-lmon");
            if (lmon) {
              const syncLm = () => {
                lmon.classList.toggle("on", !!edit.lmOn);
                lmon.setAttribute("aria-checked", edit.lmOn ? "true" : "false");
              };
              lmon.onclick = () => {
                edit.lmOn = !edit.lmOn;
                sheetDirty = true;
                syncLm();
              };
              syncLm();
            }
            renderEditRows();
            $("e-add").onclick = () => {
              edit.rows.push({ thread: "", spec: "", picker: null, open: true, rt: false });
              renderEditRows();
              sheetDirty = true;
              const box = $("e-rows");
              box.lastElementChild && box.lastElementChild.querySelector("input").focus();
            };
            save.onclick = () => saveApp(save);
          },
        });
      }
