// Minimal WebSocket server that logs what the Eaglercraft client sends to a "multiplayer relay".
//   node relay-probe.js [port]
const http = require("http"), crypto = require("crypto");
const port = +(process.argv[2] || 8766);
const srv = http.createServer((q, s) => { s.writeHead(426); s.end(); });
srv.on("upgrade", (req, sock) => {
  console.log("UPGRADE", req.url, JSON.stringify({ proto: req.headers["sec-websocket-protocol"], origin: req.headers.origin }));
  const acc = crypto.createHash("sha1").update(req.headers["sec-websocket-key"] + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").digest("base64");
  let h = "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: " + acc + "\r\n";
  if (req.headers["sec-websocket-protocol"]) h += "Sec-WebSocket-Protocol: " + req.headers["sec-websocket-protocol"].split(",")[0].trim() + "\r\n";
  sock.write(h + "\r\n");
  let buf = Buffer.alloc(0), n = 0;
  sock.on("data", d => {
    buf = Buffer.concat([buf, d]);
    for (;;) {
      if (buf.length < 2) return;
      const op = buf[0] & 15, masked = buf[1] & 128; let len = buf[1] & 127, o = 2;
      if (len === 126) { if (buf.length < 4) return; len = buf.readUInt16BE(2); o = 4; } else if (len === 127) { if (buf.length < 10) return; len = Number(buf.readBigUInt64BE(2)); o = 10; }
      const mk = masked ? buf.slice(o, o + 4) : null; if (masked) o += 4;
      if (buf.length < o + len) return;
      const p = Buffer.from(buf.slice(o, o + len)); if (mk) for (let i = 0; i < p.length; i++) p[i] ^= mk[i & 3];
      buf = buf.slice(o + len);
      n++; console.log("FRAME", n, "op", op, "len", p.length, op === 1 ? "TEXT " + p.toString() : "HEX " + p.slice(0, 200).toString("hex"));
      if (op === 8) { sock.end(); return; }
    }
  });
  sock.on("close", () => console.log("CLOSED"));
});
srv.listen(port, "127.0.0.1", () => console.log("probe on ws://127.0.0.1:" + port));
