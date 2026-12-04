      const UISTACK = [];
      /* uiPop 自己也会 back()，那一下的 popstate 不能再当成「用户按返回」，
         否则关掉确认框时会立刻被重新弹出来 */

      let uiSelfBack = false;

      function uiPush(close) {
        try {
          history.pushState({ ui: UISTACK.length + 1 }, "");
        } catch (e) {
          return; // file:// 或老 WebView 不允许 pushState，退化成不接管返回键
        }
        UISTACK.push(close);
      }
      /* 界面主动关闭：先把栈项摘掉再 back()，回来的 popstate 就不会重复关 */

      function uiPop(close) {
        const i = UISTACK.lastIndexOf(close);
        if (i < 0) {
          close();
          return;
        }
        UISTACK.splice(i, 1);
        close();
        if (i === UISTACK.length) {
          uiSelfBack = true;
          history.back();
        }
      }
      addEventListener("popstate", () => {
        if (uiSelfBack) {
          uiSelfBack = false;
          return;
        }
        if (!UISTACK.length) return;
        /* 有未保存修改时不能静默丢弃：把状态压回去，走一次确认流程 */
        if (sheetDirty && !$("mask").hidden) {
          try {
            history.pushState({ ui: UISTACK.length }, "");
          } catch (e) {}
          closeSheet();
          return;
        }
        UISTACK.pop()();
      });
