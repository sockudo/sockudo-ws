#![cfg(feature = "tokio-runtime")]

use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use futures_util::{StreamExt, poll};
use sockudo_ws::error::CloseReason;
use sockudo_ws::{Config, Error, Message, WebSocketStream};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf};

/// Records every write; reads never complete.
#[derive(Clone, Default)]
struct RecordingIo {
    writes: Arc<AtomicUsize>,
    bytes: Arc<Mutex<Vec<u8>>>,
}

impl AsyncRead for RecordingIo {
    fn poll_read(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        _: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Poll::Pending
    }
}

impl AsyncWrite for RecordingIo {
    fn poll_write(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        self.bytes.lock().unwrap().extend_from_slice(buf);
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

fn text(msg: Message) -> String {
    match msg {
        Message::Text(bytes) => String::from_utf8(bytes.to_vec()).unwrap(),
        other => panic!("expected text, got {other:?}"),
    }
}

fn config() -> Config {
    Config::builder().auto_ping(false).idle_timeout(0).build()
}

#[tokio::test]
async fn batch_is_one_write_in_order() {
    let io = RecordingIo::default();
    let (_reader, mut writer) = WebSocketStream::server(io.clone(), config()).split();
    writer
        .send_batch(&[
            Message::text("a"),
            Message::binary(vec![1, 2]),
            Message::text("bc"),
        ])
        .await
        .unwrap();
    assert_eq!(io.writes.load(Ordering::SeqCst), 1);
    assert_eq!(
        *io.bytes.lock().unwrap(),
        [0x81, 1, b'a', 0x82, 2, 1, 2, 0x81, 2, b'b', b'c']
    );
    writer.send_batch(&[]).await.unwrap();
    assert_eq!(io.writes.load(Ordering::SeqCst), 1);
    assert!(!writer.is_closed());
}

#[tokio::test]
async fn close_in_batch_follows_earlier_frames_and_ends_it() {
    let io = RecordingIo::default();
    let (_reader, mut writer) = WebSocketStream::server(io.clone(), config()).split();
    let result = writer
        .send_batch(&[
            Message::text("a"),
            Message::Close(Some(CloseReason::new(1000, ""))),
            Message::text("after"),
        ])
        .await;
    assert!(result.is_err(), "frames after Close must not be sent");
    assert_eq!(
        *io.bytes.lock().unwrap(),
        [0x81, 1, b'a', 0x88, 2, 0x03, 0xe8]
    );
    assert!(writer.is_closed());
}

#[tokio::test]
async fn batch_round_trips_to_client() {
    let (server_io, client_io) = tokio::io::duplex(1 << 16);
    let (_reader, mut writer) = WebSocketStream::server(server_io, config()).split();
    let mut client = WebSocketStream::client(client_io, config());
    let batch: Vec<Message> = (0..50).map(|i| Message::text(format!("m{i}"))).collect();
    writer.send_batch(&batch).await.unwrap();
    for i in 0..50 {
        let got = client.next().await.unwrap().unwrap();
        assert_eq!(text(got), format!("m{i}"));
    }
}

#[cfg(feature = "permessage-deflate")]
#[tokio::test]
async fn compressed_batch_round_trips_to_client() {
    use sockudo_ws::CompressedWebSocketStream;
    let (server_io, client_io) = tokio::io::duplex(1 << 16);
    let (_reader, mut writer) =
        CompressedWebSocketStream::server(server_io, config(), Default::default()).split();
    let mut client = CompressedWebSocketStream::client(client_io, config(), Default::default());
    let batch: Vec<Message> = (0..20)
        .map(|i| Message::text(format!("{i}:{}", "x".repeat(200))))
        .collect();
    writer.send_batch(&batch).await.unwrap();
    for msg in &batch {
        assert_eq!(
            text(client.next().await.unwrap().unwrap()),
            text(msg.clone())
        );
    }
}

#[tokio::test]
async fn cancelled_partial_batch_closes_connection() {
    let (io, mut peer) = tokio::io::duplex(8);
    let (_reader, mut writer) = WebSocketStream::server(io, config()).split();
    {
        let batch = [Message::binary(vec![42; 64]), Message::text("second")];
        let send = writer.send_batch(&batch);
        tokio::pin!(send);
        assert!(poll!(&mut send).is_pending());
    }
    let mut prefix = [0; 8];
    peer.read_exact(&mut prefix).await.unwrap();
    assert_eq!(&prefix[..2], &[0x82, 64]);
    assert!(writer.is_closed());
    assert!(matches!(
        writer.send_batch(&[Message::text("next")]).await,
        Err(Error::ConnectionClosed)
    ));
}
