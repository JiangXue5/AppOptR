      function btnHTML(o) {
        const kind = o.kind === "secondary" ? "ghost" : o.kind === "danger" ? "danger" : "";
        const size = o.size === "md" ? "md" : o.size === "sm" ? "sm" : "";
        const layout = o.layout === "block" ? "block" : o.layout === "grow" ? "grow" : "";
        const cls = ["btn", kind, size, layout].filter(Boolean).join(" ");
        return (
          '<button class="' + cls + '"' +
          (o.id ? ' id="' + o.id + '"' : "") +
          (o.ariaLabel ? ' aria-label="' + o.ariaLabel + '"' : "") +
          (o.disabled ? " disabled" : "") +
          (o.attrs ? " " + o.attrs : "") +
          ">" + o.label + "</button>"
        );
      }

      /* 列表收纳：折叠 → “显示更多（还有 N 条）”，展开 → “收起”。
         纯函数，状态由调用方给；测试直接从 index.html 里抠出来跑 */

      function moreBarHTML(o) {
        const rest = Math.max(0, (o.total || 0) - (o.shown || 0));
        const unit = o.unit || "条";
        const more = rest
          ? btnHTML({
              label: "显示更多（还有 " + rest + " " + unit + "）",
              kind: "secondary",
              size: "md",
              layout: "grow",
              attrs:
                'data-morebar="' + o.id + '" data-act="more" aria-expanded="false"' +
                (o.controls ? ' aria-controls="' + o.controls + '"' : ""),
            })
          : "";
        const less = o.expanded
          ? btnHTML({
              label: "收起",
              kind: "secondary",
              size: "md",
              layout: "grow",
              attrs:
                'data-morebar="' + o.id + '" data-act="less" aria-expanded="true"' +
                (o.controls ? ' aria-controls="' + o.controls + '"' : ""),
            })
          : "";
        if (!more && !less) return "";
        return '<div class="morebar">' + more + less + "</div>";
      }

      /* 三处列表各自只声明“多显示多少 / 收回到多少”，样式与文案全在 moreBarHTML 里 */

      function stripHTML(spec) {
        const set = spec instanceof Set ? spec : specSet(spec);
        const hi = set.size ? Math.max(...set) + 1 : 0;
        const total = Math.max(hi, CORE.all.size, 1);
        if (!total) return '<i class="off"></i>';
        let html = "";
        for (let i = 0; i < total; i++) {
          const c = coreOf(i);
          html +=
            '<i class="' + (set.has(i) ? "on " + (c === "x" ? "all" : c) : "off") + '" title="cpu ' + i + '"></i>';
        }
        return html;
      }

      const BAD = /[;$`\\|&><()"']/;

      function pkgErr(s) {
        s = String(s || "").trim();
        if (!s) return "请输入应用包名";
        if (s.length >= 128) return "包名过长";
        if (CTRL.test(s) || BAD.test(s) || s.includes("#") || s.includes("//") || s.includes(".."))
          return "包名含有非法字符";
        if (s.includes("{") && s.endsWith("}")) return "包名含 { 且以 } 结尾时不支持包级规则";
        return "";
      }

      function threadErr(s) {
        s = String(s || "").trim();
        if (!s) return "请输入线程名";
        if (s.length >= 32) return "线程名过长（≤31）";
        if (CTRL.test(s) || BAD.test(s) || /[{}]/.test(s) || s.includes("=")) return "线程名含有非法字符";
        if (s.includes("#") || s.includes("//") || s.includes("..")) return "线程名含有非法字符";
        return "";
      }

      function specErr(spec) {
        if (!spec) return "请选择 CPU 核心";
        if (spec.length >= 64) return "CPU 规格过长";
        const set = specSet(spec);
        if (!set.size) return "无法解析的 CPU 范围";
        /* 保存前按本机核数拦一道：picker 里的红字是提示，这里是真正的门 */
        const maxCore = CORE.all.size ? Math.max(...CORE.all) : -1;
        if (maxCore >= 0 && [...set].some((i) => i > maxCore))
          return "核编号超出本机范围（0-" + maxCore + "）";
        return "";
      }

      const ICO_DEL = '<svg viewBox="0 0 24 24"><path d="M4 7h16M9 7V4h6v3m-8 0l1 13h8l1-13"/></svg>';

      function pkgHTML(p) {
        const i = String(p).lastIndexOf(".");
        return i > 0 ? esc(p.slice(0, i + 1)) + "<b>" + esc(p.slice(i + 1)) + "</b>" : "<b>" + esc(p) + "</b>";
      }

      function statHTML(label, v, warn) {
        const n = num(v);
        return (
          '<div class="stat' +
          (warn && n > 0 ? " " + (warn === "e" ? "err" : "warn") : "") +
          '"><b>' +
          n +
          "</b><span>" +
          label +
          "</span></div>"
        );
      }

      function threadRows() {
        const all = (S.diag && S.diag.threads) || [];
        const q = DF.q.trim().toLowerCase();
        return all.filter((t) => {
          if (DF.f === "bad" && (t.ok || t.bg)) return false;
          if (q && !((t.comm || "") + " " + (t.pkg || "") + " " + t.tid).toLowerCase().includes(q)) return false;
          return true;
        });
      }
