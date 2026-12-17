//! Profile pictures of server members who aren't my friends. Friends' pictures come over the
//! friend chat; everyone else's travel P2P with server data, signed by their owner (`MemberPic`):
//! with thread hellos in communities and with normal sync in small servers and groups. The one
//! exception is a community host's picture, which also rides in their bulletin. Kept on disk (`cache/members`), loaded when first shown.
use crate::node::{Inner, Node};
use reaper_core::identity::PublicId;
use reaper_core::server::{MemberCard, MemberPic, ServerId};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Mutex;

#[derive(Default)]
pub(crate) struct Pics {
    /// id -> (picture time, image key) once looked up; None = I have none.
    index: Mutex<HashMap<(PublicId, Option<ServerId>), Option<(u64, u64)>>>,
    /// (server, member, my picture time) I've already sent my picture to this run.
    pub(crate) sent: Mutex<HashSet<(ServerId, PublicId, u64)>>,
    /// Same for my profile card.
    pub(crate) cards_sent: Mutex<HashSet<(ServerId, PublicId, u64)>>,
    /// Cards I've loaded: id -> (at, card, banner key).
    cards: Mutex<HashMap<PublicId, Option<(u64, reaper_core::protocol::CardInfo, Option<u64>)>>>,
}

fn hex(b: &[u8]) -> String { b.iter().map(|x| format!("{x:02x}")).collect() }

impl Node {
    /// A server member's profile card (name font/colour, status), for people who aren't friends.
    pub fn member_card(&self, id: PublicId) -> Option<reaper_core::protocol::CardInfo> { self.inner.member_card_entry(&id).map(|e| e.1) }
    /// Someone's pronouns: mine, a friend's, or a server member's (empty = none given).
    pub fn pronouns(&self, id: PublicId) -> String {
        let st = self.inner.st();
        if id == self.inner.identity.public() { return st.ext7.get("pronouns").unwrap_or_default(); }
        let friends: std::collections::HashMap<PublicId, String> = st.ext7.get("fpronouns").unwrap_or_default();
        if let Some(p) = friends.get(&id) { return p.clone(); }
        drop(st);
        self.inner.read_card_pub(&id).map(|c| c.pronouns).unwrap_or_default()
    }
    /// Set my pronouns (friends get them over the friend chat; server members with my card).
    pub fn set_pronouns(&self, p: &str) {
        let p: String = p.trim().chars().take(40).collect();
        let ids = { let mut st = self.inner.st(); if st.ext7.get::<String>("pronouns").unwrap_or_default() == p { return; } st.ext7.set("pronouns", &p); let t = crate::node::now().max(st.ext7.get::<u64>("card_at").unwrap_or(0) + 1); st.ext7.set("card_at", &t); self.inner.profile_targets_pub(&st) };
        self.inner.save();
        for id in ids { let _ = self.inner.send_pronouns(id); }
        self.inner.clone().pic_changed();
        { let i = self.inner.clone(); tokio::spawn(async move { i.advertise_profile_cloud().await; }); }
    }
    /// A server member's About Me (people who aren't friends).
    pub fn member_bio(&self, id: PublicId) -> Option<String> { self.inner.read_card_pub(&id).map(|c| c.bio).filter(|b| !b.trim().is_empty()) }
    /// Fetch server members' profiles from their own clouds right now (the UI can call this when a
    /// member list / profile opens), so an offline member's pfp/banner/bio still show up to date. The
    /// background sweep does the same every minute.
    pub async fn refresh_member_profiles(&self) { self.inner.clone().fetch_member_profiles(None).await; }
    /// Image key of a server member's banner (people who aren't friends).
    pub fn member_banner_key(&self, id: PublicId) -> Option<u64> { self.inner.member_card_entry(&id).and_then(|e| e.2) }
    /// Image key of a server member's picture (None = none known), for people who aren't friends.
    pub fn member_pic_key(&self, id: PublicId) -> Option<u64> { self.history_pic_key(&id).or_else(|| self.inner.member_pic_entry(&id, None).map(|e| e.1)) }
    /// Someone's picture just for this server (mine included), if they set one.
    pub fn server_pic_key(&self, server: ServerId, id: PublicId) -> Option<u64> {
        if id == self.inner.identity.public() { return self.inner.st().ext6.server_pics.get(&server).map(|p| crate::state::image_key(&p.1)); }
        self.inner.member_pic_entry(&id, Some(server)).map(|e| e.1)
    }
    pub fn server_pic(&self, server: ServerId, id: PublicId) -> Option<Vec<u8>> {
        if id == self.inner.identity.public() { return self.inner.st().ext6.server_pics.get(&server).map(|p| p.1.clone()); }
        self.inner.member_pic(&id, Some(server))
    }
    /// My name and picture just for this server (None = my usual ones).
    pub fn server_profile(&self, server: ServerId) -> (Option<String>, Option<Vec<u8>>) {
        let st = self.inner.st();
        (st.ext6.server_names.get(&server).cloned(), st.ext6.server_pics.get(&server).map(|p| p.1.clone()))
    }
    /// Set (or clear, with None) my name / picture for one server.
    pub fn set_server_profile(&self, server: ServerId, name: Option<String>, pic: Option<Vec<u8>>) -> Result<(), crate::node::NodeError> {
        if let Some(b) = &pic {
            if b.len() > reaper_core::protocol::MAX_CARD_IMAGE { return Err(crate::node::NodeError::other("that image is too big")); }
            let p = reaper_core::identity::Profile { username: "x".into(), avatar: Some(b.clone()), ..Default::default() };
            p.validate()?;
        }
        let name = name.map(|n| reaper_core::identity::clip_name(&n)).filter(|n| !n.is_empty());
        let pic_changed = {
            let mut st = self.inner.st();
            match &name { Some(n) => { st.ext6.server_names.insert(server, n.clone()); } None => { st.ext6.server_names.remove(&server); } }
            let before = st.ext6.server_pics.get(&server).map(|p| p.1.clone());
            match pic.clone() { Some(b) => { st.ext6.server_pics.insert(server, (crate::node::now(), b)); } None => { st.ext6.server_pics.remove(&server); } }
            before != pic
        };
        self.inner.save();
        self.inner.clone().refresh_my_entry(server);
        if pic_changed { self.inner.clone().pic_changed_in(server); }
        Ok(())
    }
}

impl Inner {
    fn pic_path(&self, id: &PublicId, server: Option<ServerId>) -> PathBuf {
        let d = self.dir.join("cache").join("members");
        match server { Some(s) => d.join(hex(&s)).join(format!("{}.pic", hex(&id.0[..16]))), None => d.join(format!("{}.pic", hex(&id.0[..16]))) }
    }
    fn read_pic(&self, id: &PublicId, server: Option<ServerId>) -> Option<MemberPic> {
        let b = std::fs::read(self.pic_path(id, server)).ok()?;
        postcard::from_bytes::<MemberPic>(&b).ok().filter(|p| &p.member == id && p.server == server && p.verify())
    }
    fn member_pic_entry(&self, id: &PublicId, server: Option<ServerId>) -> Option<(u64, u64)> {
        if let Some(e) = self.pics.index.lock().unwrap().get(&(*id, server)) { return *e; }
        let e = self.read_pic(id, server).filter(|p| !p.pic.is_empty()).map(|p| (p.at, crate::state::image_key(&p.pic)));
        self.pics.index.lock().unwrap().insert((*id, server), e);
        e
    }
    pub(crate) fn member_pic(&self, id: &PublicId, server: Option<ServerId>) -> Option<Vec<u8>> { self.read_pic(id, server).filter(|p| !p.pic.is_empty()).map(|p| p.pic) }
    /// A picture arrived (from anywhere): keep it if it's newer. Returns true if it changed.
    pub(crate) fn take_member_pic(&self, p: MemberPic) -> bool {
        if p.member == self.identity.public() || !p.verify() { return false; }
        let cur_at = self.read_pic(&p.member, p.server).map_or(0, |x| x.at);
        if p.at <= cur_at { return false; }
        let path = self.pic_path(&p.member, p.server);
        if let Some(d) = path.parent() { let _ = std::fs::create_dir_all(d); }
        if std::fs::write(&path, postcard::to_allocvec(&p).unwrap()).is_err() { return false; }
        let e = (!p.pic.is_empty()).then(|| (p.at, crate::state::image_key(&p.pic)));
        self.pics.index.lock().unwrap().insert((p.member, p.server), e);
        true
    }
    /// My picture for server `id`, signed: the one just for that server if I set one, else my
    /// usual one (or a signed "removed" if I took it off).
    pub(crate) fn my_member_pic(&self, id: ServerId) -> Option<MemberPic> {
        let st = self.st();
        if let Some((at, b)) = st.ext6.server_pics.get(&id) { return Some(MemberPic::new(&self.identity, Some(id), (*at).max(1), b.clone())); }
        let at = st.ext6.my_pic_at;
        if at == 0 && st.profile.avatar.is_none() { return None; }
        Some(MemberPic::new(&self.identity, None, at.max(1), st.profile.avatar.clone().unwrap_or_default()))
    }
    /// My picture for `to` in server `id`, unless they already got this one from me this run.
    pub(crate) fn pic_for(&self, id: ServerId, to: PublicId) -> Option<MemberPic> {
        let p = self.my_member_pic(id)?;
        if !self.pics.sent.lock().unwrap().insert((id, to, p.at)) { return None; }
        Some(p)
    }
}

impl Inner {
    fn card_path(&self, id: &PublicId) -> PathBuf { self.dir.join("cache").join("members").join(format!("{}.card", hex(&id.0[..16]))) }
    fn read_card(&self, id: &PublicId) -> Option<MemberCard> {
        let b = std::fs::read(self.card_path(id)).ok()?;
        postcard::from_bytes::<MemberCard>(&b).ok().filter(|c| &c.member == id && c.verify())
    }
    fn member_card_entry(&self, id: &PublicId) -> Option<(u64, reaper_core::protocol::CardInfo, Option<u64>)> {
        if let Some(e) = self.pics.cards.lock().unwrap().get(id) { return e.clone(); }
        let e = self.read_card(id).map(|c| (c.at, c.card.clone(), (!c.banner.is_empty()).then(|| crate::state::image_key(&c.banner))));
        self.pics.cards.lock().unwrap().insert(*id, e.clone());
        e
    }
    pub(crate) fn read_card_pub(&self, id: &PublicId) -> Option<MemberCard> { self.read_card(id) }
    pub(crate) fn member_banner(&self, id: &PublicId) -> Option<Vec<u8>> { self.read_card(id).map(|c| c.banner).filter(|b| !b.is_empty()) }
    /// A card arrived: keep it if it's newer, and remember where its owner's cloud profile lives.
    pub(crate) fn take_member_card(&self, c: MemberCard) -> bool {
        if c.member == self.identity.public() || !c.verify() { return false; }
        self.note_member_profile_cloud(c.member, c.cloud.clone());
        if self.read_card(&c.member).map_or(false, |x| x.at >= c.at) { return false; }
        let path = self.card_path(&c.member);
        if let Some(d) = path.parent() { let _ = std::fs::create_dir_all(d); }
        if std::fs::write(&path, postcard::to_allocvec(&c).unwrap()).is_err() { return false; }
        let e = Some((c.at, c.card.clone(), (!c.banner.is_empty()).then(|| crate::state::image_key(&c.banner))));
        self.pics.cards.lock().unwrap().insert(c.member, e);
        true
    }
    /// My default picture (my usual one, server=None), signed — the one that goes in my cloud bundle.
    pub(crate) fn my_default_member_pic(&self) -> Option<MemberPic> {
        let st = self.st();
        let at = st.ext6.my_pic_at;
        if at == 0 && st.profile.avatar.is_none() { return None; }
        Some(MemberPic::new(&self.identity, None, at.max(1), st.profile.avatar.clone().unwrap_or_default()))
    }
    /// My card without a cloud locator (used inside the cloud bundle, and as the base for the P2P
    /// card). `None` if I never set anything.
    pub(crate) fn my_member_card_base(&self, cloud: Option<(reaper_core::mailbox::Endpoint, [u8; 32])>) -> Option<MemberCard> {
        let st = self.st();
        let at: u64 = st.ext7.get("card_at").unwrap_or(0);
        let at = if at == 0 { st.ext.my_card.updated } else { at };
        if at == 0 && st.profile.banner.is_none() { return None; }
        let pronouns: String = st.ext7.get("pronouns").unwrap_or_default();
        Some(MemberCard::new(&self.identity, at.max(1), st.ext.my_card.clone(), st.profile.bio.clone(), pronouns, st.profile.banner.clone().unwrap_or_default(), cloud))
    }
    /// My card as sent to server members: carries my cloud profile locator (if I have one) so members
    /// can fetch my latest profile from my cloud while I'm offline. `None` if I never set anything.
    pub(crate) fn my_member_card(&self) -> Option<MemberCard> {
        // (Two statements: a `self.st()` guard lives to the end of its statement, and the key needs
        // the state lock too - in one line this deadlocked every bulletin publish and froze the app.)
        let ep = self.st().ext7.get::<reaper_core::mailbox::Endpoint>("my_member_ep");
        let cloud = ep.map(|ep| (ep, self.pub_profile_key()));
        self.my_member_card_base(cloud)
    }
    /// My card for `to` in server `id`, unless they already got this one from me this run.
    pub(crate) fn card_for(&self, id: ServerId, to: PublicId) -> Option<MemberCard> {
        let c = self.my_member_card()?;
        if !self.pics.cards_sent.lock().unwrap().insert((id, to, c.at)) { return None; }
        Some(c)
    }
}
