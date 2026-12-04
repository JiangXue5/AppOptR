      function renderEditRows() {
        const box = $("e-rows");
        $("e-nt").textContent = "（" + edit.rows.length + "）";
        box.innerHTML = "";
        edit.rows.forEach((r, i) => {
          const el = document.createElement("div");
          el.className = "trow";
          el.innerHTML =
            '<div class="th"><input class="mono" spellcheck="false" autocomplete="off" placeholder="线程名" value="' +
            esc(r.thread) +
            '"><button type="button" class="rtc' +
            (r.rt ? " on" : "") +
            '" role="switch" aria-checked="' +
            (r.rt ? "true" : "false") +
            '" aria-label="' +
            esc(r.thread || "该线程") +
            ' 实时优先级" title="提升到实时优先级"' +
            (edit.rtOn ? "" : " hidden") +
            ">RT</button><button class=\"icon danger\" aria-label=\"删除\">" +
            ICO_DEL +
            "</button></div>" +
            '<div class="sum" role="button" tabindex="0"><span class="strip">' +
            stripHTML(r.spec || "") +
            "</span>" +
            '<span class="sub mono">' +
            (r.spec ? esc(r.spec) : "未设置") +
            '</span><span class="chev" aria-hidden="true"></span></div>' +
            '<div class="pkbox"></div>';
          const inp = el.querySelector("input");
          const boxEl = el.querySelector(".pkbox");
          const syncSum = () => {
            el.querySelector(".strip").innerHTML = stripHTML(r.spec || "");
            el.querySelector(".sub.mono").textContent = r.spec || "未设置";
          };
          const onChange = (v) => {
            r.spec = v ?? r.spec;
            syncSum();
            sheetDirty = true;
          };
          /* 重建 DOM 后 picker.el 是既有节点，必须重新挂回本行的 pkbox，
             否则该行的选择器再也打不开；展开状态也按 r.open 还原。 */
          if (r.picker) {
            r.picker.setOnChange(onChange);
            boxEl.appendChild(r.picker.el);
          }
          boxEl.hidden = !r.open;
          el.classList.toggle("open", !!r.open);
          inp.addEventListener("input", () => {
            r.thread = inp.value;
            inp.classList.remove("bad");
            sheetDirty = true;
          });
          attachSuggest(inp, {
            thread: true,
            pkg: () => $("e-pkg").value.trim(),
            onpick: (v) => {
              r.thread = v;
              inp.value = v;
            },
          });
          const toggle = () => {
            if (!r.picker) {
              r.picker = picker(r.spec, { onChange: onChange });
              boxEl.appendChild(r.picker.el);
            }
            r.open = boxEl.hidden;
            boxEl.hidden = !r.open;
            el.classList.toggle("open", r.open);
          };
          /* 摘要行是 role=button，键盘也该能展开——只有 onclick 的话读屏用户点不开 */
          const sumEl = el.querySelector(".sum");
          sumEl.onclick = toggle;
          sumEl.onkeydown = (e) => {
            if (e.key !== "Enter" && e.key !== " ") return;
            e.preventDefault();
            toggle();
          };
          const rtc = el.querySelector(".rtc");
          if (rtc)
            rtc.onclick = () => {
              /* 上限是硬约束：点第 N+1 个直接拒绝，别让保存时才发现超了 */
              if (!r.rt) {
                const n = edit.rows.filter((x) => x.rt).length;
                if (n >= edit.rtMax)
                  return toast("RT 上限是 " + edit.rtMax + "，先调高上限或取消其它线程", { type: "err" });
              }
              r.rt = !r.rt;
              rtc.classList.toggle("on", r.rt);
              rtc.setAttribute("aria-checked", r.rt ? "true" : "false");
              /* 勾了线程就意味着「按名点名」，自动模式要让位，
                 否则保存出来的是 auto，勾选被静默丢掉 */
              if (r.rt && edit.rtAuto) {
                edit.rtAuto = false;
                const cb = $("e-rtauto");
                if (cb) cb.checked = false;
              }
              sheetDirty = true;
            };
          el.querySelector(".icon").onclick = () => {
            edit.rows.splice(i, 1);
            renderEditRows();
            sheetDirty = true;
          };
          box.appendChild(el);
        });
      }

      function collectEdit() {
        const jobs = [];
        for (let i = 0; i < edit.rows.length; i++) {
          const r = edit.rows[i];
          const tn = String(r.thread || "").trim();
          const sp = r.picker ? r.picker.get() : r.spec;
          if (!tn && !sp) continue;
          if (!tn) return { err: "第 " + (i + 1) + " 条：请输入线程名", at: i };
          if (sp === null || !sp) return { err: "第 " + (i + 1) + " 条：请选择 CPU 核心", at: i };
          const se = specErr(sp);
          if (se) return { err: "第 " + (i + 1) + " 条：" + se, at: i };
          const te = threadErr(tn);
          if (te) return { err: "第 " + (i + 1) + " 条：" + te, at: i };
          if (jobs.some((j) => j.thread === tn)) return { err: "线程名重复：" + tn, at: i };
          jobs.push({ thread: tn, cpus: sp });
        }
        const ps = edit.pkgPicker ? edit.pkgPicker.get() : edit.pkgSpec;
        if (ps === null) return { err: "包级默认的 CPU 范围无效" };
        if (ps) jobs.unshift({ thread: "", cpus: ps });
        return { jobs: jobs };
      }

      async function saveApp(btn) {
        if (btn.disabled) return;
        const pkg = $("e-pkg").value.trim();
        const pe = pkgErr(pkg);
        if (pe) {
          $("e-pkg").classList.add("bad");
          return toast(pe, { type: "err" });
        }
        const c = collectEdit();
        if (c.err) {
          if (c.at != null) {
            const el = $("e-rows").children[c.at];
            el && el.querySelector("input").classList.add("bad");
          }
          return toast(c.err, { type: "err" });
        }
        if (!c.jobs.length) return toast("请至少配置一条规则", { type: "err" });
        busy(btn, true, "保存中…");
        let failAt = -1,
          failName = "";
        try {
          if (edit.oldPkg && pkg !== edit.oldPkg) {
            await api("/api/rule/rename", { old: edit.oldPkg, new: pkg });
            edit.oldPkg = pkg; // 改名已生效，重试时不再对旧名 rename
          }
          /* 先全部写、后删除：中途失败不会出现「删完旧规则、新规则没写进去」的空窗 */
          for (let i = 0; i < c.jobs.length; i++) {
            const j = c.jobs[i];
            failAt = i;
            failName = j.thread || "包级";
            await api("/api/rule", { pkg: pkg, thread: j.thread, cpus: j.cpus });
          }
          failAt = -1;
          const cur = new Set(c.jobs.map((j) => j.thread));
          if (edit.oldPkg) {
            for (const th of [...edit.oldThreads]) {
              if (!cur.has(th)) await api("/api/rule/del", { pkg: pkg, thread: th });
            }
            if (edit.hadPkg && !cur.has("")) await api("/api/rule/del", { pkg: pkg, thread: "" });
          }
          /* 规则写完后同步 RT：勾了线程就按名点名，勾了「自动」就交给模块，
             应用级开关关着则把该应用的 RT 配置清掉。失败不回滚规则——规则已经
             写进去了，回滚只会让用户重填一遍 */
          const rtNames = edit.rtOn
            ? [
                ...new Set(
                  edit.rows
                    .filter((r) => r.rt)
                    .map((r) => String(r.thread || "").trim())
                    .filter(Boolean),
                ),
              ]
            : [];
          let rtBody = null;
          if (edit.rtShow) {
            if (edit.rtOn) {
              rtBody =
                edit.rtAuto || !rtNames.length
                  ? { enabled: true, mode: "auto", patterns: [] }
                  : { enabled: true, mode: "names", patterns: rtNames };
            } else if (edit.rtHad) {
              rtBody = { enabled: false, mode: "auto", patterns: [] };
            }
          }
          if (rtBody) {
            try {
              await api("/api/rt/app", {
                pkg: pkg,
                max: Math.max(1, Math.min(8, num(edit.rtMax) || 2)),
                ...rtBody,
              });
              await loadRt(true).catch(() => {});
            } catch (e) {
              toast("规则已保存，RT 配置未生效：" + e.message, { type: "err", ms: 6e3 });
            }
          }
          /* λmod 只有「按应用开启」模式才有名单可写；模式不对时后端会 409，
             所以这里先按模式挡一道 */
          if (edit.lmShow && edit.lmOn !== edit.lmHad) {
            try {
              await api("/api/lambda/app", { pkg: pkg, enabled: edit.lmOn });
              await loadCfg(true).catch(() => {});
            } catch (e) {
              toast("规则已保存，λmod 未生效：" + e.message, { type: "err", ms: 6e3 });
            }
          }
          sheetDirty = false;
          closeSheet(true);
          toast("已保存");
          await loadRules();
          kick("sched");
        } catch (e) {
          /* 半成功：按服务端现状重建基线，重试时只会补写缺的那几条 */
          await loadRules().catch(() => {});
          if (edit) {
            const g = ((S.rules && S.rules.rules) || []).find((x) => x.pkg === pkg);
            edit.oldPkg = g ? g.pkg : "";
            edit.oldThreads = new Set(g ? g.items.filter((it) => it.thread).map((it) => it.thread) : []);
            edit.hadPkg = !!(g && g.items.some((it) => !it.thread));
          }
          toast(
            failAt >= 0
              ? "第 " + (failAt + 1) + " 条（" + failName + "）失败：" + e.message
              : "保存未完成：" + e.message,
            { type: "err" },
          );
        } finally {
          busy(btn, false);
        }
      }

      async function delApp(pkg, btn) {
        const g = ((S.rules && S.rules.rules) || []).find((x) => x.pkg === pkg);
        if (!g) return;
        const items = g.items.map((it) => ({ thread: it.thread || "", spec: it.spec }));
        confirmSheet({
          title: "删除应用",
          msg: "删除 " + pkg + " 的全部 " + items.length + " 条规则？",
          ok: "删除",
          danger: true,
          onOk: async () => {
            try {
              await api("/api/rule/del", { pkg: pkg, all: true });
              sheetDirty = false;
              closeSheet(true);
              await loadRules();
              toast("已删除", {
                ms: 6e3,
                action: {
                  label: "撤销",
                  fn: async () => {
                    try {
                      for (const it of items)
                        await api("/api/rule", { pkg: pkg, thread: it.thread, cpus: it.spec });
                      toast("已恢复");
                      await loadRules();
                    } catch (e) {
                      toast("恢复失败：" + e.message, { type: "err" });
                    }
                  },
                },
              });
            } catch (e) {
              toast(e.message, { type: "err" });
            }
          },
        });
      }

      let candAll = false;
      MORE.cand = {
        more() { candAll = true; loadCand(); },
        less() { candAll = false; loadCand(); },
      };

      async function loadCand() {
        let items = [];
        try {
          const d = await api("/api/candidates");
          items = Array.isArray(d.items) ? d.items : [];
        } catch (e) {}
        S.cand = items;
        const box = $("r-cand");
        if (!items.length) {
          mount(box, "", "0");
          return;
        }
        const ROLE = { Critical: "关键", Latency: "延迟敏感", Worker: "计算", Background: "后台" };
        const CONF = { high: "可信度高", medium: "中等", low: "可信度低" };
        /* 默认只铺 3 条：候选一多就会把规则列表整段挤出首屏 */
        const rows = (candAll ? items : items.slice(0, 3)).map((c) => [items.indexOf(c), c]);
        const html =
          '<div class="card"><div class="h2 ch ph">推荐规则 ' +
          items.length +
          " 条</div>" +
          rows
            .map(
              ([i, c]) =>
                '<div class="cand"><div class="fx">' +
                '<span class="sub mono g1 ell">' +
                esc(c.pkg) +
                "</span>" +
                '<span class="chip mono">' +
                esc(c.cpus) +
                "</span></div>" +
                '<div class="fx"><b class="g1 ell cand-th">' +
                esc(c.thread || "整个 App") +
                '</b><span class="sub">' +
                esc(ROLE[c.role] || c.role || "") +
                (c.confidence ? "，" + (CONF[c.confidence] || esc(c.confidence)) : "") +
                "</span>" +
                '<button class="btn sm" data-cok="' +
                i +
                '">采纳</button>' +
                '<button class="icon danger" data-cno="' +
                i +
                '" aria-label="忽略">' +
                ICO_DEL +
                "</button></div></div>",
            )
            .join("") +
          (items.length > 3
            ? moreBarHTML({
                id: "cand",
                total: items.length,
                shown: rows.length,
                unit: "条",
                expanded: candAll,
                controls: "r-cand",
              })
            : "") +
          (items.length > 1
            ? '<div class="cand-foot">' +
              btnHTML({
                label: "全部采纳 " + items.length + " 条",
                size: "md",
                layout: "grow",
                attrs: 'id="cand-accept-all"',
              }) +
              "</div>"
            : "") +
          "</div>";
        mount(box, html, html);
      }
      /* 一键采纳：后端没有批量接口，逐条串行打 /api/candidate/accept。
         串行而非并发——每条都会改写配置文件并触发一次 config_reload_now。
         失败不中断，最后汇总；撤销只回滚已经写成功的那些 */

      async function acceptAllCand(btn) {
        const items = (S.cand || []).slice();
        if (!items.length) return;
        busy(btn, true, "采纳中…");
        const done = [];
        let failed = 0,
          lastErr = "";
        for (const c of items) {
          try {
            await api("/api/candidate/accept", { pkg: c.pkg, thread: c.thread });
            done.push(c);
          } catch (e) {
            failed++;
            lastErr = e.message;
          }
        }
        busy(btn, false);
        await loadCand();
        await loadRules();
        if (!done.length) {
          toast("采纳失败：" + (lastErr || "未知错误"), { type: "err" });
          return;
        }
        const opt = { ms: failed ? 8e3 : 6e3 };
        if (failed) opt.type = "err";
        opt.action = {
          label: "撤销",
          fn: async () => {
            try {
              for (const c of done) await api("/api/rule/del", { pkg: c.pkg, thread: c.thread || "" });
              toast("已撤销 " + done.length + " 条");
              await loadRules();
              await loadCand();
            } catch (e) {
              toast("撤销失败：" + e.message, { type: "err" });
            }
          },
        };
        toast(
          failed
            ? "已采纳 " + done.length + " 条，" + failed + " 条失败：" + lastErr
            : "已采纳 " + done.length + " 条推荐规则",
          opt,
        );
      }
      $("r-cand").addEventListener("click", async (e) => {
        const ok = e.target.closest("[data-cok]"),
          no = e.target.closest("[data-cno]");
        if (e.target.closest("#cand-accept-all")) {
          acceptAllCand(e.target.closest("#cand-accept-all"));
          return;
        }
        if (!ok && !no) return;
        const i = +((ok || no).dataset.cok || (ok || no).dataset.cno);
        const c = S.cand[i];
        if (!c) return;
        try {
          if (ok) {
            await api("/api/candidate/accept", { pkg: c.pkg, thread: c.thread });
            /* 采纳是覆盖式写入，给一次撤销机会比事后去规则页翻更省事 */
            toast("已写入规则：" + (c.thread || c.pkg), {
              action: {
                label: "撤销",
                fn: async () => {
                  try {
                    await api("/api/rule/del", { pkg: c.pkg, thread: c.thread || "" });
                    toast("已撤销");
                    await loadRules();
                    await loadCand();
                  } catch (err) {
                    toast("撤销失败：" + err.message, { type: "err" });
                  }
                },
              },
            });
          } else {
            await api("/api/candidate/del", { pkg: c.pkg, thread: c.thread });
            toast("已忽略该候选");
          }
          await loadCand();
          await loadRules();
        } catch (err) {
          toast(err.message, { type: "err" });
        }
      });
