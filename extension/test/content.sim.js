// Content script lifecycle & invalidated extension-context tests.
// node extension/test/content.sim.js
const fs = require("fs");
const path = require("path");
const vm = require("vm");
const assert = require("assert");

const src = fs.readFileSync(path.join(__dirname, "..", "content.js"), "utf8");

function makeEl(tag) {
  const attrs = {};
  const listeners = new Map();
  const classes = new Set();
  const children = [];
  let inner = "";
  const styleProps = {};
  const el = {
    tagName: String(tag || "div").toUpperCase(),
    dataset: {},
    style: {
      setProperty(k, v) { styleProps[k] = v; },
      getPropertyValue(k) { return styleProps[k] || ""; },
    },
    classList: {
      add(...cs) { cs.forEach((c) => classes.add(c)); },
      remove(...cs) { cs.forEach((c) => classes.delete(c)); },
      toggle(c, on) {
        if (on === undefined) on = !classes.has(c);
        if (on) classes.add(c); else classes.delete(c);
        return on;
      },
      contains(c) { return classes.has(c); },
    },
    get className() { return [...classes].join(" "); },
    set className(v) {
      classes.clear();
      String(v || "").split(/\s+/).filter(Boolean).forEach((c) => classes.add(c));
    },
    get id() { return attrs.id || ""; },
    set id(v) { attrs.id = String(v); },
    get textContent() {
      return inner + children.map((c) => c.textContent || "").join("");
    },
    set textContent(v) { children.length = 0; inner = String(v ?? ""); },
    get innerHTML() { return inner; },
    set innerHTML(v) { inner = String(v ?? ""); children.length = 0; },
    children,
    isConnected: true,
    parentNode: null,
    hidden: false,
    shadowRoot: null,
    attachShadow() {
      const root = makeEl("#shadow");
      el.shadowRoot = root;
      return root;
    },
    setAttribute(k, v) { attrs[k] = String(v); if (k === "class") el.className = v; },
    getAttribute(k) { return attrs[k] ?? null; },
    hasAttribute(k) { return k in attrs; },
    appendChild(c) {
      if (typeof c === "string") {
        const t = makeEl("#text"); t.textContent = c; c = t;
      }
      c.parentNode = el;
      children.push(c);
      return c;
    },
    append(...xs) { xs.forEach((x) => el.appendChild(x)); },
    replaceChildren(...xs) { children.length = 0; inner = ""; xs.forEach((x) => el.appendChild(x)); },
    remove() {
      if (el.parentNode) {
        const i = el.parentNode.children.indexOf(el);
        if (i >= 0) el.parentNode.children.splice(i, 1);
        el.parentNode = null;
      }
    },
    addEventListener(type, fn) {
      if (!listeners.has(type)) listeners.set(type, []);
      listeners.get(type).push(fn);
    },
    removeEventListener(type, fn) {
      const l = listeners.get(type);
      if (l) { const i = l.indexOf(fn); if (i >= 0) l.splice(i, 1); }
    },
    dispatch(type, ev = {}) {
      for (const fn of (listeners.get(type) || []).slice()) fn(ev);
    },
    click() { el.clicked = (el.clicked || 0) + 1; el.dispatch("click", { isTrusted: true, button: 0, preventDefault() {}, stopPropagation() {} }); },
    contains(node) {
      if (node === el) return true;
      return children.some((c) => c.contains(node));
    },
    getBoundingClientRect() { return el._rect || { left: 10, top: 10, right: 650, bottom: 370, width: 640, height: 360 }; },
    getElementById(id) {
      if (attrs.id === id) return el;
      for (const c of children) { const f = c.getElementById(id); if (f) return f; }
      return null;
    },
    querySelector(sel) {
      return el.querySelectorAll(sel)[0] || null;
    },
    querySelectorAll(sel) {
      const out = [];
      const match = (n) => {
        if (sel.startsWith(".")) return n.classList.contains(sel.slice(1));
        if (sel.startsWith("#")) return n.id === sel.slice(1);
        return n.tagName === sel.toUpperCase();
      };
      const walk = (n) => {
        for (const c of n.children) {
          if (match(c)) out.push(c);
          walk(c);
        }
      };
      walk(el);
      return out;
    },
  };
  return el;
}

function loadContent() {
  const winListeners = new Map();
  const docListeners = new Map();
  const activeIntervals = new Map();
  let nextInterval = 1;
  let onMessageListener = null;
  let invalidated = false;
  let reloadCalled = false;
  const sent = [];
  const docEl = makeEl("html");
  const body = makeEl("body");
  docEl.appendChild(body);
  const video = makeEl("video");
  video.paused = false;
  video.duration = 120;
  video.currentSrc = "https://example.com/v.mp4";
  body.appendChild(video);

  const location = {
    href: "https://example.com/watch?v=1",
    hostname: "example.com",
    search: "?v=1",
    reload() { reloadCalled = true; },
  };
  const document = {
    title: "Test Video",
    documentElement: docEl,
    body,
    fullscreenElement: null,
    createElement: (tag) => makeEl(tag),
    createElementNS: (_ns, tag) => makeEl(tag),
    createTextNode: (t) => { const n = makeEl("#text"); n.textContent = t; return n; },
    querySelectorAll: (sel) => docEl.querySelectorAll(sel),
    elementFromPoint: () => null,
    elementsFromPoint: () => [],
    addEventListener(type, fn) {
      if (!docListeners.has(type)) docListeners.set(type, []);
      docListeners.get(type).push(fn);
    },
  };
  const chrome = {
    extension: { inIncognitoContext: false },
    storage: {
      local: {
        get: (defaults, cb) => cb && cb(defaults),
        set: () => {
          if (invalidated) throw new Error("Extension context invalidated.");
        },
      },
      onChanged: { addListener: () => {} },
    },
    runtime: {
      get id() { return invalidated ? undefined : "abcdefghijklmnopabcdefghijklmnop"; },
      lastError: null,
      onMessage: { addListener: (fn) => { onMessageListener = fn; } },
      sendMessage: (msg, cb) => {
        if (invalidated) throw new Error("Extension context invalidated.");
        sent.push(msg);
        if (!cb) return Promise.resolve();
        if (msg.type === "swiftget-link-rules") {
          cb({ exts: ["zip"], skipKey: "alt", forceKey: "none", skipSites: [], skipAddresses: [] });
        } else if (msg.type === "swiftget-config") {
          cb({ enabled: true, skipSites: [] });
        } else if (msg.type === "swiftget-media-request") {
          cb([]);
        } else if (msg.type === "swiftget-download" || msg.type === "swiftget-link" || msg.type === "swiftget-magnet") {
          cb({ ok: true });
        }
      },
    },
  };

  const ctx = {
    chrome,
    document,
    location,
    navigator: { language: "en-US" },
    innerWidth: 1280,
    innerHeight: 720,
    URL,
    console,
    setTimeout: (fn) => fn,
    clearTimeout: () => {},
    setInterval: (fn, ms) => {
      const id = nextInterval++;
      activeIntervals.set(id, { fn, ms });
      return id;
    },
    clearInterval: (id) => { activeIntervals.delete(id); },
    addEventListener(type, fn) {
      if (!winListeners.has(type)) winListeners.set(type, []);
      winListeners.get(type).push(fn);
    },
    getSelection: () => null,
  };
  ctx.window = ctx;
  ctx.top = ctx;
  ctx.globalThis = ctx;
  vm.createContext(ctx);
  vm.runInContext(src, ctx);

  return {
    ctx,
    chrome,
    document,
    docEl,
    body,
    video,
    location,
    sent,
    activeIntervals,
    winListeners,
    onMessage: (msg) => onMessageListener && onMessageListener(msg, {}, () => {}),
    invalidate: () => { invalidated = true; },
    invalidateThrowOnly: () => {
      // Simulate Chrome's race where runtime.id is still truthy but sendMessage throws synchronously
      chrome.runtime.sendMessage = () => { throw new Error("Extension context invalidated."); };
    },
    wasReloaded: () => reloadCalled,
  };
}

// 1. Normal download works and sends swiftget-download
{
  const s = loadContent();
  assert.ok(s.activeIntervals.size >= 3, "expected background intervals to start");
  s.onMessage({
    type: "swiftget-media",
    items: [{ label: "MP4 · 720p", url: "https://cdn.example.com/v.mp4", ext: "mp4" }],
  });
  const host = s.docEl.children.find((c) => c.shadowRoot);
  assert.ok(host, "bubble host should be created");
  s.onMessage({ type: "swiftget-open-panel" });
  const item = host.shadowRoot.querySelector(".item");
  assert.ok(item, "download item row should be rendered");
  item.dispatch("click", { isTrusted: true });
  assert.ok(s.sent.some((m) => m.type === "swiftget-download"), "expected swiftget-download message");
}

// 2. Context invalidated (sync throw on sendMessage, exact content.js:1381 scenario):
//    does NOT throw, shows refresh note, clears all intervals, and mousedown stays quiet.
{
  const s = loadContent();
  s.onMessage({
    type: "swiftget-media",
    items: [{ label: "MP4 · 1080p", url: "https://cdn.example.com/v.mp4", ext: "mp4" }],
  });
  const host = s.docEl.children.find((c) => c.shadowRoot);
  s.onMessage({ type: "swiftget-open-panel" });
  const item = host.shadowRoot.querySelector(".item");

  // Simulate extension reload while the tab is open (sendMessage throws synchronously)
  s.invalidateThrowOnly();
  assert.doesNotThrow(() => item.dispatch("click", { isTrusted: true }), "download click must not throw on invalidated context");
  assert.strictEqual(s.activeIntervals.size, 0, "all background intervals must be cleared on context loss");
  const listText = host.shadowRoot.getElementById("list").textContent;
  assert.ok(/updated or reloaded/i.test(listText), "expected reload notice in bubble, got: " + listText);
  const act = host.shadowRoot.querySelector(".act");
  assert.ok(act && /Refresh page/i.test(act.textContent), "expected Refresh page action");
  act.dispatch("click", { isTrusted: true });
  assert.strictEqual(s.wasReloaded(), true, "Refresh page action should reload page");

  // Subsequent mousedown must also not throw
  for (const fn of s.winListeners.get("mousedown") || []) {
    assert.doesNotThrow(() => fn({ altKey: false, ctrlKey: false, shiftKey: false, composedPath: () => [] }));
  }
}

// 3. File link click when context is already invalidated (runtime.id === undefined):
//    does not throw and does NOT preventDefault, letting browser handle the download.
{
  const s = loadContent();
  s.invalidate();
  const a = makeEl("a");
  a.href = "https://example.com/archive.zip";
  let prevented = false;
  const ev = {
    button: 0,
    defaultPrevented: false,
    altKey: false,
    ctrlKey: false,
    shiftKey: false,
    metaKey: false,
    composedPath: () => [a],
    preventDefault() { prevented = true; this.defaultPrevented = true; },
    stopPropagation() {},
  };
  for (const fn of s.winListeners.get("click") || []) {
    assert.doesNotThrow(() => fn(ev));
  }
  assert.strictEqual(prevented, false, "file link click must not be intercepted after context loss");
}

// 4. File link click when sendMessage throws mid-click: falls back to synthetic anchor click.
{
  const s = loadContent();
  s.invalidateThrowOnly();
  const a = makeEl("a");
  a.href = "https://example.com/archive.zip";
  let fallbackClicked = false;
  const origCreate = s.document.createElement;
  s.document.createElement = (tag) => {
    const el = origCreate(tag);
    if (tag === "a") {
      const origClick = el.click;
      el.click = () => { fallbackClicked = true; origClick(); };
    }
    return el;
  };
  const ev = {
    button: 0,
    defaultPrevented: false,
    altKey: false,
    ctrlKey: false,
    shiftKey: false,
    metaKey: false,
    composedPath: () => [a],
    preventDefault() { this.defaultPrevented = true; },
    stopPropagation() {},
  };
  for (const fn of s.winListeners.get("click") || []) {
    assert.doesNotThrow(() => fn(ev));
  }
  assert.strictEqual(fallbackClicked, true, "file link click must trigger browser fallback when sendMessage throws");
}

// 5. Magnet link click when sendMessage throws mid-click: falls back to location.href.
{
  const s = loadContent();
  s.invalidateThrowOnly();
  const magnet = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567";
  const a = makeEl("a");
  a.href = magnet;
  const ev = {
    button: 0,
    defaultPrevented: false,
    altKey: false,
    ctrlKey: false,
    shiftKey: false,
    metaKey: false,
    composedPath: () => [a],
    preventDefault() { this.defaultPrevented = true; },
    stopPropagation() {},
  };
  for (const fn of s.winListeners.get("click") || []) {
    assert.doesNotThrow(() => fn(ev));
  }
  assert.strictEqual(s.location.href, magnet, "magnet click must fall back to location.href when sendMessage throws");
}

console.log("content.sim.js: all 5 tests passed");
