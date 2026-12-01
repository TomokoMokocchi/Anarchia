//! Frozen copies of the v1 data-file layout. postcard is positional, so a v1 `reaper.vault`
//! can only be read with exactly these shapes; `migrate` turns it into the current `State`.
//! Never edit these structs.
use crate::backup::CloudLink;
use crate::state::*;
use reaper_core::attachments::AttachmentOffer;
use reaper_core::friend::Invite;
use reaper_core::identity::{Profile, PublicId};
use reaper_core::linkpreview::LinkPreview;
use reaper_core::mailbox::Endpoint;
use reaper_core::protocol::MsgId;
use reaper_core::session::Session;
use reaper_core::settings::{Settings, SettingsV1};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Serialize, Deserialize)]
pub struct ChatMsgV1 {
    pub id: MsgId, pub contact: PublicId, pub outgoing: bool, pub sent_at: u64, pub body: String,
    pub reply_to: Option<MsgId>, pub state: MsgState, pub seen: bool,
    pub attachments: Vec<AttachmentOffer>, pub previews: Vec<LinkPreview>, pub backed_up: bool,
}

#[derive(Serialize, Deserialize)]
pub struct ContactV1 {
    pub id: PublicId, pub onion: String, pub profile: Profile, pub session: Session, pub nickname: Option<String>,
    pub verified: bool, pub blocked: bool, pub queue: Vec<Queued>, pub added_at: u64,
    pub backup: bool, pub my_backup: Option<Endpoint>, pub backup_digest: Option<[u8; 32]>, pub backup_error: Option<String>,
    pub their_outbox: Option<Endpoint>, pub their_digest: Option<[u8; 32]>,
}

#[derive(Serialize, Deserialize)]
pub struct PendingInviteV1 { pub invite: Invite, pub secret: [u8; 32] }

#[derive(Serialize, Deserialize)]
pub struct StateV1 {
    pub identity_secret: [u8; 32], pub profile: Profile, pub settings: SettingsV1,
    pub contacts: HashMap<PublicId, ContactV1>, pub pending_invites: Vec<PendingInviteV1>,
    pub messages: Vec<ChatMsgV1>, pub cloud: Option<CloudLink>,
}

impl StateV1 {
    pub fn migrate(self) -> State {
        let base = self.settings.data_dir.parent().map(|p| p.to_path_buf()).unwrap_or_default();
        let mut st = State::fresh(&self.profile.username, base);
        st.identity_secret = self.identity_secret;
        st.profile = self.profile;
        st.settings = Settings::from_v1(self.settings);
        st.cloud = self.cloud;
        st.pending_invites = self.pending_invites.into_iter().map(|p| PendingInvite { invite: p.invite, secret: p.secret, reusable: false }).collect();
        let last: HashMap<PublicId, u64> = self.messages.iter().fold(HashMap::new(), |mut m, x| { let e = m.entry(x.contact).or_insert(0); *e = (*e).max(x.sent_at); m });
        st.contacts = self.contacts.into_iter().map(|(id, c)| {
            let mut n = Contact::new(c.id, c.onion, &c.profile.username, c.session, c.added_at);
            n.profile = c.profile; n.nickname = c.nickname; n.verified = c.verified; n.blocked = c.blocked; n.queue = c.queue;
            n.backup = c.backup; n.my_backup = c.my_backup; n.backup_digest = c.backup_digest; n.backup_error = c.backup_error;
            n.their_outbox = c.their_outbox; n.their_digest = c.their_digest;
            n.last_activity = last.get(&id).copied().unwrap_or(c.added_at);
            (id, n) // everyone in a v1 file was already a friend
        }).collect();
        st.messages = self.messages.into_iter().map(|m| ChatMsg {
            id: m.id, contact: m.contact, outgoing: m.outgoing, sent_at: m.sent_at, body: m.body, reply_to: m.reply_to,
            state: m.state, seen: m.seen, previews: m.previews, backed_up: m.backed_up, mentions_me: false,
            attachments: m.attachments.into_iter().map(|offer| ChatAttachment {
                state: if m.outgoing { FileState::Missing } else { FileState::Remote }, offer, path: None, cached: false,
            }).collect(),
        }).collect();
        st
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::Vault;

    #[test]
    fn v1_data_file_migrates_and_keeps_a_backup() {
        let dir = tempfile::tempdir().unwrap();
        let fresh = State::fresh("Old Me", dir.path().to_path_buf());
        let peer = reaper_core::identity::Identity::generate();
        let me = reaper_core::identity::Identity::from_secret_bytes(fresh.identity_secret);
        let (inv, _) = Invite::create(&peer, "p.onion", "Pal", 1, 1000);
        let (_, session) = Session::initiate(&inv, &me, "me.onion", "Old Me", 2).unwrap();
        let c = ContactV1 { id: peer.public(), onion: "p.onion".into(), profile: Profile { username: "Pal".into(), ..Default::default() }, session,
            nickname: None, verified: true, blocked: false, queue: vec![], added_at: 5, backup: false, my_backup: None, backup_digest: None,
            backup_error: None, their_outbox: None, their_digest: None };
        let m = ChatMsgV1 { id: [1; 16], contact: peer.public(), outgoing: false, sent_at: 9, body: "hi".into(), reply_to: None,
            state: MsgState::Delivered, seen: false, attachments: vec![], previews: vec![], backed_up: false };
        let s = reaper_core::settings::Settings::defaults(dir.path().to_path_buf());
        let sv1 = SettingsV1 { data_dir: s.data_dir, attachments_dir: s.attachments_dir, auto_delete: s.auto_delete, auto_download: s.auto_download,
            storage_saver: s.storage_saver, gif_autoplay: s.gif_autoplay, status: s.status, send_typing: false, send_read_receipts: true,
            mailbox_enabled: true, mailbox_poll_secs: 77, outbox_retention_days: Some(3), calls_allow_direct: false, link_previews: s.link_previews };
        let old = StateV1 { identity_secret: fresh.identity_secret, profile: Profile { username: "Old Me".into(), ..Default::default() }, settings: sv1,
            contacts: [(peer.public(), c)].into_iter().collect(), pending_invites: vec![], messages: vec![m], cloud: None };
        crate::state::write_v1_for_test(dir.path(), "pw", &postcard::to_allocvec(&old).unwrap());

        let (_v, st) = Vault::open(dir.path(), "pw").unwrap();
        let st = st.unwrap();
        assert_eq!(st.profile.username, "Old Me");
        assert_eq!(st.identity_secret, fresh.identity_secret);
        let c = &st.contacts[&peer.public()];
        assert!(c.accepted() && c.verified && c.last_activity == 9);
        assert_eq!((st.messages.len(), st.settings.mailbox_poll_secs, st.settings.send_typing), (1, 77, false));
        assert!(!st.settings.activity_sharing && st.settings.language == "en");
        assert!(dir.path().join("anarchia.vault.v1-backup").exists());
        let raw = std::fs::read(dir.path().join("anarchia.vault")).unwrap();
        assert_eq!(&raw[..5], b"RPRV3", "rewritten in the new format");
        assert!(Vault::open(dir.path(), "pw").unwrap().1.is_some(), "and opens again");
    }
}
