# Eaglercraft worlds in Anarchia: findings and design

Tested against `eaglercraft26-2.html` (Eaglercraft 26.2, zeus/master, Wasm-GC) in the built-in browser
pane, 2026-12-14.

## What is proven

| Piece | Status | How |
|---|---|---|
| Name + skin injection | **works** | `anarchia-eagler-identity.js` writes `<ns>.p` / `<ns>.username`; `roundtrip.test.js` rebuilds Ray's real profile byte for byte, then sets a new name + skin |
| Several identities in one origin | **works** | `eaglercraftXOpts.localStorageNamespace` per identity |
| Auto-join with Eaglercraft's own setting | **works, zero clicks** | `eaglercraftXOpts.joinServer` + a multiplayer relay pointing at a local bridge |
| Bridge protocol | **known** | client opens `ws://<relay>/minecraft?target=<host:port>`, then sends plain Minecraft packets (protocol 776) in binary frames; replies go back the same way |
| Name reaches the server | **works** | stand-in server (`fake-server.js`) received `login from Friendo` and answered by name |
| Real always-on 26.2 server behind it | **works** | official 26.2 `server.jar` (Java 25, `online-mode=false`, `server-ip=127.0.0.1`) behind `bridge.js`: two fresh identities auto-joined with zero clicks, spawned in the same world, chat reached the server log |

## Profile format (`<ns>.p`, base64 of uncompressed big-endian NBT)

`capes` (empty list) · `presetCape` int · `customCape` int (-1 none) · `skins`: list of
`{model: byte 0 wide / 1 slim, data: byte[16384], name: string}` · `username` · `hideDefaultUsernameWarning26`
byte · `presetSkin` int (-1 = custom) · `customSkin` int (0-based index into `skins`).
Skin pixels are 64×64, 4 bytes each, in **A, B, G, R** order. Old 64×32 skins are upgraded the way the game does.
Names: `[A-Za-z0-9_]`, 3–16 characters (Anarchia names are ≤15 now; other characters are dropped).

## Structure

```
 host's machine                                   friend's machine
 ┌──────────────────────────────┐                 ┌────────────────────────────────────┐
 │ Anarchia                      │                 │ Anarchia                            │
 │  ├ always-on server process   │  friend stream  │  ├ local page server  127.0.0.1:A   │
 │  │  (MC 26.2, offline mode,   │◄═══════════════►│  │  serves the game HTML + bootstrap │
 │  │   127.0.0.1:25565 only)    │  (existing P2P, │  ├ local bridge  ws://127.0.0.1:B    │
 │  └ accepts "world" streams    │   authenticated)│  │  /minecraft?target=<host's id>    │
 │    from friends it allows     │                 │  └ opens the game: ns=<identity>,    │
 └──────────────────────────────┘                 │     relay=ws://127.0.0.1:B,          │
                                                  │     joinServer=<host's id>           │
                                                  └────────────────────────────────────┘
```

- **Host**: "Host a world" in settings starts a background server process (stays up when the game window
  is closed, like voice/sync). It listens on loopback only. A new stream kind carries a friend's bytes to it;
  only friends the host allows get through, and the server is told the friend's Anarchia name.
- **Friend**: right-click a friend → **Join world** → Anarchia opens the game in its own window with the
  bootstrap: identity (name, skin), relay = local bridge, `joinServer` = the host. The bridge pipes the
  WebSocket bytes into a stream to the host. No public relay, no join codes, works while the host's game
  window is closed.
- **Names can't be faked**: the server runs offline mode, so the bridge on the host's side should rewrite or
  check the login name against the friend's verified Anarchia name before passing bytes on (the login start
  packet is the second packet, easy to check). Otherwise anyone could join as someone else.
- **Bridge safety** (in `bridge.js`): loopback only, `/minecraft` only, page origin must be the local page
  server, targets limited to known friends, frame size capped.

## Open points

1. **Skins between players.** Over the relay route the server is plain Minecraft, so other players see default
   skins (the player always sees their own). Options: EaglerXServer-style skin channel if the 26.2 client sends
   it on this route (to check), or a server plugin fed by Anarchia with each friend's PNG.
2. **The Edit Profile screen** opens at every start; the bootstrap closes it (Escape) so `joinServer` runs.
3. **Worlds DB is shared across namespaces**; give each identity `worldsDB = <ns>_worlds` if their worlds should
   stay apart.
4. **The HTML must be served over http** with `__eaglerAssetDownloadProgress` disabled. Otherwise the game
   fetches its inline assets with XMLHttpRequest and fails.
5. **A backgrounded game window drops out.** A hidden tab stops the game loop, so the client stops answering
   keepalives and the server times it out after about 30 s of silence (seen: `Friendo lost connection: Timed out`).
   The server itself keeps running. The app's game window must not be throttled, e.g. Chromium/WebView2
   arguments `--disable-background-timer-throttling --disable-renderer-backgrounding
   --disable-backgrounding-occluded-windows`, and it has to be checked that the game loop really keeps running.
6. Relay-LAN sharing (the game's "Open to LAN") also works between two visible windows, but it ends when the
   host closes the game. It isn't the structure to build on.

## Files

- `anarchia-eagler-identity.js`: profile reader/writer, name and skin conversion, `setIdentity`, `setRelay`.
- `roundtrip.test.js`: `node roundtrip.test.js <profile.b64>`.
- `serve.js`: page server with the bootstrap (`?ns=&name=&slim=&relay=&join=`).
- `bridge.js`: the local relay bridge (`node bridge.js 8766 name=host:port`).
- `fake-server.js`: stand-in server that greets the player by name.
- `relay-probe.js`: logs what the client sends to a relay (how the `/minecraft` protocol was found).
