# Privacy Policy

_Last updated: 2026-12-03_

Anarchia is public-domain software (see [LICENSE](LICENSE)) with **no company, no operator, and no
servers run by its authors**. There is no "we" that can see your data. This document describes how the
software handles information so you can make informed choices — it is not a promise by any service
provider, because there is no service provider.

## The short version
- **The authors collect nothing.** No accounts with us, no telemetry, no analytics, no crash
  reporting, no phone-home. We never receive your messages, contacts, keys, IP address, or usage.
- **Your data stays on your device**, encrypted at rest (Argon2id key derivation + XChaCha20-Poly1305).
- **Messages travel peer-to-peer over Tor** (onion services), so your IP address is hidden from the
  people you talk to and from network observers.
- **The only third parties are ones you choose to connect** (optional cloud backup/relay). When you do,
  that provider's own privacy policy applies to what they can see.

## What the app stores, and where
Everything is local to your device unless you turn on a cloud feature:
- Your identity keys, friends, servers, messages, settings and media live in your local data folder,
  encrypted with your passphrase. On the live-USB build nothing is written to the host computer's disk,
  and the passphrase is never saved.
- Your passphrase is never transmitted and (except where you explicitly enable "remember passphrase"
  on a normal install) is never stored; on the live USB it is never stored at all.

## Network and metadata
- Connections between people use **Tor onion services**. Your real IP address is not revealed to peers.
- Tor itself learns that you are using Tor (as with any Tor use), but not the content of your traffic.
- Group/server membership and message content are end-to-end encrypted between participants.

## Optional cloud backup and relay (off by default)
Anarchia can optionally use **your own** Google Drive or Dropbox account as a fallback so messages can
reach friends who are offline, and so you can sign in to your account on another device. This is
entirely opt-in. If you enable it:
- You sign in with **your** cloud account; files are created in an "Anarchia" folder in **your** drive.
- The cloud provider can see that you use the account, the encrypted files, and **when** they are
  written or read. Message **contents** are encrypted so the provider cannot read them.
- **Google Drive comments expose your account name.** If comment features are on, the name on your
  Google account is visible to anyone who can open the relevant file. A master switch
  (Settings → Cloud backups) lets you turn all comment use off, and the app warns you to use an
  **alternate/anonymous** cloud account to stay private.
- The cloud provider's own privacy policy governs whatever they can see. Anarchia's authors still
  receive nothing.

## Content and moderation
Anarchia is decentralized. There is no central server and no operator who can read, moderate, or remove
content. "Anarchy" servers in particular have no roles, bans, or moderators by design. You are
responsible for what you send, host, and store, and for the people you connect with.

## Children
Anarchia is not directed at children and collects no information from anyone, including children.

## Changes
Because this is public-domain software with no operator, this document may be updated in the source
repository. Any fork or modified copy is governed by **its own** documentation, not this one.

## Contact
There is no data controller to contact — the authors hold none of your data. Questions about the
software itself can be raised in the project's source repository.
