#![cfg(feature = "tokio-runtime")]

use sockudo_ws::{Config, Error, WebSocketStream};
use tokio::io::AsyncWriteExt;

#[cfg_attr(not(feature = "test-util"), ignore = "requires test-util clock")]
#[tokio::test(start_paused = true)]
async fn elapsed_idle_timeout_precedes_ready_transport_data() {
    let (io, mut peer) = tokio::io::duplex(128);
    let config = Config::builder().auto_ping(false).idle_timeout(1).build();
    let (mut reader, _writer) = WebSocketStream::client(io, config).split();

    peer.write_all(b"\x82\x01a").await.unwrap();
    tokio::task::yield_now().await;
    tokio::time::advance(std::time::Duration::from_secs(2)).await;
    tokio::task::yield_now().await;

    assert!(matches!(reader.next().await, Some(Err(Error::IdleTimeout))));
    assert!(reader.next().await.is_none());
}

macro_rules! drain_after_failed_pong {
    ($name:ident, $client:expr) => {
        #[tokio::test]
        async fn $name() {
            let (io, mut peer) = tokio::io::duplex(65536);
            let config = Config::builder().auto_ping(false).idle_timeout(0).build();
            let (mut reader, writer) = ($client)(io, config).split();
            // The peer cannot receive our Pong, but complete messages are
            // still queued both in the decoder and in the transport.
            peer.write_all(b"\x89\x01p\x82\x01a").await.unwrap();
            for byte in 1..=3 {
                peer.write_all(b"\x82\x7e\x40\x00").await.unwrap();
                peer.write_all(&[byte; 16384]).await.unwrap();
            }
            peer.write_all(b"\x82\x02z").await.unwrap();
            drop(peer);

            tokio::time::timeout(std::time::Duration::from_secs(1), async {
                assert!(reader.next().await.unwrap().unwrap().is_ping());
                while !writer.is_closed() {
                    tokio::task::yield_now().await;
                }
                assert_eq!(reader.next().await.unwrap().unwrap().as_bytes(), b"a");
                for byte in 1..=3 {
                    assert_eq!(
                        reader.next().await.unwrap().unwrap().as_bytes(),
                        &[byte; 16384]
                    );
                }
                assert!(reader.next().await.is_none());
            })
            .await
            .unwrap();
        }
    };
}

drain_after_failed_pong!(plain_drains_after_failed_pong, WebSocketStream::client);

#[cfg(feature = "permessage-deflate")]
drain_after_failed_pong!(deflate_drains_after_failed_pong, |io, config| {
    sockudo_ws::CompressedWebSocketStream::client(io, config, Default::default())
});

#[tokio::test]
async fn failed_pong_wakes_reader_without_waiting_for_peer_eof() {
    let (input, mut peer) = tokio::io::duplex(64);
    let (output, other) = tokio::io::duplex(64);
    drop(other);
    let io = tokio::io::join(input, output);
    let (mut reader, mut writer) = WebSocketStream::client(io, Config::default()).split();

    peer.write_all(b"\x89\x00").await.unwrap();
    assert!(reader.next().await.unwrap().unwrap().is_ping());
    let end = tokio::time::timeout(std::time::Duration::from_secs(1), reader.next()).await;
    assert!(end.unwrap().is_none());
    assert!(matches!(writer.flush().await, Err(Error::ConnectionClosed)));
}

#[cfg_attr(not(feature = "test-util"), ignore = "requires test-util clock")]
#[tokio::test(start_paused = true)]
async fn abandoned_drain_releases_transport_at_close_timeout() {
    let (input, mut peer) = tokio::io::duplex(64);
    let (output, other) = tokio::io::duplex(64);
    drop(other);
    let io = tokio::io::join(input, output);
    let config = Config::builder().close_timeout(1).build();
    let (mut reader, writer) = WebSocketStream::client(io, config).split();

    peer.write_all(b"\x89\x00\x82\x01x").await.unwrap();
    assert!(reader.next().await.unwrap().unwrap().is_ping());
    tokio::task::yield_now().await;
    assert!(writer.is_closed());
    peer.write_all(b"\x82\x01y").await.unwrap();
    tokio::time::advance(std::time::Duration::from_secs(2)).await;
    tokio::task::yield_now().await;
    assert!(peer.write_all(b"\x82\x01z").await.is_err());
    assert!(reader.next().await.is_none());
}
