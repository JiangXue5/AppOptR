      let cmFocus = null;

      function confirmLayer() {
        $("cmask").hidden = true;
        const back = cmFocus;
        cmFocus = null;
        if (back && back.focus && document.contains(back)) back.focus({ preventScroll: true });
      }

      function closeConfirm() {
        if (!$("cmask").hidden) uiPop(confirmLayer);
      }

      function confirmSheet(o) {
        const wasOpen = !$("cmask").hidden;
        if (!wasOpen) cmFocus = document.activeElement;
        $("cm-t").textContent = o.title || "确认";
        $("cm-b").innerHTML = '<p class="sub pmsg">' + esc(o.msg || "") + "</p>";
        const f = $("cm-f");
        f.innerHTML = "";
        const c = document.createElement("button");
        c.className = "btn ghost";
        c.textContent = o.cancel || "取消";
        c.setAttribute("data-act", "cm-cancel");
        const k = document.createElement("button");
        k.className = "btn" + (o.danger ? " danger" : "");
        k.textContent = o.ok || "确定";
        k.setAttribute("data-act", "cm-ok");
        CM_OK = o.onOk || null;
        f.appendChild(c);
        f.appendChild(k);
        $("cmask").hidden = false;
        if (!wasOpen) uiPush(confirmLayer);
        /* 危险操作默认焦点给「取消」，防手滑回车 */
        (o.danger ? c : k).focus({ preventScroll: true });
      }
