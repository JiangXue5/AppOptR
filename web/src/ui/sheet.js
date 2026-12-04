      let sheetClose = null,
        sheetDirty = false,
        uiFocus = null;
      /* 返回键：Sheet 与确认框各压一条 history，按返回时关最上层，
         而不是直接把整个 WebUI 退掉。栈里存的是「怎么关这一层」 */

      function openSheet(cfg) {
        const wasOpen = !$("mask").hidden;
        sheetDirty = false;
        uiFocus = document.activeElement;
        $("sh-t").textContent = cfg.title || "";
        $("sh-b").innerHTML = "";
        if (typeof cfg.body === "string") $("sh-b").innerHTML = cfg.body;
        else if (cfg.body) $("sh-b").appendChild(cfg.body);
        $("sh-f").innerHTML = "";
        $("sh-f").hidden = !cfg.footer;
        if (cfg.footer) for (const b of cfg.footer) $("sh-f").appendChild(b);
        $("mask").hidden = false;
        $("sheet").style.transform = "";
        sheetClose = cfg.onClose || null;
        if (!wasOpen) uiPush(sheetLayer);
        if (cfg.after) cfg.after();
        /* 打开就落到第一个输入框，省一次点击；没有输入框就落关闭按钮 */
        const first = $("sh-b").querySelector("input:not([disabled]), textarea, select");
        (first || $("sh-x")).focus({ preventScroll: true });
      }

      function sheetLayer() {
        hideSheet();
      }
      /* 纯收起：不碰 history、不跑回调，供 popstate 与 closeSheet 共用 */

      function hideSheet() {
        $("mask").hidden = true;
        $("sheet").style.transform = "";
        sheetDirty = false;
        const back = uiFocus;
        uiFocus = null;
        if (back && back.focus && document.contains(back)) back.focus({ preventScroll: true });
      }

      function closeSheet(force) {
        if ($("mask").hidden) return;
        if (!force && sheetDirty) {
          confirmSheet({
            title: "放弃修改？",
            msg: "当前修改尚未保存。",
            ok: "放弃",
            danger: true,
            onOk: () => {
              sheetDirty = false;
              closeSheet(true);
            },
          });
          return;
        }
        hideSheet();
        const cb = sheetClose;
        sheetClose = null;
        if (cb) cb();
        uiPop(sheetLayer);
      }
      $("mask").addEventListener("click", (e) => {
        if (e.target === $("mask")) closeSheet();
      });
      document.addEventListener("keydown", (e) => {
        if (e.key === "Escape") {
          if (!$("cmask").hidden) {
            closeConfirm();
            return;
          }
          if (!$("mask").hidden) {
            closeSheet();
            return;
          }
          document.querySelectorAll(".page2.on").forEach((p) => p.classList.remove("on"));
          return;
        }
        /* Tab 不出框：焦点在最上层弹窗内循环，别跑到背后的页面上。
           令牌闸门和确认框也是模态的，同样要拦 */
        if (e.key !== "Tab") return;
        const box = !$("gate").hidden
          ? $("gate").querySelector(".box")
          : !$("cmask").hidden
            ? $("cmask").querySelector(".sheet")
            : !$("mask").hidden
              ? $("sheet")
              : null;
        if (!box) return;
        const f = [...box.querySelectorAll('button, input, select, textarea, a[href], [tabindex]:not([tabindex="-1"])')]
          .filter((x) => !x.disabled && x.offsetParent !== null);
        if (!f.length) return;
        const first = f[0],
          last = f[f.length - 1];
        if (!e.shiftKey && document.activeElement === last) {
          e.preventDefault();
          first.focus();
        } else if (e.shiftKey && document.activeElement === first) {
          e.preventDefault();
          last.focus();
        }
      });
      $("cmask").addEventListener("click", (e) => {
        if (e.target === $("cmask")) closeConfirm();
      });
      (function drag() {
        let y0 = 0,
          dy = 0,
          on = false;
        const sh = $("sheet"),
          g = $("grab");
        g.addEventListener("pointerdown", (e) => {
          on = true;
          y0 = e.clientY;
          dy = 0;
          sh.style.transition = "none";
          g.setPointerCapture(e.pointerId);
        });
        g.addEventListener("pointermove", (e) => {
          if (!on) return;
          dy = Math.max(0, e.clientY - y0);
          sh.style.transform = "translateY(" + dy + "px)";
        });
        g.addEventListener("pointerup", () => {
          on = false;
          sh.style.transition = "";
          if (dy > 88) {
            closeSheet();
            sh.style.transform = "";
          } else sh.style.transform = "";
        });
      })();
      /* 关闭确认框要把焦点还给触发它的按钮，否则读屏和键盘用户会掉回 body */
