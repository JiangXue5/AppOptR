      /*! pages js: diag */
      const DF = { f: "bad", q: "", page: 1 };
      job("diag", "diag", 5e3, async () => {
        await getDiag(true);
        renderDiag();
      });
      /* 调度页的 λmod 模型详情跟着 status 走（2 秒一次，见 refreshStatus），
         不必为了它单独拉一次完整诊断 */
      /* 失败明细的时间：相对时间比绝对时间更容易判断「是不是刚才那次」 */

      function renderDiag() {
        const d = S.diag || {},
          a = d.affinity || {};
        if (!d.affinity) {
          $("d-stats").innerHTML = '<div class="skel gfull"><i></i><i></i></div>';
          return;
        }
        $("d-ts").textContent = "更新于 " + new Date().toLocaleTimeString("zh-CN", { hour12: false });
        S.ts = new Date().toLocaleString("zh-CN");
        /* 按「一次写入走到了哪一步」分组，比 21 个数字平铺好读 */
        const grp = (h, note, cells) =>
          '<div class="dgh">' + h + '</div><div class="dgn">' + note + "</div>" + cells;
        let g = "";
        let rest = "";
        const cells12 = [
          ["调用", a.calls, ""], ["真写", a.writes, ""], ["短路", a.noop, ""],
          ["失败", a.failed, "e"], ["写前不一致", a.clip, ""], ["被裁剪", a.ineffective, "w"],
          ["按组重绑", a.retarget, ""], ["桶重设", a.bucket_reset, ""],
          ["外部加核", a.external_widen, ""], ["后台组跳过", a.sysgroup_skip, ""],
          ["规则来源", a.rule, ""], ["同步来源", a.sync, ""],
        ];
        g += grp(
          "概览",
          "12 个关键计数；其余按组折叠在下面，点开就是原来的全部明细。",
          cells12.map(([k, v, c]) => statHTML(k, v, c)).join(""),
        );

        rest += grp(
          "写入结果",
          "调用=尝试写入的次数；真写=内核接受了新掩码；短路=读回已一致，直接返回。",
          statHTML("调用", a.calls) + statHTML("真写", a.writes) + statHTML("短路", a.noop),
        );
        rest += grp(
          "失败",
          "errno 说明内核为什么拒绝；线程已退出（ESRCH）是竞态，不计入故障。",
          statHTML("失败", a.failed, "e") +
            statHTML("无权限", a.eperm, num(a.eperm) ? "w" : "") +
            statHTML("无效参数", a.einval, num(a.einval) ? "w" : "") +
            statHTML("不支持", a.enosys, num(a.enosys) ? "w" : "") +
            statHTML("其它错误", a.other, "w") +
            statHTML("线程已退出", a.gone),
        );
        /* 「无效参数 2」这类数字没法定位到具体线程，明细紧跟在失败分组下面 */
        const fails = (a.fails || []).filter((f) => f && (num(f.tid) || f.comm));
        if (fails.length) {
          const en = { 1: "无权限", 13: "无权限", 22: "无效参数", 38: "不支持" };
          rest +=
            '<div class="dgh">最近失败的线程</div>' +
            '<div class="dgn">同一条线程的同一种错误只留最近一次；「→」后面是规则要求的目标核。</div>' +
            '<div class="flist">' +
            fails
              .map(
                (f) =>
                  '<div class="fitem"><div class="fl1"><b class="mono">' +
                  esc(f.comm || "tid " + num(f.tid)) +
                  '</b><span class="fid mono">' +
                  num(f.tid) +
                  '</span><span class="fgo mono">→ ' +
                  esc(f.want || "?") +
                  '</span><span class="ftag">' +
                  esc(en[num(f.errno)] || "错误 " + num(f.errno)) +
                  "</span></div>" +
                  (f.note ? '<div class="fwhy">' + esc(f.note) + "</div>" : "") +
                  '<div class="fage">' +
                  agoTxt(num(f.age)) +
                  "</div></div>",
              )
              .join("") +
            "</div>";
        }
        rest += grp(
          "cpuset",
          "目录写入失败时改由 sched_setaffinity 单独维持；连续失败会暂停一段时间不再尝试。",
          statHTML("cpuset 失败", a.cpuset_fail, "w") + statHTML("cpuset 暂停", a.cpuset_paused ? 1 : 0),
        );
        rest += grp(
          "校验与重绑",
          "写前不一致=写入之前读到的掩码是目标的子集（多数随后就写宽了，不等于没绑上）；已写宽=其中已按目标补回的次数（不会超过写前不一致）；重置=被整体写回更宽的集合；桶重设=系统改桶后把组内线程设成新集合（下一轮写回即恢复）；改簇=被挪到另一簇；被裁剪=写入后回读仍窄，分三态：组上限裁窄（读回正好是组能给的全部）、其它写入方裁窄、组集合读不到；按组重绑=按线程当前所在组重算并写成功（目标在规划后过期）。",
          statHTML("写前不一致", a.clip) +
            statHTML("已写宽", a.widen_heal) + statHTML("改写宽", a.widen_residual) +
            statHTML("重置", a.reset) +
            statHTML("桶重设", a.bucket_reset) +
            statHTML("改簇", a.shifted) +
            statHTML("被裁剪", a.ineffective, "w") +
            statHTML("组上限裁窄", a.clip_group) +
            statHTML("其它写入方", a.clip_other) +
            statHTML("组未知", a.clip_unknown, "w") +
            statHTML("暂停重绑", a.stuck, "w") +
            statHTML("跳过重绑", a.stuck_skip) +
            statHTML("按组重绑", a.retarget),
        ) +
          (a.clip_view
            ? '<div class="fitem"><div class="fmain">最近被裁剪：期望 ' +
              esc(a.clip_view.expect) + " 实际 " + esc(a.clip_view.actual) +
              " cpuset=" + esc(a.clip_view.cpuset) + "</div><div class=\"fnote\">判定时组 cpus=" +
              esc(a.clip_view.cpus || "读不到") + " effective=" + esc(a.clip_view.eff || "读不到") +
              (a.clip_view.changed
                ? "；现在 cpus=" + esc(a.clip_view.now_cpus || "读不到") + " effective=" + esc(a.clip_view.now_eff || "读不到") + "（组在判定后变过）"
                : "；现在与判定时一致") +
              "。日志里只印判定时读数，跨时刻对比看这里。</div></div>"
            : "") +
          grp(
            "已自愈（不进首页）",
            "这些计数由我方下一轮改写、退避重试或全量复核自动恢复，不需要改配置或提权，所以不进首页；连续 5 分钟不退的退避会单独升一条首页提示。",
            statHTML("无交集", a.unreachable) +
              statHTML("被裁剪", a.ineffective) +
              statHTML("暂停重绑", a.stuck) +
              statHTML("组未知", a.clip_unknown) +
              statHTML("事件丢弃", (S.status || {}).dropped) +
              statHTML("线程名截断", (S.status || {}).parse_note),
          ) +
          grp(
            "外部写入",
            "boost=先加核、1.5 秒内又复位成组 cpus（SchedBoost 指纹）；外部加核=组不限制却被加了核；挪核=回读与目标互不包含。它们只做归因，不改变绑定行为。",
            statHTML("外部加核", a.external_widen) +
              statHTML("外部挪核", a.external_narrow) +
              statHTML("boost", a.boost, "w") +
              statHTML("疑似 boost", a.boost_suspect, "w") +
              statHTML("已接管", a.pin_writes) +
              statHTML("已跟随", a.follow_merges),
          );
        rest += grp(
          "跳过",
          "后台组跳过=系统把线程放进受限组，规则目标不在该组；无交集=目标与该组生效集合没有交集，内核必然拒绝；写入竞争=写完连续两次回读给出两个集合，有组件同时写这条线程。",
          statHTML("后台组跳过", a.sysgroup_skip) + statHTML("无交集", a.unreachable, "w"),
        );
        rest += grp(
          "来源",
          "按触发原因拆分，用来看绑核主要由规则、定时同步还是分层动态调度驱动。",
          statHTML("规则来源", a.rule) + statHTML("同步来源", a.sync) + statHTML("动态调度", a.sched),
        );
        mount(
          $("d-stats"),
          g + '<details class="dm"><summary>全部 41 项计数（按组折叠）</summary>' + rest + "</details>",
          g + rest,
        );
        $("d-line").textContent = a.line || "";
        $("d-errno").textContent = a.errno_line || "";
        const jank = (d.jank || []).slice().sort((x, y) => num(y.wait_ms) - num(x.wait_ms));
        $("d-press").textContent = d.pressure != null ? "系统 CPU 争用 " + d.pressure + "%" : "—";
        const mx = jank.length ? Math.max(...jank.map((j) => num(j.wait_ms))) : 1;
        mount(
          $("d-jank"),
          jank.length
            ? jank
                .map(
                  (j) =>
                    '<div class="jrow"><div><b>' +
                    esc(j.comm || "?") +
                    '</b> <span class="sub">等待 ' +
                    num(j.wait_ms) +
                    " ms · " +
                    num(j.switches) +
                    " 次调度 · affinity " +
                    esc(String(j.affinity)) +
                    " · cpu " +
                    num(j.cpu) +
                    "</span></div>" +
                    '<div class="bar"><i style="width:' +
                    Math.max(3, (num(j.wait_ms) / mx) * 100) +
                    '%"></i></div></div>',
                )
                .join("")
            : '<div class="sub pj">没有渲染线程就绪等待超过 4 ms</div>',
          JSON.stringify(jank),
        );
        renderThreads();
        const ev = d.events || [];
        const box = $("d-ev");
        /* 每 5s 整段重写会打断选区：内容没变就不碰 DOM */
        const evTxt = ev.length ? ev.join("\n") : "—";
        if (box.textContent !== evTxt) box.textContent = evTxt;
        if ($("d-autosc").checked) box.scrollTop = box.scrollHeight;
      }
      /* λmod 模型详情：从诊断页挪到调度页的 λmod 卡里，和开关放在一起。
         面板常驻——按「有没有数据」整块显示/隐藏，用户看到的就是一块时有时无的
         区域，分不清是没配好还是没采样。没数据时把卡在哪一步写出来。
         数据来自 /api/status 的 lambda 字段（2 秒一次），不再为这一块拉完整诊断 */

      function renderLambda(l) {
        const box = $("lm-model");
        if (!box) return;
        box.hidden = false;
        const tiers = l && Array.isArray(l.tiers) ? l.tiers : [];
        if (!tiers.length) {
          $("lm-model-n").textContent = l && l.state ? " · " + l.state : "";
          mount(
            $("lm-body"),
            '<div class="sub ph">' +
              (l
                ? "模型这一窗口没有分层结果（" + esc(l.state || "未知") + "）。前台有受管线程在跑时会自动出现。"
                : "还没有模型快照：模块刚启动，或这一窗口没采样到线程。") +
              "</div>",
            JSON.stringify(l || null),
          );
          return;
        }
        $("lm-model-n").textContent =
          " · " +
          (l.state || "—") +
          (num(l.threads)
            ? " · " +
              num(l.threads) +
              " 线程" +
              /* 固定线程不参与 λ：不写出来，读者会拿线程总数去对这个只按
                 自由线程算的分配份额，怎么对都对不上 */
              (num(l.fixed) ? "（固定 " + num(l.fixed) + "）" : "")
            : "");
        const pct = (v) => Math.round(num(v));
        const small = l.state === "样本不足";
        /* 冻结窗口（样本不足 / 全被固定）的分配不可报：前者样本不够，
           后者是所有线程的落层都由规则与降档决定，0/98/2% 这类数字
           只会被读成「模型算错了」 */
        const frozen = small || l.state === "全被固定";
        const rows = l.tiers
          .map(
            (t, i) =>
              '<div class="row"><span class="k">' +
              esc(t.cpus) +
              '</span><span class="v sub mono">λ ' +
              num((l.lambda || [])[i]).toFixed(2) +
              " · 分配 " +
              (frozen || tiers.length < 2 ? "—" : pct((l.share || [])[i]) + "%") +
              " → 容量 " +
              pct(t.rho) +
              "%</span></div>",
          )
          .join("");
        /* 只有一层核心时谈不上层间分配：别拿 0% 份额和「已进采纳线」糊过去，
           那是「没得算」，不是「算得很好」 */
        const tail =
          tiers.length < 2
            ? '<div class="row"><span class="k">本轮</span><span class="v sub">' +
              (l.state === "层数不足"
                ? "核心只分成一层，没有层间可分配；换成多簇机型才会出结果"
                : esc(l.state || "模型未就绪") + "：这一轮没有可分配的分层") +
              "</span></div>"
            : small
              ? '<div class="row"><span class="k">本轮</span><span class="v sub">样本太少，模型未更新（误差 ' +
                num(l.err).toFixed(1) +
                "%）· 前台回来会自动恢复</span></div>"
              : l.state === "全被固定"
                ? '<div class="row"><span class="k">本轮</span><span class="v sub">这些线程的落层都由规则或后台降档决定，没有可调的自由线程 · 模型保持上次的 λ 不动</span></div>'
                : l.state === "已收敛"
                ? '<div class="row"><span class="k">收敛</span><span class="v sub">误差 ' +
                  num(l.err).toFixed(1) +
                  "%（采纳线 8%）· 连续稳定 " +
                  num(l.stable) +
                  " 轮，已可被采纳 · 已迭代 " +
                  num(l.rounds) +
                  " 轮</span></div>"
                : '<div class="row"><span class="k">收敛</span><span class="v sub">误差 ' +
                  num(l.err).toFixed(1) +
                  "% · " +
                  (num(l.err) <= 8
                    ? "已进采纳线，连续稳定 " + num(l.stable) + "/3 轮后才改绑核"
                    : "高于采纳线 8%，本轮不改绑核") +
                  " · 已迭代 " +
                  num(l.rounds) +
                  " 轮</span></div>";
        const picks = (l.picks || [])
          .slice(0, 5)
          .map(
            (p) =>
              '<div class="row"><span class="k">' +
              esc(p.comm || "?") +
              '</span><span class="v sub">' +
              esc(((l.tiers[p.tier] || {}).cpus || "?").toString()) +
              " · " +
              Math.round(num(p.p)) +
              "%</span></div>",
          )
          .join("");
        mount(
          $("lm-body"),
          rows +
            tail +
            // 冻结窗口的 picks 与分配同源，一样不可信；后端已经清空，这里再挡一次
            (picks && !small ? '<div class="h2 lhead">模型认为该上大核的线程</div>' + picks : ""),
          JSON.stringify(l),
        );
      }

      function renderThreads() {
        const all = (S.diag && S.diag.threads) || [];
        const badN = all.filter((t) => !t.ok && !t.bg).length;
        const bgN = all.filter((t) => t.bg && !t.ok).length;
        $("d-badn").textContent = badN ? " " + badN : "";
        $("d-bgn").hidden = !bgN;
        $("d-bgn").textContent = "后台受限 " + bgN + " 条（正常）";
        const rows = threadRows();
        const show = rows.slice(0, DF.page * 50);
        mount(
          $("d-th"),
          show.length
            ? show
                .map((t) => {
                  const bad = !t.ok;
                  return (
                    '<div class="tr' +
                    (bad && !t.bg ? " bad" : "") +
                    '"><div class="c1">' +
                    esc(t.comm || "?") +
                    "（" +
                    num(t.tid) +
                    "）</div>" +
                    '<div class="c2">' +
                    esc(t.pkg || "") +
                    '</div><div class="c3">' +
                    '<span class="lbl">期望</span><span class="strip">' +
                    stripHTML(t.expect || "") +
                    "</span>" +
                    '<span class="lbl">实际</span><span class="strip">' +
                    stripHTML(t.actual || "") +
                    "</span>" +
                    (t.bg ? '<span class="chip">后台</span>' : "") +
                    (!t.ok
                      ? t.bg
                        ? '<span class="chip warn" title="线程在后台组：该组可用核与规则目标没有交集，write 必被拒绝。切前台后自动恢复；要强制接管写 @sysgroup=takeover">受限</span>'
                        : '<span class="chip warn" title="实际亲和性与规则要求不一致：写入被内核拒绝、或刚被外部组件改写。日志里对应「失败 / 改写」行，下一轮会重试">不符规则</span>'
                      : "") +
                    "</div></div>"
                  );
                })
                .join("")
            : '<div class="sub p14">' +
                (DF.f === "bad" ? "没有待处理的异常" : "没有匹配的线程") +
                "</div>",
          show.length + "|" + JSON.stringify(show),
        );
        mount(
          $("d-more"),
          moreBarHTML({
            id: "diag",
            total: rows.length,
            shown: show.length,
            unit: "条",
            expanded: DF.page > 1,
            controls: "d-th",
          }),
          rows.length + "|" + DF.page,
        );
      }
      $("d-tf").addEventListener("click", (e) => {
        const b = e.target.closest("[data-tf]");
        if (!b) return;
        DF.f = b.dataset.tf;
        DF.page = 1;
        document.querySelectorAll("#d-tf .fchip").forEach((x) => x.classList.toggle("on", x === b));
        renderThreads();
      });
      $("d-q").addEventListener("input", () => {
        DF.q = $("d-q").value;
        DF.page = 1;
        renderThreads();
      });
      MORE.diag = {
        more() {
          DF.page++;
          renderThreads();
        },
        less() {
          DF.page = 1;
          renderThreads();
        },
      };

      function diagText() {
        const d = S.diag || {},
          a = d.affinity || {},
          s7 = d.s7 || {};
        const bad = (d.threads || []).filter((t) => !t.ok).slice(0, 50);
        const L = [];
        L.push(
          "AppOpt " +
            (S.status
              ? "v" + S.status.version + " · " + modeLabel(S.status.mode) + " · 运行 " + fmtUp(S.status.uptime)
              : ""),
          "时间 " + (S.ts || new Date().toLocaleString("zh-CN")),
        );
        L.push("[绑核] " + (a.line || ""));
        if (a.errno_line) L.push("[errno] " + a.errno_line);
        const lm = d.pmu && d.pmu.lambda;
        if (lm && lm.tiers && lm.tiers.length)
          L.push("[λmod] " + (lm.line || lm.state + " 误差 " + num(lm.err).toFixed(1) + "%"));
        L.push(
          "[S7] mode=" +
            num(s7.mode) +
            " " +
            (s7.state || "") +
            " 迁移 " +
            num(s7.moved) +
            " 失败 " +
            num(s7.failed) +
            " 拦回 " +
            num(s7.bounced) +
            " 冻结 " +
            num(s7.frozen) +
            " 阻塞 " +
            num(s7.blocked),
        );
        const sk = (s7.skip || [])
          .map((v, i) => (num(v) ? (s7.skip_labels || [])[i] + "=" + num(v) : ""))
          .filter(Boolean);
        if (sk.length) L.push("[S7 跳过] " + sk.join(" "));
        const jank = d.jank || [];
        if (jank.length)
          L.push(
            "[卡顿] " +
              jank.map((j) => j.comm + " 等待" + num(j.wait_ms) + "ms/" + num(j.switches) + "次").join("; "),
          );
        if (d.pressure != null) L.push("[争用] " + d.pressure + "%");
        if (bad.length) {
          L.push("[与规则不符的线程 " + bad.length + "]");
          bad.forEach((t) =>
            L.push(
              "  " +
                t.comm +
                "(" +
                t.tid +
                ") " +
                t.pkg +
                " 期望 " +
                t.expect +
                " 实际 " +
                t.actual +
                (t.bg ? " [后台]" : ""),
            ),
          );
        }
        const ev = (d.events || []).slice(-40);
        if (ev.length) L.push("[最近事件]", ...ev);
        const lg = d.ledger;
        if (lg)
          L.push(
            "[账本] records=" + num(lg.records) + " managed=" + num(lg.managed) + " blocked=" + num(lg.blocked),
          );
        return L.join("\n");
      }

      async function copyText(t) {
        try {
          if (navigator.clipboard && navigator.clipboard.writeText) {
            await navigator.clipboard.writeText(t);
            return true;
          }
        } catch (e) {}
        try {
          const ta = document.createElement("textarea");
          ta.value = t;
          ta.style.position = "fixed";
          ta.style.opacity = "0";
          document.body.appendChild(ta);
          ta.select();
          const ok = document.execCommand("copy");
          ta.remove();
          return ok;
        } catch (e) {
          return false;
        }
      }
      $("d-copy").onclick = async () => {
        const t = diagText();
        if (await copyText(t)) return toast("已复制诊断报告");
        openSheet({
          title: "诊断报告",
          body: '<textarea readonly class="pk-in taarea">' + esc(t) + "</textarea>",
        });
      };
      $("d-evcopy").onclick = async () => {
        const t = ((S.diag && S.diag.events) || []).join("\n");
        if (await copyText(t)) toast("已复制");
        else toast("复制失败", { type: "err" });
      };
