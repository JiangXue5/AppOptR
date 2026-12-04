/*
 * 够用的 DOM 替身，只为「能在 node 里把整包脚本跑一遍」。
 *
 * 目的不是模拟浏览器，而是把「白屏级」错误提前抓出来：TDZ（const 在定义前被读）、
 * 拼装顺序错、初始化时 `$("x")` 拿到 null 直接抛。这些在真机上只表现为一片空白，
 * 在这里会带着堆栈失败。
 */
import vm from "node:vm";

function el() {
  const e = {
    classList: {
      add() {},
      remove() {},
      toggle() {},
      contains() {
        return false;
      },
    },
    style: { setProperty() {}, removeProperty() {} },
    dataset: {},
    children: [],
    hidden: false,
    tabIndex: 0,
    scrollTop: 0,
    offsetWidth: 100,
    textContent: "",
    value: "",
    setAttribute() {},
    getAttribute() {
      return null;
    },
    removeAttribute() {},
    appendChild(c) {
      e.children.push(c);
      return c;
    },
    removeChild() {},
    remove() {},
    insertBefore(c) {
      return c;
    },
    addEventListener() {},
    removeEventListener() {},
    querySelector() {
      return el();
    },
    querySelectorAll() {
      return [];
    },
    closest() {
      return null;
    },
    contains() {
      return false;
    },
    focus() {},
    blur() {},
    click() {},
    getBoundingClientRect() {
      return { top: 0, left: 0, width: 100, height: 20 };
    },
  };
  /* innerHTML 当普通字段：拼字符串时不会真的解析，也就不会报错 */
  let html = "";
  Object.defineProperty(e, "innerHTML", {
    get() {
      return html;
    },
    set(v) {
      html = String(v);
    },
  });
  return e;
}

export function loadBundle(js, title) {
  const doc = {
    hidden: false,
    title: "",
    createElement: () => el(),
    createTextNode: () => ({}),
    getElementById: () => el(),
    querySelector: () => el(),
    querySelectorAll: () => [],
    addEventListener() {},
    removeEventListener() {},
    body: el(),
    documentElement: el(),
  };
  const store = new Map();
  const ctx = {
    document: doc,
    location: { port: "8889", href: "http://127.0.0.1:8889/", origin: "http://127.0.0.1:8889" },
    navigator: { userAgent: "node-stub", clipboard: { writeText: async () => {} } },
    localStorage: {
      getItem: (k) => (store.has(k) ? store.get(k) : null),
      setItem: (k, v) => store.set(k, String(v)),
      removeItem: (k) => store.delete(k),
    },
    matchMedia: () => ({ matches: false, addEventListener() {}, removeEventListener() {} }),
    requestAnimationFrame: (fn) => setTimeout(fn, 0),
    cancelAnimationFrame: () => {},
    setTimeout: (fn) => setTimeout(fn, 0),
    setInterval: () => 0,
    clearTimeout: () => {},
    clearInterval: () => {},
    fetch: () => Promise.reject(new Error("stub: 没有网络")),
    addEventListener() {},
    removeEventListener() {},
    AbortController,
    console,
    URL,
    URLSearchParams,
    Blob,
    TextEncoder,
    TextDecoder,
  };
  ctx.window = ctx;
  ctx.globalThis = ctx;
  ctx.self = ctx;
  const sandbox = vm.createContext(ctx);
  vm.runInContext(js, sandbox, { filename: title || "bundle.js", timeout: 5000 });
  return sandbox;
}
