//! Removing a device from the account.

use super::{
    our_devices::{in_server, introduce, link, reopen, stop, wait_connected},
    *,
};

async fn wait_signed_out(rx: &mut broadcast::Receiver<Event>) {
    tokio::time::timeout(WAIT, async {
        while !matches!(rx.recv().await.unwrap(), Event::SignedOut) {}
    })
    .await
    .expect("timed out waiting for the device to sign out");
}

fn listed(node: &Node) -> Vec<(String, bool)> {
    let devices = node.our_devices().unwrap();
    devices.into_iter().map(|d| (d.name, d.leaving)).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_removed_device_signs_out_and_erases_itself() {
    let dir = tempfile::tempdir().unwrap();
    let pc = node(&dir, "alice").await;
    pc.name_device("PC").unwrap();
    let squad = pc.create_server("squad").await.unwrap();
    pc.send(squad.id, "secret plans").await.unwrap();
    let phone = link(&dir, &pc, "phone").await;
    phone.name_device("Phone").unwrap();
    wait_connected(&pc, &phone, squad.id).await;
    wait_until("both to be listed", || {
        listed(&pc) == [("PC".into(), false), ("Phone".into(), false)]
            && listed(&phone) == [("Phone".into(), false), ("PC".into(), false)]
    })
    .await;
    wait_until("the phone to have the history", || {
        bodies(&phone, squad.id) == ["secret plans"]
    })
    .await;

    let account = pc.id();
    let mut rx = phone.subscribe();
    pc.remove_device(phone.endpoint_id()).unwrap();
    wait_signed_out(&mut rx).await;
    wait_until("the pc to know it signed out", || {
        listed(&pc) == [("PC".into(), false)]
    })
    .await;

    // Restarted, it's a new device that knows nothing.
    phone.shutdown().await.unwrap();
    drop((phone, rx));
    let phone = reopen(&dir, "phone").await;
    assert_ne!(phone.id(), account);
    assert!(phone.servers().unwrap().is_empty());
    assert!(phone.store(|s| s.account_entries()).unwrap().is_empty());
    // The pc is as it was.
    assert_eq!(pc.id(), account);
    assert_eq!(bodies(&pc, squad.id), ["secret plans"]);
    stop(&[&pc, &phone]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_removed_while_off_hears_it_when_it_is_back() {
    let dir = tempfile::tempdir().unwrap();
    let pc = node(&dir, "alice").await;
    let phone = link(&dir, &pc, "phone").await;
    phone.name_device("Phone").unwrap();
    wait_until("the phone to be listed", || {
        listed(&pc).iter().any(|(name, _)| name == "Phone")
    })
    .await;
    let gone = phone.endpoint_id();
    phone.shutdown().await.unwrap();
    drop(phone);

    pc.remove_device(gone).unwrap();
    assert!(listed(&pc).contains(&("Phone".into(), true)));
    let later = pc.create_server("after the phone was lost").await.unwrap();

    let phone = reopen(&dir, "phone").await;
    let mut rx = phone.subscribe();
    introduce(&pc, &phone);
    phone.sync_our_devices();
    wait_signed_out(&mut rx).await;
    // It was told that it was removed, and nothing else.
    assert!(!in_server(&phone, later.id));
    wait_until("the pc to know it signed out", || {
        !listed(&pc).iter().any(|(name, _)| name == "Phone")
    })
    .await;
    stop(&[&pc, &phone]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_removed_device_cannot_change_the_account_or_remove_others() {
    let dir = tempfile::tempdir().unwrap();
    let pc = node(&dir, "alice").await;
    let phone = link(&dir, &pc, "phone").await;
    wait_until("the pc to know the phone", || {
        pc.endpoints_of(&pc.id()).contains(&phone.endpoint_id())
    })
    .await;
    // Each removes the other while neither can hear it.
    let ids = [pc.endpoint_id(), phone.endpoint_id()];
    stop(&[&pc, &phone]).await;
    drop((pc, phone));
    let offline = |name: &str, key: String, value: &[u8]| {
        let store = Store::open(dir.path().join(format!("{name}.db"))).unwrap();
        store.set_account_entry(&key, value).unwrap();
    };
    let waiting = [0u8];
    offline("alice", format!("removed.{}", ids[1]), &waiting);
    offline("phone", format!("removed.{}", ids[0]), &waiting);
    offline("phone", "name".into(), b"thief");
    let pc = reopen(&dir, "alice").await;
    let phone = reopen(&dir, "phone").await;
    introduce(&pc, &phone);

    let mut rx = pc.subscribe();
    phone.sync_device(pc.endpoint_id()).await.unwrap();
    pc.sync_device(phone.endpoint_id()).await.unwrap();
    assert_eq!(pc.display_name().unwrap(), "alice");
    while let Ok(event) = rx.try_recv() {
        assert!(!matches!(event, Event::SignedOut));
    }
    assert!(pc.our_devices().unwrap().iter().any(|d| d.leaving));
    stop(&[&pc, &phone]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn only_another_device_of_the_account_can_be_removed() {
    let dir = tempfile::tempdir().unwrap();
    let pc = node(&dir, "alice").await;
    let bob = node(&dir, "bob").await;
    assert!(pc.remove_device(pc.endpoint_id()).is_err());
    assert!(pc.remove_device(bob.endpoint_id()).is_err());
    stop(&[&pc, &bob]).await;
}
