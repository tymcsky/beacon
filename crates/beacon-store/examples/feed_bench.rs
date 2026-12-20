//! How long sending, receiving and opening take as history grows:
//! `cargo run --release -p beacon-store --example feed_bench -- 2000 20000`

use std::time::Instant;

use beacon_core::{ChatMessage, SecretKey, Server};
use beacon_store::Store;

fn main() {
    let sizes: Vec<usize> = std::env::args()
        .skip(1)
        .map(|a| a.parse().unwrap())
        .collect();
    for n in sizes {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bench.db");
        let mut a = Store::open(&path).unwrap();
        let mut b = Store::open_in_memory().unwrap();
        let key = SecretKey::generate();
        let server = Server::create(key.public(), "bench");
        a.add_server(&server).unwrap();
        b.add_server(&server).unwrap();
        let msg = |i: usize| {
            let body = format!("message number {i}, about as long as chat tends to be");
            ChatMessage::new(
                &key,
                server.id,
                "bench",
                &body,
                1_700_000_000_000 + i as u64,
            )
            .unwrap()
        };
        // History written by someone else arrives in one sync.
        let empty = Store::empty_version();
        for i in 0..n {
            b.append(&msg(i)).unwrap();
        }
        let history = b.export_since(server.id, &empty).unwrap();
        let t = Instant::now();
        a.import(server.id, &history).unwrap();
        let sync = t.elapsed();
        let t = Instant::now();
        for i in 0..20 {
            a.append(&msg(n + i)).unwrap();
        }
        let send = t.elapsed() / 20;
        let version = b.version(server.id).unwrap();
        let sent = a.export_since(server.id, &version).unwrap();
        b.import(server.id, &sent).unwrap();
        let updates: Vec<_> = (0..20)
            .map(|i| b.append(&msg(n + 20 + i)).unwrap())
            .collect();
        let t = Instant::now();
        for u in &updates {
            a.import(server.id, u).unwrap();
        }
        let receive = t.elapsed() / 20;
        drop(a);
        let t = Instant::now();
        drop(Store::open(&path).unwrap());
        println!(
            "{n:>6} messages: first sync {sync:.1?}, send {send:.1?}, receive {receive:.1?}, open {:.1?}",
            t.elapsed()
        );
    }
}
