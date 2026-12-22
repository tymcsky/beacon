//! One account on two devices, with and without friends online.

use beacon_core::{Availability, Game};

use super::*;

/// Local-only mode has no address lookup: show each where the other is.
pub(super) fn introduce(a: &Node, b: &Node) {
    a.inner.lookup.add_endpoint_info(b.inner.endpoint.addr());
    b.inner.lookup.add_endpoint_info(a.inner.endpoint.addr());
}

pub(super) async fn reopen(dir: &tempfile::TempDir, name: &str) -> Node {
    Node::spawn(dir.path().join(format!("{name}.db")), NetMode::LocalOnly)
        .await
        .unwrap()
}

/// Links a new device to `pc`'s account and restarts it. They know where
/// each other is, but nobody has told `pc` about it yet.
pub(super) async fn link(dir: &tempfile::TempDir, pc: &Node, name: &str) -> Node {
    let new = node(dir, name).await;
    let code = pc.link_code().await.unwrap().to_string();
    new.link_with(&code).await.unwrap();
    new.shutdown().await.unwrap();
    drop(new);
    let new = reopen(dir, name).await;
    introduce(pc, &new);
    // The first try may have come before it knew the way.
    new.sync_our_devices();
    new
}

pub(super) async fn wait_connected(a: &Node, b: &Node, server: ServerId) {
    wait_until("the devices to meet", || {
        let met = |n: &Node, other: &Node| {
            let neighbors = n.inner.neighbors.lock().unwrap();
            neighbors
                .get(&server)
                .is_some_and(|p| p.contains(&other.endpoint_id()))
        };
        met(a, b) && met(b, a)
    })
    .await;
}

pub(super) fn in_server(node: &Node, server: ServerId) -> bool {
    node.servers().unwrap().iter().any(|s| s.id == server)
}

pub(super) async fn stop(nodes: &[&Node]) {
    for n in nodes {
        n.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_device_gets_everything_with_no_friend_online() {
    let dir = tempfile::tempdir().unwrap();
    let pc = node(&dir, "alice").await;
    let squad = pc.create_server("squad").await.unwrap();
    pc.send(squad.id, "from before").await.unwrap();
    let phone = link(&dir, &pc, "phone").await;

    wait_until("the phone to get the history", || {
        bodies(&phone, squad.id) == ["from before"]
    })
    .await;
    wait_connected(&pc, &phone, squad.id).await;
    phone.send(squad.id, "from my phone").await.unwrap();
    wait_until("the pc to get what the phone sent", || {
        bodies(&pc, squad.id) == ["from before", "from my phone"]
    })
    .await;
    // Our own devices don't count as someone being here.
    assert_eq!(pc.online_peers(squad.id), 0);
    assert_eq!(phone.online_peers(squad.id), 0);
    stop(&[&pc, &phone]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn servers_and_name_follow_the_account() {
    let dir = tempfile::tempdir().unwrap();
    let pc = node(&dir, "alice").await;
    let phone = link(&dir, &pc, "phone").await;
    let mut phone_rx = phone.subscribe();

    // Made on one, it appears on the other, and works there.
    let squad = pc.create_server("squad").await.unwrap();
    wait_until("the server to appear on the phone", || {
        in_server(&phone, squad.id)
    })
    .await;
    tokio::time::timeout(WAIT, async {
        while !matches!(phone_rx.recv().await.unwrap(), Event::AccountChanged) {}
    })
    .await
    .unwrap();
    wait_connected(&pc, &phone, squad.id).await;
    pc.send(squad.id, "hi").await.unwrap();
    wait_until("the phone to get a message", || {
        bodies(&phone, squad.id) == ["hi"]
    })
    .await;

    phone
        .set_avatar(Bytes::from(test_png(64, 64)))
        .await
        .unwrap();
    wait_until("the new photo", || pc.my_avatar().unwrap().is_some()).await;
    pc.clear_avatar().await.unwrap();
    wait_until("the photo to go", || phone.my_avatar().unwrap().is_none()).await;

    phone.set_display_name("Alice A").unwrap();
    wait_until("the new name", || pc.display_name().unwrap() == "Alice A").await;

    // Left on one while the other is off, it's gone when that comes back,
    // and friends aren't told we rejoined.
    let bob = node(&dir, "bob").await;
    bob.join(&pc.ticket(squad.id).unwrap().to_string())
        .await
        .unwrap();
    wait_member(&bob, squad.id, pc.id(), true).await;
    phone.shutdown().await.unwrap();
    drop(phone);
    pc.leave(squad.id).await.unwrap();
    wait_member(&bob, squad.id, pc.id(), false).await;
    let phone = reopen(&dir, "phone").await;
    introduce(&phone, &bob);
    introduce(&phone, &pc);
    phone.sync_our_devices();
    wait_until("the server to go from the phone", || {
        !in_server(&phone, squad.id)
    })
    .await;
    wait_member(&bob, squad.id, pc.id(), false).await;
    assert!(!in_server(&pc, squad.id), "it must not come back");

    // Joining again on the phone brings it back on both.
    phone
        .join(&bob.ticket(squad.id).unwrap().to_string())
        .await
        .unwrap();
    wait_until("the server to come back", || in_server(&pc, squad.id)).await;
    stop(&[&pc, &phone, &bob]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn reading_settings_and_deleted_conversations_follow_the_account() {
    let dir = tempfile::tempdir().unwrap();
    let pc = node(&dir, "alice").await;
    let bob = node(&dir, "bob").await;
    let squad = pc.create_server("squad").await.unwrap();
    bob.join(&pc.ticket(squad.id).unwrap().to_string())
        .await
        .unwrap();
    wait_member(&bob, squad.id, pc.id(), true).await;
    wait_member(&pc, squad.id, bob.id(), true).await;
    let phone = link(&dir, &pc, "phone").await;
    introduce(&phone, &bob);

    let sent = bob.send(squad.id, "look at this").await.unwrap();
    wait_until("both to get it", || {
        !bodies(&pc, squad.id).is_empty() && !bodies(&phone, squad.id).is_empty()
    })
    .await;
    assert_eq!(phone.read_elsewhere(squad.id), None);
    pc.mark_read(squad.id).unwrap();
    wait_until("the phone to know it was read", || {
        phone.read_elsewhere(squad.id) == Some(sent.sent_at_ms)
    })
    .await;
    assert_eq!(
        pc.read_elsewhere(squad.id),
        None,
        "read here, not elsewhere"
    );

    phone.set_account_setting("prefs", b"quiet").unwrap();
    wait_until("the setting", || {
        pc.account_setting("prefs").unwrap().as_deref() == Some(b"quiet")
    })
    .await;

    // Allowed on the pc, allowed on the phone.
    let dm = bob.open_dm(pc.id()).unwrap();
    bob.send(dm.id, "psst").await.unwrap();
    wait_until("the request on both", || {
        pc.is_dm(dm.id) && phone.is_dm(dm.id)
    })
    .await;
    assert!(phone.is_dm_request(dm.id));
    pc.allow_dm(&bob.id()).unwrap();
    wait_until("the phone to allow bob", || !phone.is_dm_request(dm.id)).await;

    // Deleted on the phone, it goes from the pc, and stays gone though bob
    // still has it, until he writes again.
    phone.close_dm(dm.id).unwrap();
    wait_until("the conversation to go", || !pc.is_dm(dm.id)).await;
    bob.dm_sync(dm.id).await.unwrap();
    assert!(!pc.is_dm(dm.id) && !phone.is_dm(dm.id));
    bob.send(dm.id, "you there?").await.unwrap();
    wait_until("the conversation to come back", || {
        pc.is_dm(dm.id) && phone.is_dm(dm.id)
    })
    .await;
    stop(&[&pc, &phone, &bob]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn joining_a_call_on_another_device_moves_it_there() {
    let dir = tempfile::tempdir().unwrap();
    let pc = node(&dir, "alice").await;
    let bob = node(&dir, "bob").await;
    let squad = pc.create_server("squad").await.unwrap();
    bob.join(&pc.ticket(squad.id).unwrap().to_string())
        .await
        .unwrap();
    wait_member(&bob, squad.id, pc.id(), true).await;
    let phone = link(&dir, &pc, "phone").await;
    introduce(&phone, &bob);
    wait_connected(&pc, &phone, squad.id).await;
    wait_until("bob to know the phone", || {
        bob.account_of(&phone.endpoint_id()) == pc.id()
    })
    .await;

    let join = async |n: &Node| {
        n.join_call(squad.id, Arc::new(Collect::default()))
            .await
            .unwrap()
    };
    let bob_call = join(&bob).await;
    let pc_call = join(&pc).await;
    wait_until("the pc and bob to connect", || {
        bob_call.peers().len() == 1 && pc_call.peers().len() == 1
    })
    .await;
    // The phone sees we're in it elsewhere.
    wait_until("the phone to see it", || {
        phone
            .call_presence(squad.id)
            .iter()
            .any(|p| p.id == pc.id())
    })
    .await;

    let mut pc_rx = pc.subscribe();
    let phone_call = join(&phone).await;
    tokio::time::timeout(WAIT, async {
        while !matches!(
            pc_rx.recv().await.unwrap(),
            Event::Call(CallEvent::Moved { server }) if server == squad.id
        ) {}
    })
    .await
    .unwrap();
    assert!(pc.call().is_none());
    wait_until("bob to reach the phone", || {
        phone_call.peers().len() == 1 && bob_call.peers().len() == 1
    })
    .await;
    assert!(phone.call().is_some(), "the phone keeps the call");
    let here = |n: &Node| n.call_presence(squad.id).len();
    assert_eq!((here(&bob), here(&phone)), (2, 2), "we're one person in it");

    // And back.
    let pc_call = join(&pc).await;
    wait_until("the call to move back", || {
        phone.call().is_none() && pc_call.peers().len() == 1
    })
    .await;
    stop(&[&pc, &phone, &bob]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn friends_see_us_online_while_any_device_is() {
    let dir = tempfile::tempdir().unwrap();
    let pc = node(&dir, "alice").await;
    let bob = node(&dir, "bob").await;
    let squad = pc.create_server("squad").await.unwrap();
    bob.join(&pc.ticket(squad.id).unwrap().to_string())
        .await
        .unwrap();
    wait_member(&bob, squad.id, pc.id(), true).await;
    let phone = link(&dir, &pc, "phone").await;
    introduce(&phone, &bob);
    wait_connected(&pc, &phone, squad.id).await;
    wait_connected(&bob, &phone, squad.id).await;

    let alice = pc.id();
    let seen = || {
        let all = bob.statuses(squad.id);
        all.into_iter().find(|(id, _)| *id == alice).map(|(_, s)| s)
    };
    let game = Game {
        name: "Chess".into(),
        since_ms: 5,
    };
    pc.set_status(Some(Availability::Online), Some(game.clone()))
        .await;
    wait_until("bob to see the game", || {
        seen().is_some_and(|s| s.game.as_ref() == Some(&game))
    })
    .await;
    // The phone comes on with less to say, and the pc speaks up again.
    let mut rx = bob.subscribe();
    phone.set_status(Some(Availability::Online), None).await;
    for want in [None, Some(&game)] {
        tokio::time::timeout(WAIT, async {
            loop {
                if let Event::Status {
                    status: Some(s), ..
                } = rx.recv().await.unwrap()
                    && s.game.as_ref() == want
                {
                    return;
                }
            }
        })
        .await
        .unwrap();
    }

    // The pc quits: we're still online, on the phone.
    pc.shutdown().await.unwrap();
    wait_until("bob to see only the phone", || {
        seen().is_some_and(|s| s.availability == Availability::Online && s.game.is_none())
    })
    .await;
    phone.shutdown().await.unwrap();
    wait_until("bob to see us go", || seen().is_none()).await;
    stop(&[&bob]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn only_our_devices_get_the_accounts_state() {
    let dir = tempfile::tempdir().unwrap();
    let pc = node(&dir, "alice").await;
    let mallory = node(&dir, "mallory").await;
    introduce(&pc, &mallory);
    pc.create_server("secret").await.unwrap();
    let before = mallory.store(|s| s.account_entries()).unwrap();
    assert!(mallory.sync_device(pc.endpoint_id()).await.is_err());
    assert_eq!(mallory.store(|s| s.account_entries()).unwrap(), before);
    assert_eq!(pc.display_name().unwrap(), "alice");
    stop(&[&pc, &mallory]).await;
}
