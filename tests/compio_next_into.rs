#![cfg(feature = "compio-runtime")]
//! `next_into`: final, uncompressed Binary payloads land in caller buffers;
//! everything else is returned as an ordinary message, in wire order.

use bytes::BytesMut;
use compio::io::AsyncWriteExt;
use compio::net::{TcpListener, TcpStream};
use sockudo_ws::compio::Received;
use sockudo_ws::frame::{OpCode, encode_frame};
use sockudo_ws::{CompioSplitReader, CompioSplitWriter, CompioWebSocketStream, Config, Message};
use std::time::Duration;

const MASK: [u8; 4] = [0x37, 0xfa, 0x21, 0x3d];

async fn tcp_pair() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (connected, accepted) = futures_util::join!(TcpStream::connect(addr), listener.accept());
    (connected.unwrap(), accepted.unwrap().0)
}

fn frame(opcode: OpCode, payload: &[u8], fin: bool, mask: Option<[u8; 4]>) -> Vec<u8> {
    let mut buf = BytesMut::new();
    encode_frame(&mut buf, opcode, payload, fin, mask);
    buf.to_vec()
}
fn client_frame(opcode: OpCode, payload: &[u8]) -> Vec<u8> {
    frame(opcode, payload, true, Some(MASK))
}
fn payload(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}
async fn write(peer: &mut TcpStream, bytes: Vec<u8>) {
    let compio::BufResult(result, _) = peer.write_all(bytes).await;
    result.unwrap();
}
fn quiet() -> Config {
    Config::builder().auto_ping(false).idle_timeout(0).build()
}

/// Unified stream or native split reader, driven through `next_into`.
// Test-only: one receiver per test, so variant size does not matter.
#[allow(clippy::large_enum_variant)]
enum Receiver {
    Unified(CompioWebSocketStream<TcpStream>),
    // The writer half is held so its driver keeps the connection open.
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
    async fn next_into_with(
        &mut self,
        alloc: impl FnOnce(usize) -> Vec<u8>,
    ) -> Option<sockudo_ws::Result<Received<Vec<u8>>>> {
        let received = match self {
            Self::Unified(ws) => ws.next_into(alloc),
            Self::Split(reader, _) => {
                return compio::time::timeout(Duration::from_secs(5), reader.next_into(alloc))
                    .await
                    .expect("receive within 5 s");
            }
        };
        compio::time::timeout(Duration::from_secs(5), received)
            .await
            .expect("receive within 5 s")
    }
    async fn next_into(&mut self) -> Option<sockudo_ws::Result<Received<Vec<u8>>>> {
        self.next_into_with(Vec::with_capacity).await
    }
    async fn binary(&mut self) -> Vec<u8> {
        match self.next_into().await {
            Some(Ok(Received::Binary(buf))) => buf,
            other => panic!("expected zero-copy Binary, got {other:?}"),
        }
    }
    async fn message(&mut self) -> Message {
        match self.next_into().await {
            Some(Ok(Received::Message(message))) => message,
            other => panic!("expected an ordinary message, got {other:?}"),
        }
    }
}

macro_rules! both {
    ($name:ident, |$split:ident| $body:block) => {
        mod $name {
            use super::*;
            #[compio::test]
            async fn unified() {
                let $split = false;
                $body
            }
            #[compio::test]
            async fn split() {
                let $split = true;
                $body
            }
        }
    };
}

both!(binary_payloads_of_every_length_encoding, |split| {
    for config in [quiet(), Config::default()] {
        let (mut peer, socket) = tcp_pair().await;
        let mut rx = Receiver::server(socket, config, split);
        for (seed, len) in [0, 1, 125, 126, 65535, 65536, (1 << 20) + 3]
            .into_iter()
            .enumerate()
        {
            let body = payload(len, seed as u8);
            write(&mut peer, client_frame(OpCode::Binary, &body)).await;
            let received = rx.binary().await;
            assert_eq!(received.len(), len);
            assert!(received == body, "payload of {len} bytes differs");
        }
    }
});

both!(other_messages_keep_wire_order_in_one_read, |split| {
    let (mut peer, socket) = tcp_pair().await;
    let mut rx = Receiver::server(socket, quiet(), split);
    let big = payload(70_000, 7);
    let small = payload(10, 9);
    let mut wire = client_frame(OpCode::Text, b"hi");
    wire.extend(client_frame(OpCode::Ping, b"p"));
    wire.extend(client_frame(OpCode::Binary, &big));
    wire.extend(client_frame(OpCode::Binary, &small));
    wire.extend(client_frame(OpCode::Text, b"bye"));
    write(&mut peer, wire).await;

    assert_eq!(rx.message().await.as_text(), Some("hi"));
    assert!(matches!(rx.message().await, Message::Ping(_)));
    assert!(rx.binary().await == big);
    assert_eq!(rx.binary().await, small);
    assert_eq!(rx.message().await.as_text(), Some("bye"));
});

both!(fragmented_binary_falls_back_to_a_message, |split| {
    let (mut peer, socket) = tcp_pair().await;
    let mut rx = Receiver::server(socket, quiet(), split);
    let mut wire = frame(OpCode::Binary, b"frag", false, Some(MASK));
    wire.extend(frame(OpCode::Continuation, b"mented", true, Some(MASK)));
    wire.extend(client_frame(OpCode::Binary, b"after"));
    write(&mut peer, wire).await;

    match rx.message().await {
        Message::Binary(bytes) => assert_eq!(&bytes[..], b"fragmented"),
        other => panic!("expected Binary message, got {other:?}"),
    }
    assert_eq!(rx.binary().await, b"after");
});

both!(
    header_split_across_reads_still_lands_in_caller_memory,
    |split| {
        let (mut peer, socket) = tcp_pair().await;
        let mut rx = Receiver::server(socket, quiet(), split);
        for (len, cuts) in [(300usize, vec![1, 3, 6]), (70_000, vec![1, 2, 9, 13, 5000])] {
            let body = payload(len, 3);
            let wire = client_frame(OpCode::Binary, &body);
            let writer = async {
                let mut at = 0;
                for cut in cuts.iter().copied().chain([wire.len()]) {
                    write(&mut peer, wire[at..cut].to_vec()).await;
                    at = cut;
                    compio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            let (_, received) = futures_util::join!(writer, rx.binary());
            assert!(received == body, "split header, {len} bytes");
        }
    }
);

both!(payload_is_appended_after_existing_bytes, |split| {
    let (mut peer, socket) = tcp_pair().await;
    let mut rx = Receiver::server(socket, quiet(), split);
    write(&mut peer, client_frame(OpCode::Binary, b"payload")).await;
    let received = rx
        .next_into_with(|len| {
            assert_eq!(len, 7);
            b"pre:".to_vec()
        })
        .await;
    match received {
        Some(Ok(Received::Binary(buf))) => assert_eq!(buf, b"pre:payload"),
        other => panic!("expected Binary, got {other:?}"),
    }
});

both!(plain_next_is_unchanged_after_next_into, |split| {
    let (mut peer, socket) = tcp_pair().await;
    let mut rx = Receiver::server(socket, quiet(), split);
    let mut wire = client_frame(OpCode::Binary, b"one");
    wire.extend(client_frame(OpCode::Binary, b"two"));
    write(&mut peer, wire).await;
    assert_eq!(rx.binary().await, b"one");
    let next = match &mut rx {
        Receiver::Unified(ws) => ws.next().await,
        Receiver::Split(reader, _) => reader.next().await,
    };
    match next {
        Some(Ok(Message::Binary(bytes))) => assert_eq!(&bytes[..], b"two"),
        other => panic!("expected Binary message, got {other:?}"),
    }
});

#[compio::test]
async fn client_role_reads_unmasked_server_frames() {
    let (mut peer, socket) = tcp_pair().await;
    let mut ws = CompioWebSocketStream::client(socket, quiet());
    let body = payload(200_000, 5);
    write(&mut peer, frame(OpCode::Binary, &body, true, None)).await;
    match ws.next_into(Vec::with_capacity).await {
        Some(Ok(Received::Binary(buf))) => assert!(buf == body),
        other => panic!("expected Binary, got {other:?}"),
    }
}

#[compio::test]
async fn buffer_that_cannot_grow_fails_and_ends_the_stream() {
    let (mut peer, socket) = tcp_pair().await;
    let mut ws = CompioWebSocketStream::server(socket, quiet());
    write(&mut peer, client_frame(OpCode::Binary, &payload(64, 1))).await;
    // A full fixed-size array has no spare capacity to reserve.
    let received = ws.next_into(|_| [0u8; 8]).await;
    assert!(matches!(
        received,
        Some(Err(sockudo_ws::Error::Capacity(_)))
    ));
    assert!(ws.next().await.is_none());
}
