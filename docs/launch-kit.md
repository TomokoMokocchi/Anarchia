# Anarchia launch kit

Reusable copy for promoting Anarchia for free. Keep it honest — the crypto isn't audited yet (see the
README's "Known limits"), so pitch it as *promising / in-development*, never "audited" or "secure."
Delete this file if you don't want it tracked in the repo.

---

## One-liner (use everywhere)

> **Anarchia — private group chat over Tor with no servers.** DMs, communities, voice/video and
> screen share, all end-to-end encrypted and peer-to-peer. Windows, Linux, macOS, Android, iOS, and a
> bootable USB.

Shorter still: *"Discord-style chat that runs over Tor with no central server."*

---

## One-paragraph pitch (Product Hunt / AlternativeTo / directories)

Anarchia is a private, serverless chat app. Friends connect directly to each other over Tor — each
identity is a Tor onion service, so there's no central server to run, trust, or subpoena, and your IP
stays hidden. It does the things you'd actually use: one-to-one DMs, group chats, Discord-style
servers with roles and channels, large "community" servers, leaderless "anarchy" servers, even git
repositories as a channel type — plus voice/video calls and screen sharing, all end-to-end encrypted.
No phone number or email; you add friends with one-time codes or a QR. Your own Google Drive or
Dropbox is an *optional* fallback for offline delivery and big groups — never a hub. The same account
works across Windows, Linux, macOS, Android and iOS, with a bootable live-USB build too. Free and
open. (Early-stage: the cryptography hasn't had an independent audit yet.)

---

## Show HN post

**Title** (≤80 chars):
```
Show HN: Anarchia – Discord-style chat over Tor, with no servers
```

**Body:**
```
I've been building Anarchia, a private chat app with no central server. Every identity is its own
Tor onion service, so friends' apps connect directly to each other — there's nothing in the middle to
run, trust, or subpoena, and your IP is hidden by Tor.

It's not just DMs. There are Discord-style servers (roles, channels, categories), big "community"
servers, leaderless "anarchy" servers, and even git repositories as a channel type that members
push/pull peer-to-peer. Plus voice/video calls and screen sharing, all end-to-end encrypted. No phone
number or email — you add friends with a one-time code or QR. Your own Google Drive/Dropbox is an
optional fallback for offline delivery and large groups, never a required hub.

It's written in Rust (arti for Tor, egui for the UI) and runs on Windows, Linux, macOS, Android and
iOS, plus a bootable live-USB image that starts straight into the app with a WiFi picker.

Honest status: this is early and the crypto has NOT had an independent audit yet (it's on a hash
ratchet; swapping in an audited Double Ratchet + a review is the next big milestone). So: a working,
usable thing I'd love feedback on, not something to trust with your life today.

Repo: <link>
I'd really appreciate feedback on the architecture — especially the no-server/onion-per-identity
model and the cloud-fallback privacy tradeoff.
```

*Tip: post a weekday morning US time, and reply to comments quickly — that's what keeps a Show HN alive.*

---

## Reddit post (r/privacy, r/opensource, r/selfhosted, r/p2p, etc.)

**Title:**
```
I built Anarchia: serverless, end-to-end encrypted chat that runs over Tor (open source)
```

**Body:**
```
Wanted to share a project I've been working on. Anarchia is a chat app with no central server —
each account is a Tor onion service and friends' apps talk directly to each other, so there's no
server to run or trust and your IP is hidden.

What it does:
- DMs and group chats, Discord-style servers (roles/channels), big communities, "anarchy" servers
- Git repositories as a channel type (push/pull P2P, no host)
- Voice/video calls + screen sharing, all E2E encrypted
- No phone number or email — friend codes / QR
- Optional: your own Google Drive/Dropbox as a fallback for offline delivery (never a hub)
- Windows, Linux, macOS, Android, iOS + a bootable live-USB build

It's Rust (Tor via arti, egui UI), free and open.

Being upfront: it's early and the cryptography hasn't been independently audited yet, so please
don't treat it as battle-tested. Feedback very welcome, especially on the design.

<link>
```
*(Check each subreddit's self-promotion rules first — several want a participation ratio or a specific flair.)*

---

## Short social posts (Mastodon / Bluesky / X, ≤280 chars)

1.
```
Anarchia: a chat app with no servers. Each identity is a Tor onion service, friends connect directly,
everything's end-to-end encrypted. DMs, communities, calls, screen share, even git channels.
Win/Linux/mac/Android/iOS + live USB. Open source, early days. #privacy #tor #foss #p2p
<link>
```
2.
```
What if Discord had no servers and ran over Tor? That's Anarchia — serverless, E2E encrypted,
no phone number, P2P files, voice/video/screenshare. Rust + arti. Free & open (not audited yet,
feedback welcome). #privacy #decentralization
<link>
```
3.
```
Built a serverless, Tor-native chat app: communities, calls, screen share, and git repos as channels
— all peer-to-peer, all encrypted. Runs everywhere incl. a bootable USB. #FOSS #privacy #Tor
<link>
```

---

## Comparison table (reuse in posts / landing copy)

| | **Anarchia** | Discord | Signal | Element / Matrix |
|---|---|---|---|---|
| Central server | **None** (onion per identity) | Discord Inc. | Signal servers | Homeserver (self-host option) |
| Phone number / email | **Neither** (friend codes/QR) | Email/phone | Phone number | Account on a homeserver |
| Hides your IP / metadata | **Yes (Tor)** | No | Minimized, but server+phone | On the homeserver |
| End-to-end encrypted | **Yes** | Mostly no | Yes | Yes (optional) |
| Peer-to-peer file transfer | **Yes** | No | No | No (via server) |
| Servers / communities | **Yes** | Yes | Groups only | Rooms / Spaces |
| Voice / video / screen share | **Yes** | Yes | Voice/video | Yes |
| Needs you to run a server | **No** | No | No | Yes (to self-host) |
| Platforms | Win/Linux/mac/Android/iOS + USB | All | All | All |
| Cost | **Free & open** | Free | Free | Free |

*Honesty note to keep with the table: Signal and Matrix/Element have had independent security audits;
Anarchia has not yet. Don't imply otherwise.*

---

## Where to post (checklist)

**Spikes:** Show HN (Hacker News) · Product Hunt · Reddit (r/privacy, r/PrivacyGuides, r/opensource,
r/selfhosted, r/degoogle, r/p2p, r/onions, r/TOR, r/fossdroid, r/messengers) · Lobste.rs (if invited).

**Durable discovery:** PRs to `awesome-privacy`, `awesome-p2p`, `awesome-decentralized`,
`awesome-selfhosted`, `awesome-tor`, `fossdroid` · AlternativeTo.net (vs Discord/Signal/Element) ·
IzzyOnDroid + Obtainium (Android) · GitHub repo topics + tagged Releases + pinned demo GIF.

**Communities/fediverse:** Mastodon/Lemmy privacy instances, Bluesky, X — hashtags `#privacy #tor
#foss #p2p #decentralization`.

**Creators (free coverage, send a specific tip not spam):** Techlore, The Hated One, Mental Outlaw,
Rob Braxman, NBTV/Naomi Brockwell. Tor Project forum (you use arti).

**Content:** a dev.to/Medium post on the architecture (onion-per-identity, no server, git channels,
multi-device over Tor) that you can link from the above.

**Must-have asset:** a 30–60s demo GIF/video. It multiplies the conversion of every link above.
