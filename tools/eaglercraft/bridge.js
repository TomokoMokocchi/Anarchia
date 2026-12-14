// What the Anarchia app would run on each player's machine: a local "multiplayer relay" that the game
// connects to (ws://127.0.0.1:<port>/minecraft?target=<name>) and that pipes the bytes to a server.
// Here the pipe is plain TCP to a local port; in the app it is a stream over the friend connection to the
// host's always-on server.
//   node bridge.js <ws port> <name>=<host:port> [...]
const http = require("http"), net = require("net"), crypto = require("crypto");
const [port, ...maps] = process.argv.slice(2);
const routes = Object.fromEntries(maps.map(m => { const [k, v] = m.split("="); return [k.toLowerCase(), v]; }));
function frame(op, data) {
  const n = data.length, h = n < 126 ? Buffer.from([0x80 | op, n]) : n < 65536 ? Buffer.from([0x80 | op, 126, n >> 8, n & 255]) : (() => { const b = Buffer.alloc(10); b[0] = 0x80 | op; b[1] = 127; b.writeBigUInt64BE(BigInt(n), 2); return b; })();
  return Buffer.concat([h, data]);
}
const srv = http.createServer((q, s) => { s.writeHead(426); s.end(); });
srv.on("upgrade", (req, sock) => {
  const u = new URL(req.url, "http://x"), target = (u.searchParams.get("target") || "").toLowerCase();
  const name = target.replace(/:\d+$/, ""), to = routes[name] || routes[target];
  // Only the game page served by the app may use the bridge, and only to servers of friends it knows.
  if (u.pathname !== "/minecraft" || !to || !/^http:\/\/(127\.0\.0\.1|localhost)(:\d+)?$/.test(req.headers.origin || "")) { sock.end("HTTP/1.1 403 Forbidden\r\n\r\n"); return; }
  const acc = crypto.createHash("sha1").update(req.headers["sec-websocket-key"] + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").digest("base64");
  sock.write("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: " + acc + "\r\n\r\n");
  const [h, p] = to.split(":"); const up = net.connect(+p, h);
  console.log("bridge", target, "->", to);
  up.on("data", d => sock.write(frame(2, d)));
  up.on("close", () => { try { sock.end(frame(8, Buffer.alloc(0))); } catch (e) {} });
  up.on("error", e => { console.log("upstream", e.message); sock.destroy(); });
  let buf = Buffer.alloc(0);
  sock.on("data", d => {
    buf = Buffer.concat([buf, d]);
    for (;;) {
      if (buf.length < 2) return;
      const op = buf[0] & 15, masked = buf[1] & 128; let len = buf[1] & 127, o = 2;
      if (len === 126) { if (buf.length < 4) return; len = buf.readUInt16BE(2); o = 4; } else if (len === 127) { if (buf.length < 10) return; len = Number(buf.readBigUInt64BE(2)); o = 10; }
      if (len > (1 << 24)) { sock.destroy(); up.destroy(); return; }
      const mk = masked ? buf.slice(o, o + 4) : null; if (masked) o += 4;
      if (buf.length < o + len) return;
      const pl = Buffer.from(buf.slice(o, o + len)); if (mk) for (let i = 0; i < pl.length; i++) pl[i] ^= mk[i & 3];
      buf = buf.slice(o + len);
      if (op === 8) { up.end(); sock.end(); return; }
      if (op === 9) { sock.write(frame(10, pl)); continue; }
      if (op === 2 || op === 0) up.write(pl);
    }
  });
  sock.on("close", () => up.destroy());
  sock.on("error", () => up.destroy());
});
srv.listen(+port, "127.0.0.1", () => console.log("bridge on ws://127.0.0.1:" + port, routes));
