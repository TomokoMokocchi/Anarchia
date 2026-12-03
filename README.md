# Anarchia

Private chat over Tor: friends and DMs, group chats, servers, big "community" servers, leaderless
"anarchy" servers, repository (git) channels, voice/video calls and screen sharing. End-to-end
encrypted. Your own cloud storage (Google Drive or Dropbox) is used only as an optional fallback and
for big servers, never as a central server.

Runs on **Windows, Linux, macOS, Android and iOS**, and as a **bootable live USB** OS. The same
account works on several devices at once (multi-device); each device keeps the others in step.

## Layout
- `crates/reaper-core`   identity, E2E sessions, friend strings/QR, servers (file format, roles, categories, bulletins, anarchy + repository channels), attachments, settings, call crypto, account transfer. UI/OS-free.
- `crates/reaper-node`   **the messaging engine**: friends, send/receive with acks and retries, presence, servers and communities, anarchy servers, repository channels, voice channels, multi-device sync, cloud fallback, encrypted local storage (`anarchia.vault`). Transport-agnostic; tested over an in-memory network.
- `crates/reaper-tor`    **Tor transport** (arti): one persistent onion service, connections to friends, HTTPS-over-Tor for previews and cloud APIs.
- `crates/reaper-cloud`  Google Drive / Dropbox providers + browser sign-in (OAuth PKCE).
- `crates/reaper-media`  video frames and Opus voice.
- `apps/reaper-desktop`  the egui app (desktop **and** mobile UI live here; `anarchia.exe` on Windows).
- `apps/anarchia-android`  Android library wrapper (cdylib) built into the `.apk`.
- `apps/anarchia-ios`      iOS static-library wrapper built into the `.ipa`.
- `tools/`               per-platform build scripts (`linux/`, `vm/`, `iso/`, `android/`, `ios/`, `mac/`, `ci/`).
- `xtask/`               build helper (`cargo xtask`).

(The crate folders keep their old `reaper-*` names; only the app and everything users see is called Anarchia.)

## Build

Needs stable Rust. Builds never run tests — see "Tests" below.

| Command | Output |
|---|---|
| `cargo xtask dist` | `dist\anarchia.exe` (release) + the Linux `.deb` when WSL is present |
| `cargo xtask debug` | fast debug build into `dist\` |
| `cargo xtask deb` | Linux `.deb` (built in WSL, see `tools/linux/build-deb.sh`) |
| `cargo xtask vm` | VirtualBox `.ova` that boots straight into Anarchia (`tools/vm/build-vm.sh`) |
| `cargo xtask iso` | bootable live-USB `.iso` (`tools/iso/build-iso.sh`, see [docs/iso.md](docs/iso.md)) |
| `cargo xtask apk` | Android `dist\anarchia.apk` (needs the Android SDK/NDK; `--x86_64` adds the emulator ABI) |
| `cargo xtask models [langs...]` | translation models into `dist\models` (else fetched over Tor on demand) |

- **Windows:** output is `dist\anarchia.exe`. The C runtime is linked statically (`.cargo\config.toml`), so `dist\` runs on a clean PC. Cargo writes to `target\x86_64-pc-windows-msvc\<profile>\`.
- **macOS and iOS** are built on CI (Codemagic): `codemagic.yaml` workflows `mac-app` (`.app` + `.dmg`) and `ios-app` (unsigned device `.ipa` + arm64 simulator `.app.zip`). See [docs/ios.md](docs/ios.md). Trigger a build from the terminal with `tools/ci/codemagic-build.ps1` / `.sh`.
- Inline video from untrusted sites uses `ffmpeg` from `PATH` if it's installed; trusted sites like YouTube play in an embedded web view without it, and the camera needs nothing. (ffmpeg/yt-dlp are no longer bundled into `dist\`.)

### Tests
Tests are **never** part of a build — `dist`/`deb`/`vm`/`iso`/`apk` and the Codemagic workflows never
run them, so a build never blocks on a test. If tests are used at all they run as a separate,
after-build background step whose failures are checked later. `cargo xtask test` runs the engine
tests on demand.

## Platforms at a glance
- **Windows** — `anarchia.exe` (portable `dist\` folder).
- **Linux** — `.deb` (Debian 12+/Ubuntu 24.04+), or run the live USB without installing anything.
- **Live USB OS** — a bootable Debian-based image that starts straight into Anarchia with a WiFi picker; works from a plain USB stick or Ventoy, and can save your data back to the stick. See [docs/iso.md](docs/iso.md).
- **VirtualBox** — `Anarchia.ova`, boots into Anarchia; data on the VM disk.
- **Android** — `anarchia.apk` (arm64; add x86_64 for the emulator).
- **macOS / iOS** — built on Codemagic; see [docs/ios.md](docs/ios.md).

## Cloud providers (one-time, for whoever builds the app)
Put the app registrations in `cloud-keys.json` at the repo root (built in), or set `ANARCHIA_*` environment variables (older `REAPER_*` names still work):
- `google_client_id`, `google_client_secret` (`ANARCHIA_GOOGLE_CLIENT_ID`, `ANARCHIA_GOOGLE_CLIENT_SECRET`): Google Cloud console > OAuth client, type **Desktop app**, enable the **Google Drive API**. Scope: `drive.file` only (the app sees just the files it made). That's a non-sensitive scope, so no Google verification is needed.
- Optional, for one-click "I'm here" notices in communities: `google_api_key` and `google_project_number` (`ANARCHIA_GOOGLE_API_KEY`, `ANARCHIA_GOOGLE_PROJECT_NUMBER`). Enable the **Google Picker API**, create an API key (restricted to the Picker API), and copy the project number from the project dashboard. Members click their community's bulletin once in Google's picker; that gives the app `drive.file` access to just that file, so it can comment on it without any verification.
- `dropbox_app_key` (`ANARCHIA_DROPBOX_APP_KEY`): Dropbox App Console, **App folder** access, PKCE, redirect `http://127.0.0.1:53682/`, scopes `files.content.write files.content.read sharing.write sharing.read`.
Each user then links **their own** account (Settings > Cloud). Sign-in listens on `127.0.0.1:53682`; everything else goes over Tor. The VM and live-USB builds can also do a one-time "sign in with cloud storage" at launch to join an existing account.

## Data
- **Windows:** `%APPDATA%\Anarchia`. **Linux/live USB:** `~/.local/share/anarchia`. **macOS:** `~/Library/Application Support/anarchia`. **Android/iOS:** the app's private sandbox. A data folder from when the app was called Reaper is migrated automatically.
- Inside: `anarchia.vault` (Argon2id + XChaCha20-Poly1305, compressed), Tor state in `tor/`, image cache. Set `ANARCHIA_DATA` to point at a different data folder (used for throwaway test copies — never repoint `APPDATA` itself).
- Codes and files: friend codes `anarchia1:…`, server invites `anarchia-srv1:…` / `.anarchiaserver` files, account transfer `anarchia-sync1:…`. The old `reaper…` forms are still accepted.

## Friends and DMs
- Friend codes are one-time (15 min, optional passphrase). Each message is sealed, queued and retried over Tor until acknowledged.
- Optional cloud fallback: text a friend hasn't received after ~20 s waits in ONE outbox file in your cloud, sealed per friend, readable only by the friends you enable. Friends' outboxes are checked once at launch (and while you're not connected to them). Delivered text is removed; files never go to the cloud.
- Files in DMs are peer-to-peer only, resumable and encrypted; identical files are reused. Upload/download speed limits (Settings > Downloads) apply to all file transfers, never to calls.

## Servers, groups and communities
- **Servers** (up to 20 members) and **group chats** sync member-to-member over Tor. Hosting needs a linked cloud account: the server's bulletin (settings, bans, key changes) lives there. Kicking someone rotates the server key. Files are P2P.
- **Voice channels**: up to 5 people in any call.
- **Roles and permissions** (Discord-style): Administrator, Manage channels & categories, Manage roles, Kick & ban, Delete others' messages, Post in announcement channels, Mention @everyone. Roles are ranked; nobody edits or hands out roles at or above their own, or permissions they don't have. Any channel can be limited to some roles ("Who can post here"); with none ticked, everyone can post.
- **Categories**: anyone with Manage channels creates them on demand; right-click to rename, reorder, delete or move channels.
- **Communities** (no member limit): normal channels are announcements (host, admins and roles allowed to post); everyone else talks in **threads**. A thread connects only the people who have it open, at most 30 at once; closing it cuts the connections.
  - Announcements go through the host's cloud bulletin, uploaded right after each post. Only if the cloud can't take it do they go P2P, paced: at most 20 connections at once while you're looking at that channel, 3 otherwise.
  - The host's images/small GIFs (≤ 2 MB) in normal channels also ride in the bulletin (the 5 newest). Every other file is P2P.
  - Each member keeps a member file in their own cloud (their posts, their member entry, pings for people they couldn't reach, links to other members' files). A new member file's link is handed to a few online members once; links then spread from file to file, so nobody is a hub. Members with no cloud account hand their new threads to a few online members who keep a member file, and they pass them on.
  - Bans are a list in the bulletin: everyone refuses the banned person and their app removes the server. The key isn't rotated (that would need a key per member).
- **Anarchy servers**: no roles, permissions, bans, kicks or mutes — anyone can post and make channels. Peers form a chain (each keeps at most ~30 active connections, so not everyone connects to everyone). The creator sets a member limit once, at creation (2 to unlimited); it can never change and is the only control. Shown with an Ⓐ in front of the name.
- **Repository (git) channels**: a decentralized git server as a channel type — members push/pull over Tor with no central host, and each follower keeps a copy of the repo. See [docs/git-channels.md](docs/git-channels.md).
- Settings > Cloud: "Check the cloud storages of server members", "Share cloud storage to server members", and (once) a prompt recommending Google Drive, which can be dismissed for good.

## Multi-device
- The same account on several devices at once (see [docs/multi-device.md](docs/multi-device.md)). Link a new device from Settings > Devices (QR/string), or sign in from an account copy kept in your cloud.
- One main Tor address is shared by all devices; each device also has its own address used for sync and calls. A device's "siblings" (your other devices) keep friends, DMs, servers and your profile in step, and a call rings every device.
- Cloud writes come from the "writer" — the lowest-numbered device that's currently alive. Lost devices can be unlinked.

## Other features
- Message search (DMs, servers, groups), lazy loading of history, repeated messages collapsed as ×N, jump-to-message on replies.
- A GIF library stored (encrypted) in your own cloud and synced to your devices.
- Real-time translation, on by default, fully local (Firefox Translations engine); "Translated from … · Show original".
- App language follows the system language (25 languages).
- Calls: Opus voice, video, screen share with audio, over Tor. Viewers can fullscreen a shared camera/screen; the sharer controls camera and screen-share quality.
- Account transfer to a new device (QR/string, 6-digit confirmation).
- Mobile (Android/iOS): phone layout, swipe gestures for the sidebars, background notifications, file/photo/camera pickers.

## Known limits
- Swap the hash ratchet for an audited Double Ratchet before release; get an independent crypto review.
- Calls over Tor are TCP-only (expect 0.3-1 s delay).
- Cloud fallback trades some privacy for reachability: the provider knows your account and when files change or are read.
- P2P files can't be fetched while their sender is offline.

## License
Public domain ([The Unlicense](LICENSE)). Anarchia is a passion project and belongs to no one:
copy it, modify it, reupload it, sell it, relicense it — for any purpose, with no conditions and no
attribution required. Do whatever you want with it.

## Legal
These are the Terms/Privacy documents registered on the Google Drive and Dropbox OAuth consent screens,
so keep them at these paths (their raw URLs are what the connectors point to).
- [Privacy Policy](PrivacyPolicy.txt) — the authors collect nothing; there is no operator. Data is
  local, encrypted, and peer-to-peer over Tor. Only the cloud account **you** optionally link sees
  anything (and its own policy applies).
- [Terms of Use](TOS.txt) — as-is, no warranty, no liability, no central moderation; you are responsible
  for your own use and for obeying the laws that apply to you.
