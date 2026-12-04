      /* 令牌是唯一允许落盘的键，读写都经 platform/storage 的包装 */
      let TOKEN = ls.get(TOK_KEY, "") || "";

      function setToken(t) {
        TOKEN = (t || "").trim().toLowerCase();
        try {
          if (TOK_RE.test(TOKEN)) {
            ls.set(TOK_KEY, TOKEN);
            hideGate();
          } else {
            ls.del(TOK_KEY);
            TOKEN = "";
          }
        } catch (e) {
          if (!TOK_RE.test(TOKEN)) TOKEN = "";
        }
      }

      function showGate() {
        $("gate").hidden = false;
        setTimeout(() => $("tok").focus(), 60);
      }

      function hideGate() {
        $("gate").hidden = true;
      }

      async function fileToken() {
        return fetchTokenFile();
      }

      function ksuRef() {
        const cand = [];
        try {
          cand.push(window);
        } catch (e) {}
        try {
          cand.push(window.top);
        } catch (e) {}
        try {
          cand.push(window.parent);
        } catch (e) {}
        for (const w of cand) {
          if (w && w.ksu && typeof w.ksu.exec === "function") return w.ksu;
        }
        return null;
      }

      async function ksuToken() {
        let k = null;
        for (let i = 0; i < 30; i++) {
          k = ksuRef();
          if (k) break;
          await new Promise((r) => setTimeout(r, 100));
        }
        if (!k) return "";
        for (const cmd of ["cat /data/adb/modules/AppOpt/web.token", "cat web.token"]) {
          try {
            const r = await k.exec(cmd);
            const s = typeof r === "string" ? r : (r && (r.stdout || r.result)) || "";
            const m = String(s).match(/[0-9a-fA-F]{32}/);
            if (m) return m[0].toLowerCase();
          } catch (e) {}
        }
        return "";
      }

      async function autoToken() {
        const t = await fileToken();
        if (t) return t;
        return await ksuToken();
      }

      async function initToken() {
        const m = location.hash.match(/[#&]t=([0-9a-fA-F]{32})/);
        if (m) {
          setToken(m[1]);
          history.replaceState(null, "", location.pathname + location.search);
          return;
        }
        const t = await autoToken();
        if (t) {
          setToken(t);
          return;
        }
        if (TOKEN) return;
        showGate();
      }
      /* 令牌就绪闸门：boot 时赋值为 initToken()，所有 api 调用先等它。
         initToken / autoToken 内部只用 fetch，绝不走 api，避免自锁。 */

      let tokenReady = null;

      let booted = false;
      /* 上次自动重取令牌的时间戳，0 表示还没试过。用冷却而不是一次性开关：
         模块更新会轮换令牌，页面不刷新也要能自己恢复 */

      let authTried = 0;

      let authWait = null;
