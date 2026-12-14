// Stand-in for the host's always-on server: answers a login with a message naming the player, which
// proves the game reached it through the bridge with its Anarchia name. (A real setup runs a Minecraft
// 26.2 server, offline mode, in its place.)
const net = require("net");
function varint(b, i) { let v = 0, s = 0, c; do { c = b[i++]; v |= (c & 127) << s; s += 7; } while (c & 128); return [v, i]; }
function wv(n) { const o = []; do { let c = n & 127; n >>>= 7; if (n) c |= 128; o.push(c); } while (n); return Buffer.from(o); }
function str(s) { const b = Buffer.from(s, "utf8"); return Buffer.concat([wv(b.length), b]); }
function packet(id, body) { const p = Buffer.concat([wv(id), body]); return Buffer.concat([wv(p.length), p]); }
net.createServer(c => {
  let buf = Buffer.alloc(0), proto = 0;
  c.on("data", d => {
    buf = Buffer.concat([buf, d]);
    for (;;) {
      let [len, i] = varint(buf, 0); if (buf.length < i + len) return;
      const pk = buf.slice(i, i + len); buf = buf.slice(i + len);
      let [id, j] = varint(pk, 0);
      if (id === 0 && !proto) { [proto, j] = varint(pk, j); console.log("handshake, protocol", proto); continue; }
      if (id === 0) {
        let [n, k] = varint(pk, j); const name = pk.slice(k, k + n).toString();
        console.log("login from", name);
        c.end(packet(0, str(JSON.stringify({ text: "Hello " + name + "! You reached the Anarchia host's always-on server.", color: "green" }))));
        return;
      }
    }
  });
  c.on("error", () => {});
}).listen(25599, "127.0.0.1", () => console.log("fake server on 25599"));
