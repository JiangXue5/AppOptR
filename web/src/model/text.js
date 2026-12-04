      /*! util: esc fmtUp parseRanges fmtRanges */
      const esc = (s) =>
        String(s ?? "")
          .replace(/&/g, "&amp;")
          .replace(/</g, "&lt;")
          .replace(/>/g, "&gt;")
          .replace(/"/g, "&quot;")
          .replace(/'/g, "&#39;");
      const num = (v) => (typeof v === "number" && isFinite(v) ? v : parseInt(v, 10) || 0);
      function fmtUp(s) {
        s = +s || 0;
        const d = Math.floor(s / 86400),
          h = Math.floor((s % 86400) / 3600),
          m = Math.floor((s % 3600) / 60);
        return d > 0 ? d + " 天 " + h + " 小时" : h > 0 ? h + " 小时 " + m + " 分" : m > 0 ? m + " 分" : "刚刚";
      }
      const modeLabel = (m) => (m === "ebpf" ? "eBPF 事件驱动" : "Proc 轮询");
      const modeShort = (m) => (m === "ebpf" ? "eBPF" : "Proc");
      function parseRanges(str) {
        const s = String(str || "").replace(/\s+/g, "");
        const out = new Set();
        if (!s) return out;
        for (const part of s.split(",")) {
          if (!part) return null;
          const m = part.match(/^(\d{1,3})(?:-(\d{1,3}))?$/);
          if (!m) return null;
          const a = +m[1],
            b = m[2] === undefined ? a : +m[2];
          if (b < a || b > 255) return null;
          for (let i = a; i <= b; i++) out.add(i);
        }
        return out.size ? out : null;
      }
      function fmtRanges(set) {
        const a = [...set].filter((n) => Number.isInteger(n) && n >= 0).sort((x, y) => x - y);
        const out = [];
        let i = 0;
        while (i < a.length) {
          let j = i;
          while (j + 1 < a.length && a[j + 1] === a[j] + 1) j++;
          out.push(i === j ? String(a[i]) : a[i] + "-" + a[j]);
          i = j + 1;
        }
        return out.join(",");
      }
