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

  // Keep playing while the window is minimized or covered: a paused game stops answering the server,
  // which throws the player out after 30 seconds. Frames that the browser holds back come from a
  // worker's clock instead (page timers are slowed down in the background, a worker's aren't).
  var raf = window.requestAnimationFrame.bind(window), caf = window.cancelAnimationFrame.bind(window);
  var wait = new Map(), next = 1, seen = performance.now();
  window.requestAnimationFrame = function (f) {
    var id = next++, w = { f: f };
    w.raf = raf(function (t) { seen = performance.now(); if (wait.delete(id)) f(t); });
    wait.set(id, w);
    return id;
  };
  window.cancelAnimationFrame = function (id) { var w = wait.get(id); if (w) { caf(w.raf); wait.delete(id); } };
  var clock = new Worker(URL.createObjectURL(new Blob(["setInterval(function(){postMessage(0)},50)"], { type: "text/javascript" })));
  clock.onmessage = function () {
    if (performance.now() - seen < 400) return;
    var now = Array.from(wait); wait.clear();
    now.forEach(function (e) { caf(e[1].raf); try { e[1].f(performance.now()); } catch (x) { setTimeout(function () { throw x; }); } });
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
