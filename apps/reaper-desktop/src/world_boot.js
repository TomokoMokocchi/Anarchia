// Runs before the Eaglercraft page's own scripts (put right after <head> by world.rs).
(function () {
  var C = __CFG__, E = window.AnarchiaEagler, ns = "anarchia";
  E.setRelay(localStorage, ns, C.relay);
  var skin = null;
  if (C.skin) { var px = E.unb64(C.skin); skin = { rgba: px.length === 8192 ? E.upgrade64x32(px) : px, slim: C.slim, name: "anarchia.png" }; }
  E.setIdentity(localStorage, ns, C.name, skin);

  // Served over http, the download-progress hook makes the game fetch its inline assets in a way
  // that can't work here: keep the plain path.
  Object.defineProperty(window, "__eaglerAssetDownloadProgress", { configurable: true, get: function () { return undefined; }, set: function () {} });
  var real, over = { localStorageNamespace: ns, joinServer: C.join };
  Object.defineProperty(window, "eaglercraftXOpts", { configurable: true, get: function () { return real; }, set: function (v) { real = Object.assign(v, over); } });

  // Without a graphics card (VMs) every pixel costs processor time: draw a quarter of them.
  var soft = C.soft;
  try {
    var gl = document.createElement("canvas").getContext("webgl2"), inf = gl && gl.getExtension("WEBGL_debug_renderer_info");
    if (inf && /swiftshader|llvmpipe|softpipe|basic render|warp/i.test(gl.getParameter(inf.UNMASKED_RENDERER_WEBGL))) soft = true;
    var lose = gl && gl.getExtension("WEBGL_lose_context"); if (lose) lose.loseContext();
  } catch (e) {}
  if (soft) { var ratio = window.devicePixelRatio || 1; Object.defineProperty(window, "devicePixelRatio", { configurable: true, get: function () { return ratio / 2; }, set: function () {} }); }
  if (soft && !localStorage.getItem(ns + ".g")) localStorage.setItem(ns + ".g", C.light);

  // Keep playing while the window is minimized or covered: a paused game stops answering the server,
  // which throws the player out after 30 seconds. Frames that the browser holds back come from a
  // worker's clock instead (page timers are slowed down in the background, a worker's aren't).
  // A slow computer is not a held-back window: only time in which the page was idle counts, or the
  // clock would take over there and nothing would ever be painted.
  var raf = window.requestAnimationFrame.bind(window), caf = window.cancelAnimationFrame.bind(window), now = performance.now.bind(performance);
  var wait = new Map(), next = 1, idle = now(), held = false;
  function run(f, t) { try { f(t); } finally { idle = now(); } }
  window.requestAnimationFrame = function (f) {
    var id = next++, w = { f: f };
    w.raf = raf(function (t) { held = false; idle = now(); if (wait.delete(id)) run(f, t); });
    wait.set(id, w);
    return id;
  };
  window.cancelAnimationFrame = function (id) { var w = wait.get(id); if (w) { caf(w.raf); wait.delete(id); } };
  var clock = new Worker(URL.createObjectURL(new Blob(["setInterval(function(){postMessage(0)},50)"], { type: "text/javascript" })));
  clock.onmessage = function () {
    var t = now();
    if (!wait.size) { idle = t; return; }
    if (t - idle > 700) held = true;
    // (Ticks that piled up behind a long frame are dropped, so real frames get their turn.)
    if (!held || t - idle < 15) return;
    var all = Array.from(wait); wait.clear();
    all.forEach(function (e) { caf(e[1].raf); try { run(e[1].f, now()); } catch (x) { setTimeout(function () { throw x; }); } });
    // Asks for a real frame, to notice when the window is back.
    raf(function () { held = false; idle = now(); });
  };
  ["hidden", "webkitHidden"].forEach(function (k) { Object.defineProperty(document, k, { get: function () { return false; } }); });
  Object.defineProperty(document, "visibilityState", { get: function () { return "visible"; } });
  document.addEventListener("visibilitychange", function (e) { e.stopImmediatePropagation(); }, true);

  // The game opens its Edit Profile screen at every start and only joins after it closes: close it
  // (Escape keeps the profile) once the menu is up.
  (function ready() {
    if (!window.__eaglerMenuReady) { setTimeout(ready, 250); return; }
    setTimeout(function () {
      var c = document.querySelector("canvas") || document.body;
      ["keydown", "keyup"].forEach(function (t) { c.dispatchEvent(new KeyboardEvent(t, { key: "Escape", code: "Escape", keyCode: 27, which: 27, bubbles: true, cancelable: true })); });
    }, 1200);
  })();
})();
