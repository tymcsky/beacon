//! End-to-end tests over real iroh endpoints on localhost, with no relays.

use std::time::Duration;

use super::*;
use beacon_core::PublicKey;

mod our_devices;
mod removed_devices;

const WAIT: Duration = Duration::from_secs(20);

/// Logs at the level the app does, so what only runs when logging is on is
/// tested too: a deadlock inside a log line froze every call in 1.3.0.
fn log_like_the_app() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_test_writer()
            .try_init();
    });
}

async fn node(dir: &tempfile::TempDir, name: &str) -> Node {
    log_like_the_app();
    let node = Node::spawn(dir.path().join(format!("{name}.db")), NetMode::LocalOnly)
        .await
        .unwrap();
    node.set_display_name(name).unwrap();
    node
}

/// Waits for the message with `body` in `server`.
async fn recv_body(
    rx: &mut broadcast::Receiver<Event>,
    server: ServerId,
    body: &str,
) -> ChatMessage {
    tokio::time::timeout(WAIT, async {
        loop {
            if let Event::Message(m) = rx.recv().await.unwrap()
                && m.server == server
                && m.body == body
            {
                return m;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {body:?}"))
}

async fn wait_online(rx: &mut broadcast::Receiver<Event>, server: ServerId) {
    tokio::time::timeout(WAIT, async {
        loop {
            if let Event::Peers { server: s, online } = rx.recv().await.unwrap()
                && s == server
                && online > 0
            {
                return;
            }
        }
    })
    .await
    .expect("timed out waiting for a neighbor");
}

fn bodies(node: &Node, server: ServerId) -> Vec<String> {
    node.messages(server, 100)
        .unwrap()
        .into_iter()
        .map(|m| m.body)
        .collect()
}

#[test]
fn ticket_roundtrip() {
    let ticket = Ticket {
        server: Server::create(beacon_core::SecretKey::generate().public(), "squad"),
        peers: vec![EndpointAddr::from(
            beacon_core::SecretKey::generate().public(),
        )],
        expiry: None,
    };
    let text = ticket.to_string();
    assert!(text.starts_with("beacon"));
    let parsed: Ticket = text.parse().unwrap();
    assert_eq!(parsed.server, ticket.server);
    assert_eq!(parsed.peers, ticket.peers);
    assert!("nope".parse::<Ticket>().is_err());
    assert!(parsed.server.owner.is_some());
}

/// Invites from before owners still work, and older versions can read new
/// invites.
#[test]
fn tickets_work_across_versions() {
    #[derive(Serialize, Deserialize)]
    struct Old {
        server: (ServerId, String),
        peers: Vec<EndpointAddr>,
    }
    let encode = |bytes: Vec<u8>| {
        let mut text = data_encoding::BASE32_NOPAD.encode(&bytes);
        text.make_ascii_lowercase();
        format!("beacon{text}")
    };
    let peer = EndpointAddr::from(beacon_core::SecretKey::generate().public());
    let id = ServerId::random();
    let old = Old {
        server: (id, "squad".into()),
        peers: vec![peer.clone()],
    };
    let parsed: Ticket = encode(postcard::to_stdvec(&old).unwrap()).parse().unwrap();
    assert_eq!(parsed.server.id, id);
    assert_eq!(parsed.server.owner, None);
    assert_eq!(parsed.peers, vec![peer.clone()]);

    let new = Ticket {
        server: Server::create(beacon_core::SecretKey::generate().public(), "squad"),
        peers: vec![peer],
        expiry: None,
    };
    let text = new.to_string();
    let bytes = data_encoding::BASE32_NOPAD
        .decode(text["beacon".len()..].to_ascii_uppercase().as_bytes())
        .unwrap();
    let read_by_old: Old = postcard::from_bytes(&bytes).unwrap();
    assert_eq!(read_by_old.server.0, new.server.id);

    // An owner that doesn't match the id is dropped.
    let mut forged = new.clone();
    forged.server.owner.as_mut().unwrap().key = beacon_core::SecretKey::generate().public();
    let parsed: Ticket = forged.to_string().parse().unwrap();
    assert_eq!(parsed.server.owner, None);
}

async fn wait_deleted(rx: &mut broadcast::Receiver<Event>, server: ServerId) -> String {
    tokio::time::timeout(WAIT, async {
        loop {
            if let Event::ServerDeleted { server: s, name } = rx.recv().await.unwrap()
                && s == server
            {
                return name;
            }
        }
    })
    .await
    .expect("timed out waiting for the deletion")
}

#[tokio::test(flavor = "multi_thread")]
async fn owner_deletes_server_for_everyone() {
    let dir = tempfile::tempdir().unwrap();
    let a = node(&dir, "alice").await;
    let server = a.create_server("squad").await.unwrap();
    let ticket = a.ticket(server.id).unwrap().to_string();

    let b = node(&dir, "bob").await;
    let c = node(&dir, "carol").await;
    let mut b_rx = b.subscribe();
    let mut c_rx = c.subscribe();
    let joined = b.join(&ticket).await.unwrap();
    assert!(joined.is_owned_by(&a.id()));
    c.join(&ticket).await.unwrap();
    wait_online(&mut b_rx, server.id).await;
    wait_online(&mut c_rx, server.id).await;
    a.send(server.id, "hi").await.unwrap();
    recv_body(&mut b_rx, server.id, "hi").await;
    recv_body(&mut c_rx, server.id, "hi").await;

    // Only the creator can delete it.
    assert!(b.delete_server(server.id).await.is_err());

    // Carol is offline when it happens.
    c.shutdown().await.unwrap();
    drop(c);

    a.delete_server(server.id).await.unwrap();
    assert!(a.servers().unwrap().is_empty());
    assert_eq!(wait_deleted(&mut b_rx, server.id).await, "squad");
    assert!(b.servers().unwrap().is_empty());
    assert!(b.messages(server.id, 10).is_err());

    // Carol comes back, hears it from Bob, who keeps the deletion.
    let c = node(&dir, "carol").await;
    let mut c_rx = c.subscribe();
    assert_eq!(c.servers().unwrap().len(), 1);
    c.inner.lookup.add_endpoint_info(b.inner.endpoint.addr());
    c.sync_with(server.id, b.id()).await.unwrap();
    assert_eq!(wait_deleted(&mut c_rx, server.id).await, "squad");
    assert!(c.servers().unwrap().is_empty());

    // The old invite no longer works.
    assert!(c.join(&ticket).await.is_err());

    a.shutdown().await.unwrap();
    b.shutdown().await.unwrap();
    c.shutdown().await.unwrap();
}

/// A server made before creators were recorded: its first poster can
/// delete it.
#[tokio::test(flavor = "multi_thread")]
async fn first_poster_deletes_an_old_server() {
    let dir = tempfile::tempdir().unwrap();
    let a = node(&dir, "alice").await;
    let server = Server {
        id: ServerId::random(),
        name: "old squad".into(),
        owner: None,
    };
    a.store(|s| s.add_server(&server)).unwrap();
    a.open_topic(server.id, vec![]).await.unwrap();
    // Nobody can delete it before anyone has posted.
    assert!(!a.can_delete(&server));
    a.send(server.id, "first").await.unwrap();
    assert!(a.can_delete(&server));
    let ticket = a.ticket(server.id).unwrap().to_string();

    let b = node(&dir, "bob").await;
    let c = node(&dir, "carol").await;
    let mut b_rx = b.subscribe();
    let mut c_rx = c.subscribe();
    b.join(&ticket).await.unwrap();
    c.join(&ticket).await.unwrap();
    recv_body(&mut b_rx, server.id, "first").await;
    recv_body(&mut c_rx, server.id, "first").await;
    wait_online(&mut b_rx, server.id).await;
    assert!(!b.can_delete(&server));
    assert!(b.delete_server(server.id).await.is_err());

    c.shutdown().await.unwrap();
    drop(c);

    a.delete_server(server.id).await.unwrap();
    assert!(a.servers().unwrap().is_empty());
    assert_eq!(wait_deleted(&mut b_rx, server.id).await, "old squad");
    assert!(b.servers().unwrap().is_empty());

    // Carol was offline and hears it from Bob.
    let c = node(&dir, "carol").await;
    let mut c_rx = c.subscribe();
    c.inner.lookup.add_endpoint_info(b.inner.endpoint.addr());
    c.sync_with(server.id, b.id()).await.unwrap();
    assert_eq!(wait_deleted(&mut c_rx, server.id).await, "old squad");
    assert!(c.servers().unwrap().is_empty());
    assert!(c.join(&ticket).await.is_err());

    a.shutdown().await.unwrap();
    b.shutdown().await.unwrap();
    c.shutdown().await.unwrap();
}

/// Waits until `node` sees `who` in `server` as joined (or not).
async fn wait_member(node: &Node, server: ServerId, who: PublicKey, joined: bool) {
    tokio::time::timeout(WAIT, async {
        loop {
            let found = node
                .members(server)
                .unwrap()
                .into_iter()
                .any(|m| m.member == who && m.joined == joined);
            if found {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for joined = {joined}"));
}

#[tokio::test(flavor = "multi_thread")]
async fn leaving_reaches_everyone_and_rejoining_wins() {
    let dir = tempfile::tempdir().unwrap();
    let a = node(&dir, "alice").await;
    let server = a.create_server("squad").await.unwrap();
    let ticket = a.ticket(server.id).unwrap().to_string();
    let b = node(&dir, "bob").await;
    let c = node(&dir, "carol").await;
    let mut b_rx = b.subscribe();
    let mut c_rx = c.subscribe();
    b.join(&ticket).await.unwrap();
    c.join(&ticket).await.unwrap();
    wait_online(&mut b_rx, server.id).await;
    wait_online(&mut c_rx, server.id).await;
    for n in [&a, &b, &c] {
        for who in [a.id(), b.id(), c.id()] {
            wait_member(n, server.id, who, true).await;
        }
    }

    // Carol is offline when Bob leaves.
    c.shutdown().await.unwrap();
    drop(c);
    b.leave(server.id).await.unwrap();
    assert!(b.servers().unwrap().is_empty());
    wait_member(&a, server.id, b.id(), false).await;

    // Carol comes back and learns it from Alice.
    let c = node(&dir, "carol").await;
    c.inner.lookup.add_endpoint_info(a.inner.endpoint.addr());
    c.sync_with(server.id, a.id()).await.unwrap();
    wait_member(&c, server.id, b.id(), false).await;

    // Bob rejoins: his newer join wins over his leave everywhere.
    b.join(&a.ticket(server.id).unwrap().to_string())
        .await
        .unwrap();
    wait_member(&a, server.id, b.id(), true).await;
    c.sync_with(server.id, a.id()).await.unwrap();
    wait_member(&c, server.id, b.id(), true).await;

    a.shutdown().await.unwrap();
    b.shutdown().await.unwrap();
    c.shutdown().await.unwrap();
}

#[test]
fn invites_expire_and_the_expiry_cant_be_changed() {
    let key = beacon_core::SecretKey::generate();
    let server = Server::create(key.public(), "squad");
    let mut ticket = Ticket {
        server: server.clone(),
        peers: vec![],
        expiry: Some(beacon_core::InviteExpiry::new(&key, server.id, 1)),
    };
    let parsed: Ticket = ticket.to_string().parse().unwrap();
    assert!(parsed.expired());
    // Invites from the version before expiry still read fine, and that
    // version can read new ones.
    #[derive(Serialize, Deserialize)]
    struct V2 {
        server: (ServerId, String),
        peers: Vec<EndpointAddr>,
        owner: Option<ServerOwner>,
    }
    let decode = |t: &Ticket| {
        let text = t.to_string();
        data_encoding::BASE32_NOPAD
            .decode(text["beacon".len()..].to_ascii_uppercase().as_bytes())
            .unwrap()
    };
    let v2: V2 = postcard::from_bytes(&decode(&ticket)).unwrap();
    assert_eq!(v2.owner, server.owner);
    let mut text = data_encoding::BASE32_NOPAD.encode(&postcard::to_stdvec(&v2).unwrap());
    text.make_ascii_lowercase();
    let old: Ticket = format!("beacon{text}").parse().unwrap();
    assert!(old.expiry.is_none() && !old.expired());
    // Pushing the expiry out breaks the signature.
    ticket.expiry.as_mut().unwrap().expires_at_ms = u64::MAX;
    assert!(ticket.to_string().parse::<Ticket>().is_err());
}

async fn wait_removed(rx: &mut broadcast::Receiver<Event>, server: ServerId) -> bool {
    tokio::time::timeout(WAIT, async {
        loop {
            if let Event::Removed {
                server: s, banned, ..
            } = rx.recv().await.unwrap()
                && s == server
            {
                return banned;
            }
        }
    })
    .await
    .expect("timed out waiting to be removed")
}

fn standing(node: &Node, server: ServerId, who: PublicKey) -> Option<beacon_store::Standing> {
    node.roster(server)
        .unwrap()
        .into_iter()
        .find(|e| e.member == who)
        .map(|e| e.standing)
}

async fn wait_standing(
    node: &Node,
    server: ServerId,
    who: PublicKey,
    want: beacon_store::Standing,
) {
    tokio::time::timeout(WAIT, async {
        while standing(node, server, who) != Some(want) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {want:?}"));
}

#[tokio::test(flavor = "multi_thread")]
async fn kicks_and_bans_hold_across_peers() {
    use beacon_store::Standing;
    let dir = tempfile::tempdir().unwrap();
    let a = node(&dir, "alice").await;
    let server = a.create_server("squad").await.unwrap();
    let ticket = a.ticket(server.id).unwrap().to_string();
    let b = node(&dir, "bob").await;
    let sam = node(&dir, "sam").await;
    let mut b_rx = b.subscribe();
    let mut sam_rx = sam.subscribe();
    b.join(&ticket).await.unwrap();
    sam.join(&ticket).await.unwrap();
    wait_online(&mut b_rx, server.id).await;
    wait_online(&mut sam_rx, server.id).await;
    sam.send(server.id, "hi from sam").await.unwrap();
    recv_body(&mut b_rx, server.id, "hi from sam").await;
    wait_standing(&a, server.id, sam.id(), Standing::Joined).await;

    // Only the creator moderates, and not themselves.
    assert!(
        b.moderate(server.id, sam.id(), ModKind::Kick)
            .await
            .is_err()
    );
    assert!(a.moderate(server.id, a.id(), ModKind::Ban).await.is_err());

    // A kick removes Sam, who can come back with an invite.
    a.moderate(server.id, sam.id(), ModKind::Kick)
        .await
        .unwrap();
    assert!(!wait_removed(&mut sam_rx, server.id).await);
    assert!(sam.servers().unwrap().is_empty());
    wait_standing(&b, server.id, sam.id(), Standing::Kicked).await;
    sam.join(&ticket).await.unwrap();
    wait_standing(&a, server.id, sam.id(), Standing::Joined).await;
    wait_standing(&b, server.id, sam.id(), Standing::Joined).await;

    // A ban removes Sam and hides what Sam wrote.
    a.moderate(server.id, sam.id(), ModKind::Ban).await.unwrap();
    assert!(wait_removed(&mut sam_rx, server.id).await);
    wait_standing(&b, server.id, sam.id(), Standing::Banned).await;
    assert!(!bodies(&b, server.id).contains(&"hi from sam".to_string()));

    // A fresh invite from Bob doesn't get Sam back in: Bob refuses Sam's
    // sync and tells Sam why.
    let from_bob = b.ticket(server.id).unwrap().to_string();
    sam.join(&from_bob).await.unwrap();
    assert!(wait_removed(&mut sam_rx, server.id).await);
    assert!(sam.servers().unwrap().is_empty());

    // Unbanned, Sam can come back.
    a.moderate(server.id, sam.id(), ModKind::Unban)
        .await
        .unwrap();
    wait_standing(&b, server.id, sam.id(), Standing::Left).await;
    sam.join(&b.ticket(server.id).unwrap().to_string())
        .await
        .unwrap();
    wait_standing(&b, server.id, sam.id(), Standing::Joined).await;
    assert!(bodies(&b, server.id).contains(&"hi from sam".to_string()));

    a.shutdown().await.unwrap();
    b.shutdown().await.unwrap();
    sam.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn expired_invites_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let a = node(&dir, "alice").await;
    let server = a.create_server("squad").await.unwrap();
    let b = node(&dir, "bob").await;
    let expired = a
        .ticket_expiring(server.id, Some(Duration::ZERO))
        .unwrap()
        .to_string();
    let err = b.join(&expired).await.unwrap_err().to_string();
    assert!(err.contains("expired"), "{err}");
    assert!(b.servers().unwrap().is_empty());
    let fresh = a
        .ticket_expiring(server.id, Some(Duration::from_secs(3600)))
        .unwrap()
        .to_string();
    b.join(&fresh).await.unwrap();
    a.shutdown().await.unwrap();
    b.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn live_messages_and_catch_up() {
    let dir = tempfile::tempdir().unwrap();
    let a = node(&dir, "alice").await;
    let server = a.create_server("squad").await.unwrap();

    // Alice talks before anyone else is there.
    a.send(server.id, "anyone here?").await.unwrap();
    a.send(server.id, "guess not").await.unwrap();

    // Bob joins from an invite and catches up on history.
    let b = node(&dir, "bob").await;
    let mut b_rx = b.subscribe();
    let mut a_rx = a.subscribe();
    let ticket = a.ticket(server.id).unwrap().to_string();
    let joined = b.join(&ticket).await.unwrap();
    assert_eq!(joined, server);
    recv_body(&mut b_rx, server.id, "guess not").await;
    wait_online(&mut a_rx, server.id).await;

    // Live messages both ways, signed by their authors.
    b.send(server.id, "hey!").await.unwrap();
    let got = recv_body(&mut a_rx, server.id, "hey!").await;
    assert_eq!(got.author, b.id());
    assert_eq!(got.author_name, "bob");
    a.send(server.id, "gg").await.unwrap();
    recv_body(&mut b_rx, server.id, "gg").await;

    assert_eq!(
        bodies(&a, server.id),
        ["anyone here?", "guess not", "hey!", "gg"]
    );
    assert_eq!(bodies(&a, server.id), bodies(&b, server.id));

    // Bob goes offline; Alice keeps talking.
    b.shutdown().await.unwrap();
    drop(b);
    a.send(server.id, "you missed this").await.unwrap();

    // Bob comes back: his history and server list survived, and he syncs
    // the message he missed.
    let b = node(&dir, "bob").await;
    let mut b_rx = b.subscribe();
    assert_eq!(b.servers().unwrap(), vec![server.clone()]);
    assert_eq!(bodies(&b, server.id).len(), 4);
    // In local-only mode there is no address lookup, so give Bob Alice's
    // current address again. With the internet preset, the stored peer id
    // is enough.
    b.join(&a.ticket(server.id).unwrap().to_string())
        .await
        .unwrap();
    recv_body(&mut b_rx, server.id, "you missed this").await;
    assert_eq!(bodies(&a, server.id), bodies(&b, server.id));

    a.shutdown().await.unwrap();
    b.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn identity_backup_restores_on_a_new_device() {
    let dir = tempfile::tempdir().unwrap();
    let a = node(&dir, "alice").await;
    let b = node(&dir, "bob").await;
    let server = a.create_server("squad").await.unwrap();
    let mut a_rx = a.subscribe();
    b.join(&a.ticket(server.id).unwrap().to_string())
        .await
        .unwrap();
    wait_online(&mut a_rx, server.id).await;
    a.send(server.id, "before the reinstall").await.unwrap();
    let backup = a.backup_identity("correct horse").unwrap();
    let alice = a.id();
    a.shutdown().await.unwrap();
    drop(a);

    // A fresh install: a new identity until the backup is restored.
    let fresh = node(&dir, "alice-new-pc").await;
    assert_ne!(fresh.id(), alice);
    assert!(fresh.restore_identity(&backup, "wrong").is_err());
    let restored = fresh.restore_identity(&backup, "correct horse").unwrap();
    assert_eq!(restored.id(), alice);
    fresh.shutdown().await.unwrap();
    drop(fresh);

    // After a restart it is Alice again, in her server, and her history
    // comes back from Bob.
    let a = Node::spawn(dir.path().join("alice-new-pc.db"), NetMode::LocalOnly)
        .await
        .unwrap();
    assert_eq!(a.id(), alice);
    assert_eq!(a.display_name().unwrap(), "alice");
    assert_eq!(a.servers().unwrap(), vec![server.clone()]);
    let mut a_rx = a.subscribe();
    // Local-only mode has no address lookup: point Alice at Bob.
    b.join(&a.ticket(server.id).unwrap().to_string())
        .await
        .unwrap();
    recv_body(&mut a_rx, server.id, "before the reinstall").await;

    a.shutdown().await.unwrap();
    b.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn one_account_on_two_pcs_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let a = node(&dir, "alice").await;
    let b = node(&dir, "bob").await;
    let server = a.create_server("squad").await.unwrap();
    let mut a_rx = a.subscribe();
    b.join(&a.ticket(server.id).unwrap().to_string())
        .await
        .unwrap();
    wait_online(&mut a_rx, server.id).await;
    let alice = a.id();
    assert_eq!(a.endpoint_id(), alice, "an account's first PC is its key");

    // Alice links her laptop with a one-time code from her PC.
    let laptop = node(&dir, "alice-laptop").await;
    let code = a.link_code().await.unwrap().to_string();
    assert!(laptop.link_with("beaconlinkaaaa").await.is_err());
    // Scanned from a QR code, it comes in capitals.
    let scanned = code.to_ascii_uppercase();
    let linked = laptop.link_with(&scanned).await.unwrap();
    assert_eq!(linked.id(), alice);
    // A code works once.
    let other = node(&dir, "someone-else").await;
    assert!(other.link_with(&code).await.is_err());
    other.shutdown().await.unwrap();
    laptop.shutdown().await.unwrap();
    drop(laptop);

    // After a restart the laptop is Alice, on an endpoint of its own, and
    // both are online together.
    let laptop = Node::spawn(dir.path().join("alice-laptop.db"), NetMode::LocalOnly)
        .await
        .unwrap();
    assert_eq!(laptop.id(), alice);
    assert_ne!(laptop.endpoint_id(), a.endpoint_id());
    assert_eq!(laptop.display_name().unwrap(), "alice");
    assert_eq!(laptop.servers().unwrap(), vec![server.clone()]);
    let mut l_rx = laptop.subscribe();
    let mut b_rx = b.subscribe();
    // Local-only mode has no address lookup: show Bob where the laptop is.
    b.join(&laptop.ticket(server.id).unwrap().to_string())
        .await
        .unwrap();
    wait_online(&mut l_rx, server.id).await;

    // Bob learns the laptop speaks for Alice, and what she writes from it
    // is hers.
    wait_until("bob to learn alice's laptop", || {
        b.account_of(&laptop.endpoint_id()) == alice
    })
    .await;
    assert_eq!(b.endpoints_of(&alice), vec![alice, laptop.endpoint_id()]);
    laptop.send(server.id, "from my laptop").await.unwrap();
    let got = recv_body(&mut b_rx, server.id, "from my laptop").await;
    assert_eq!(got.author, alice);
    recv_body(&mut a_rx, server.id, "from my laptop").await;

    // Bob's direct message reaches both of Alice's PCs.
    let dm = b.open_dm(alice).unwrap();
    b.send(dm.id, "on which pc are you").await.unwrap();
    recv_body(&mut a_rx, dm.id, "on which pc are you").await;
    recv_body(&mut l_rx, dm.id, "on which pc are you").await;
    // And her answer from the laptop is from Alice.
    laptop.send(dm.id, "both").await.unwrap();
    let got = recv_body(&mut b_rx, dm.id, "both").await;
    assert_eq!(got.author, alice);
    // Her own PCs keep each other's copy of the conversation up to date.
    recv_body(&mut a_rx, dm.id, "both").await;

    // A call with Alice on her laptop: Bob reaches the PC that's in it,
    // and sees Alice.
    let l_call = laptop
        .join_call(server.id, Arc::new(Collect::default()))
        .await
        .unwrap();
    wait_until("bob to see alice in the call", || {
        b.call_presence(server.id).iter().any(|p| p.id == alice)
    })
    .await;
    let b_call = b
        .join_call(server.id, Arc::new(Collect::default()))
        .await
        .unwrap();
    wait_until("call link", || {
        b_call.peers().len() == 1 && l_call.peers().len() == 1
    })
    .await;
    assert_eq!(b_call.peers()[0].0.id, alice);
    assert_eq!(l_call.peers()[0].0.id, b.id());
    drop((b_call, l_call));

    // With Bob offline, what Alice writes on one PC still reaches the
    // other.
    b.shutdown().await.unwrap();
    laptop.send(dm.id, "bob's away").await.unwrap();
    recv_body(&mut a_rx, dm.id, "bob's away").await;

    // With Alice's first PC off, Bob still reaches the laptop quickly.
    a.shutdown().await.unwrap();
    let b = Node::spawn(dir.path().join("bob.db"), NetMode::LocalOnly)
        .await
        .unwrap();
    let mut b_rx = b.subscribe();
    b.join(&laptop.ticket(server.id).unwrap().to_string())
        .await
        .unwrap();
    wait_online(&mut b_rx, server.id).await;
    // Known, but nobody answers there.
    let gone = iroh::EndpointAddr::new(alice).with_ip_addr("127.0.0.1:9".parse().unwrap());
    b.inner.lookup.add_endpoint_info(gone);
    let _l_call = laptop
        .join_call(server.id, Arc::new(Collect::default()))
        .await
        .unwrap();
    let b_call = b
        .join_call(server.id, Arc::new(Collect::default()))
        .await
        .unwrap();
    let start = std::time::Instant::now();
    wait_until("the call link", || b_call.peers().len() == 1).await;
    let took = start.elapsed();
    println!("linked in {took:?}");
    assert!(took < Duration::from_millis(2500), "took {took:?}");

    b.shutdown().await.unwrap();
    laptop.shutdown().await.unwrap();
}

/// Collects received media for call tests.
#[derive(Default)]
struct Collect {
    audio: Mutex<Vec<(PublicKey, u32, Vec<u8>)>>,
    video: Mutex<Vec<(PublicKey, VideoFrame)>>,
    screen_audio: Mutex<Vec<(PublicKey, u32)>>,
    notify: tokio::sync::Notify,
}

impl MediaSink for Collect {
    fn audio(&self, from: PublicKey, seq: u32, packet: &[u8]) {
        self.audio
            .lock()
            .unwrap()
            .push((from, seq, packet.to_vec()));
        self.notify.notify_waiters();
    }
    fn video(&self, from: PublicKey, frame: VideoFrame) {
        self.video.lock().unwrap().push((from, frame));
        self.notify.notify_waiters();
    }
    fn screen_audio(&self, from: PublicKey, seq: u32, _packet: &[u8]) {
        self.screen_audio.lock().unwrap().push((from, seq));
    }
}

async fn wait_call_event(
    rx: &mut broadcast::Receiver<Event>,
    what: &str,
    mut pred: impl FnMut(&CallEvent) -> bool,
) -> CallEvent {
    tokio::time::timeout(WAIT, async {
        loop {
            if let Event::Call(e) = rx.recv().await.unwrap()
                && pred(&e)
            {
                return e;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

async fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    tokio::time::timeout(WAIT, async {
        while !f() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

fn video(track: Track, keyframe: bool, ts: u64) -> VideoFrame {
    VideoFrame {
        track,
        rendition: Rendition::Full,
        keyframe,
        layer: 0,
        timestamp_us: ts,
        data: Bytes::from(vec![if keyframe { 0xAA } else { 0xBB }; 30_000]),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn call_audio_video_and_presence() {
    let dir = tempfile::tempdir().unwrap();
    let a = node(&dir, "alice").await;
    let b = node(&dir, "bob").await;
    let server = a.create_server("squad").await.unwrap();
    let mut a_rx = a.subscribe();
    let mut b_rx = b.subscribe();
    b.join(&a.ticket(server.id).unwrap().to_string())
        .await
        .unwrap();
    wait_online(&mut a_rx, server.id).await;

    // Alice starts the call; Bob sees her in it before joining.
    let a_sink = Arc::new(Collect::default());
    let a_call = a.join_call(server.id, a_sink.clone()).await.unwrap();
    wait_call_event(&mut b_rx, "alice's presence", |e| {
        matches!(e, CallEvent::Presence { peers, .. } if peers.iter().any(|p| p.name == "alice"))
    })
    .await;
    assert_eq!(b.call_presence(server.id).len(), 1);

    // Bob joins: one connection between them, whoever dials.
    let b_sink = Arc::new(Collect::default());
    let b_call = b.join_call(server.id, b_sink.clone()).await.unwrap();
    wait_call_event(
        &mut a_rx,
        "bob joining",
        |e| matches!(e, CallEvent::PeerJoined { name, .. } if name == "bob"),
    )
    .await;
    wait_until("bob's link", || b_call.peers().len() == 1).await;
    assert_eq!(b_call.peers()[0].0.name, "alice");
    assert_eq!(b.call_presence(server.id).len(), 2);

    // Voice: datagrams both ways.
    wait_until("audio a->b", || {
        b_call.send_audio(0, b"x");
        a_call.send_audio(7, b"opus!");
        !b_sink.audio.lock().unwrap().is_empty() && !a_sink.audio.lock().unwrap().is_empty()
    })
    .await;
    let (from, seq, data) = b_sink.audio.lock().unwrap()[0].clone();
    assert_eq!((from, seq, data.as_slice()), (a.id(), 7, &b"opus!"[..]));

    // Video: Alice turns on her camera. Bob auto-watches it, so Alice's
    // encoder gets a bitrate and a keyframe request.
    a_call.set_state(MediaState {
        camera: Some(TrackInfo {
            codec: "vp8".into(),
            width: 640,
            height: 360,
        }),
        ..Default::default()
    });
    wait_call_event(
        &mut b_rx,
        "alice's camera state",
        |e| matches!(e, CallEvent::PeerState { state, .. } if state.camera.is_some()),
    )
    .await;
    wait_call_event(
        &mut a_rx,
        "bitrate for the camera",
        |e| matches!(e, CallEvent::Bitrate { track: Track::Camera, rendition: Rendition::Full, bps } if *bps > 0),
    )
    .await;
    // A delta before any keyframe is not sent; then a keyframe and deltas
    // arrive in order.
    a_call.send_video(video(Track::Camera, false, 1));
    a_call.send_video(video(Track::Camera, true, 2));
    for ts in 3..10 {
        a_call.send_video(video(Track::Camera, false, ts));
    }
    wait_until("video frames", || b_sink.video.lock().unwrap().len() == 8).await;
    let frames = b_sink.video.lock().unwrap().clone();
    assert!(frames[0].1.keyframe);
    let stamps: Vec<_> = frames.iter().map(|(_, f)| f.timestamp_us).collect();
    assert_eq!(stamps, (2..10).collect::<Vec<_>>());
    assert_eq!(frames[0].1.data.len(), 30_000);

    // Bob's link to Alice is measured: direct on localhost, with the video
    // he just got counted.
    let alice = a.id();
    wait_call_event(&mut b_rx, "link quality", |e| {
        matches!(e, CallEvent::PeerQuality { peer, quality }
            if *peer == alice && !quality.relayed && quality.recv_kbps > 0 && quality.camera_fps > 0.0)
    })
    .await;
    let (peer, quality) = b_call.quality().remove(0);
    assert_eq!(peer, alice);
    assert_eq!(quality.grade, Grade::Good);

    // Bob stops watching: Alice's encoder is told to pause.
    b_call.set_watch(a.id(), Track::Camera, false);
    wait_call_event(&mut a_rx, "camera paused", |e| {
        matches!(
            e,
            CallEvent::Bitrate {
                track: Track::Camera,
                rendition: Rendition::Full,
                bps: 0
            }
        )
    })
    .await;

    // Screen audio goes only to people watching the screen. Before Alice
    // shares, nothing is delivered.
    a_call.send_screen_audio(1, b"game");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(b_sink.screen_audio.lock().unwrap().is_empty());
    a_call.set_state(MediaState {
        screen: Some(TrackInfo {
            codec: "vp8".into(),
            width: 1280,
            height: 720,
        }),
        ..Default::default()
    });
    wait_call_event(
        &mut a_rx,
        "bitrate for the screen",
        |e| matches!(e, CallEvent::Bitrate { track: Track::Screen, rendition: Rendition::Full, bps } if *bps > 0),
    )
    .await;
    wait_until("screen audio a->b", || {
        a_call.send_screen_audio(2, b"game");
        !b_sink.screen_audio.lock().unwrap().is_empty()
    })
    .await;
    assert_eq!(b_sink.screen_audio.lock().unwrap()[0], (a.id(), 2));
    assert!(
        b_sink
            .audio
            .lock()
            .unwrap()
            .iter()
            .all(|(_, _, d)| d != b"game")
    );
    b_call.set_watch(a.id(), Track::Screen, false);
    wait_call_event(&mut a_rx, "screen paused", |e| {
        matches!(
            e,
            CallEvent::Bitrate {
                track: Track::Screen,
                rendition: Rendition::Full,
                bps: 0
            }
        )
    })
    .await;
    // Let anything already on the way land first.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let before = b_sink.screen_audio.lock().unwrap().len();
    for seq in 3..10 {
        a_call.send_screen_audio(seq, b"game");
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(b_sink.screen_audio.lock().unwrap().len(), before);

    // Bob leaves: Alice sees him go.
    b.leave_call();
    wait_call_event(&mut a_rx, "bob leaving", |e| {
        matches!(e, CallEvent::PeerLeft { .. })
    })
    .await;
    wait_until("bob out of presence", || {
        a.call_presence(server.id).len() == 1
    })
    .await;

    a.shutdown().await.unwrap();
    b.shutdown().await.unwrap();
}

/// A friend whose app crashed and restarted gets back into the call, though
/// our connection to the crashed app still looks alive.
#[tokio::test(flavor = "multi_thread")]
async fn restarted_caller_gets_back_in() {
    let dir = tempfile::tempdir().unwrap();
    let (x, y) = (node(&dir, "x").await, node(&dir, "y").await);
    // The one with the higher id isn't the one that normally dials.
    let (stays, crashes) = if x.id() < y.id() { (x, y) } else { (y, x) };
    let server = stays.create_server("squad").await.unwrap();
    let mut rx = stays.subscribe();
    crashes
        .join(&stays.ticket(server.id).unwrap().to_string())
        .await
        .unwrap();
    wait_online(&mut rx, server.id).await;
    let sink = Arc::new(Collect::default());
    let call = stays.join_call(server.id, sink.clone()).await.unwrap();
    let crashed = crashes
        .join_call(server.id, Arc::new(Collect::default()))
        .await
        .unwrap();
    wait_until("the link", || {
        call.peers().len() == 1 && crashed.peers().len() == 1
    })
    .await;
    tokio::time::sleep(Duration::from_secs(6)).await;

    // Forgets its link without closing it, like a crash.
    crashed.forget_links();
    assert_eq!(call.peers().len(), 1, "nobody told the other side");
    wait_until("the new link", || crashed.peers().len() == 1).await;
    wait_until("voice over the new link", || {
        crashed.send_audio(7, b"back!");
        !sink.audio.lock().unwrap().is_empty()
    })
    .await;

    stays.shutdown().await.unwrap();
    crashes.shutdown().await.unwrap();
}

/// Someone connected to us in the call shows in the list of who's in it,
/// even when their announcements stop reaching us. The call view used to
/// show a friend the list said wasn't there.
#[tokio::test(flavor = "multi_thread")]
async fn linked_caller_counts_as_present() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (node(&dir, "a").await, node(&dir, "b").await);
    let server = a.create_server("squad").await.unwrap();
    let mut rx = a.subscribe();
    b.join(&a.ticket(server.id).unwrap().to_string())
        .await
        .unwrap();
    wait_online(&mut rx, server.id).await;
    let a_call = a
        .join_call(server.id, Arc::new(Collect::default()))
        .await
        .unwrap();
    let b_call = b
        .join_call(server.id, Arc::new(Collect::default()))
        .await
        .unwrap();
    wait_until("the link", || {
        a_call.peers().len() == 1 && b_call.peers().len() == 1
    })
    .await;

    // B's announcements are lost on the way, as when gossip drops them.
    a.inner.presence.lock().unwrap().remove(&server.id);
    let shown: Vec<_> = a.call_presence(server.id).iter().map(|p| p.id).collect();
    assert_eq!(shown, vec![a.id(), b.id()]);

    // Once the link is gone, nothing keeps B in the list.
    b.leave_call();
    wait_until("b out of the list", || {
        a.call_presence(server.id).len() == 1
    })
    .await;

    a.shutdown().await.unwrap();
    b.shutdown().await.unwrap();
}

/// A camera turned on after minutes of only voice shows at once. Congestion
/// control used to take the little that voice needs for all the link can
/// carry, and then paced the video out at that.
#[tokio::test(flavor = "multi_thread")]
async fn video_starts_fast_after_only_voice() {
    let dir = tempfile::tempdir().unwrap();
    let a = node(&dir, "alice").await;
    let b = node(&dir, "bob").await;
    let server = a.create_server("squad").await.unwrap();
    let mut rx = a.subscribe();
    b.join(&a.ticket(server.id).unwrap().to_string())
        .await
        .unwrap();
    wait_online(&mut rx, server.id).await;
    let sink = Arc::new(Collect::default());
    let call = a
        .join_call(server.id, Arc::new(Collect::default()))
        .await
        .unwrap();
    let b_call = b.join_call(server.id, sink.clone()).await.unwrap();
    wait_until("the link", || {
        call.peers().len() == 1 && b_call.peers().len() == 1
    })
    .await;
    for seq in 0..400 {
        call.send_audio(seq, &[0; 160]);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    call.set_state(MediaState {
        camera: Some(TrackInfo {
            codec: "vp8".into(),
            width: 1280,
            height: 720,
        }),
        ..Default::default()
    });
    // 1.5 Mbps at 30 fps, with a keyframe when one is asked for.
    let mut tick = tokio::time::interval(Duration::from_millis(33));
    for ts in 0..90u64 {
        tick.tick().await;
        call.send_video(VideoFrame {
            data: Bytes::from(vec![0; if ts % 15 == 3 { 30_000 } else { 6000 }]),
            ..video(Track::Camera, ts % 15 == 3, ts)
        });
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let got = sink.video.lock().unwrap().len();
    println!("{got} of 90 frames arrived");
    assert!(got > 80, "only {got} of 90 frames arrived");
    a.shutdown().await.unwrap();
    b.shutdown().await.unwrap();
}

/// Three in a call: who shows a camera small gets the small encoding, who
/// shows it large the full one, and who shows nothing no video, though a
/// screen's sound still comes.
#[tokio::test(flavor = "multi_thread")]
async fn watchers_get_the_size_they_show() {
    let dir = tempfile::tempdir().unwrap();
    let a = node(&dir, "alice").await;
    let b = node(&dir, "bob").await;
    let c = node(&dir, "carol").await;
    let server = a.create_server("squad").await.unwrap();
    let mut rx = a.subscribe();
    let ticket = a.ticket(server.id).unwrap().to_string();
    b.join(&ticket).await.unwrap();
    c.join(&ticket).await.unwrap();
    wait_online(&mut rx, server.id).await;
    let (b_sink, c_sink) = (Arc::new(Collect::default()), Arc::new(Collect::default()));
    let call = a
        .join_call(server.id, Arc::new(Collect::default()))
        .await
        .unwrap();
    let b_call = b.join_call(server.id, b_sink.clone()).await.unwrap();
    let c_call = c.join_call(server.id, c_sink.clone()).await.unwrap();
    wait_until("both links", || {
        call.peers().len() == 2 && b_call.peers().len() == 2 && c_call.peers().len() == 2
    })
    .await;
    // Said before the track exists: it must hold from its first frame on.
    for track in Track::ALL {
        b_call.set_video_size(a.id(), track, 720);
        c_call.set_video_size(a.id(), track, 200);
    }
    for track in Track::ALL {
        call.set_low_rendition(
            track,
            Some(LowRendition {
                height: 360,
                max_bps: 400_000,
            }),
        );
    }
    let info = Some(TrackInfo {
        codec: "vp8".into(),
        width: 1280,
        height: 720,
    });
    call.set_state(MediaState {
        camera: info.clone(),
        screen: info,
        ..Default::default()
    });
    let send = |ts: u64| {
        for track in Track::ALL {
            for (rendition, size) in [(Rendition::Full, 3000), (Rendition::Low, 500)] {
                call.send_video(VideoFrame {
                    rendition,
                    data: Bytes::from(vec![0; size]),
                    ..video(track, ts.is_multiple_of(10), ts)
                });
            }
        }
    };
    let sizes = |sink: &Collect| -> Vec<usize> {
        let v = sink.video.lock().unwrap();
        v.iter().map(|(_, f)| f.data.len()).collect()
    };
    for ts in 0..60 {
        send(ts);
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    wait_until("video", || {
        sizes(&b_sink).len() > 20 && sizes(&c_sink).len() > 20
    })
    .await;
    assert!(sizes(&b_sink).iter().all(|s| *s == 3000));
    assert!(sizes(&c_sink).iter().all(|s| *s == 500));

    // Carol minimizes the window.
    for track in Track::ALL {
        c_call.set_video_size(a.id(), track, 0);
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let shown = sizes(&c_sink).len();
    for ts in 60..80 {
        send(ts);
        call.send_screen_audio(ts as u32, b"game");
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(sizes(&c_sink).len(), shown, "video while hidden");
    assert!(!c_sink.screen_audio.lock().unwrap().is_empty());

    // And opens it again, large: the full one, from a keyframe.
    c_call.set_video_size(a.id(), Track::Camera, 700);
    let mut ts = 80;
    wait_until("the full camera", || {
        send(ts);
        ts += 1;
        sizes(&c_sink)[shown..].contains(&3000)
    })
    .await;
    assert!(c_sink.video.lock().unwrap()[shown].1.keyframe);

    for n in [a, b, c] {
        n.shutdown().await.unwrap();
    }
}

/// Waits for the next message in `server` from `author`.
async fn recv_from(
    rx: &mut broadcast::Receiver<Event>,
    server: ServerId,
    author: PublicKey,
) -> ChatMessage {
    tokio::time::timeout(WAIT, async {
        loop {
            if let Event::Message(m) = rx.recv().await.unwrap()
                && m.server == server
                && m.author == author
            {
                return m;
            }
        }
    })
    .await
    .expect("timed out waiting for a message")
}

/// Deterministic bytes that don't compress, standing in for a video.
fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn media_travels_peer_to_peer_and_spreads() {
    let dir = tempfile::tempdir().unwrap();
    let a = node(&dir, "alice").await;
    let server = a.create_server("squad").await.unwrap();
    let b = node(&dir, "bob").await;
    let (mut a_rx, mut b_rx) = (a.subscribe(), b.subscribe());
    b.join(&a.ticket(server.id).unwrap().to_string())
        .await
        .unwrap();
    wait_online(&mut a_rx, server.id).await;
    wait_online(&mut b_rx, server.id).await;

    // Alice shares a "video" with a thumbnail. Only hashes go in the message.
    let video = noise(3 * 1024 * 1024 + 123, 1);
    let thumb = noise(20_000, 2);
    let (vh, vsize) = a.add_media(server.id, video.clone().into()).await.unwrap();
    let (th, tsize) = a.add_media(server.id, thumb.clone().into()).await.unwrap();
    let attachment = beacon_core::Attachment {
        hash: vh,
        size: vsize,
        name: "clutch.mp4".into(),
        mime: "video/mp4".into(),
        width: 1280,
        height: 720,
        duration_ms: 12_000,
        thumbnail: Some(beacon_core::Thumbnail {
            hash: th,
            size: tsize,
            mime: "image/jpeg".into(),
            width: 480,
            height: 270,
        }),
    };
    let sent = a
        .send_with_media(server.id, "watch this", vec![attachment.clone()], &[])
        .await
        .unwrap();
    assert!(
        sent.to_bytes().len() < 1024,
        "media must not ride in gossip"
    );

    let got = recv_body(&mut b_rx, server.id, "watch this").await;
    assert_eq!(got.attachments, vec![attachment]);
    assert_eq!(b.media_size(vh).await.unwrap(), None);
    b.fetch_media(server.id, th, tsize, Some(got.author))
        .await
        .unwrap();
    assert_eq!(b.read_media(th, (0, u64::MAX)).await.unwrap().1, thumb);
    // Two fetches of the same video at once share one transfer.
    let (r1, r2) = tokio::join!(
        b.fetch_media(server.id, vh, vsize, Some(got.author)),
        b.fetch_media(server.id, vh, vsize, Some(got.author)),
    );
    r1.unwrap();
    r2.unwrap();
    let (size, part) = b.read_media(vh, (1000, 2000)).await.unwrap();
    assert_eq!(size, vsize);
    assert_eq!(part, video[1000..2000]);

    // Alice leaves. Carol joins through Bob and still gets the video, from
    // Bob, because everyone who fetched media also serves it.
    a.shutdown().await.unwrap();
    let c = node(&dir, "carol").await;
    let mut c_rx = c.subscribe();
    c.join(&b.ticket(server.id).unwrap().to_string())
        .await
        .unwrap();
    let got = recv_body(&mut c_rx, server.id, "watch this").await;
    c.fetch_media(server.id, vh, vsize, Some(got.author))
        .await
        .unwrap();
    assert_eq!(c.read_media(vh, (0, u64::MAX)).await.unwrap().1, video);

    // Unknown media that nobody has fails instead of hanging.
    let missing = beacon_core::BlobHash([3; 32]);
    assert!(c.fetch_media(server.id, missing, 10, None).await.is_err());

    b.shutdown().await.unwrap();
    c.shutdown().await.unwrap();
}

/// Serves a page with OpenGraph tags and its image on localhost.
async fn preview_site() -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req.split_whitespace().nth(1).unwrap_or("/").to_string();
                let (mime, body): (&str, Vec<u8>) = match path.as_str() {
                    "/patch" => (
                        "text/html; charset=utf-8",
                        br#"<html><head><title>x</title>
                        <meta property="og:title" content="Patch 1.2 is out">
                        <meta property="og:description" content="New map &amp; balance changes">
                        <meta property="og:site_name" content="Game News">
                        <meta property="og:image" content="/hero.gif">
                        <meta name="twitter:card" content="summary_large_image">
                        </head><body>hi</body></html>"#
                            .to_vec(),
                    ),
                    "/hero.gif" | "/dance.gif" => {
                        let mut gif = b"GIF89a\x40\x01\xf0\x00".to_vec();
                        gif.extend(noise(5000, 9));
                        ("image/gif", gif)
                    }
                    _ => ("text/plain", b"nope".to_vec()),
                };
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(&body).await;
            });
        }
    });
    format!("http://{addr}")
}

#[tokio::test(flavor = "multi_thread")]
async fn link_previews_travel_with_the_message() {
    let site = preview_site().await;
    let dir = tempfile::tempdir().unwrap();
    let a = node(&dir, "alice").await;
    let server = a.create_server("squad").await.unwrap();
    let b = node(&dir, "bob").await;
    let (mut a_rx, mut b_rx) = (a.subscribe(), b.subscribe());
    b.join(&a.ticket(server.id).unwrap().to_string())
        .await
        .unwrap();
    wait_online(&mut a_rx, server.id).await;

    let page = format!("{site}/patch");
    let gif = format!("{site}/dance.gif");
    let p = a.link_preview(server.id, &page).await.unwrap();
    assert_eq!(p.title, "Patch 1.2 is out");
    assert_eq!(p.description, "New map & balance changes");
    assert_eq!(p.site_name, "Game News");
    assert!(p.large_image && !p.direct);
    let img = p.image.clone().unwrap();
    assert_eq!(
        (img.mime.as_str(), img.width, img.height),
        ("image/gif", 320, 240)
    );
    // A link straight to a GIF previews as the GIF itself.
    let g = a.link_preview(server.id, &gif).await.unwrap();
    assert!(g.direct);
    assert!(
        a.link_preview(server.id, &format!("{site}/other"))
            .await
            .is_err()
    );

    a.send_with_media(
        server.id,
        &format!("{page} and {gif}"),
        vec![],
        &[page.clone(), gif.clone()],
    )
    .await
    .unwrap();
    let got = recv_from(&mut b_rx, server.id, a.id()).await;
    assert_eq!(got.previews, vec![p, g]);
    // Bob gets the preview image from Alice, without visiting the site.
    b.fetch_media(server.id, img.hash, img.size, Some(a.id()))
        .await
        .unwrap();
    assert!(b.media_size(img.hash).await.unwrap().is_some());

    a.shutdown().await.unwrap();
    b.shutdown().await.unwrap();
}

async fn wait_avatar(
    rx: &mut broadcast::Receiver<Event>,
    who: PublicKey,
) -> Option<beacon_core::BlobHash> {
    tokio::time::timeout(WAIT, async {
        loop {
            if let Event::Avatar { peer, photo } = rx.recv().await.unwrap()
                && peer == who
            {
                return photo;
            }
        }
    })
    .await
    .expect("timed out waiting for a profile photo")
}

fn test_png(w: u32, h: u32) -> Vec<u8> {
    use image::ImageEncoder;
    let img = image::RgbImage::from_fn(w, h, |x, y| image::Rgb([x as u8, y as u8, 120]));
    let mut out = Vec::new();
    image::codecs::png::PngEncoder::new(&mut out)
        .write_image(img.as_raw(), w, h, image::ExtendedColorType::Rgb8)
        .unwrap();
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn profile_photos_are_checked_and_reencoded() {
    let dir = tempfile::tempdir().unwrap();
    let a = node(&dir, "alice").await;
    let server = a.create_server("squad").await.unwrap();
    let mine = a.set_avatar(test_png(800, 500).into()).await.unwrap();
    assert_eq!(a.my_avatar().unwrap(), Some(mine));

    // Bob joins later and still gets it, as his own re-encoded copy.
    let b = node(&dir, "bob").await;
    let mut b_rx = b.subscribe();
    b.join(&a.ticket(server.id).unwrap().to_string())
        .await
        .unwrap();
    let got = wait_avatar(&mut b_rx, a.id()).await.expect("a photo");
    let (_, bytes) = b.read_media(got, (0, u64::MAX)).await.unwrap();
    let img = image::load_from_memory_with_format(&bytes, image::ImageFormat::Jpeg).unwrap();
    assert_eq!(
        (img.width(), img.height()),
        (avatar::AVATAR_PX, avatar::AVATAR_PX)
    );
    assert!(b.avatars().unwrap().contains(&(a.id(), got)));

    // A forged profile (someone else's key, Alice's name on it) is ignored.
    let mut forged = beacon_core::Profile::new(
        &beacon_core::SecretKey::generate(),
        None,
        beacon_core::now_ms() + 10_000,
    )
    .unwrap();
    forged.peer = a.id();
    b.on_profile(server.id, &forged.to_bytes());
    assert!(b.avatars().unwrap().contains(&(a.id(), got)));

    // Removing it reaches Bob too.
    a.clear_avatar().await.unwrap();
    assert_eq!(wait_avatar(&mut b_rx, a.id()).await, None);
    assert!(b.avatars().unwrap().is_empty());

    // Carol's version skips the checks and shares a PNG as her photo:
    // Bob refuses it and never shows it.
    let c = node(&dir, "carol").await;
    c.join(&a.ticket(server.id).unwrap().to_string())
        .await
        .unwrap();
    let raw = Bytes::from(test_png(64, 64));
    let (h, size) = c.add_media(server.id, raw).await.unwrap();
    c.publish_profile(Some(beacon_core::AvatarRef { hash: h, size }))
        .await
        .unwrap();
    wait_until("Bob refuses Carol's photo", || {
        b.store(|s| s.profile(&c.id()))
            .unwrap()
            .is_some_and(|p| p.bad)
    })
    .await;
    assert!(b.avatars().unwrap().is_empty());

    a.shutdown().await.unwrap();
    b.shutdown().await.unwrap();
    c.shutdown().await.unwrap();
}

async fn wait_delivered(rx: &mut broadcast::Receiver<Event>, dm: ServerId) {
    tokio::time::timeout(WAIT, async {
        loop {
            if let Event::DmDelivered { dm: d } = rx.recv().await.unwrap()
                && d == dm
            {
                return;
            }
        }
    })
    .await
    .expect("timed out waiting for delivery");
}

#[tokio::test(flavor = "multi_thread")]
async fn direct_messages_reach_only_the_two_and_wait_for_offline_friends() {
    let dir = tempfile::tempdir().unwrap();
    let a = node(&dir, "alice").await;
    let b = node(&dir, "bob").await;
    let server = a.create_server("squad").await.unwrap();
    let mut a_rx = a.subscribe();
    let mut b_rx = b.subscribe();
    b.join(&a.ticket(server.id).unwrap().to_string())
        .await
        .unwrap();
    wait_online(&mut a_rx, server.id).await;
    wait_until("bob to see alice in the server", || {
        b.store(|s| s.shares_server(&a.id())).unwrap()
    })
    .await;

    // Bob writes to Alice; it reaches her and is marked delivered.
    let dm = b.open_dm(a.id()).unwrap();
    assert_eq!(dm.id, beacon_core::dm_id(&a.id(), &b.id()));
    assert!(!b.servers().unwrap().iter().any(|s| s.id == dm.id));
    b.send(dm.id, "psst").await.unwrap();
    let got = recv_body(&mut a_rx, dm.id, "psst").await;
    assert_eq!(got.author, b.id());
    wait_delivered(&mut b_rx, dm.id).await;
    let theirs = a.dms().unwrap();
    assert_eq!(theirs.len(), 1);
    assert_eq!(theirs[0].peer, b.id());
    assert_eq!(a.peer_name(&b.id()), "bob");

    // Alice answers.
    a.send(dm.id, "what").await.unwrap();
    recv_body(&mut b_rx, dm.id, "what").await;
    assert_eq!(bodies(&a, dm.id), ["psst", "what"]);
    assert_eq!(bodies(&a, dm.id), bodies(&b, dm.id));

    // A stranger, in no server with Alice, can't start a conversation...
    let c = node(&dir, "carol").await;
    assert!(c.open_dm(a.id()).is_err());
    c.inner.lookup.add_endpoint_info(a.inner.endpoint.addr());
    let (cd, _) = c.store(|s| s.open_dm(a.id())).unwrap();
    c.send(cd.id, "hi, I'm totally bob").await.unwrap();
    assert!(c.dm_sync(cd.id).await.is_err());
    assert_eq!(a.dms().unwrap().len(), 1);
    // ...nor read Alice and Bob's over the server sync protocol, though
    // anyone can work out its id.
    let _ = c.sync_with(dm.id, a.id()).await;
    assert!(c.messages(dm.id, 10).is_err());
    // ...nor slip it in as a server.
    let fake = Ticket {
        server: Server {
            id: dm.id,
            name: "gotcha".into(),
            owner: None,
        },
        peers: vec![c.inner.endpoint.addr()],
        expiry: None,
    };
    assert!(a.join(&fake.to_string()).await.is_err());
    c.shutdown().await.unwrap();

    // Alice goes offline. Bob's message waits, undelivered.
    a.shutdown().await.unwrap();
    drop(a);
    b.send(dm.id, "you there?").await.unwrap();
    let before = b.dm(dm.id).unwrap().unwrap().delivered_ms;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(b.dm(dm.id).unwrap().unwrap().delivered_ms, before);

    // She comes back: once they see each other, it arrives.
    let a = node(&dir, "alice").await;
    let mut a_rx = a.subscribe();
    let mut b_rx = b.subscribe();
    a.join(&b.ticket(server.id).unwrap().to_string())
        .await
        .unwrap();
    recv_body(&mut a_rx, dm.id, "you there?").await;
    wait_delivered(&mut b_rx, dm.id).await;
    assert_eq!(bodies(&a, dm.id), bodies(&b, dm.id));

    a.shutdown().await.unwrap();
    b.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn first_messages_are_a_request_until_allowed_or_declined() {
    let dir = tempfile::tempdir().unwrap();
    let a = node(&dir, "alice").await;
    let b = node(&dir, "bob").await;
    let server = a.create_server("squad").await.unwrap();
    let mut a_rx = a.subscribe();
    let mut b_rx = b.subscribe();
    b.join(&a.ticket(server.id).unwrap().to_string())
        .await
        .unwrap();
    wait_online(&mut a_rx, server.id).await;
    wait_until("bob to see alice in the server", || {
        b.store(|s| s.shares_server(&a.id())).unwrap()
    })
    .await;

    // Bob writes first: for Alice it's a request, for Bob it isn't.
    let dm = b.open_dm(a.id()).unwrap();
    b.send(dm.id, "hi alice").await.unwrap();
    recv_body(&mut a_rx, dm.id, "hi alice").await;
    assert!(a.is_dm_request(dm.id));
    assert!(!b.is_dm_request(dm.id));

    // Alice allows it; her answer reaches Bob without him allowing anything.
    a.allow_dm(&b.id()).unwrap();
    assert!(!a.is_dm_request(dm.id));
    a.send(dm.id, "hey bob").await.unwrap();
    recv_body(&mut b_rx, dm.id, "hey bob").await;

    // Carol writes to Alice, who declines: the conversation is gone, and
    // nothing more comes from Carol.
    let c = node(&dir, "carol").await;
    let mut c_rx = c.subscribe();
    c.join(&a.ticket(server.id).unwrap().to_string())
        .await
        .unwrap();
    wait_online(&mut c_rx, server.id).await;
    wait_until("carol to see alice in the server", || {
        c.store(|s| s.shares_server(&a.id())).unwrap()
    })
    .await;
    let cd = c.open_dm(a.id()).unwrap();
    c.send(cd.id, "buy my stuff").await.unwrap();
    recv_body(&mut a_rx, cd.id, "buy my stuff").await;
    assert!(a.is_dm_request(cd.id));
    a.decline_dm(&c.id()).unwrap();
    assert!(a.dm(cd.id).unwrap().is_none());
    c.send(cd.id, "please").await.unwrap();
    assert!(c.dm_sync(cd.id).await.is_err());
    assert!(a.dm(cd.id).unwrap().is_none());

    // Alice changes her mind and writes to Carol: that undoes the decline.
    let cd = a.open_dm(c.id()).unwrap();
    assert!(!a.dm_blocked(&c.id()));
    a.send(cd.id, "fine, what is it").await.unwrap();
    recv_body(&mut c_rx, cd.id, "fine, what is it").await;

    a.shutdown().await.unwrap();
    b.shutdown().await.unwrap();
    c.shutdown().await.unwrap();
}

async fn wait_changed(
    rx: &mut broadcast::Receiver<Event>,
    what: &str,
    mut f: impl FnMut(&FeedMessage) -> bool,
) -> FeedMessage {
    tokio::time::timeout(WAIT, async {
        loop {
            if let Event::MessageChanged(m) = rx.recv().await.unwrap()
                && f(&m)
            {
                return m;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

async fn wait_mention(rx: &mut broadcast::Receiver<Event>, body: &str) -> MentionReason {
    tokio::time::timeout(WAIT, async {
        loop {
            if let Event::Mention { message, reason } = rx.recv().await.unwrap()
                && message.body == body
            {
                return reason;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for a mention in {body:?}"))
}

#[tokio::test(flavor = "multi_thread")]
async fn replies_mentions_edits_reactions_and_pins() {
    let dir = tempfile::tempdir().unwrap();
    let a = node(&dir, "alice").await;
    let b = node(&dir, "bob").await;
    let server = a.create_server("squad").await.unwrap();
    let mut a_rx = a.subscribe();
    let mut b_rx = b.subscribe();
    b.join(&a.ticket(server.id).unwrap().to_string())
        .await
        .unwrap();
    wait_online(&mut a_rx, server.id).await;

    let q = a.send(server.id, "who's on tonight?").await.unwrap();
    recv_body(&mut b_rx, server.id, "who's on tonight?").await;

    // Bob replies to Alice, mentioning her: she hears it as a mention.
    let r = b
        .send_message(
            server.id,
            "@alice me",
            vec![],
            &[],
            Some(q.id),
            vec![a.id()],
        )
        .await
        .unwrap();
    recv_body(&mut a_rx, server.id, "@alice me").await;
    assert_eq!(
        wait_mention(&mut a_rx, "@alice me").await,
        MentionReason::Direct
    );
    let got = a.message(server.id, r.id).unwrap().unwrap();
    assert_eq!(got.state.reply_to, Some(q.id));
    assert_eq!(got.state.mentions, vec![a.id()]);
    // A plain reply counts too, and so does @everyone.
    b.send_message(server.id, "same", vec![], &[], Some(q.id), vec![])
        .await
        .unwrap();
    assert_eq!(wait_mention(&mut a_rx, "same").await, MentionReason::Reply);
    b.send(server.id, "@everyone gg").await.unwrap();
    assert_eq!(
        wait_mention(&mut a_rx, "@everyone gg").await,
        MentionReason::Everyone
    );
    // Nobody is told about their own messages.
    assert_eq!(
        b.mentions_me(&b.message(server.id, r.id).unwrap().unwrap()),
        None
    );

    // Bob edits; Alice can't.
    b.edit_message(server.id, r.id, "me, in 10", vec![])
        .await
        .unwrap();
    let m = wait_changed(&mut a_rx, "the edit", |m| m.state.body == "me, in 10").await;
    assert!(m.state.edited_at_ms.is_some());
    assert!(
        a.edit_message(server.id, r.id, "nope", vec![])
            .await
            .is_err()
    );

    // Alice reacts and pins; Bob sees both.
    a.react(server.id, r.id, "🔥", true).await.unwrap();
    a.set_pinned(server.id, q.id, true).await.unwrap();
    wait_changed(&mut b_rx, "the reaction", |m| m.state.reactions.len() == 1).await;
    wait_changed(&mut b_rx, "the pin", |m| m.state.pinned.is_some()).await;
    assert_eq!(b.pinned(server.id).unwrap()[0].message.id, q.id);

    // Apart, both change things; after a sync they agree.
    b.shutdown().await.unwrap();
    drop(b);
    a.react(server.id, r.id, "🔥", false).await.unwrap();
    a.react(server.id, r.id, "😂", true).await.unwrap();
    let b = node(&dir, "bob").await;
    let mut b_rx = b.subscribe();
    b.edit_message(server.id, r.id, "on in 5", vec![])
        .await
        .unwrap();
    b.join(&a.ticket(server.id).unwrap().to_string())
        .await
        .unwrap();
    wait_changed(&mut b_rx, "the offline reactions", |m| {
        m.state
            .reactions
            .iter()
            .map(|r| r.emoji.as_str())
            .collect::<Vec<_>>()
            == ["😂"]
    })
    .await;
    wait_until("alice gets the offline edit", || {
        a.message(server.id, r.id).unwrap().unwrap().state.body == "on in 5"
    })
    .await;
    assert_eq!(
        a.message(server.id, r.id).unwrap(),
        b.message(server.id, r.id).unwrap()
    );
    // Search sees the current text.
    assert_eq!(a.search(Some(server.id), "in 5").unwrap().len(), 1);
    assert!(a.search(None, "in 10").unwrap().is_empty());

    a.shutdown().await.unwrap();
    b.shutdown().await.unwrap();
}

async fn wait_status(
    rx: &mut broadcast::Receiver<Event>,
    server: ServerId,
    who: PublicKey,
    want: Option<&PeerStatus>,
) {
    tokio::time::timeout(WAIT, async {
        loop {
            if let Event::Status {
                server: s,
                peer,
                status,
            } = rx.recv().await.unwrap()
                && s == server
                && peer == who
                && status.as_ref() == want
            {
                return;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for status {want:?}"));
}

#[tokio::test(flavor = "multi_thread")]
async fn online_status_and_games_reach_friends() {
    use beacon_core::{Availability, Game, Status};
    let dir = tempfile::tempdir().unwrap();
    let a = node(&dir, "alice").await;
    let server = a.create_server("squad").await.unwrap();
    let b = node(&dir, "bob").await;
    let mut b_rx = b.subscribe();
    a.set_status(Some(Availability::Online), None).await;
    b.set_status(Some(Availability::Online), None).await;
    b.join(&a.ticket(server.id).unwrap().to_string())
        .await
        .unwrap();
    // Alice's status reaches Bob when they become neighbors.
    let online = PeerStatus {
        availability: Availability::Online,
        game: None,
    };
    wait_status(&mut b_rx, server.id, a.id(), Some(&online)).await;

    // Starting a game is sent right away, with a display-safe name.
    let game = Game {
        name: "Deep\u{202E}Rock  Galactic".into(),
        since_ms: 7,
    };
    a.set_status(Some(Availability::Online), Some(game)).await;
    let playing = PeerStatus {
        availability: Availability::Online,
        game: Some(Game {
            name: "DeepRock Galactic".into(),
            since_ms: 7,
        }),
    };
    wait_status(&mut b_rx, server.id, a.id(), Some(&playing)).await;
    assert_eq!(b.statuses(server.id), vec![(a.id(), playing.clone())]);

    // Going invisible shows as offline at once.
    a.set_status(None, None).await;
    wait_status(&mut b_rx, server.id, a.id(), None).await;
    assert!(b.statuses(server.id).is_empty());

    // Someone else's status, a status for another server, and an old one
    // are all refused.
    let key = beacon_core::SecretKey::generate();
    let now = beacon_core::now_ms();
    let other = Status::new(&key, ServerId::random(), Availability::Online, None, now).unwrap();
    b.on_status(server.id, &other.to_bytes());
    let old = Status::new(&key, server.id, Availability::Online, None, now - 3_600_000).unwrap();
    b.on_status(server.id, &old.to_bytes());
    let mut forged = Status::new(&key, server.id, Availability::Online, None, now)
        .unwrap()
        .to_bytes();
    let last = forged.len() - 1;
    forged[last] ^= 1;
    b.on_status(server.id, &forged);
    assert!(b.statuses(server.id).is_empty());

    a.shutdown().await.unwrap();
    b.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn soundboard_syncs_and_plays_in_calls() {
    let dir = tempfile::tempdir().unwrap();
    let a = node(&dir, "alice").await;
    let b = node(&dir, "bob").await;
    let server = a.create_server("squad").await.unwrap();
    let (mut a_rx, mut b_rx) = (a.subscribe(), b.subscribe());
    b.join(&a.ticket(server.id).unwrap().to_string())
        .await
        .unwrap();
    wait_online(&mut a_rx, server.id).await;
    wait_online(&mut b_rx, server.id).await;

    // Alice adds a sound; Bob's board gets it and he can fetch the clip.
    let clip = noise(9_000, 7);
    let sound = a
        .add_sound(server.id, "  air\u{202e}horn  ", clip.clone().into(), 1200)
        .await
        .unwrap();
    assert_eq!(sound.name, "airhorn");
    wait_until("bob's board", || {
        b.sounds(server.id).unwrap() == vec![sound.clone()]
    })
    .await;
    assert_eq!(b.sound_clip(&sound).await.unwrap(), clip);
    assert!(a.may_remove_sound(&sound));
    assert!(!b.may_remove_sound(&sound), "only its author or the owner");

    // In a call, playing it reaches Bob as an event naming it and Alice.
    let a_call = a
        .join_call(server.id, Arc::new(Collect::default()))
        .await
        .unwrap();
    let _b_call = b
        .join_call(server.id, Arc::new(Collect::default()))
        .await
        .unwrap();
    wait_until("link", || a_call.peers().len() == 1).await;
    assert_eq!(a_call.play_sound(sound.id).unwrap(), sound);
    let e = wait_call_event(&mut b_rx, "the sound", |e| {
        matches!(e, CallEvent::Sound { .. })
    })
    .await;
    let CallEvent::Sound { peer, sound: heard } = e else {
        unreachable!()
    };
    assert_eq!((peer, heard), (a.id(), sound.clone()));

    // A burst is fine; past it Alice is told to slow down.
    let mut refused = false;
    for _ in 0..10 {
        refused |= a_call.play_sound(sound.id).is_err();
    }
    assert!(refused);

    // Removing it takes it off both boards.
    a.remove_sound(server.id, sound.id).await.unwrap();
    wait_until("removed for bob", || {
        b.sounds(server.id).unwrap().is_empty()
    })
    .await;
    assert!(a_call.play_sound(sound.id).is_err());
}

async fn wait_server_photo(
    rx: &mut broadcast::Receiver<Event>,
    of: ServerId,
) -> Option<beacon_core::BlobHash> {
    tokio::time::timeout(WAIT, async {
        loop {
            if let Event::ServerPhoto { server, photo } = rx.recv().await.unwrap()
                && server == of
            {
                return photo;
            }
        }
    })
    .await
    .expect("timed out waiting for a server photo")
}

#[tokio::test(flavor = "multi_thread")]
async fn server_photos_sync_and_are_checked() {
    let dir = tempfile::tempdir().unwrap();
    let a = node(&dir, "alice").await;
    let server = a.create_server("squad").await.unwrap();
    let mine = a
        .set_server_photo(server.id, test_png(900, 400).into())
        .await
        .unwrap();
    assert_eq!(a.server_photos().await.unwrap(), vec![(server.id, mine)]);

    // Bob joins later and gets it, as his own re-encoded copy, but can't
    // change it.
    let b = node(&dir, "bob").await;
    let mut b_rx = b.subscribe();
    b.join(&a.ticket(server.id).unwrap().to_string())
        .await
        .unwrap();
    let got = wait_server_photo(&mut b_rx, server.id)
        .await
        .expect("a photo");
    let (_, bytes) = b.read_media(got, (0, u64::MAX)).await.unwrap();
    let img = image::load_from_memory_with_format(&bytes, image::ImageFormat::Jpeg).unwrap();
    assert_eq!(
        (img.width(), img.height()),
        (avatar::AVATAR_PX, avatar::AVATAR_PX)
    );
    assert_eq!(b.server_photos().await.unwrap(), vec![(server.id, got)]);
    let png = Bytes::from(test_png(64, 64));
    assert!(b.set_server_photo(server.id, png.clone()).await.is_err());
    assert!(b.clear_server_photo(server.id).await.is_err());

    // Removing it reaches Bob too.
    a.clear_server_photo(server.id).await.unwrap();
    assert_eq!(wait_server_photo(&mut b_rx, server.id).await, None);
    assert!(b.server_photos().await.unwrap().is_empty());

    // A version that skips the checks shares a PNG: Bob never shows it.
    let (h, size) = a.add_media(server.id, png).await.unwrap();
    a.publish_server_photo(server.id, Some(beacon_core::AvatarRef { hash: h, size }))
        .await
        .unwrap();
    assert_eq!(wait_server_photo(&mut b_rx, server.id).await, None);
    assert!(b.server_photos().await.unwrap().is_empty());

    a.shutdown().await.unwrap();
    b.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn callers_learn_which_codecs_everyone_decodes() {
    let dir = tempfile::tempdir().unwrap();
    let a = node(&dir, "alice").await;
    let b = node(&dir, "bob").await;
    let server = a.create_server("squad").await.unwrap();
    let mut a_rx = a.subscribe();
    b.join(&a.ticket(server.id).unwrap().to_string())
        .await
        .unwrap();
    wait_online(&mut a_rx, server.id).await;

    let a_call = a
        .join_call(server.id, Arc::new(Collect::default()))
        .await
        .unwrap();
    a_call.set_decoders(vec!["av01".into(), "hvc1".into(), "avc1".into()]);
    let b_call = b
        .join_call(server.id, Arc::new(Collect::default()))
        .await
        .unwrap();
    // Bob's GPU decodes H.265 but not AV1: Alice's encoders must not use AV1.
    b_call.set_decoders(vec!["hvc1".into(), "avc1".into(), "vp8".into()]);
    let want = vec!["hvc1".to_string(), "avc1".to_string(), "vp8".to_string()];
    wait_call_event(
        &mut a_rx,
        "what bob decodes",
        |e| matches!(e, CallEvent::Decoders { families: Some(f) } if *f == want),
    )
    .await;
    assert_eq!(a_call.common_decoders(), Some(want));

    // Bob leaves: Alice is alone, and anything goes again.
    b.leave_call();
    wait_call_event(&mut a_rx, "alice alone", |e| {
        matches!(e, CallEvent::Decoders { families: None })
    })
    .await;

    a.shutdown().await.unwrap();
    b.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn leaving_ends_the_call_even_while_the_app_holds_it() {
    let dir = tempfile::tempdir().unwrap();
    let a = node(&dir, "alice").await;
    let b = node(&dir, "bob").await;
    let server = a.create_server("squad").await.unwrap();
    let mut a_rx = a.subscribe();
    b.join(&a.ticket(server.id).unwrap().to_string())
        .await
        .unwrap();
    wait_online(&mut a_rx, server.id).await;

    let a_sink = Arc::new(Collect::default());
    let a_call = a.join_call(server.id, a_sink.clone()).await.unwrap();
    // The app's audio engine keeps a handle to the call to send voice.
    let b_call = b
        .join_call(server.id, Arc::new(Collect::default()))
        .await
        .unwrap();
    wait_until("the call link", || {
        a_call.peers().len() == 1 && b_call.peers().len() == 1
    })
    .await;

    b.leave_call();
    // Its links are gone at once, not whenever their tasks notice.
    assert!(b_call.peers().is_empty());
    assert!(!b_call.is_live());
    wait_until("alice to see bob go", || a_call.peers().is_empty()).await;
    // Voice from the old handle reaches nobody.
    let heard = a_sink.audio.lock().unwrap().len();
    b_call.send_audio(99, b"still here?");
    assert!(b_call.peers().is_empty());
    assert_eq!(a_sink.audio.lock().unwrap().len(), heard);

    a.shutdown().await.unwrap();
    b.shutdown().await.unwrap();
}

/// Leaving a server while in its call tells the others at once. The goodbye
/// used to be sent after the server's topic was already gone, so friends
/// kept seeing, and dialing, someone who had left until it timed out.
#[tokio::test(flavor = "multi_thread")]
async fn leaving_a_server_mid_call_leaves_its_call_for_everyone() {
    let dir = tempfile::tempdir().unwrap();
    let a = node(&dir, "alice").await;
    let b = node(&dir, "bob").await;
    let server = a.create_server("squad").await.unwrap();
    let mut a_rx = a.subscribe();
    b.join(&a.ticket(server.id).unwrap().to_string())
        .await
        .unwrap();
    wait_online(&mut a_rx, server.id).await;
    let a_call = a
        .join_call(server.id, Arc::new(Collect::default()))
        .await
        .unwrap();
    let _b_call = b
        .join_call(server.id, Arc::new(Collect::default()))
        .await
        .unwrap();
    wait_until("bob in alice's call", || {
        let announced = a
            .inner
            .presence
            .lock()
            .unwrap()
            .get(&server.id)
            .is_some_and(|m| m.contains_key(&b.id()));
        a_call.peers().len() == 1 && announced
    })
    .await;

    b.leave(server.id).await.unwrap();
    wait_until("alice to see bob leave the call", || {
        a.call_presence(server.id).iter().all(|p| p.id != b.id())
    })
    .await;

    a.shutdown().await.unwrap();
    b.shutdown().await.unwrap();
}

/// A burst of reasons to sync with one peer (neighbors, updates that build
/// on missing history, timers) makes one or two syncs, not a connection
/// and a full history download for each.
#[tokio::test(flavor = "multi_thread")]
async fn sync_requests_with_one_peer_share_a_connection() {
    let dir = tempfile::tempdir().unwrap();
    let a = node(&dir, "alice").await;
    let b = node(&dir, "bob").await;
    let server = a.create_server("squad").await.unwrap();
    let mut b_rx = b.subscribe();
    b.join(&a.ticket(server.id).unwrap().to_string())
        .await
        .unwrap();
    wait_online(&mut b_rx, server.id).await;
    wait_until("the first syncs", || b.inner.syncs.idle()).await;

    let metrics = b.inner.endpoint.metrics().socket.clone();
    let (opened, closed) = (
        metrics.num_conns_opened.get(),
        metrics.num_conns_closed.get(),
    );
    for _ in 0..30 {
        spawn_sync(b.clone(), server.id, a.endpoint_id());
    }
    // Done once every connection it opened has closed again.
    let made = || metrics.num_conns_opened.get() - opened;
    wait_until("the burst of syncs", || {
        b.inner.syncs.idle() && made() > 0 && metrics.num_conns_closed.get() - closed >= made()
    })
    .await;
    let made = made();
    assert!(made <= 2, "{made} connections for one burst of syncs");

    a.shutdown().await.unwrap();
    b.shutdown().await.unwrap();
}

/// After leaving a server, nothing more from it is taken in, though its
/// topic stays up a few seconds to pass on the leave. Statuses, call
/// presence and neighbor counts for the left server used to come back.
#[tokio::test(flavor = "multi_thread")]
async fn a_left_server_is_not_heard_from_again() {
    use beacon_core::Availability;
    let dir = tempfile::tempdir().unwrap();
    let a = node(&dir, "alice").await;
    let b = node(&dir, "bob").await;
    let left = a.create_server("left").await.unwrap();
    let kept = a.create_server("kept").await.unwrap();
    let mut b_rx = b.subscribe();
    for server in [&left, &kept] {
        b.join(&a.ticket(server.id).unwrap().to_string())
            .await
            .unwrap();
        wait_online(&mut b_rx, server.id).await;
    }

    b.leave(left.id).await.unwrap();
    // Alice announces on both servers; once Bob hears it on the one he
    // kept, he has had the chance to hear it on the one he left.
    a.set_status(Some(Availability::Online), None).await;
    let online = PeerStatus {
        availability: Availability::Online,
        game: None,
    };
    wait_status(&mut b_rx, kept.id, a.id(), Some(&online)).await;
    assert!(b.statuses(left.id).is_empty());
    assert_eq!(b.online_peers(left.id), 0);

    a.shutdown().await.unwrap();
    b.shutdown().await.unwrap();
}

/// With three friends watching a screen, the sharer sends
/// the full picture to one of them, which forwards it to the other two.
/// When that friend leaves, the others get it straight from the sharer
/// again.
#[tokio::test(flavor = "multi_thread")]
async fn screen_goes_through_a_friend() {
    let dir = tempfile::tempdir().unwrap();
    let sharer = node(&dir, "sharer").await;
    let server = sharer.create_server("squad").await.unwrap();
    let mut rx = sharer.subscribe();
    let ticket = sharer.ticket(server.id).unwrap().to_string();
    let mut watchers = vec![];
    for name in ["w1", "w2", "w3"] {
        let w = node(&dir, name).await;
        w.join(&ticket).await.unwrap();
        watchers.push(w);
    }
    wait_online(&mut rx, server.id).await;

    let a_call = sharer
        .join_call(server.id, Arc::new(Collect::default()))
        .await
        .unwrap();
    let mut calls = vec![];
    for w in &watchers {
        let sink = Arc::new(Collect::default());
        let call = w.join_call(server.id, sink.clone()).await.unwrap();
        calls.push((call, sink));
    }
    wait_until("everyone linked", || {
        a_call.peers().len() == 3 && calls.iter().all(|(c, _)| c.peers().len() == 3)
    })
    .await;

    a_call.set_state(MediaState {
        screen: Some(TrackInfo {
            codec: "vp8".into(),
            width: 1920,
            height: 1080,
        }),
        ..Default::default()
    });
    wait_until("a hub with two watchers behind it", || {
        a_call.share_hub().is_some_and(|(_, via)| via.len() == 2)
    })
    .await;
    let (hub, via) = a_call.share_hub().unwrap();
    assert!(!via.contains(&hub));

    // Every watcher gets the sharer's frames, in order, as the sharer's.
    let mut ts = 0;
    let got_all = |calls: &Vec<(Call, Arc<Collect>)>, since: usize| {
        calls
            .iter()
            .all(|(_, sink)| sink.video.lock().unwrap().len() > since)
    };
    wait_until("frames everywhere", || {
        ts += 1;
        a_call.send_video(video(Track::Screen, ts % 10 == 1, ts));
        got_all(&calls, 3)
    })
    .await;
    for (call, sink) in &calls {
        let me = watchers
            .iter()
            .find(|w| call.peers().iter().all(|p| p.0.id != w.id()));
        let me = me.unwrap().id();
        let expected = (me != hub).then_some(hub);
        assert_eq!(call.screen_via(sharer.id()), expected);
        let frames = sink.video.lock().unwrap().clone();
        assert!(frames.iter().all(|(from, _)| *from == sharer.id()));
        let stamps: Vec<_> = frames.iter().map(|(_, f)| f.timestamp_us).collect();
        assert!(stamps.windows(2).all(|w| w[0] < w[1]), "{stamps:?}");
        assert!(frames[0].1.keyframe);
    }

    // The hub leaves: the other two go back to getting it directly.
    let hub_at = watchers.iter().position(|w| w.id() == hub).unwrap();
    let (_, _) = calls.remove(hub_at);
    watchers[hub_at].leave_call();
    wait_until("no hub with one watcher fewer than needed", || {
        a_call.share_hub().is_none()
    })
    .await;
    let before: Vec<_> = calls
        .iter()
        .map(|(_, s)| s.video.lock().unwrap().len())
        .collect();
    wait_until("frames directly again", || {
        ts += 1;
        a_call.send_video(video(Track::Screen, ts % 10 == 1, ts));
        calls
            .iter()
            .zip(&before)
            .all(|((_, s), n)| s.video.lock().unwrap().len() > n + 3)
    })
    .await;

    sharer.shutdown().await.unwrap();
    for w in watchers {
        w.shutdown().await.unwrap();
    }
}
