//! End-to-end tests over real iroh endpoints on localhost, with no relays.

use std::time::Duration;

use super::*;

const WAIT: Duration = Duration::from_secs(20);

async fn node(dir: &tempfile::TempDir, name: &str) -> Node {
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
        server: Server {
            id: ServerId::random(),
            name: "squad".into(),
        },
        peers: vec![EndpointAddr::from(
            beacon_core::SecretKey::generate().public(),
        )],
    };
    let text = ticket.to_string();
    assert!(text.starts_with("beacon"));
    let parsed: Ticket = text.parse().unwrap();
    assert_eq!(parsed.server, ticket.server);
    assert_eq!(parsed.peers, ticket.peers);
    assert!("nope".parse::<Ticket>().is_err());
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
