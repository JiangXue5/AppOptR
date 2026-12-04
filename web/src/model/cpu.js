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

      function coreOf(cpu) {
        if (CORE.hp.has(cpu)) return "hp";
        if (CORE.p.has(cpu)) return "p";
        if (CORE.e.has(cpu)) return "e";
        return "x";
      }

      function specSet(spec) {
        const s0 = String(spec || "").trim();
        const join = (...keys) => {
          const s = new Set();
          keys.forEach((k) => CORE[k].forEach((c) => s.add(c)));
          return s;
        };
        if (s0 === "all-core") return CORE.all.size ? new Set(CORE.all) : join("e", "p", "hp");
        if (s0 === "e-core") return new Set(CORE.e);
        if (s0 === "p-core") return new Set(CORE.p);
        if (s0 === "hp-core") return new Set(CORE.hp);
        const p = parseSpec(s0);
        if (p.custom) return parseRanges(p.customVal) || new Set();
        const s = new Set();
        (p.sem || []).forEach((k) =>
          CORE[k === "e-core" ? "e" : k === "p-core" ? "p" : "hp"].forEach((c) => s.add(c)),
        );
        return s;
      }

      function semanticVisible() {
        const t = CORE,
          ek = t.e.size,
          hk = t.hp.size;
        const multi = ek > 0 && hk > 0 && fmtRanges(t.e) !== fmtRanges(t.hp);
        if (!multi) return [];
        return ["e-core", "p-core", "hp-core"].filter(
          (k) =>
            k !== "p-core" ||
            (t.p.size > 0 && fmtRanges(t.p) !== fmtRanges(t.e) && fmtRanges(t.p) !== fmtRanges(t.hp)),
        );
      }

      function parseSpec(spec) {
        const vis = semanticVisible();
        const parts = String(spec || "")
          .split(",")
          .map((s) => s.trim())
          .filter(Boolean);
        if (spec === "all-core") return { sem: vis, all: true };
        const sem = parts.filter((p) => ["e-core", "p-core", "hp-core"].includes(p) && vis.includes(p));
        if (parts.length && sem.length === parts.length) return { sem: sem };
        return { custom: true, customVal: String(spec || "") };
      }

      const mkRow = (o) => ({ thread: "", sem: [], all: false, custom: false, customVal: "", ...o });

      function specOf(r) {
        if (r.custom) return String(r.customVal || "").trim();
        if (r.all) return "all-core";
        return r.sem.join(",");
      }

      function unionSpec(items) {
        const s = new Set();
        items.forEach((it) => specSet(it.spec).forEach((c) => s.add(c)));
        return s;
      }
