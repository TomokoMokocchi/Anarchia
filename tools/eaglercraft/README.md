# Eaglercraft worlds in Anarchia: findings and design

Tested against `eaglercraft26-2.html` (Eaglercraft 26.2, zeus/master, Wasm-GC) in the built-in browser
pane, 2026-12-14.

## In the app (2026-12-16)

Built into Anarchia for desktop: Settings > Minecraft world (game file, skin, EULA, host switch), **Join world** in a
friend's menu, **Play in my world** for the host.

- `crates/reaper-node/src/world.rs`: the encrypted friend stream, who may join, and the login name, which the host
  replaces with the friend's verified Anarchia name.
- `apps/reaper-desktop/src/world.rs`: fetches the official server over Tor (checksum verified), runs it on loopback,
  serves the game page and the bridge, opens the game window. `world_boot.js` sets name, skin, relay and auto-join.
- `apps/reaper-desktop/src/tray.rs` (Windows): closing Anarchia's window closes to the tray and the world keeps
  running. Exit in the tray menu saves and stops it. On Linux and macOS closing the window still exits.
- The server's input is held by a helper process, so it saves and stops even if Anarchia crashes.
- Minecraft version: chosen before the download; one world folder (`server-<version>`) and one game file
  (`games/<version>.html`) each. Friends are told the world's version and asked for the matching file.
- Server console: the server's log and its commands, for the host only.
- VMs without a graphics card: the game draws in software, at half size (about 8-15 fps, over 4 GB of memory, so the
  VM has 6 GB and 4 processors). On Linux the window is plain GTK, and flushes WebKit's view after each paint:
  otherwise the picture freezes while the mouse is captured.
- The host needs Java 25 or newer. The game HTML is never shipped: each player picks their own copy.

Checked by hand-run tests: `world::tests::live_world` (real server, two players in real game windows) and
`live_ui_test::live_tray` (console, a shared port over real Tor, close to tray, start again, Exit). Two people playing over real
Tor hasn't been tried yet.

The rest of this file is the research behind it; the scripts here are the prototypes.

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
5. **A backgrounded game window dropped out** (solved in the app). A hidden tab stops the game loop, so the server
   times the player out after about 30 s. The app's game window turns Chromium's background throttling off and drives
   the loop from a worker clock: two minimized windows stayed connected for 4.5 minutes.
6. Relay-LAN sharing (the game's "Open to LAN") also works between two visible windows, but it ends when the
   host closes the game. It isn't the structure to build on.

## Files

- `anarchia-eagler-identity.js`: profile reader/writer, name and skin conversion, `setIdentity`, `setRelay`.
- `roundtrip.test.js`: `node roundtrip.test.js <profile.b64>`.
- `serve.js`: page server with the bootstrap (`?ns=&name=&slim=&relay=&join=`).
- `bridge.js`: the local relay bridge (`node bridge.js 8766 name=host:port`).
- `fake-server.js`: stand-in server that greets the player by name.
- `relay-probe.js`: logs what the client sends to a relay (how the `/minecraft` protocol was found).
