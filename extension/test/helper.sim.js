// The add-in talks to the program through the program's helper (native
// messaging); without it (or when it can't reach the program) the port.
// node extension/test/helper.sim.js
const fs = require("fs"), path = require("path"), vm = require("vm"), assert = require("assert");
const dir = path.join(__dirname, "..");

function load({ helper, firefox = false, granted = false, fetchPortUp = true }) {
  const on = () => ({ addListener: () => {} });
  const store = {};
  const sessionStore = {};
  const fetched = [];
  const posted = [];
  const chrome = {
    storage: { onChanged: on(), local: { get: async (d) => ({ ...(typeof d === "object" && !Array.isArray(d) ? d : {}), ...store }), set: async (o) => Object.assign(store, o), remove: async () => {} },
               session: {
                 get: async (k) => { const ks = Array.isArray(k) ? k : [k]; const o = {}; for (const x of ks) if (x in sessionStore) o[x] = JSON.parse(JSON.stringify(sessionStore[x])); return o; },
                 set: async (o) => Object.assign(sessionStore, JSON.parse(JSON.stringify(o))),
                 remove: async (k) => { for (const x of [].concat(k)) delete sessionStore[x]; },
                 clear: async () => { for (const k of Object.keys(sessionStore)) delete sessionStore[k]; },
               } },
    downloads: { onCreated: on(), onDeterminingFilename: on() },
    webRequest: { onHeadersReceived: on(), onBeforeRequest: on(), onBeforeSendHeaders: on(), onSendHeaders: on() },
    tabs: { onUpdated: on(), onRemoved: on(), onCreated: on(), get: async () => null, query: async () => [], sendMessage: async () => {} },
    action: { setBadgeBackgroundColor: () => {}, setBadgeText: async () => {} },
    runtime: { id: "abcdefghijklmnopabcdefghijklmnop", onInstalled: on(), onStartup: on(), onMessage: on(), getManifest: () => ({ version: "1.0.11" }), reload: () => {},
               getURL: (p) => "chrome-extension://sim/" + p },
    permissions: { contains: async () => granted },
    contextMenus: { removeAll: () => {}, create: () => {}, onClicked: on() },
    cookies: { getAll: async () => [] },
  };
  if (helper) {
    chrome.runtime.connectNative = (name) => {
      assert.strictEqual(name, "com.ezoo.download");
      const msgL = [], discL = [];
      const port = {
        onMessage: { addListener: (f) => msgL.push(f) },
        onDisconnect: { addListener: (f) => discL.push(f) },
        disconnect: () => {},
        postMessage: (m) => {
          posted.push(m);
          setTimeout(() => {
            const a = helper(m);
            if (a === "gone") discL.forEach((f) => f());
            else msgL.forEach((f) => f({ id: m.id, ...a }));
          }, 5);
        },
      };
      return port;
    };
  }
  const fetch = async (url, opts = {}) => {
    fetched.push(url);
    if (url === "chrome-extension://sim/token.json") return { ok: true, status: 200, json: async () => ({ token: "k".repeat(64), port: 47000 }) };
    if (url.startsWith("chrome-extension://sim/")) return { ok: true, status: 200, text: async () => "file" };
    if (fetchPortUp && (url.includes(":9614/ping") || url.includes(":47000/"))) return { ok: true, status: 200, json: async () => ({ ok: true, via: "port" }) };
    throw new TypeError("Failed to fetch");
  };
  const ctx = { chrome, fetch, AbortController, TextEncoder, crypto: globalThis.crypto, setTimeout, clearTimeout, console, URL,
    navigator: { userAgent: firefox ? "Mozilla/5.0 Firefox/150.0" : "Chrome/150" }, importScripts: (...f) => f.forEach((x) => vm.runInContext(fs.readFileSync(path.join(dir, x), "utf8"), ctx)) };
  vm.createContext(ctx);
  vm.runInContext(fs.readFileSync(path.join(dir, "background.js"), "utf8"), ctx);
  return { ctx, fetched, posted };
}
const run = (s, code) => vm.runInContext(code, s.ctx);

(async () => {
  // 1. the helper answers: nothing goes over the port
  let s = load({ helper: (m) => ({ status: 200, body: JSON.stringify({ ok: true, via: "helper", path: m.path }) }) });
  await new Promise((r) => setTimeout(r, 30));
  s.fetched.length = 0;
  let r = await run(s, `fetchWithTimeout(apiUrl(9614, "/config"), { headers: { "X-SwiftGet": "1" } }, 1000)`);
  assert.strictEqual((await r.json()).via, "helper");
  assert.ok(!s.fetched.some((u) => u.includes("127.0.0.1")), "no port at all: " + s.fetched);
  const m = s.posted.find((x) => x.path === "/config");
  assert.strictEqual(m.headers["X-Ezoo-Id"], "abcdefghijklmnopabcdefghijklmnop");
  assert.strictEqual(m.start, false);
  assert.strictEqual(await run(s, `appAlive()`), true);
  // a download may open a closed program
  await run(s, `fetchWithTimeout(apiUrl(9614, "/add"), { method: "POST", body: "{}" }, 1000)`);
  assert.strictEqual(s.posted.find((x) => x.path === "/add").start, true);

  // 2. the helper can't reach the program: the port is tried as before
  s = load({ helper: () => ({ error: "down" }) });
  r = await run(s, `fetchWithTimeout(apiUrl(9614, "/config"), { headers: { "X-SwiftGet": "1" } }, 1000)`);
  assert.strictEqual((await r.json()).via, "port");

  // 3. no helper on this computer (an older program): the port, and the
  //    helper is not asked again for a while
  s = load({ helper: () => "gone" });
  r = await run(s, `fetchWithTimeout(apiUrl(9614, "/config"), { headers: { "X-SwiftGet": "1" } }, 1000)`);
  assert.strictEqual((await r.json()).via, "port");
  const asked = s.posted.length;
  await run(s, `fetchWithTimeout(apiUrl(9614, "/config"), {}, 1000)`);
  assert.strictEqual(s.posted.length, asked, "not asked again at once");

  // 4. the program takes too long through the helper: told so (not "not running")
  s = load({ helper: () => ({ error: "timeout" }) });
  await assert.rejects(run(s, `fetchWithTimeout(apiUrl(9614, "/resolve"), { method: "POST", body: "{}" }, 1000)`), (e) => e.name === "AbortError");

  // 5. Firefox: only after the user allowed it
  s = load({ helper: () => ({ status: 200, body: '{"via":"helper"}' }), firefox: true, granted: false });
  r = await run(s, `fetchWithTimeout(apiUrl(9614, "/config"), {}, 1000)`);
  assert.strictEqual((await r.json()).via, "port");
  assert.strictEqual(s.posted.length, 0);
  s = load({ helper: () => ({ status: 200, body: '{"via":"helper"}' }), firefox: true, granted: true });
  r = await run(s, `fetchWithTimeout(apiUrl(9614, "/config"), {}, 1000)`);
  assert.strictEqual((await r.json()).via, "helper");

  // 6. the browser has no native messaging at all: the port
  s = load({ helper: null });
  r = await run(s, `fetchWithTimeout(apiUrl(9614, "/config"), {}, 1000)`);
  assert.strictEqual((await r.json()).via, "port");

  // 7. closed app (#91 / #71): passive appAlive() does not launch, while decide() passes start: true
  {
    let running = false;
    s = load({
      fetchPortUp: false,
      helper: (m) => {
        if (!running && !m.start) return { error: "down" };
        if (!running && m.start) running = true;
        if (m.path === "/config") return { status: 200, body: JSON.stringify({ captureExts: ["zip"], skipSites: [], skipAddresses: [], skipKey: "alt", forceKey: "none", torrents: true }) };
        return { status: 200, body: JSON.stringify({ ok: true }) };
      },
    });
    assert.strictEqual(await run(s, `appAlive()`), false, "passive check must not start closed app");
    assert.strictEqual(running, false);
    const dec = await run(s, `decide({ id: 1, state: "in_progress", startTime: new Date().toISOString(), url: "https://example.com/app.zip", filename: "app.zip" })`);
    assert.strictEqual(dec.take, true, "decide() launches closed app via native helper");
    assert.strictEqual(running, true);
    assert.ok(s.posted.some((x) => x.path === "/ping" && x.start === true), "ping carried start: true");
  }

  // 8. closed app (#91 / #71): takeLink() launches closed app and hands off URL
  {
    let running = false;
    s = load({
      fetchPortUp: false,
      helper: (m) => {
        if (!running && !m.start) return { error: "down" };
        if (!running && m.start) running = true;
        if (m.path === "/browser") return { status: 200, body: JSON.stringify({ browser: false }) };
        return { status: 200, body: JSON.stringify({ ok: true }) };
      },
    });
    const ok = await run(s, `takeLink("https://example.com/archive.zip", "https://example.com/", undefined)`);
    assert.strictEqual(ok, true);
    assert.strictEqual(running, true);
    assert.ok(s.posted.some((x) => x.path === "/ping" && x.start === true));
    assert.ok(s.posted.some((x) => x.path === "/add" && x.start === true));
  }

  // 9. closed app (#91): active download retries native helper even during passive helperOffUntil cooldown
  {
    let phase = "gone";
    let running = false;
    s = load({
      fetchPortUp: false,
      helper: (m) => {
        if (phase === "gone") return "gone";
        if (!running && !m.start) return { error: "down" };
        if (!running && m.start) running = true;
        if (m.path === "/config") return { status: 200, body: JSON.stringify({ captureExts: ["zip"], skipSites: [], skipAddresses: [], skipKey: "alt", forceKey: "none", torrents: true }) };
        return { status: 200, body: JSON.stringify({ ok: true }) };
      },
    });
    assert.strictEqual(await run(s, `appAlive()`), false);
    phase = "ready";
    assert.strictEqual(await run(s, `appAlive()`), false, "passive check stays in cooldown");
    const dec = await run(s, `decide({ id: 2, state: "in_progress", startTime: new Date().toISOString(), url: "https://example.com/app.zip", filename: "app.zip" })`);
    assert.strictEqual(dec.take, true, "active download bypasses passive cooldown to launch app");
    assert.strictEqual(running, true);
  }

  // 10. stale cached appConfig must not suppress launching closed app (#91)
  {
    let running = true;
    let exts = ["pdf"];
    s = load({
      fetchPortUp: false,
      helper: (m) => {
        if (!running && !m.start) return { error: "down" };
        if (!running && m.start) running = true;
        if (m.path === "/config") return { status: 200, body: JSON.stringify({ captureExts: exts, skipSites: [], skipAddresses: [], skipKey: "alt", forceKey: "none", torrents: true }) };
        return { status: 200, body: JSON.stringify({ ok: true }) };
      },
    });
    await run(s, `getConfig()`);
    // User updates rules in app to include zip, then closes app.
    exts = ["zip"];
    running = false;
    s.posted.length = 0;
    // Fresh cache (< 60s) excluding .zip still skips launch fast.
    const freshDec = await run(s, `decide({ id: 3, state: "in_progress", startTime: new Date().toISOString(), url: "https://example.com/app.zip", filename: "app.zip" })`);
    assert.strictEqual(freshDec.take, false);
    assert.strictEqual(freshDec.why, "rules");
    assert.strictEqual(running, false, "fresh excluded cache must not launch app");
    assert.ok(!s.posted.some((x) => x.start === true), "fresh cache sent no start ping");
    // Stale cache (>= 60s) falls through to launch app and refresh config.
    run(s, `configAt = Date.now() - 61000`);
    const staleDec = await run(s, `decide({ id: 4, state: "in_progress", startTime: new Date().toISOString(), url: "https://example.com/app.zip", filename: "app.zip" })`);
    assert.strictEqual(staleDec.take, true, "stale cache must launch app and pick up updated rules");
    assert.strictEqual(running, true);
    assert.ok(s.posted.some((x) => x.path === "/ping" && x.start === true), "stale cache launched via native helper");
    assert.ok(s.posted.some((x) => x.path === "/config"), "stale cache refreshed /config");
    console.log("stale config cache: fresh skips launch, stale refreshes and launches");
  }
  console.log("helper.sim: all good");
  process.exit(0);
})().catch((e) => {
  console.error(e);
  process.exit(1);
});
