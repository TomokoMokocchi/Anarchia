# Reaper

Private 1:1 chat over Tor. E2E encrypted, optional per-friend cloud backup for offline text, files peer-to-peer only.

## Layout
- `crates/reaper-core`   identity, E2E sessions, friend strings/QR, attachments, settings, call crypto, device sync. UI/OS-free (reuse on iOS/Android/macOS/Linux).
- `crates/reaper-node`   **the messaging engine**: friend handshake, send/receive, retry queue with acks, receipts, typing, presence, encrypted local storage (`reaper.vault`), per-friend cloud backup. Transport-agnostic; tested over an in-memory network.
- `crates/reaper-tor`    **Tor transport** (arti 0.48): bootstraps Tor, runs one persistent onion service (stable `.onion` across restarts), connects to friends' onion addresses, HTTPS-over-Tor for link previews and cloud APIs.
- `crates/reaper-cloud`  Google Drive / OneDrive / Dropbox backup providers + browser sign-in (OAuth PKCE).
- `crates/reaper-media`  JPEG 4:2:0 video frames, Opus voice behind a trait (`--features opus`, needs libopus).
- `apps/reaper-desktop`  egui, Discord-dark UI. Wired to the real engine + Tor (no demo data).

Build (needs stable **Rust 1.92+** because of arti): run `build.bat` on Windows, or `cargo test --workspace` then `cargo run -p reaper-desktop`.

Live Tor test (needs internet, 1-3 min): `cargo test -p reaper-tor --test live_tor -- --ignored --nocapture` boots two Tor clients + onion services, befriends them and exchanges messages over the real Tor network.

UI without Tor: `cargo run -p reaper-node --example seed_demo -- <data-dir> <passphrase>` creates a profile with one friend; point the app at it with `XDG_DATA_HOME`/`APPDATA`.

## How messaging works now
- First run: pick a display name + passphrase. Keys, contacts, sessions and history live in `reaper.vault` (Argon2id + XChaCha20-Poly1305), in `%APPDATA%\Reaper` (Windows) or `~/.local/share/reaper`. Tor state lives next to it in `tor/`.
- The app unlocks immediately and bootstraps Tor in the background (first run downloads the directory, ~30 s+). The sidebar shows Tor status and your `.onion` on hover.
- Add Friend: generate a one-time friend string/QR (expires in 15 min, optional passphrase). Your friend pastes it; their node connects to your onion service and does the signed handshake. Each string works once.
- Sending: every message is sealed once and put in a persistent retry queue. It's written to a Tor stream and stays queued until the friend's node acks it (`waiting to send` > `sent` > `delivered` > `read`). Offline friends are retried with backoff (max 5 min), across restarts. Duplicates are detected and re-acked, so nothing is shown twice.
- One side keeps a stream open (deterministic by key) for presence and typing; heartbeats every 30 s.
- Not wired yet: attachments download, calls, device linking, avatars. Their buttons are disabled in the UI.

## Cloud backup (optional, per friend, per direction)
- Off by default. You turn it on **per friend** (friend ••• menu, or the ☁ button in a chat). A dialog lists the benefits and risks, and you have to tick "I understand the risks".
- **Independent sides.** Your switch only covers messages *you* send to that friend. They decide separately for theirs. If you have it on and they have it off, your undelivered text can reach them via your cloud, while theirs only ever travels over Tor.
- Uses **your own** Google Drive, OneDrive or Dropbox (Settings > Cloud backups > Link). Least-privilege scopes: Drive `drive.file`, OneDrive/Dropbox app folder, so Reaper can only see files it created.
- One file per friend in your storage, overwritten in place (the link never changes), shared "anyone with the link can view". The link is sent **only to that friend, inside the E2E chat, over Tor**, so they get access the next time you're both online. They fetch it with no account.
- What goes in: only text (and deletes of your text) that the friend hasn't acked after ~20 s. Never attachments, images, voice, receipts, typing, presence, profiles or link previews. Delivered messages are pruned and the file is rewritten. Anything older than the retention setting (default 14 days) drops out of the file but stays queued for Tor.
- The file is the already-E2E-sealed frames inside a second encrypted layer, padded to 16 KiB buckets: the provider can't read it or count messages. All uploads, downloads and token refreshes go through **Tor**, so the provider doesn't see your IP or your friend's. Only the one-time sign-in page opens in your normal browser.
- The friend's app checks your file every N seconds (default 60) **only while you're not connected over Tor**, opens anything new and ignores what it already has.
- Turning it off (or blocking/removing the friend, or unlinking the account) deletes the file, which kills the link, and tells the friend.
- Risks (also shown in the app): the provider sees the file exists, its size bucket, when it changes and when it's read, all tied to your account (probably your real name). Some providers show the file owner's name/email to viewers. A leaked link exposes timing, not content.

### Enabling providers in a build (one-time, for whoever ships the app)
Each provider requires an app registration. Set these env vars at build time (baked in) or at runtime:
- `REAPER_GOOGLE_CLIENT_ID`, `REAPER_GOOGLE_CLIENT_SECRET`: Google Cloud console > OAuth client, type **Desktop app**, enable the Drive API, scope `drive.file`.
- `REAPER_MICROSOFT_CLIENT_ID`: Azure app registration, "Personal + work accounts", platform **Mobile and desktop**, redirect `http://localhost:53682/`, delegated `Files.ReadWrite.AppFolder` + `offline_access`, public client flows on.
- `REAPER_DROPBOX_APP_KEY`: Dropbox App Console, **App folder** access, PKCE, redirect `http://127.0.0.1:53682/`, scopes `files.content.write files.content.read sharing.write sharing.read`.
Providers without a key don't appear in Settings. Sign-in listens on `127.0.0.1:53682`.

## Link previews
- Sender builds the preview (OpenGraph/Twitter metadata, fetched over Tor) and ships it in the E2E message as `Payload::LinkPreview`; the receiver never contacts the site to render a card. Thumbnails are capped at 24 KiB so previews fit a mailbox message.
- Fetches refuse localhost/private/link-local hosts, credentials in URLs and numeric-IP tricks (`linkpreview::check_public_url`); the transport must re-check on redirects.
- Direct video links (mp4/webm/mov) play inline in the desktop app via `ffmpeg` (PATH or next to reaper.exe). That stream is NOT over Tor, so the UI asks before each first play. YouTube-style embeds show a poster and open in the browser (needs a web view to embed).
- Settings > Link previews: send / show / inline video toggles.

## Rules the code enforces
- Usernames are free-form; identity is an Ed25519 key. UI shows `Name#K7QD-92MF` (tag derived from key) + a safety number for verification.
- Each contact gets a fresh X25519 key; the identity key only signs handshakes. Hash-ratchet gives forward secrecy; out-of-order OK.
- Offline text (cloud backup) only ever writes to YOUR OWN drive: one file per friend, read-only link for that friend alone, never write access to anything. Acks come back over Tor; you prune what's acknowledged (plus a retention timeout). Only text frames are eligible, so attachments and profile images can never be uploaded. File names are random hex derived from the session. (`reaper-core::mailbox` keeps the older folder-per-friend model; the app uses `reaper-node::backup`.)
- Attachments: any size, chunked 256 KiB, encrypted, resumable, hash-verified, fetched over Tor only if the receiver chooses (per-type auto-download limits).
- Device login: old device shows QR/string -> new device connects over Tor -> 6-digit confirm code -> encrypted bundle (identity, profile, contacts, text history, portable settings). No attachment bytes, no cloud tokens. v1 is a *transfer* (old device must wipe sessions).

## Calls over Tor (policy lives in `reaper-core::media`, tested)
- Voice: Opus 48 kHz mono, 20 ms frames, 24 kbps, DTX + FEC. Jitter buffer (160 ms target, 600 ms cap, skips ahead after stalls, asks Opus for concealment on loss).
- Video: standalone 4:2:0 JPEG frames, 20 FPS at 420 lines (746x420) by default. Newest-frame-only queue; quality ladder steps down fast / up slowly (420p20 -> 420p20 lower quality -> 360p15 -> 240p15 -> 240p10); can be locked.
- Audio and video go on separate Tor streams. Everything is sealed with per-call, per-direction keys.
- Measured: a synthetic 420p frame is ~14 KB (~280 KB/s at 20 fps). Real camera footage will be bigger; expect the ladder to engage on slow circuits.

## Known limits / TODO
- Swap the hash ratchet for an audited Double Ratchet before release; get an independent crypto review.
- Calls over Tor are TCP-only (expect 0.3-1 s delay). Optional direct mode reveals IPs, so it's opt-in per call.
- Cloud providers are tested against scripted HTTP, not yet against the live Google/Microsoft/Dropbox APIs (they need registered client ids). Some work/school OneDrive tenants forbid anonymous view links; Google sometimes rate-limits Tor exits. Errors show as "☁ backup error" on the friend.
- A friend only learns about your backup link over Tor, so backups help from the second time you're both offline onward, not before you've ever connected after enabling.
- Cloud mode trades anonymity for reachability: the provider knows your account, when you write, and when a link is read. Tor-direct stays the private path.
- Attachments and images can't be fetched while the sender is offline (by design).
- Servers/groups intentionally out of scope for v1.
