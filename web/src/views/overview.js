      const jStatus = job("status", "*", 2e3, refreshStatus);
      job("diagov", "over", 1e4, async () => {
        await getDiag(true);
        renderOver();
      });
      job("cfgov", "over", 15e3, async () => {
        await loadCfg(true);
        renderOver();
      });

      async function getDiag(force) {
        if (!force && S.diag && Date.now() - S.diagTs < 2500) return S.diag;
        const d = (await api("/api/diag")) || {};
        setS({ diag: d, diagTs: Date.now() });
        return S.diag;
      }

      async function refreshStatus() {
        begin("status");
        let st;
        try {
          st = await api("/api/status");
        } catch (e) {
          settle("status", e);
          throw e;
        }
        settle("status");
        setS({ status: st });
        setTopo(st);
        /* 界面刷新节奏与扫描间隔脱钩：扫描间隔可到 600s，状态点不能 10 分钟才更新 */
        jStatus.ms = Math.min(5, Math.max(2, num(st.interval) || 2)) * 1e3;
        setDot(true);
        $("top-sub").textContent = modeShort(st.mode) + " · v" + (st.version || "?");
      }
      /* 「需注意」里每一条都必须说清楚是什么、为什么。
         只写「3 行格式无效」「绑核异常 5 项」等于让用户自己复盘：
         哪三行、错在哪、哪一类异常，都得在这里给出，点进去才是明细 */

      function issues() {
        const st = S.status || {},
          cf = S.cfg || {},
          dg = S.diag || {},
          af = dg.affinity || {};
        const out = [];
        const pf = num(st.parse_fail);
        if (pf > 0) {
          const rows = st.parse_fail_lines || [];
          const first = rows[0];
          const where = first
            ? (first.line ? "第 " + first.line + " 行" : "配置结尾") +
              " `" + (first.text || "") + "`：" + (first.why || "格式无效")
            : "具体行号见规则页";
          out.push({
            t: pf + " 行规则格式无效被跳过",
            r: where + (pf > 1 ? "（共 " + pf + " 行，其余在规则页）" : ""),
            go: "rules",
          });
        }
        const pn = num(st.parse_note);
        if (pn > 0) {
          const nr = (st.parse_note_lines || [])[0];
          const where = nr
            ? (nr.line ? "第 " + nr.line + " 行" : "配置结尾") +
              " `" + (nr.text || "") + "`：" + (nr.why || "已按 15 字节截断")
            : "明细见规则页";
          out.push({
            t: pn + " 行线程名超 15 字节，已按前 15 字节生效",
            r:
              where +
              "。内核 comm 只有 15 字节，规则仍然生效，不需要删" +
              (pn > 1 ? "（共 " + pn + " 行，其余在规则页）" : ""),
            go: "rules",
          });
        }
        const dropped = num(st.dropped);
        if (dropped > 0)
          out.push({
            t: "eBPF 事件丢弃 " + dropped + " 条",
            r: "事件缓冲区（RingBuf 256 KB）写满，产生速度快于读取；已自动全量对账重扫一次，调度结果不受影响。持续增长说明线程创建/改名过于频繁",
            go: "diag",
          });
        const unreach = num(af.unreachable),
          /* 累计失败只增不减，用它会让首页永远挂一条警告；近 10 分钟的
             新鲜样本才有意义。旧服务端没有这个字段时退回累计值 */
          fail = num(af.failed_fresh ?? af.failed),
          stuck = num(af.stuck),
          /* 「被裁剪」只是「写成功但回读仍窄」：组上限、系统在写与读之间
             搬了线程、组集合读不到，三种来源里前两种下一轮会自愈。以前把
             它算进首页告警，真机 100 分钟里 1 次就让首页挂了一天「1 项需注意」 */
          clipUnknown = num(af.clip_unknown);
        const bad = fail + unreach + num(af.cpuset_fail) + stuck + clipUnknown;
        if (bad > 0) {
          const why = [];
          if (fail) why.push("写入失败 " + fail + "（近 10 分钟，errno 见诊断页）");
          if (stuck) why.push("线程卡在重试里 " + stuck + "（见诊断页）");
          if (clipUnknown) why.push("组集合读不到，无法归因 " + clipUnknown + "（见诊断页）");
          if (unreach) why.push("无交集 " + unreach + "（规则目标与该组完全不重叠）");
          if (num(af.cpuset_fail)) why.push("cpuset 目录写入失败 " + num(af.cpuset_fail));
          out.push({ t: "绑核异常 " + bad + " 项", r: why.join("；"), go: "diag" });
        }
        if (num(cf.sched_mode) > 0 && num(cf.cluster_levels) < 2)
          out.push({
            t: "动态分配已开启，但不会生效",
            r:
              "本机只识别到 " + num(cf.cluster_levels) + " 个核心层，S7 换簇至少要两层（大小核）",
            go: "sched",
          });
        return out;
      }

      function renderOver() {
        const st = S.status || {},
          cf = S.cfg || {},
          dg = S.diag || {},
          lg = dg.ledger || {};
        if (!st.version && !st.mode) return;
        $("o-mode").textContent = modeLabel(st.mode);
        $("o-mode").className = "badge" + (st.mode === "ebpf" ? "" : " proc");
        $("o-uptime").textContent = "运行 " + fmtUp(st.uptime);
        $("o-ver").textContent = "v" + (st.version || "?");
        $("o-threads").textContent = num(st.threads);
        $("o-rules").textContent = num(st.rules);
        $("o-pkgs").textContent = num(st.pkgs);
        $("o-hit").textContent = num(st.hit_pkgs);
        /* 落位率 = 账本里读回与期望一致的线程 / 受管线程。
           不看 ok 计数：那个数含「线程已退出」，分母会把已退出的也算进去 */
        const mgd = num(lg.managed),
          hit = num(lg.consistent);
        const th = $("o-th");
        /* 被内核裁掉的那批（写进去也会被裁，已暂停重写）不在 consistent 里，
           也不能算进分母以外就算完：不写清楚，用户会以为落位率无缘无故掉了 */
        const cut = num(lg.stuck);
        if (lg.known && mgd > 0) {
          const pct = (hit / mgd) * 100;
          th.textContent = (pct >= 100 ? "100" : pct.toFixed(1)) + "%";
          th.parentNode.title =
            hit +
            " / " +
            mgd +
            " 个受管线程的内核亲和性仍等于规则要求" +
            (cut > 0 ? "；另有 " + cut + " 个被内核裁剪（目标不在可用核范围内）" : "");
          th.style.color = pct >= 100 ? "var(--ok-t)" : pct >= 90 ? "" : "var(--warn-t)";
        } else {
          th.textContent = "—";
          th.parentNode.removeAttribute("title");
          th.style.color = "";
        }
        $("o-mini").textContent =
          num(st.cores) + " 核 · " + num(st.total_procs) + " 进程 · 检查间隔 " + num(st.interval) + " 秒";
        const iss = issues();
        const hl = $("o-health");
        hl.textContent = iss.length ? iss.length + " 项需注意" : "正常";
        hl.style.color = iss.length ? "var(--warn-t)" : "var(--ok-t)";
        $("o-hero").classList.toggle("warn", iss.length > 0);
        $("o-hero").classList.toggle("ok", iss.length === 0);
        $("o-att-card").hidden = !iss.length;
        mount(
          $("o-att"),
          iss
            .map(
              (x) =>
                '<button data-go="' +
                x.go +
                '"><span class="n">!</span><span class="tx"><span class="tt">' +
                esc(x.t) +
                '</span><span class="rs">' +
                esc(x.r || "") +
                '</span></span><span class="a">›</span></button>',
            )
            .join(""),
          iss.map((x) => x.t + "|" + (x.r || "")).join("|"),
        );
        const vis = semanticVisible();
        /* 2 秒一次的状态轮询不必重建这排色块：签名没变就跳过，省一次 DOM 替换 */
        mount($("o-strip"), stripHTML(CORE.all.size ? fmtRanges(CORE.all) : ""));
        $("o-e").textContent = st.e_core || "无";
        $("o-p").textContent = st.p_core || "无";
        $("o-hp").textContent = st.hp_core || "无";
        $("o-en").textContent = CORE.e.size ? CORE.e.size + " 核" : "0 核";
        $("o-pn").textContent = CORE.p.size ? CORE.p.size + " 核" : "0 核";
        $("o-hpn").textContent = CORE.hp.size ? CORE.hp.size + " 核" : "0 核";
        $("o-prow").hidden = !vis.includes("p-core");
        $("o-topo-src").textContent =
          { capacity: "分层依据 CPU capacity", max_freq: "分层依据 cpuinfo_max_freq", fallback: "无分层信息" }[
            st.topo_source
          ] || "—";
        $("o-cpuset").textContent = st.cpuset_enabled ? "可用" : "不可用（只写亲和性）";
        /* 簇数不足是拓扑事实，不是故障：灰字折叠说明，不进「需注意」 */
        const note = $("o-topo-note");
        note.hidden = !st.topo_degraded;
        if (note.hidden) {
          note.setAttribute("aria-expanded", "false");
          $("o-topo-desc").hidden = true;
        }
        $("a-ver").textContent = "v" + (st.version || "?");
      }
      $("o-topo-note").addEventListener("click", () => {
        const n = $("o-topo-note"),
          open = n.getAttribute("aria-expanded") === "true";
        n.setAttribute("aria-expanded", open ? "false" : "true");
        $("o-topo-desc").hidden = open;
      });
      $("o-att").addEventListener("click", (e) => {
        const b = e.target.closest("[data-go]");
        if (b) switchTab(b.dataset.go);
      });
