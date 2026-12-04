      const JOBS = [];

      function job(name, pg, ms, fn) {
        JOBS.push({ name: name, pg: pg, ms: ms, fn: fn, fail: 0, due: 0, busy: false });
        return JOBS[JOBS.length - 1];
      }

      async function runJob(j) {
        if (j.busy) return;
        j.busy = true;
        try {
          await j.fn();
          j.fail = 0;
          j.due = Date.now() + j.ms;
          j.ran = Date.now();
        } catch (e) {
          j.fail++;
          j.due = Date.now() + Math.min(3e4, 3e3 * Math.pow(2, Math.min(j.fail - 1, 3)));
          if (j === jStatus || j.name === "status") setDot(false);
        } finally {
          j.busy = false;
        }
      }
      /* 后台不停止轮询，只是压到 30 秒一档：切回来时不会先看到一个空壳，
         又不会在息屏时每 2 秒唤醒一次网络栈 */
      const BG_MS = 30e3;

      setInterval(() => {
        if (!booted) return;
        const now = Date.now();
        const bg = document.hidden;
        for (const j of JOBS) {
          if (j.pg !== "*" && j.pg !== S.tab) continue;
          if (j.busy) continue;
          /* 前台按各自的周期；后台同一 job 至少隔 max(周期, 30s) */
          if (bg ? now - (j.ran || 0) < Math.max(j.ms, BG_MS) : now < j.due) continue;
          runJob(j);
        }
      }, 400);

      function kick(pg) {
        const now = Date.now();
        for (const j of JOBS)
          if (j.pg === "*" || j.pg === pg) {
            j.due = now;
            j.fail = 0;
          }
      }
