use reaper_core::{attachments::*, mailbox::{Endpoint, FolderReader, InboxCursor, Outbox, OwnStorage, RemoteReader}, friend::Invite, identity::*, mailbox::{SealedMessage, FolderProvider, MAX_MAILBOX_MESSAGE}, protocol::*, session::Session, settings::*, sync::*};
use std::io::Cursor;

fn pair() -> (Session, Session, Identity, Identity) {
    let (a, b) = (Identity::generate(), Identity::generate());
    let (inv, sec) = Invite::create(&a, "aaaa.onion", "Alex", 100, 600);
    let (hello, bs) = Session::initiate(&inv, &b, "bbbb.onion", "Alex", 101).unwrap();
    let asess = Session::accept(&sec, &inv.invite_x25519, &hello).unwrap();
    (asess, bs, a, b)
}
fn text(s: &str) -> Payload { Payload::Text { id: [1; 16], body: s.into(), reply_to: None, sent_at: 1 } }

#[test] fn same_username_different_tag() {
    let (a, b) = (Identity::generate(), Identity::generate());
    assert_ne!(a.public().discriminator(), b.public().discriminator());
}
#[test] fn friend_string_plain_and_encrypted() {
    let a = Identity::generate();
    let (inv, _) = Invite::create(&a, "x.onion", "A", 0, 60);
    let plain = inv.encode(None);
    assert!(!Invite::needs_passphrase(&plain));
    assert_eq!(Invite::decode(&plain, None, 1).unwrap().onion, "x.onion");
    let enc = inv.encode(Some("hunter2"));
    assert!(Invite::needs_passphrase(&enc) && !enc.contains("x.onion"));
    assert!(Invite::decode(&enc, Some("wrong"), 1).is_err());
    assert!(Invite::decode(&enc, Some("hunter2"), 1).is_ok());
    assert!(Invite::decode(&plain, None, 61).is_err()); // expired
    assert!(Invite::qr_matrix(&plain).is_some());
}
#[test] fn session_roundtrip_out_of_order_and_tamper() {
    let (mut a, mut b, ..) = pair();
    let f: Vec<_> = (0..4).map(|i| a.seal(&text(&format!("m{i}"))).unwrap()).collect();
    for i in [2, 0, 3, 1] {
        match b.open(&f[i]).unwrap() { Payload::Text { body, .. } => assert_eq!(body, format!("m{i}")), _ => panic!() }
    }
    assert!(b.open(&f[0]).is_err()); // replay
    let mut bad = a.seal(&text("x")).unwrap(); *bad.last_mut().unwrap() ^= 1;
    assert!(b.open(&bad).is_err());
    let back = b.seal(&text("hi")).unwrap();
    assert!(a.open(&back).is_ok());
    assert_ne!(a.outbox_id, a.peer_outbox_id);
}
#[test] fn per_contact_keys_differ() {
    let a = Identity::generate();
    let (i1, s1) = Invite::create(&a, "x.onion", "A", 0, 60);
    let (i2, _) = Invite::create(&a, "x.onion", "A", 0, 60);
    assert_ne!(i1.invite_x25519, i2.invite_x25519);
    let _ = s1;
}
#[tokio::test] async fn outbox_model_read_only_sharing_acks_and_lag() {
    assert!(SealedMessage::from_frame(vec![0; MAX_MAILBOX_MESSAGE + 1]).is_err());
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (mut a, mut b, ..) = pair();
    // Each side writes only to its OWN drive; the other reads it through a read-only reader.
    let a_drive = FolderProvider { label: "A's Drive".into(), root: da.path().into() };
    let b_drive = FolderProvider { label: "B's OneDrive".into(), root: db.path().into() };
    let a_view_of_b = FolderReader { shared_root: db.path().into() }; // B's shared folder as seen on A's machine
    let b_view_of_a = FolderReader { shared_root: da.path().into() };
    let (mut a_out, mut b_out) = (Outbox::new(&a), Outbox::new(&b));
    let a_ep = a_drive.share_read_only(&a.outbox_id).await.unwrap(); // sent to B inside Payload::Outbox
    let b_ep = b_drive.share_read_only(&b.outbox_id).await.unwrap();
    assert_eq!(a_ep.locator, b.peer_outbox_id); // both sides derive the same folder name
    let (mut b_cur, mut a_cur) = (InboxCursor::default(), InboxCursor::default());

    // A publishes 3 messages while B is offline, plus shares its endpoint payload.
    a_out.publish(&a_drive, &mut a, &Payload::Outbox(a_ep.clone()), 10).await.unwrap();
    a_out.publish(&a_drive, &mut a, &text("one"), 11).await.unwrap();
    a_out.publish(&a_drive, &mut a, &text("two"), 12).await.unwrap();
    let got = reaper_core::mailbox::poll(&b_view_of_a, &a_ep, &mut b, &mut b_cur).await.unwrap();
    assert_eq!(got.len(), 3);
    assert!(matches!(&got[2], Payload::Text { body, .. } if body == "two"));
    assert!(reaper_core::mailbox::poll(&b_view_of_a, &a_ep, &mut b, &mut b_cur).await.unwrap().is_empty()); // no dupes
    assert_eq!(b_cur.ack(), 3);

    // B acks through ITS OWN outbox; A reads it and prunes. A's folder empties.
    b_out.publish(&b_drive, &mut b, &Payload::Ack { up_to: b_cur.ack() }, 20).await.unwrap();
    let back = reaper_core::mailbox::poll(&a_view_of_b, &b_ep, &mut a, &mut a_cur).await.unwrap();
    let Payload::Ack { up_to } = back[0] else { panic!() };
    assert_eq!(a_out.prune(&a_drive, &a, up_to, None).await.unwrap(), 3);
    assert!(a_drive.list_own(&a.outbox_id).await.unwrap().is_empty());

    // Sync lag: object 4 reaches B before object 3. Both are delivered, nothing lost.
    a_out.publish(&a_drive, &mut a, &text("three"), 30).await.unwrap();
    let n3 = a.object_name(3, true);
    let held = std::fs::read(da.path().join(&a.outbox_id).join(format!("{n3}.rpr"))).unwrap();
    std::fs::remove_file(da.path().join(&a.outbox_id).join(format!("{n3}.rpr"))).unwrap(); // not synced yet
    a_out.publish(&a_drive, &mut a, &text("four"), 31).await.unwrap();
    let first = reaper_core::mailbox::poll(&b_view_of_a, &a_ep, &mut b, &mut b_cur).await.unwrap();
    assert_eq!(first.len(), 1); // "four" arrived early (out-of-order is fine)
    std::fs::write(da.path().join(&a.outbox_id).join(format!("{n3}.rpr")), held).unwrap(); // sync catches up
    let second = reaper_core::mailbox::poll(&b_view_of_a, &a_ep, &mut b, &mut b_cur).await.unwrap();
    assert!(matches!(&second[0], Payload::Text { body, .. } if body == "three"));
    assert_eq!(b_cur.ack(), 5);

    // Retention: unacked objects older than the cutoff get deleted anyway.
    assert_eq!(a_out.prune(&a_drive, &a, 0, Some(100)).await.unwrap(), 2);

    // Oversize is refused BEFORE the ratchet advances, so there is no gap afterwards.
    let big = Payload::Text { id: [0; 16], body: "x".repeat(70_000), reply_to: None, sent_at: 0 };
    assert!(a_out.publish(&a_drive, &mut a, &big, 40).await.is_err());
    a_out.publish(&a_drive, &mut a, &text("after"), 41).await.unwrap();
    let after = reaper_core::mailbox::poll(&b_view_of_a, &a_ep, &mut b, &mut b_cur).await.unwrap();
    assert_eq!(after.len(), 1);
    assert_eq!(b_cur.ack(), 6);

    // Path traversal and bogus endpoints are rejected.
    let evil = Endpoint { provider: "folder".into(), locator: "../etc".into() };
    assert!(b_view_of_a.list(&evil).await.is_err());
}
#[test] fn attachment_multichunk_resume_truncate() {
    let data: Vec<u8> = (0..(CHUNK * 2 + 1234)).map(|i| (i % 251) as u8).collect();
    let offer = AttachmentOffer::from_reader(Cursor::new(&data), "../evil/a.bin", "application/octet-stream").unwrap();
    assert_eq!(offer.chunk_count(), 3);
    assert_eq!(offer.safe_name(), "_evil_a.bin");
    let chunks: Vec<_> = data.chunks(CHUNK).enumerate().map(|(i, c)| offer.encrypt_chunk(i as u64, c).unwrap()).collect();
    let mut out = vec![];
    let mut r = AttachmentReceiver::new(offer.clone(), &mut out);
    for (i, c) in chunks.iter().enumerate() { r.push(i as u64, c).unwrap(); }
    r.finish().unwrap();
    assert_eq!(out, data);
    // resume after first chunk
    let mut out2 = vec![];
    let mut r = AttachmentReceiver::resume(offer.clone(), &mut out2, Cursor::new(&data[..CHUNK])).unwrap();
    assert_eq!(r.next_index(), 1);
    for i in 1..3 { r.push(i as u64, &chunks[i]).unwrap(); }
    r.finish().unwrap();
    // truncation: last chunk presented as non-last fails
    let mut sink = vec![];
    let mut r = AttachmentReceiver::new(offer, &mut sink);
    r.push(0, &chunks[0]).unwrap(); r.push(1, &chunks[1]).unwrap();
    assert!(r.finish().is_err());
}
#[test] fn auto_download_rules() {
    let s = Settings::defaults("/tmp/x".into());
    assert_eq!(s.auto_download.decide("image/png", 1_000_000), DownloadDecision::Auto);
    assert_eq!(s.auto_download.decide("image/gif", 50_000_000), DownloadDecision::AskUser);
    assert_eq!(s.auto_download.decide("video/mp4", 10), DownloadDecision::AskUser);
    assert_eq!(s.auto_download.decide("application/zip", 10), DownloadDecision::AskUser);
}
#[test] fn gif_profiles_allowed() {
    let mut p = Profile { username: "Ray".into(), ..Default::default() };
    p.avatar = Some([&b"GIF89a"[..], &[0u8; 100]].concat());
    assert!(p.validate().is_ok());
    p.banner = Some(vec![1, 2, 3]);
    assert!(p.validate().is_err());
}
#[test] fn device_sync_roundtrip() {
    let (a, b, ida, idb) = pair();
    let (offer, secret) = SyncOffer::create("old.onion", 0, 300);
    let s = offer.encode();
    let offer = SyncOffer::decode(&s, 1).unwrap();
    let (new_pub, new_keys) = offer.new_device_keys();
    let old_keys = offer.old_device_keys(&secret, &new_pub);
    assert_eq!(new_keys.confirm_code, old_keys.confirm_code);
    assert_eq!(new_keys.key, old_keys.key);
    let bundle = SyncBundle {
        version: 1, identity_secret: ida.secret_bytes(),
        profile: Profile { username: "Ray".into(), avatar: Some(b"GIF89a....".to_vec()), ..Default::default() },
        contacts: vec![ContactRecord { id: idb.public(), onion: "bbbb.onion".into(), profile: Profile::default(), session: a, nickname: None, verified: false, blocked: false }],
        messages: vec![MessageRecord { id: [9; 16], contact: idb.public(), outgoing: true, sent_at: 5, body: "hello".into(), attachments: vec![] }],
        settings: Settings::defaults("/old".into()).portable("/new".into()),
    };
    let chunks = seal_bundle(&old_keys.key, &bundle).unwrap();
    let got = open_bundle(&new_keys.key, &chunks).unwrap();
    assert_eq!(got.messages[0].body, "hello");
    assert_eq!(got.identity_secret, ida.secret_bytes());
    assert!(got.settings.data_dir.starts_with("/new"));
    let mut bad = chunks.clone(); bad[0][5] ^= 1;
    assert!(open_bundle(&new_keys.key, &bad).is_err());
    let _ = b;
}

mod media_tests {
    use reaper_core::{call::*, media::*};
    #[test] fn packet_roundtrip_sealed() {
        let key = [7u8; 32];
        let pkt = pack(MediaHeader { ts_ms: 123_456, keyframe: true }, b"opus-bytes");
        let ct = seal_media(&key, Track::Audio, 42, &pkt).unwrap();
        let (h, p) = { let pt = open_media(&key, Track::Audio, 42, &ct).unwrap(); let (h, p) = unpack(&pt).unwrap(); (h, p.to_vec()) };
        assert_eq!(h, MediaHeader { ts_ms: 123_456, keyframe: true });
        assert_eq!(p, b"opus-bytes");
        assert!(open_media(&key, Track::Video, 42, &ct).is_err()); // track is authenticated
    }
    #[test] fn jitter_reorders_conceals_and_catches_up() {
        let mut j = JitterBuffer::new(3, 6);
        for s in [1u64, 0, 2] { j.push(s, vec![s as u8]); }
        assert_eq!(j.pop(), Playout::Frame(vec![0]));
        assert_eq!(j.pop(), Playout::Frame(vec![1]));
        assert_eq!(j.pop(), Playout::Frame(vec![2]));
        assert_eq!(j.pop(), Playout::NotReady);               // underrun
        for s in [4u64, 5, 6] { j.push(s, vec![s as u8]); }   // seq 3 never arrives
        // After running dry the buffer re-primes and resumes at the first frame it has: the gap was
        // already heard as silence, so no concealment frame for 3 (see 8a1239a, choppy voice fix).
        assert_eq!(j.pop(), Playout::Frame(vec![4]));
        assert_eq!(j.pop(), Playout::Frame(vec![5]));
        j.push(8, vec![8]); j.push(9, vec![9]); j.push(10, vec![10]); // 7 lost mid-stream
        assert_eq!(j.pop(), Playout::Frame(vec![6]));
        assert_eq!(j.pop(), Playout::Lost);                   // -> Opus PLC
        assert_eq!(j.pop(), Playout::Frame(vec![8]));
        j.push(1, vec![]); assert_eq!(j.late_dropped, 1);
        for s in 10u64..30 { j.push(s, vec![s as u8]); }      // burst after a stall
        assert!(j.skipped > 0);                               // stayed live, no 2 s delay
    }
    #[test] fn video_keeps_only_latest() {
        let mut q = LatestFrame::new();
        q.submit(1); q.submit(2); q.submit(3);
        assert_eq!(q.take(), Some(3));
        assert_eq!((q.dropped, q.sent), (2, 1));
    }
    #[test] fn adaptive_steps_down_fast_up_slow_and_locks() {
        let mut a = AdaptiveVideo::new();
        assert_eq!((a.tier().height, a.tier().fps), (420, 20));
        a.observe(900, 50); assert_eq!(a.tier(), LADDER[0]);  // one bad second isn't enough
        a.observe(900, 50); assert_eq!(a.tier(), LADDER[1]);
        for _ in 0..9 { a.observe(10, 0); } assert_eq!(a.tier(), LADDER[1]);
        a.observe(10, 0); assert_eq!(a.tier(), LADDER[0]);
        a.locked = true; a.observe(5000, 90); assert_eq!(a.tier(), LADDER[0]);
        assert_eq!(LADDER[0].width(), 746);
    }
}

mod linkpreview_tests {
    use reaper_core::linkpreview::*;

    #[test]
    fn extracts_urls_and_trims_punctuation() {
        let u = extract_urls("look https://example.com/a?b=1, and (https://en.wikipedia.org/wiki/Rust_(language)). also http://x.io/v.mp4!");
        assert_eq!(u, vec!["https://example.com/a?b=1", "https://en.wikipedia.org/wiki/Rust_(language)", "http://x.io/v.mp4"]);
    }

    #[test]
    fn ssrf_guard() {
        for bad in ["http://localhost/x", "http://127.0.0.1/", "https://10.0.0.5/a", "http://192.168.1.1", "http://[::1]/", "http://169.254.169.254/latest", "https://user:pw@example.com/", "ftp://example.com", "http://2130706433/", "http://printer.local/", "http://intranet/", "http://[::ffff:127.0.0.1]/"] {
            assert!(check_public_url(bad).is_err(), "{bad} should be refused");
        }
        for ok in ["https://example.com/", "http://8.8.8.8/x", "https://sub.example.co.uk:8443/p?q=1"] { assert!(check_public_url(ok).is_ok(), "{ok}"); }
    }

    #[test]
    fn opengraph_basic_and_entities() {
        let html = r#"<html><head><title>Fallback</title>
          <meta property="og:title" content="Tom &amp; Jerry &#8211; Ep 1">
          <meta name="twitter:title" content="ignored">
          <meta property="og:description" content="  A   cat
            and a mouse ">
          <meta property="og:image" content="/img/t.jpg"><meta property="og:site_name" content="Toons"></head><body>x</body></html>"#;
        let p = parse_html("https://toons.example/watch/1?x=2", html);
        assert_eq!(p.title.as_deref(), Some("Tom & Jerry – Ep 1"));
        assert_eq!(p.description.as_deref(), Some("A cat and a mouse"));
        assert_eq!(p.image_url.as_deref(), Some("https://toons.example/img/t.jpg"));
        assert_eq!(p.site.as_deref(), Some("Toons"));
        assert_eq!(p.media, MediaKind::None);
    }

    #[test]
    fn title_tag_fallback_and_twitter_fallback() {
        let p = parse_html("https://a.example/", "<head><title> Hi there </title><meta name='twitter:image' content='//cdn.a.example/i.png'></head>");
        assert_eq!(p.title.as_deref(), Some("Hi there"));
        assert_eq!(p.image_url.as_deref(), Some("https://cdn.a.example/i.png"));
        assert_eq!(p.site.as_deref(), Some("a.example"));
    }

    #[test]
    fn og_video_becomes_playable() {
        let html = r#"<head><meta property="og:video" content="https://cdn.v.example/clip.mp4"><meta property="og:video:type" content="video/mp4">
          <meta property="og:video:width" content="1280"><meta property="og:video:height" content="720"><meta property="og:image" content="https://cdn.v.example/p.jpg"></head>"#;
        let p = parse_html("https://v.example/clip-page", html);
        assert_eq!(p.media, MediaKind::Video { src: "https://cdn.v.example/clip.mp4".into(), mime: "video/mp4".into(), width: Some(1280), height: Some(720) });
        assert!(p.is_video());
    }

    #[test]
    fn classifies_direct_media_and_youtube() {
        assert!(matches!(classify_url("https://x.io/a/b.WEBM?t=3"), MediaKind::Video { .. }));
        assert!(matches!(classify_url("https://x.io/a.gif"), MediaKind::Image));
        assert!(matches!(classify_url("https://x.io/a.mp3"), MediaKind::Audio { .. }));
        for u in ["https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=5", "https://youtu.be/dQw4w9WgXcQ?si=abc", "https://youtube.com/shorts/dQw4w9WgXcQ"] {
            assert!(matches!(classify_url(u), MediaKind::Embed { ref player_url, .. } if player_url == "https://www.youtube-nocookie.com/embed/dQw4w9WgXcQ"), "{u}");
        }
        assert_eq!(classify_url("https://youtube.com/watch?v=short"), MediaKind::None);
    }

    #[test]
    fn preview_fits_mailbox_and_roundtrips() {
        use reaper_core::protocol::Payload;
        let mut p = parse_html("https://v.example/a.mp4", "<head></head>");
        p.thumb = Some(vec![7; MAX_THUMB]);
        assert!(p.validate().is_ok());
        let pl = Payload::LinkPreview { msg_id: [3; 16], preview: p.clone() };
        let bytes = postcard::to_allocvec(&pl).unwrap();
        assert!(bytes.len() < 64 * 1024);
        p.thumb = Some(vec![7; MAX_THUMB + 1]);
        assert!(p.validate().is_err());
    }
}

/// Multi-device: two devices of one account share a session but send on their own chains;
/// every device of the friend opens frames from either, independently.
#[test] fn per_device_chains() {
    use reaper_core::session::{frame_counter, frame_device, DevChains};
    let body = |p: Payload| match p { Payload::Text { body, .. } => body, _ => panic!() };
    let (a0, b0, _, _) = pair();
    // Alice's second device (number 7) and Bob's second device (number 9) start from copies.
    let (mut a0, mut a7, mut b0, mut b9) = (a0.clone(), a0, b0.clone(), b0);
    let (mut ca0, mut ca7, mut cb0, mut cb9) = (DevChains::default(), DevChains::default(), DevChains::default(), DevChains::default());
    let f1 = a0.seal_as(&mut ca0, 0, &text("from a0"), usize::MAX).unwrap();
    let f2 = a7.seal_as(&mut ca7, 7, &text("from a7"), usize::MAX).unwrap();
    let f3 = a7.seal_as(&mut ca7, 7, &text("a7 again"), usize::MAX).unwrap();
    assert_eq!((frame_device(&f1), frame_device(&f2)), (0, 7));
    assert_eq!((frame_counter(&f1), frame_counter(&f2), frame_counter(&f3)), (Some(0), Some(0), Some(1)), "own counters per device");
    // Both of Bob's devices open everything, each on its own.
    for (s, c) in [(&mut b0, &mut cb0), (&mut b9, &mut cb9)] {
        assert_eq!(body(s.open_any(c, &f2).unwrap()), "from a7");
        assert_eq!(body(s.open_any(c, &f1).unwrap()), "from a0");
        assert_eq!(body(s.open_any(c, &f3).unwrap()), "a7 again");
        assert!(s.open_any(c, &f3).is_err(), "no replays");
    }
    // Bob's device 9 answers; both of Alice's devices read it.
    let g = b9.seal_as(&mut cb9, 9, &text("hi from b9"), usize::MAX).unwrap();
    assert_eq!(body(a0.open_any(&mut ca0, &g).unwrap()), "hi from b9");
    assert_eq!(body(a7.open_any(&mut ca7, &g).unwrap()), "hi from b9");
    // Alice's device 7 was away while Bob's device 0 sent 1500 messages to device 0: it still reads the next one.
    for i in 0..1500 { let f = b0.seal_as(&mut cb0, 0, &text(&format!("m{i}")), usize::MAX).unwrap(); a0.open_any(&mut ca0, &f).unwrap(); }
    let late = b0.seal_as(&mut cb0, 0, &text("are you there?"), usize::MAX).unwrap();
    assert_eq!(body(a7.open_any(&mut ca7, &late).unwrap()), "are you there?");
    // A frame claiming another device can't be forged or misread.
    let mut forged = f2.clone(); forged[8] = 8;
    assert!(b0.open_any(&mut cb0, &forged).is_err());
    // Old devices' frames still open with the classic call.
    let legacy = a0.seal(&text("classic")).unwrap();
    assert_eq!(body(b0.open(&legacy).unwrap()), "classic");
}
