      const MORE = {};
      document.addEventListener("click", (e) => {
        const b = e.target.closest("[data-morebar]");
        if (!b) return;
        const m = MORE[b.dataset.morebar];
        if (!m) return;
        const act = b.dataset.act;
        if (act === "more" && m.more) m.more();
        else if (act === "less" && m.less) m.less();
        else return;
        /* 重绘会换掉按钮：把焦点落到同一列表的反向按钮上，键盘用户不会丢焦点 */
        const back = document.querySelector(
          '[data-morebar="' + b.dataset.morebar + '"][data-act="' + (act === "more" ? "less" : "more") + '"]',
        );
        if (back) back.focus();
      });

      function paintOffline() {
        const hero = $("o-hero");
        if (!hero) return;
        const off = S.online === false;
        hero.classList.toggle("stale", off);
        const el = $("o-uptime");
        if (!el) return;
        if (!off) {
          if (S.status) el.textContent = "运行 " + fmtUp(S.status.uptime);
          return;
        }
        if (!S.statusTs) {
          el.textContent = "离线";
          return;
        }
        const sec = Math.max(1, Math.round((Date.now() - S.statusTs) / 1000));
        el.textContent = "离线 · 数据 " + fmtAgo(sec);
      }

      function setSw(el, on, kind) {
        const rt = (kind || el.dataset.kind) === "rt";
        el.classList.toggle("on", on);
        el.classList.toggle("rt", on && rt);
        el.setAttribute("aria-checked", on ? "true" : "false");
      }

      function picker(initial, opt) {
        const o = opt || {};
        let spec = String(initial || "").trim();
        const el = document.createElement("div");
        el.className = "picker";
        el.innerHTML =
          '<div class="pk-chips"></div><div class="pk-grid"></div>' +
          '<input class="pk-in mono" spellcheck="false" autocomplete="off" placeholder="' +
          (o.allowEmpty ? "留空=无规则，或输入 0-3,6" : "CPU 范围，如 0-3,6") +
          '">' +
          '<div class="pk-hint"></div>';
        let onChg = o.onChange || null,
          ready = false;
        const chips = el.querySelector(".pk-chips"),
          grid = el.querySelector(".pk-grid"),
          inp = el.querySelector(".pk-in"),
          hint = el.querySelector(".pk-hint");
        function paint() {
          const vis = semanticVisible();
          const p = parseSpec(spec);
          const set = specSet(spec);
          const names = vis.length ? [...vis, "all-core"] : [];
          let cs = "";
          if (o.allowEmpty) cs += '<button class="pk-chip' + (spec ? "" : " on") + '" data-c="">无规则</button>';
          for (const n of names) {
            const on = p.all ? n === "all-core" : !p.custom && (p.sem || []).includes(n);
            cs += '<button class="pk-chip' + (on ? " on" : "") + '" data-c="' + n + '">' + n + "</button>";
          }
          cs += '<button class="pk-chip' + (p.custom ? " on" : "") + '" data-c="custom">自定义</button>';
          mount(chips, cs, cs);
          let gs = "";
          const total = Math.max(CORE.all.size, [...set].reduce((a, b) => Math.max(a, b), -1) + 1);
          for (let i = 0; i < total; i++) {
            const on = set.has(i),
              c = coreOf(i);
            gs += '<button class="pk-cell' + (on ? " on " + c : "") + '" data-k="' + i + '">' + i + "</button>";
          }
          mount(grid, gs, gs);
          if (inp.value !== spec && document.activeElement !== inp) inp.value = spec;
          const maxCore = CORE.all.size ? Math.max(...CORE.all) : -1;
          const over = maxCore >= 0 && [...set].some((i) => i > maxCore);
          const bad = (!!spec && set.size === 0 && !/^(all|e|p|hp)-core$/.test(spec)) || over;
          inp.classList.toggle("bad", bad);
          hint.classList.toggle("bad", bad);
          hint.textContent = over
            ? "超出本机核心数（0-" + maxCore + "）"
            : bad
              ? "无法解析的 CPU 范围"
              : spec
                ? CORE.all.size && set.size === CORE.all.size
                  ? "全部核心"
                  : fmtRanges(set)
                : "";
          if (ready && onChg) onChg(spec);
        }
        chips.addEventListener("click", (e) => {
          const b = e.target.closest("[data-c]");
          if (!b) return;
          const c = b.dataset.c;
          const p = parseSpec(spec);
          if (c === "") {
            spec = "";
            paint();
            return;
          }
          if (c === "all-core") {
            spec = spec === "all-core" ? "" : "all-core";
            paint();
            return;
          }
          if (c === "custom") {
            const set = specSet(spec);
            spec = set.size ? fmtRanges(set) : "";
            inp.value = spec;
            inp.focus();
            paint();
            return;
          }
          let sem = p.custom || p.all ? [] : [...(p.sem || [])];
          sem = sem.includes(c) ? sem.filter((x) => x !== c) : [...sem, c];
          spec = sem.join(",");
          paint();
        });
        grid.addEventListener("click", (e) => {
          const b = e.target.closest("[data-k]");
          if (!b) return;
          const i = +b.dataset.k;
          const set = new Set(specSet(spec));
          if (set.has(i)) set.delete(i);
          else set.add(i);
          spec = fmtRanges(set);
          inp.value = spec;
          paint();
        });
        inp.addEventListener("input", () => {
          spec = inp.value;
          paint();
        });
        inp.addEventListener("blur", () => {
          spec = spec.trim();
          inp.value = spec;
          paint();
        });
        paint();
        ready = true;
        return {
          el: el,
          get: () => {
            if (!spec) return o.allowEmpty ? "" : null;
            return specSet(spec).size ? spec : null;
          },
          set(v) {
            spec = String(v || "");
            paint();
          },
          setOnChange(fn) {
            onChg = fn;
          },
          focus() {
            inp.focus();
          },
        };
      }

      const CTRL = /[\x00-\x1f\x7f]/;

      function attachSuggest(input, opt) {
        const o = opt || {};
        let box = null,
          seq = 0,
          hl = -1,
          items = [],
          tm = null;
        const hide = () => {
          if (box) {
            box.remove();
            box = null;
          }
          hl = -1;
          items = [];
          seq++;
        };
        const render = () => {
          if (!box) return;
          box.innerHTML = items
            .map(
              (it, i) =>
                '<div class="sg-item' +
                (i === hl ? " hl" : "") +
                '" data-i="' +
                i +
                '">' +
                esc(it) +
                "</div>",
            )
            .join("");
        };
        const fetchList = async () => {
          const q = input.value.trim();
          const pkg = o.pkg ? o.pkg() : "";
          if (!q || (o.thread && !pkg)) {
            hide();
            return;
          }
          const cur = ++seq;
          try {
            const d = await api("/api/suggest", o.thread ? { pkg: pkg, q: q } : { q: q });
            if (cur !== seq) return;
            items = Array.isArray(d.list) ? d.list : [];
            if (!items.length) {
              hide();
              return;
            }
            if (!box) {
              box = document.createElement("div");
              box.style.cssText =
                "position:absolute;left:0;right:0;top:calc(100% + 4px);background:var(--card);border:1px solid var(--line);border-radius:10px;box-shadow:0 8px 24px rgba(0,0,0,.18);max-height:180px;overflow:auto;z-index:20";
              input.parentElement.style.position = "relative";
              input.parentElement.appendChild(box);
              box.addEventListener("click", (e) => {
                const it = e.target.closest("[data-i]");
                if (it && items[+it.dataset.i]) pick(items[+it.dataset.i]);
              });
            }
            hl = -1;
            render();
          } catch (e) {}
        };
        input.addEventListener("input", () => {
          clearTimeout(tm);
          tm = setTimeout(fetchList, 250);
        });
        input.addEventListener("keydown", (e) => {
          if (!box || !items.length) return;
          if (e.key === "ArrowDown" || e.key === "ArrowUp") {
            e.preventDefault();
            hl = (hl + (e.key === "ArrowDown" ? 1 : -1) + items.length) % items.length;
            render();
          } else if (e.key === "Enter" && hl >= 0) {
            e.preventDefault();
            pick(items[hl]);
          } else if (e.key === "Escape") hide();
        });
        const pick = (v) => {
          input.value = v;
          o.onpick && o.onpick(v);
          hide();
        };
        /* 每个建议框不再各自往 document 上挂监听（增删行时会越挂越多），
           只登记一个「点外面就收起」的回调，由全局那一个监听统一调度 */
        SG_HIDE.add((t) => {
          if (!document.contains(input)) return false; // 行已被重建，摘掉这条
          if (box && t !== input && !box.contains(t)) hide();
          return true;
        });
        return { hide: hide };
      }
      const SG_HIDE = new Set();
      document.addEventListener("pointerdown", (e) => {
        if (!SG_HIDE.size || e.target.closest(".picker, .sg-wrap")) return;
        for (const f of [...SG_HIDE]) if (!f(e.target)) SG_HIDE.delete(f);
      });
