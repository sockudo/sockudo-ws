#![cfg(feature = "compio-runtime")]
//! `feed` on the native Compio streams: fed frames share one transport write
//! with the next flush/send, keep wire order, and respect the coalescing threshold.

use bytes::{Bytes, BytesMut};
use compio::buf::{BufResult, IoBuf, IoBufMut};
use compio::io::{AsyncRead, AsyncWrite, util::Splittable};
use sockudo_ws::{Config, Message, Role, protocol::Protocol};
use std::{cell::RefCell, io, rc::Rc, time::Duration};

/// Records every transport write; reads never complete.
#[derive(Clone, Default)]
struct RecordingIo(Rc<RefCell<Vec<Vec<u8>>>>);
impl AsyncRead for RecordingIo {
    async fn read<B: IoBufMut>(&mut self, _buf: B) -> BufResult<usize, B> {
        std::future::pending().await
    }
}
impl AsyncWrite for RecordingIo {
    async fn write<B: IoBuf>(&mut self, buf: B) -> BufResult<usize, B> {
        let bytes = buf.as_init().to_vec();
        let len = bytes.len();
        self.0.borrow_mut().push(bytes);
        BufResult(Ok(len), buf)
    }
    async fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
    async fn shutdown(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl Splittable for RecordingIo {
    type ReadHalf = Self;
    type WriteHalf = Self;
    fn split(self) -> (Self, Self) {
        (self.clone(), self)
    }
}
impl RecordingIo {
    fn writes(&self) -> usize {
        self.0.borrow().len()
    }
    /// Decode everything written so far as a client would.
    fn messages(&self) -> Vec<Message> {
        let mut wire = BytesMut::from(self.0.borrow().concat().as_slice());
        let messages = Protocol::new(Role::Client, 1 << 20, 1 << 20)
            .process(&mut wire)
            .unwrap();
        assert!(wire.is_empty(), "trailing partial frame");
        messages
    }
}

fn config() -> Config {
    Config::builder().auto_ping(false).idle_timeout(0).build()
}
fn binary(i: usize) -> Message {
    Message::Binary(Bytes::from(vec![i as u8; 100]))
}
fn assert_in_order(messages: &[Message], count: usize) {
    assert_eq!(messages.len(), count);
    for (i, message) in messages.iter().enumerate() {
        assert_eq!(message.as_bytes(), &vec![i as u8; 100][..], "message {i}");
    }
}
/// Let a split writer's driver task drain queued requests.
async fn settle() {
    compio::time::sleep(Duration::from_millis(10)).await;
}

macro_rules! feed_cases {
    ($module:ident, $make:expr) => {
        mod $module {
            use super::*;

            #[compio::test]
            async fn feeds_share_one_write_with_flush() {
                let io = RecordingIo::default();
                let (mut writer, _guard) = ($make)(io.clone(), config());
                for i in 0..16 {
                    writer.feed(binary(i)).await.unwrap();
                }
                settle().await;
                assert_eq!(io.writes(), 0, "fed frames wait for flush");
                writer.flush().await.unwrap();
                assert_eq!(io.writes(), 1);
                assert_in_order(&io.messages(), 16);
            }

            #[compio::test]
            async fn send_carries_earlier_feeds_in_order() {
                let io = RecordingIo::default();
                let (mut writer, _guard) = ($make)(io.clone(), config());
                for i in 0..3 {
                    writer.feed(binary(i)).await.unwrap();
                }
                writer.send(binary(3)).await.unwrap();
                assert_eq!(io.writes(), 1);
                assert_in_order(&io.messages(), 4);
            }

            #[compio::test]
            async fn feeds_write_at_the_backpressure_threshold() {
                let io = RecordingIo::default();
                let config = Config::builder()
                    .auto_ping(false)
                    .idle_timeout(0)
                    .max_backpressure(1024)
                    .build();
                let (mut writer, _guard) = ($make)(io.clone(), config);
                // 102-byte frames: the 11th crosses 1024 bytes.
                for i in 0..20 {
                    writer.feed(binary(i)).await.unwrap();
                }
                settle().await;
                assert_eq!(io.writes(), 1, "one write at the threshold, no flush yet");
                writer.flush().await.unwrap();
                assert_eq!(io.writes(), 2);
                assert_in_order(&io.messages(), 20);
            }

            #[compio::test]
            async fn coalescing_off_writes_every_feed() {
                let io = RecordingIo::default();
                let config = Config::builder()
                    .auto_ping(false)
                    .idle_timeout(0)
                    .write_coalescing(false)
                    .build();
                let (mut writer, _guard) = ($make)(io.clone(), config);
                for i in 0..3 {
                    writer.feed(binary(i)).await.unwrap();
                }
                writer.flush().await.unwrap();
                assert_eq!(io.writes(), 3);
                assert_in_order(&io.messages(), 3);
            }

            #[compio::test]
            async fn fed_close_is_sent_immediately() {
                let io = RecordingIo::default();
                let (mut writer, _guard) = ($make)(io.clone(), config());
                writer.feed(binary(0)).await.unwrap();
                writer
                    .feed(Message::Close(Some(sockudo_ws::error::CloseReason::new(
                        1000, "",
                    ))))
                    .await
                    .unwrap();
                assert_eq!(io.writes(), 1, "Close flushes the fed frame with it");
                let messages = io.messages();
                assert_eq!(messages.len(), 2);
                assert!(messages[1].is_close());
                assert!(writer.feed(binary(1)).await.is_err());
            }
        }
    };
}

feed_cases!(unified, |io, config| (
    sockudo_ws::CompioWebSocketStream::server(io, config),
    ()
));
feed_cases!(split, |io, config| {
    let (reader, writer) = sockudo_ws::CompioWebSocketStream::server(io, config).split();
    (writer, reader)
});
#[cfg(feature = "permessage-deflate")]
fn uncompressed() -> sockudo_ws::DeflateConfig {
    sockudo_ws::DeflateConfig {
        compression_threshold: usize::MAX,
        ..Default::default()
    }
}
#[cfg(feature = "permessage-deflate")]
feed_cases!(compressed, |io, config| (
    sockudo_ws::compio::CompioCompressedWebSocketStream::server(io, config, uncompressed()),
    ()
));
#[cfg(feature = "permessage-deflate")]
feed_cases!(compressed_split, |io, config| {
    let (reader, writer) =
        sockudo_ws::compio::CompioCompressedWebSocketStream::server(io, config, uncompressed())
            .split();
    (writer, reader)
});

#[compio::test]
async fn unified_next_flushes_fed_output_before_reading() {
    let io = RecordingIo::default();
    let mut ws = sockudo_ws::CompioWebSocketStream::server(io.clone(), config());
    ws.feed(binary(0)).await.unwrap();
    assert_eq!(io.writes(), 0);
    // The transport never yields input; next() must still emit the fed frame.
    let waited = compio::time::timeout(Duration::from_millis(20), ws.next()).await;
    assert!(waited.is_err(), "no input to deliver");
    assert_eq!(io.writes(), 1);
    assert_in_order(&io.messages(), 1);
}
