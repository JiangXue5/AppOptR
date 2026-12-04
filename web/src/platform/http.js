      /*! auth+api (K1) */
      const API_BASE = location.port === "8889" ? "" : "http://127.0.0.1:8889";

      /* 令牌还没生效时的两次直连，也归这一层：
         一处是「验证令牌」按钮（带候选令牌问 /api/status），一处是读同目录的 token.js */
      async function probeStatus(tok) {
        const ctl = new AbortController();
        const tm = setTimeout(() => ctl.abort(), 6e3);
        try {
          const r = await fetch(API_BASE + "/api/status", {
            headers: tok ? { "X-AppOpt-Token": tok } : {},
            signal: ctl.signal,
          });
          return r.ok;
        } finally {
          clearTimeout(tm);
        }
      }

      async function fetchTokenFile() {
        const ctl = new AbortController();
        const tm = setTimeout(() => ctl.abort(), 1500);
        try {
          const r = await fetch("token.js?ts=" + Date.now(), { cache: "no-store", signal: ctl.signal });
          if (!r.ok) return "";
          const m = (await r.text()).match(/[0-9a-fA-F]{32}/);
          return m ? m[0].toLowerCase() : "";
        } catch (e) {
          return "";
        } finally {
          clearTimeout(tm);
        }
      }

      /* 同一路径的读请求只留最新一次：切页/连点时旧请求晚回来会把新结果覆盖掉，
         也会平白占住 8 秒超时窗口。写请求不在此列——两次写不是同一个意图 */
      const INFLIGHT = new Map();

      async function api(path, body, opt) {
        if (tokenReady && !booted) await tokenReady.catch(() => {});
        const read = body === undefined;
        if (read) {
          const prev = INFLIGHT.get(path);
          if (prev) prev.abort();
        }
        const ctl = new AbortController();
        /* 写请求给 15 秒：改配置要重载规则、落盘，8 秒在慢设备上会误报超时；
           读请求 8 秒够用 */
        const timeout = (opt && opt.timeout) || (body !== undefined ? 15e3 : 8e3);
        const tm = setTimeout(() => ctl.abort(), timeout);
        const send = () => {
          const h = TOKEN ? { "X-AppOpt-Token": TOKEN } : {};
          const o =
            body !== undefined
              ? {
                  method: "POST",
                  headers: { ...h, "Content-Type": "application/json" },
                  body: JSON.stringify(body),
                  signal: ctl.signal,
                }
              : { headers: h, signal: ctl.signal };
          return fetch(API_BASE + path, o);
        };
        if (read) INFLIGHT.set(path, ctl);
        let r,
          /* 记下这次请求实际带的是哪个令牌：401 回来时如果 TOKEN 已经变了，
             说明是用户在弹窗里补好了令牌，这波 401 属于旧请求，不该再弹窗 */
          sentTok = TOKEN;
        try {
          r = await send();
        } catch (e) {
          /* 读请求的网络抖动重试一次；超时不重试——8 秒都拿不到，再等 8 秒没意义 */
          if (read && e && e.name !== "AbortError") {
            try {
              await new Promise((ok) => setTimeout(ok, 120));
              r = await send();
            } catch (_) {
              r = null;
            }
          }
          if (!r) {
            clearTimeout(tm);
            if (read) INFLIGHT.delete(path);
            if (e && e.name === "AbortError") {
              /* 写请求超时不能断言「失败」：服务端可能已经落盘，只是响应没回来 */
              throw new Error(
                body !== undefined
                  ? "请求超时（" + Math.round(timeout / 1e3) + " 秒），操作可能已生效，请刷新确认"
                  : "请求超时（" + Math.round(timeout / 1e3) + " 秒）",
              );
            }
            throw new Error("无法连接本机服务，请用浏览器打开 http://127.0.0.1:8889/");
          }
        }
        if (r.status === 401) {
          if (Date.now() - authTried > 5e3 && !authWait) {
            authTried = Date.now();
            authWait = (async () => {
              const t = await autoToken();
              if (!t || t === TOKEN) return false;
              setToken(t);
              return true;
            })().catch(() => false);
          }
          const fresh = authWait ? await authWait : false;
          if (fresh) {
            sentTok = TOKEN;
            try {
              r = await send();
            } catch (e) {}
          }
          if (r.status === 401) {
            clearTimeout(tm);
            if (!TOKEN || TOKEN === sentTok) showGate();
            throw new Error("需要访问令牌");
          }
        }
        if (read && INFLIGHT.get(path) === ctl) INFLIGHT.delete(path);
        const d = await r.json().catch(() => ({}));
        clearTimeout(tm);
        if (!r.ok) throw new Error(d.err || "HTTP " + r.status);
        return d;
      }
      /* 界面偏好落盘。失败只是「下次打开样式忘了」，不该打断用户操作，
         所以调用方一律 catch 掉，不弹错误 */
      function saveUi(patch) {
        return api("/api/ui", patch);
      }
