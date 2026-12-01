# Anarchia

Private chat over Tor: friends and DMs, group chats, servers, big "community" servers, voice/video calls and screen sharing. End-to-end encrypted. Your own cloud storage (Google Drive or Dropbox) is used only as an optional fallback and for big servers, never as a central server.

## Layout
- `crates/reaper-core`   identity, E2E sessions, friend strings/QR, servers (file format, roles, categories, bulletins), attachments, settings, call crypto, account transfer. UI/OS-free.
- `crates/reaper-node`   **the messaging engine**: friends, send/receive with acks and retries, presence, servers and communities, voice channels, cloud fallback, encrypted local storage (`anarchia.vault`). Transport-agnostic; tested over an in-memory network.
- `crates/reaper-tor`    **Tor transport** (arti): one persistent onion service, connections to friends, HTTPS-over-Tor for previews and cloud APIs.
- `crates/reaper-cloud`  Google Drive / Dropbox providers + browser sign-in (OAuth PKCE).
- `crates/reaper-media`  video frames and Opus voice.
- `apps/reaper-desktop`  the egui desktop app (`anarchia.exe`).
- `xtask/`               build helper (`cargo xtask`).

(The crate folders keep their old `reaper-*` names; only the app and everything users see is called Anarchia.)

## Build
Needs stable Rust 1.92+.
- `build.bat` (tests, release build, `dist\`, launch), or `cargo xtask dist` / `cargo xtask test` / `cargo xtask debug`.
- `cargo xtask models [langs...]` downloads translation models into `dist\models` (otherwise the app fetches them over Tor when needed).
- Output: `dist\anarchia.exe`. The C runtime is linked statically (`.cargo\config.toml`), so `dist\` runs on a clean PC. Because of the explicit build target, cargo writes to `target\x86_64-pc-windows-msvc\<profile>\`.
- `ffmpeg.exe` / `yt-dlp.exe` in `tools\` are copied to `dist\` (inline video from untrusted sites). Trusted sites like YouTube play in an embedded web view without them; the camera doesn't need ffmpeg.

## Cloud providers (one-time, for whoever builds the app)
Put the app registrations in `cloud-keys.json` at the repo root (built in), or set `ANARCHIA_*` environment variables (older `REAPER_*` names still work):
- `google_client_id`, `google_client_secret` (`ANARCHIA_GOOGLE_CLIENT_ID`, `ANARCHIA_GOOGLE_CLIENT_SECRET`): Google Cloud console > OAuth client, type **Desktop app**, enable the **Google Drive API**. Scope: `drive.file` only (the app sees just the files it made). That's a non-sensitive scope, so no Google verification is needed.
- Optional, for one-click "I'm here" notices in communities: `google_api_key` and `google_project_number` (`ANARCHIA_GOOGLE_API_KEY`, `ANARCHIA_GOOGLE_PROJECT_NUMBER`). Enable the **Google Picker API**, create an API key (restricted to the Picker API), and copy the project number from the project dashboard. Members click their community's bulletin once in Google's picker; that gives the app `drive.file` access to just that file, so it can comment on it without any verification.
- `dropbox_app_key` (`ANARCHIA_DROPBOX_APP_KEY`): Dropbox App Console, **App folder** access, PKCE, redirect `http://127.0.0.1:53682/`, scopes `files.content.write files.content.read sharing.write sharing.read`.
Each user then links **their own** account (Settings > Cloud). Sign-in listens on `127.0.0.1:53682`; everything else goes over Tor.

## Data
- `%APPDATA%\Anarchia` (Windows) or `~/.local/share/anarchia`: `anarchia.vault` (Argon2id + XChaCha20-Poly1305, compressed), Tor state in `tor/`, image cache. A data folder from when the app was called Reaper (`%APPDATA%\Reaper`, `reaper.vault`) is moved over automatically.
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
- Settings > Cloud: "Check the cloud storages of server members", "Share cloud storage to server members", and (once) a prompt recommending Google Drive, which can be dismissed for good.

## Other features
- Message search (DMs, servers, groups), lazy loading of history, repeated messages collapsed as ×N.
- Real-time translation, on by default, fully local (Firefox Translations engine); "Translated from … · Show original".
- App language follows the system language (16 languages).
- Calls: Opus voice, video, screen share with audio, over Tor.
- Account transfer to a new device (QR/string, 6-digit confirmation).

## Known limits
- Swap the hash ratchet for an audited Double Ratchet before release; get an independent crypto review.
- Calls over Tor are TCP-only (expect 0.3-1 s delay).
- Cloud fallback trades some privacy for reachability: the provider knows your account and when files change or are read.
- P2P files can't be fetched while their sender is offline.
