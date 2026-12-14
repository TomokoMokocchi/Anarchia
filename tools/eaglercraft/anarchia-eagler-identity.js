// Anarchia -> Eaglercraft 26.2 identity setter.
//
// Writes the player's name and skin into the browser storage the game reads at start-up, so a
// friend who clicks "Join world" in Anarchia arrives with their Anarchia name and skin.
//
// What the game stores (found in eaglercraft26-2.html, checked against a real profile):
//   <ns>.p         base64 of an UNCOMPRESSED NBT compound:
//                    capes: list (empty), presetCape: int, customCape: int (-1 = none),
//                    skins: list of { model: byte (0 = wide arms, 1 = slim), data: byte[16384], name: string },
//                    username: string, hideDefaultUsernameWarning26: byte,
//                    presetSkin: int (-1 = use a custom skin), customSkin: int (index into skins)
//                  data = 64x64 pixels, 4 bytes each, in the order ALPHA, BLUE, GREEN, RED.
//   <ns>.username  base64 of the name (UTF-8).
//   <ns>.relay.uri / <ns>.relay.list.v3   base64 of the relay address / JSON list.
// <ns> is eaglercraftXOpts.localStorageNamespace ("_eaglercraftX" unless set): giving each
// identity its own namespace lets several of them share one origin.
(function (root) {
  "use strict";
  var enc = typeof TextEncoder !== "undefined" ? new TextEncoder() : null;
  function utf8(s) { return enc ? enc.encode(s) : Uint8Array.from(Buffer.from(s, "utf8")); }
  function b64(bytes) {
    if (typeof btoa === "function") { var s = ""; for (var i = 0; i < bytes.length; i += 0x8000) s += String.fromCharCode.apply(null, bytes.subarray(i, i + 0x8000)); return btoa(s); }
    return Buffer.from(bytes).toString("base64");
  }
  function unb64(s) {
    if (typeof atob === "function") { var b = atob(s), o = new Uint8Array(b.length); for (var i = 0; i < b.length; i++) o[i] = b.charCodeAt(i); return o; }
    return new Uint8Array(Buffer.from(s, "base64"));
  }

  // ---- minimal NBT writer (big-endian, only the tag types the profile uses) ----
  function W() { this.a = []; }
  W.prototype.u8 = function (v) { this.a.push(v & 255); };
  W.prototype.u16 = function (v) { this.a.push((v >>> 8) & 255, v & 255); };
  W.prototype.i32 = function (v) { this.a.push((v >>> 24) & 255, (v >>> 16) & 255, (v >>> 8) & 255, v & 255); };
  W.prototype.bytes = function (b) { for (var i = 0; i < b.length; i++) this.a.push(b[i]); };
  W.prototype.str = function (s) { var b = utf8(s); this.u16(b.length); this.bytes(b); };
  W.prototype.head = function (type, name) { this.u8(type); this.str(name); };
  W.prototype.out = function () { return Uint8Array.from(this.a); };

  /** The profile NBT, exactly as the game writes it. */
  function profileNBT(p) {
    var w = new W();
    w.head(10, "");
    w.head(9, "capes"); w.u8(0); w.i32(0);
    w.head(3, "presetCape"); w.i32(p.presetCape == null ? 24 : p.presetCape);
    w.head(3, "customCape"); w.i32(p.customCape == null ? -1 : p.customCape);
    w.head(9, "skins"); w.u8(10); w.i32(p.skins.length);
    p.skins.forEach(function (s) {
      if (s.data.length !== 16384) throw new Error("a skin must be 64x64 (16384 bytes)");
      w.head(1, "model"); w.u8(s.model ? 1 : 0);
      w.head(7, "data"); w.i32(s.data.length); w.bytes(s.data);
      w.head(8, "name"); w.str(s.name || "skin.png");
      w.u8(0);
    });
    w.head(8, "username"); w.str(p.username);
    w.head(1, "hideDefaultUsernameWarning26"); w.u8(p.hideWarning ? 1 : 0);
    w.head(3, "presetSkin"); w.i32(p.presetSkin == null ? -1 : p.presetSkin);
    w.head(3, "customSkin"); w.i32(p.customSkin == null ? 0 : p.customSkin);
    w.u8(0);
    return w.out();
  }

  // ---- minimal NBT reader (to keep a player's other skins and settings) ----
  function readNBT(b) {
    var i = 0;
    function u16() { var v = (b[i] << 8) | b[i + 1]; i += 2; return v; }
    function i32() { var v = (b[i] << 24) | (b[i + 1] << 16) | (b[i + 2] << 8) | b[i + 3]; i += 4; return v; }
    function str() { var n = u16(); var s = new TextDecoder().decode(b.subarray(i, i + n)); i += n; return s; }
    function val(t) {
      switch (t) {
        case 1: return (b[i++] << 24) >> 24;
        case 2: return (u16() << 16) >> 16;
        case 3: return i32();
        case 7: { var n = i32(); var d = b.slice(i, i + n); i += n; return d; }
        case 8: return str();
        case 9: { var et = b[i++], n = i32(), a = []; for (var k = 0; k < n; k++) a.push(val(et)); return a; }
        case 10: { var o = {}; for (;;) { var tt = b[i++]; if (tt === 0) return o; var name = str(); o[name] = val(tt); } }
        default: throw new Error("NBT tag " + t + " not supported");
      }
    }
    if (b[i++] !== 10) throw new Error("not an NBT compound");
    str();
    return val(10);
  }

  /** Minecraft names: letters, digits and _ only, 3-16 long (the game turns anything else into a guest name). */
  function minecraftName(name) {
    var n = String(name || "").normalize("NFKD").replace(/[^A-Za-z0-9_]/g, "").slice(0, 16);
    while (n.length < 3) n += "_";
    return n;
  }

  /** RGBA pixels (canvas ImageData order) -> the game's ALPHA,BLUE,GREEN,RED bytes. */
  function rgbaToEagler(rgba) {
    var o = new Uint8Array(16384);
    for (var p = 0; p < 4096; p++) { o[p * 4] = rgba[p * 4 + 3]; o[p * 4 + 1] = rgba[p * 4 + 2]; o[p * 4 + 2] = rgba[p * 4 + 1]; o[p * 4 + 3] = rgba[p * 4]; }
    return o;
  }
  function eaglerToRgba(d) {
    var o = new Uint8ClampedArray(16384);
    for (var p = 0; p < 4096; p++) { o[p * 4] = d[p * 4 + 3]; o[p * 4 + 1] = d[p * 4 + 2]; o[p * 4 + 2] = d[p * 4 + 1]; o[p * 4 + 3] = d[p * 4]; }
    return o;
  }

  /** Old 64x32 skins: the same as the game does, mirror the right arm/leg into the new left slots. */
  function upgrade64x32(rgba32) {
    var o = new Uint8ClampedArray(16384);
    o.set(rgba32.subarray(0, 64 * 32 * 4));
    function copy(sx, sy, w, h, dx, dy) {
      for (var y = 0; y < h; y++) for (var x = 0; x < w; x++) {
        var s = ((sy + y) * 64 + sx + (w - 1 - x)) * 4, d = ((dy + y) * 64 + dx + x) * 4;
        for (var c = 0; c < 4; c++) o[d + c] = o[s + c];
      }
    }
    // leg: top, bottom, then the four sides; arm the same (positions from the vanilla converter)
    copy(4, 16, 4, 4, 20, 48); copy(8, 16, 4, 4, 24, 48); copy(0, 20, 4, 12, 24, 52); copy(4, 20, 4, 12, 20, 52); copy(8, 20, 4, 12, 16, 52); copy(12, 20, 4, 12, 28, 52);
    copy(44, 16, 4, 4, 36, 48); copy(48, 16, 4, 4, 40, 48); copy(40, 20, 4, 12, 40, 52); copy(44, 20, 4, 12, 36, 52); copy(48, 20, 4, 12, 32, 52); copy(52, 20, 4, 12, 44, 52);
    return o;
  }

  /** PNG/JPEG bytes or a data: URL -> 64x64 RGBA, in a browser. */
  function decodeSkin(src) {
    return new Promise(function (ok, fail) {
      var img = new Image();
      img.onload = function () {
        if (img.width !== 64 || (img.height !== 64 && img.height !== 32)) { fail(new Error("a skin must be 64x64 or 64x32")); return; }
        var c = document.createElement("canvas"); c.width = 64; c.height = img.height;
        var g = c.getContext("2d"); g.drawImage(img, 0, 0);
        var px = g.getImageData(0, 0, 64, img.height).data;
        ok(img.height === 32 ? upgrade64x32(px) : px);
      };
      img.onerror = function () { fail(new Error("that skin isn't a readable image")); };
      img.src = typeof src === "string" ? src : URL.createObjectURL(new Blob([src], { type: "image/png" }));
    });
  }

  /**
   * Make `name` (and `skin`, if given) the player in storage namespace `ns`, before the game starts.
   * skin = { rgba: 64x64 RGBA bytes, slim: bool, name: "file.png" }. Other skins already there are kept;
   * the new one becomes the selected one (replacing an earlier one of the same file name).
   */
  function setIdentity(storage, ns, name, skin) {
    ns = ns || "_eaglercraftX";
    var mc = minecraftName(name);
    var cur = null;
    try { var raw = storage.getItem(ns + ".p"); if (raw) cur = readNBT(unb64(raw)); } catch (e) { cur = null; }
    var skins = cur && Array.isArray(cur.skins) ? cur.skins.map(function (s) { return { model: s.model, data: s.data, name: s.name }; }) : [];
    var sel = cur ? cur.customSkin : 0, preset = cur ? cur.presetSkin : 0;
    if (skin) {
      var entry = { model: skin.slim ? 1 : 0, data: rgbaToEagler(skin.rgba), name: skin.name || "anarchia.png" };
      var at = -1; for (var k = 0; k < skins.length; k++) if (skins[k].name === entry.name) at = k;
      if (at < 0) { skins.push(entry); at = skins.length - 1; } else skins[at] = entry;
      sel = at; preset = -1;
    }
    var p = {
      presetCape: cur ? cur.presetCape : 24, customCape: cur ? cur.customCape : -1, skins: skins,
      username: mc, hideWarning: true, presetSkin: preset, customSkin: sel,
    };
    storage.setItem(ns + ".p", b64(profileNBT(p)));
    storage.setItem(ns + ".username", b64(utf8(mc)));
    return mc;
  }

  /** Relay used to host / join shared worlds (wss://relay.eaglercraft.net unless given). */
  function setRelay(storage, ns, uri) {
    ns = ns || "_eaglercraftX";
    uri = uri || "wss://relay.eaglercraft.net";
    storage.setItem(ns + ".relay.uri", b64(utf8(uri)));
    var list = [
      { detected: "singleplayer", private: false, address: uri, capability: "auto", name: "Anarchia relay" },
      { detected: "multiplayer", private: false, address: uri, capability: "auto", name: "Anarchia relay (Java)" },
    ];
    storage.setItem(ns + ".relay.list.v3", b64(utf8(JSON.stringify(list))));
  }

  var api = { profileNBT: profileNBT, readNBT: readNBT, minecraftName: minecraftName, rgbaToEagler: rgbaToEagler, eaglerToRgba: eaglerToRgba,
    upgrade64x32: upgrade64x32, decodeSkin: decodeSkin, setIdentity: setIdentity, setRelay: setRelay, b64: b64, unb64: unb64 };
  if (typeof module !== "undefined" && module.exports) module.exports = api; else root.AnarchiaEagler = api;
})(typeof window !== "undefined" ? window : this);
