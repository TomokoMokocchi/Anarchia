# Multi-device: one account on several devices at once

## The problem
Every friendship has one session: a hash ratchet with ONE send counter per side. Two devices sharing
it would send different messages under the same counter, and each would break the other's chain.
So "move account" (transfer) wipes the old device. Multi-device has to lift that.

## The design
**Per-device send chains, derived from the friendship's root secret.**
- Each device of an account has a device number. The original device is 0 and keeps today's chain
  (old vaults, old peers: unchanged). A linked device gets a random non-zero number.
- Device d of side S (initiator/responder) sends on a chain derived from the session root:
  `HKDF(root, "reaper/dev/{i|r}" || d)`. Frames say which device sent them:
  `n (7 bytes) || 0xDE || d (4 bytes) || ciphertext`. (Legacy frames are `n (8 bytes) || ct`;
  their 8th byte is always 0, so the two can't be confused.)
- The friend derives that chain the first time a frame from device d arrives. No new handshake,
  no new friend request. Every device of the friend can open it independently (the chain is
  deterministic), and each keeps its own receive position.
- Receive chains accept big forward jumps (a device that was offline while another device talked):
  the keys in between are stepped over, not stored.

**Addresses: one main, one per device (the user's model, 2026-12-01).**
- The account has a MAIN Tor address. Its key is copied to every device (in the link transfer, or in
  the passphrase-locked cloud copy), so every device hosts it; Tor clients reach whichever device
  published it most recently and is up. That's the failover: no checks needed.
- Each device also has its OWN address (a second onion service, started once the account has two
  devices). My devices sync with each other on their own addresses (never the main one, which may be
  answered by the device itself), and calls go to the answering device's own address.
- Friend codes and server entries lead with the main address; friend codes are shared between my
  devices, so a request reaching any of them works.

**Reaching an account with several devices.**
- Each device has its own Tor address. An account keeps a device list `(device number, onion)` with
  a version number. It is sent to friends as `Payload::Devices` inside the E2E session, so only the
  account can change it.
- To reach a friend, dial all of their devices' addresses at once and use the first that answers.
  The friend's devices keep each other up to date (below), so reaching any one is enough.

**My devices keep each other up to date ("siblings").**
- Linking reuses the transfer flow (QR/string, 6-digit code typed on the old device, encrypted
  bundle), but the old device keeps running. The new device gets a new device number, keeps its own
  Tor key, and both get the account's sibling key.
- Siblings talk over Tor with frames sealed by the sibling key: copies of DMs sent and received, new
  friends (with their session, so the new device can talk to them), friend-request changes, my
  profile, the device list. Queued and retried like messages.

## Servers (milestone 2)
- A member entry's address field lists every device's onion, space-separated, in device order, so
  all my devices write the same entry (no tug of war). Anyone connecting to a member tries all of
  them at once (`connect_member`). The field may now be up to 600 bytes (8 devices).
- My devices send each other each server's settings, members, layout and key (when they change)
  and the messages the other doesn't have; leaving a server leaves it on every device. A newer key
  (rotation after a kick/ban) is adopted by epoch.
- Downloads try each of the poster's devices until one has the file.
- Hosting: either device can post and moderate (all signed by the account key). The bulletin in the
  cloud is written by the first device only (see below).

## Milestone 3
- **Unlinking** a device: it leaves the device list, my other devices switch to a new sibling key
  (sent sealed with the old one, which stays valid for a day), and friends refuse frames from a
  device that's not in my list (the device list itself always gets through, so a new device can
  announce itself). It still has its copy of the account; that can't be taken back.
- **Cloud**: only device 0 writes the cloud. The others send it their undelivered texts
  (`SibMsg::Relay`), which it puts in the outbox file with its own; friends open frames from any
  device. Other devices get a read-only view of the cloud.
- **Calls** ring every device: the device a friend reaches tells my others (`SibMsg::Ring`), the
  first to answer or decline stops the rest (`RingStop`). Before an invite or an answer a device
  sends `Payload::CallDevice` with its address, so media and call signals go to the device that's
  actually in the call.

## Signing in with the cloud
- Opt-in (Settings > Cloud backups, or by starting with "Sign in with Google Drive/OneDrive/Dropbox"):
  the device that writes the cloud keeps an encrypted copy of the account there (at most every 10
  minutes, when it changed). Its key sits in the same cloud: getting into that cloud account is
  enough to open it, which the setting says.
- A device that signs in with that cloud joins as a NEW device (its own number and Tor address),
  so it never forks another device's chains even from an older copy. It introduces itself with the
  current sibling key; my other devices add its entry (each device is the authority on its own
  entry). Friends refuse only devices they saw removed, so a new one isn't locked out before its
  device list arrives.
- No account in that cloud: the start screen makes a new one with that cloud linked.
- The cloud writer is device 0, or the lowest-numbered device once device 0 is unlinked.

## Milestones
1. Done: sessions with per-device chains; device lists; dialing any device; linking; sibling sync
   of DMs, friends and profile.
2. Done: servers.
3. Done: unlinking, cloud for every device (through device 0), calls on every device.
4. Done: signing in with the cloud; the writer role moves on when device 0 is unlinked.
5. Later: GIF library and settings between devices, files on several devices.
