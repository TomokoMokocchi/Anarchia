// Prototype of what the app would do: serve an Eaglercraft HTML on 127.0.0.1 with the identity
// setter injected before the game starts.
//   node serve.js <eaglercraft.html> [port] [skin.png]
// Open  http://127.0.0.1:<port>/?ns=<namespace>&name=<name>[&slim=1][&relay=ws://127.0.0.1:<bridge>][&join=<server>]
//   ns    storage namespace = one identity (several can share the origin)
//   name  the Anarchia name (turned into a valid Minecraft name)
//   join  a server name the relay knows (eaglercraftXOpts.joinServer): connects to it at start-up
//   relay the multiplayer relay; Anarchia points it at its local bridge (bridge.js)
const http = require("http"), fs = require("fs"), path = require("path");
const [html, port = "8765", skin] = process.argv.slice(2);
const lib = fs.readFileSync(path.join(__dirname, "anarchia-eagler-identity.js"));
const boot = `<script src="/anarchia-eagler-identity.js"></script><script>
(function () {
  var q = new URLSearchParams(location.search), E = window.AnarchiaEagler;
  var ns = q.get("ns") || "_eaglercraftX", over = { localStorageNamespace: ns };
  // Auto-join: Eaglercraft's own joinServer option. With a multiplayer relay set, the client opens
  // <relay>/minecraft?target=<server> and speaks plain Minecraft over it, so the relay can be Anarchia's
  // local bridge to a friend's always-on server.
  if (q.get("join")) over.joinServer = q.get("join");
  E.setRelay(localStorage, ns, q.get("relay") || undefined);
  if (q.get("name")) E.setIdentity(localStorage, ns, q.get("name"), null);
  window.__anarchiaSkin = q.get("name") ? fetch("/skin.png").then(function (r) { return r.ok ? r.arrayBuffer() : null; })
    .then(function (b) { return b && E.decodeSkin(new Uint8Array(b)); })
    .then(function (rgba) { if (rgba) E.setIdentity(localStorage, ns, q.get("name"), { rgba: rgba, slim: q.get("slim") === "1", name: "anarchia.png" }); return true; })
    .catch(function (e) { console.warn("anarchia skin:", e); }) : Promise.resolve();
  // Served over http, the download-progress hook makes the game fetch its inline assets with
  // XMLHttpRequest, which the inline payload loader doesn't serve: keep the plain fetch path.
  Object.defineProperty(window, "__eaglerAssetDownloadProgress", { configurable: true, get: function () { return undefined; }, set: function () {} });
  if (q.has("wslog")) {
    var WS = window.WebSocket; window.__wsLog = [];
    window.WebSocket = function (u, p) { window.__wsLog.push(String(u)); return p === undefined ? new WS(u) : new WS(u, p); };
    window.WebSocket.prototype = WS.prototype; ["CONNECTING", "OPEN", "CLOSING", "CLOSED"].forEach(function (k) { window.WebSocket[k] = WS[k]; });
  }
  // The game opens its Edit Profile screen at every start and only runs joinServer after it closes:
  // close it (Escape keeps the profile) once the menu is up.
  if (q.get("join")) (function wait() {
    if (!window.__eaglerMenuReady) { setTimeout(wait, 250); return; }
    setTimeout(function () {
      var c = document.querySelector("canvas") || document.body;
      ["keydown", "keyup"].forEach(function (t) { c.dispatchEvent(new KeyboardEvent(t, { key: "Escape", code: "Escape", keyCode: 27, which: 27, bubbles: true, cancelable: true })); });
      console.log("[anarchia] closed the profile screen; joining " + q.get("join"));
    }, 1200);
  })();
  var real;
  Object.defineProperty(window, "eaglercraftXOpts", { configurable: true, get: function () { return real; }, set: function (v) { real = Object.assign(v, over); } });
})();
</script>`;
let page = null;
http.createServer((req, res) => {
  const u = req.url.split("?")[0];
  if (u === "/") {
    if (!page) { const s = fs.readFileSync(html, "latin1"); const i = s.indexOf("<head>") + 6; page = Buffer.from(s.slice(0, i) + boot + s.slice(i), "latin1"); }
    res.writeHead(200, { "content-type": "text/html; charset=utf-8", "cache-control": "no-store" }); res.end(page);
  } else if (u === "/duo") {
    // Host and friend side by side, both visible (a hidden tab's game loop stops, so two tabs can't test hosting).
    res.writeHead(200, { "content-type": "text/html" });
    res.end(`<body style="margin:0;display:flex;background:#000"><iframe src="/?ns=anarchiaA&name=TomoTest&slim=1&wslog=1" style="width:50vw;height:100vh;border:0"></iframe><iframe id="f" style="width:50vw;height:100vh;border:0"></iframe>
<script>window.friend=function(qs){document.getElementById("f").src="/?"+qs;};</script></body>`);
  } else if (u === "/anarchia-eagler-identity.js") { res.writeHead(200, { "content-type": "text/javascript" }); res.end(lib); }
  else if (u === "/skin.png" && skin) { res.writeHead(200, { "content-type": "image/png" }); res.end(fs.readFileSync(skin)); }
  else { res.writeHead(404); res.end(); }
}).listen(+port, "127.0.0.1", () => console.log("serving on http://127.0.0.1:" + port));
