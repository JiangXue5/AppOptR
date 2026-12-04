      /*! store+poller */
      const S = {
        tab: "over",
        status: null,
        cfg: null,
        rules: null,
        rt: null,
        diag: null,
        diagTs: 0,
        cand: [],
        theme: "auto",
        /* null = 还没联通过；true/false = 最近一次状态轮询的结果 */
        online: null,
        statusTs: 0,
      };

      /* 状态只有一个写入口：改 S 一律走 setS，订阅按 key 分发。
         这样「谁改了状态」与「谁因此重绘」解耦，取数函数不再顺手改 DOM，
         页面订阅自己关心的 key 即可（S.tab 变化也走同一条路） */
      const SUBS = new Map();

      function sub(key, fn) {
        if (!SUBS.has(key)) SUBS.set(key, []);
        SUBS.get(key).push(fn);
      }

      function setS(patch) {
        const hit = [];
        for (const k of Object.keys(patch)) {
          if (S[k] === patch[k]) continue;
          S[k] = patch[k];
          hit.push(k);
        }
        for (const k of hit) for (const fn of SUBS.get(k) || []) fn(S[k], k);
        return hit;
      }

      /* 异步三态：idle → loading → ok | err。
         只记录，不自动重绘；需要骨架屏的视图读 S.phase[key] 自行决定 */
      const PHASE = {};

      function begin(key) {
        PHASE[key] = "loading";
      }

      function settle(key, err) {
        PHASE[key] = err ? "err" : "ok";
        if (err) PHASE[key + ":err"] = String((err && err.message) || err);
        else delete PHASE[key + ":err"];
      }

      const CORE = { e: new Set(), p: new Set(), hp: new Set(), all: new Set() };

      function setTopo(st) {
        CORE.e = parseRanges(st && st.e_core) || new Set();
        CORE.p = parseRanges(st && st.p_core) || new Set();
        CORE.hp = parseRanges(st && st.hp_core) || new Set();
        CORE.all = parseRanges(st && st.all_core) || new Set();
      }
