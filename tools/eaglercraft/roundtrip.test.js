// node roundtrip.test.js <profile.b64>  - rebuilds a real profile byte-for-byte, then sets a new identity.
const fs = require("fs"), E = require("./anarchia-eagler-identity.js");
const orig = fs.readFileSync(process.argv[2], "utf8").trim();
const p = E.readNBT(E.unb64(orig));
const rebuilt = E.b64(E.profileNBT({ presetCape: p.presetCape, customCape: p.customCape, skins: p.skins, username: p.username,
  hideWarning: !!p.hideDefaultUsernameWarning26, presetSkin: p.presetSkin, customSkin: p.customSkin }));
console.log("username:", p.username, "| skins:", p.skins.map(s => s.name).join(", "), "| selected:", p.customSkin);
if (rebuilt !== orig) { console.error("MISMATCH"); process.exit(1); }
console.log("byte-for-byte identical rebuild: OK");
// A fake storage: set a new identity over the old profile.
const store = new Map([["_eaglercraftX.p", orig]]); const storage = { getItem: k => store.get(k) ?? null, setItem: (k, v) => store.set(k, v) };
const rgba = new Uint8Array(16384); for (let i = 0; i < 4096; i++) rgba.set([255, 0, 0, 255], i * 4); // all red
const name = E.setIdentity(storage, "_eaglercraftX", "Tomoko ✨ Moko!!", { rgba, slim: false, name: "anarchia.png" });
const q = E.readNBT(E.unb64(store.get("_eaglercraftX.p")));
console.log("new name:", name, "| stored:", q.username, "| username key:", Buffer.from(store.get("_eaglercraftX.username"), "base64").toString());
console.log("skins now:", q.skins.length, "| selected:", q.customSkin, q.skins[q.customSkin].name, "| preset:", q.presetSkin, "| first pixel bytes (A,B,G,R):", Array.from(q.skins[q.customSkin].data.slice(0, 4)));
if (q.username !== "TomokoMoko" || q.skins.length !== 4 || q.customSkin !== 3 || q.presetSkin !== -1 || q.skins[3].data[0] !== 255 || q.skins[3].data[3] !== 255 || q.skins[3].data[1] !== 0) { console.error("FAIL"); process.exit(1); }
console.log("identity setter: OK");
