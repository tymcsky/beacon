//! End-to-end tests over real iroh endpoints on localhost, with no relays.

use std::time::Duration;

use super::*;
use beacon_core::PublicKey;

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

/// Collects received media for call tests.
#[derive(Default)]
struct Collect {
    audio: Mutex<Vec<(PublicKey, u32, Vec<u8>)>>,
    video: Mutex<Vec<(PublicKey, VideoFrame)>>,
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
        |e| matches!(e, CallEvent::Bitrate { track: Track::Camera, bps } if *bps > 0),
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

    // Bob stops watching: Alice's encoder is told to pause.
    b_call.set_watch(a.id(), Track::Camera, false);
    wait_call_event(&mut a_rx, "camera paused", |e| {
        matches!(
            e,
            CallEvent::Bitrate {
                track: Track::Camera,
                bps: 0
            }
        )
    })
    .await;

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
