#![cfg(feature = "compio-runtime")]
//! `next_or`: racing a receive against another future never loses or
//! corrupts received bytes, and the other future's output is returned.

use bytes::BytesMut;
use compio::io::AsyncWriteExt;
use compio::net::{TcpListener, TcpStream};
use sockudo_ws::compio::NextOr;
use sockudo_ws::frame::{OpCode, encode_frame};
use sockudo_ws::{CompioSplitReader, CompioSplitWriter, CompioWebSocketStream, Config, Message};
use std::time::Duration;

async fn tcp_pair() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (connected, accepted) = futures_util::join!(TcpStream::connect(addr), listener.accept());
    (connected.unwrap(), accepted.unwrap().0)
}
fn quiet() -> Config {
    Config::builder().auto_ping(false).idle_timeout(0).build()
}
/// Heartbeat on, so receives go through the deadline-aware read path.
fn heartbeat() -> Config {
    Config::builder()
        .auto_ping(true)
        .ping_interval(3600)
        .idle_timeout(3600)
        .build()
}
/// Frame `i`: a sequence number plus a length that varies across frame-size encodings.
fn numbered(i: u32) -> Vec<u8> {
    let len = 4 + (i as usize * 7919) % 20_000;
    let mut body = vec![(i % 251) as u8; len];
    body[..4].copy_from_slice(&i.to_be_bytes());
    body
}

// Test-only: one receiver per test, so variant size does not matter.
#[allow(clippy::large_enum_variant)]
enum Receiver {
    Unified(CompioWebSocketStream<TcpStream>),
    Split(
        CompioSplitReader<TcpStream>,
        #[allow(dead_code)] CompioSplitWriter<TcpStream>,
    ),
}
impl Receiver {
    fn server(socket: TcpStream, config: Config, split: bool) -> Self {
        let ws = CompioWebSocketStream::server(socket, config);
        if split {
            let (reader, writer) = ws.split();
            Self::Split(reader, writer)
        } else {
            Self::Unified(ws)
        }
    }
    async fn next_or<F: std::future::Future>(&mut self, other: F) -> NextOr<F::Output> {
        match self {
            Self::Unified(ws) => ws.next_or(other).await,
            Self::Split(reader, _) => reader.next_or(other).await,
        }
    }
}

/// The peer sends `count` numbered frames in uneven chunks with pauses, so the
/// receiver's reads keep losing races against a short timer mid-frame.
async fn race_against_timer(config: Config, split: bool) {
    const COUNT: u32 = 3000;
    let (mut peer, socket) = tcp_pair().await;
    let mut rx = Receiver::server(socket, config, split);

    let sender = compio::runtime::spawn(async move {
        let mut wire = BytesMut::new();
        for i in 0..COUNT {
            encode_frame(
                &mut wire,
                OpCode::Binary,
                &numbered(i),
                true,
                Some([9, 8, 7, 6]),
            );
        }
        let wire = wire.freeze();
        let mut at = 0;
        let mut step = 1usize;
        while at < wire.len() {
            let end = (at + step).min(wire.len());
            let compio::BufResult(result, _) = peer.write_all(wire.slice(at..end)).await;
            result.unwrap();
            at = end;
            step = (step * 7 + 13) % 40_000 + 1;
            if step.is_multiple_of(3) {
                compio::time::sleep(Duration::from_micros(200)).await;
            }
        }
        peer
    });

    let (mut next, mut interrupted) = (0u32, 0u32);
    while next < COUNT {
        match rx
            .next_or(compio::time::sleep(Duration::from_micros(50)))
            .await
        {
            NextOr::Next(Some(Ok(Message::Binary(bytes)))) => {
                assert!(bytes == numbered(next), "frame {next} corrupted");
                next += 1;
            }
            NextOr::Next(other) => panic!("unexpected receive at frame {next}: {other:?}"),
            NextOr::Other(()) => interrupted += 1,
        }
    }
    let _peer = sender.await;
    assert!(interrupted > 0, "the timer never won a race");
}

#[compio::test]
async fn unified_race_keeps_every_frame() {
    race_against_timer(quiet(), false).await;
}
#[compio::test]
async fn unified_race_with_heartbeat_keeps_every_frame() {
    race_against_timer(heartbeat(), false).await;
}
#[compio::test]
async fn split_race_keeps_every_frame() {
    race_against_timer(quiet(), true).await;
}

#[compio::test]
async fn ready_other_wins_before_buffered_input() {
    for split in [false, true] {
        let (mut peer, socket) = tcp_pair().await;
        let mut rx = Receiver::server(socket, quiet(), split);
        let mut wire = BytesMut::new();
        encode_frame(&mut wire, OpCode::Text, b"queued", true, Some([1, 2, 3, 4]));
        let compio::BufResult(result, _) = peer.write_all(wire.freeze()).await;
        result.unwrap();
        compio::time::sleep(Duration::from_millis(10)).await;

        assert!(matches!(
            rx.next_or(std::future::ready(7)).await,
            NextOr::Other(7)
        ));
        match rx.next_or(std::future::pending::<()>()).await {
            NextOr::Next(Some(Ok(message))) => assert_eq!(message.as_text(), Some("queued")),
            other => panic!("expected the queued message, got {other:?}"),
        }
    }
}

#[compio::test]
async fn other_output_is_returned_while_waiting() {
    for split in [false, true] {
        let (_peer, socket) = tcp_pair().await;
        let mut rx = Receiver::server(socket, quiet(), split);
        let (tx, outbound) = futures_channel::oneshot::channel();
        compio::runtime::spawn(async move {
            compio::time::sleep(Duration::from_millis(20)).await;
            tx.send("reply").unwrap();
        })
        .detach();
        assert!(matches!(
            rx.next_or(outbound).await,
            NextOr::Other(Ok("reply"))
        ));
    }
}

#[compio::test]
async fn peer_eof_ends_the_stream() {
    for split in [false, true] {
        let (peer, socket) = tcp_pair().await;
        let mut rx = Receiver::server(socket, quiet(), split);
        drop(peer);
        let received = compio::time::timeout(
            Duration::from_secs(5),
            rx.next_or(std::future::pending::<()>()),
        )
        .await
        .expect("EOF within 5 s");
        assert!(matches!(received, NextOr::Next(None)), "{received:?}");
    }
}

#[compio::test]
async fn partial_frame_does_not_hold_a_reply() {
    for cfg in [quiet(), heartbeat()] {
        let (mut peer, socket) = tcp_pair().await;
        let mut ws = CompioWebSocketStream::server(socket, cfg);
        peer.write_all(vec![0x82, 0x81, 1]).await.0.unwrap();
        let wake = compio::time::sleep(Duration::from_millis(20));
        let result = compio::time::timeout(Duration::from_secs(2), ws.next_or(wake))
            .await
            .expect("a reply must not wait for more peer bytes");
        assert!(matches!(result, NextOr::Other(())));
        peer.write_all(vec![2, 3, 4, 43]).await.0.unwrap();
        assert!(
            matches!(ws.next().await, Some(Ok(Message::Binary(data))) if data.as_ref() == [42])
        );
    }
}
