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

#[tokio::test(start_paused = true)]
async fn abandoned_drain_releases_transport_at_close_timeout() {
    let (input, mut peer) = tokio::io::duplex(64);
    let (output, other) = tokio::io::duplex(64);
    drop(other);
    let io = tokio::io::join(input, output);
    let config = Config::builder()
        .auto_ping(false)
        .idle_timeout(0)
        .close_timeout(1)
        .build();
    let (mut reader, writer) = WebSocketStream::client(io, config).split();

    peer.write_all(b"\x89\x00\x82\x01x").await.unwrap();
    assert!(reader.next().await.unwrap().unwrap().is_ping());
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while !writer.is_closed() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    peer.write_all(b"\x82\x01y").await.unwrap();
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    assert!(peer.write_all(b"\x82\x01z").await.is_err());
    assert!(reader.next().await.is_none());
}

#[cfg_attr(not(feature = "test-util"), ignore = "requires test-util clock")]
#[tokio::test(start_paused = true)]
async fn failed_automatic_ping_preserves_unread_data() {
    let (io, mut peer) = tokio::io::duplex(64);
    let config = Config::builder().ping_interval(1).idle_timeout(0).build();
    let (mut reader, writer) = WebSocketStream::client(io, config).split();
    peer.write_all(b"\x82\x01x").await.unwrap();
    drop(peer);
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    assert!(writer.is_closed());
    assert_eq!(reader.next().await.unwrap().unwrap().as_bytes(), b"x");
    assert!(reader.next().await.is_none());
}

#[tokio::test]
async fn failed_batch_wakes_reader_and_rejects_further_writes() {
    let (input, mut peer) = tokio::io::duplex(64);
    let (output, other) = tokio::io::duplex(64);
    drop(other);
    let io = tokio::io::join(input, output);
    let (mut reader, mut writer) = WebSocketStream::client(io, Config::default()).split();
    peer.write_all(b"\x82\x01x").await.unwrap();
    let frame = sockudo_ws::Message::text("ping");
    assert!(writer.send_batch(&[frame]).await.is_err());
    assert!(matches!(writer.flush().await, Err(Error::ConnectionClosed)));
    assert_eq!(reader.next().await.unwrap().unwrap().as_bytes(), b"x");
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(1), reader.next())
            .await
            .unwrap()
            .is_none()
    );
}

#[cfg(feature = "rustls-webpki-roots")]
#[tokio::test]
async fn failed_application_send_preserves_complete_tls_records() {
    use std::sync::Arc;
    use tokio_rustls::{TlsAcceptor, TlsConnector};

    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der());
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert.cert.der().clone()).unwrap();
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let server = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert.cert.der().clone()], key.into())
        .unwrap();
    let client = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let acceptor = TlsAcceptor::from(Arc::new(server));
    let connector = TlsConnector::from(Arc::new(client));
    let (a, b) = tokio::io::duplex(65536);
    let (client, server) = tokio::join!(
        connector.connect("localhost".try_into().unwrap(), a),
        acceptor.accept(b)
    );
    let mut peer = server.unwrap();
    peer.write_all(b"\x82\x01a").await.unwrap();
    peer.flush().await.unwrap();
    peer.write_all(b"\x82\x01b\x82\x02z").await.unwrap();
    peer.flush().await.unwrap();
    drop(peer);

    let (mut reader, mut writer) =
        WebSocketStream::client(client.unwrap(), Config::default()).split();
    assert!(
        writer
            .send(sockudo_ws::Message::text("ping"))
            .await
            .is_err()
    );
    for byte in *b"ab" {
        assert_eq!(reader.next().await.unwrap().unwrap().as_bytes(), &[byte]);
    }
    assert!(matches!(
        reader.next().await,
        Some(Err(Error::ConnectionClosed))
    ));
    assert!(reader.next().await.is_none());
}

#[tokio::test(start_paused = true)]
async fn failed_flush_starts_drain_deadline_on_idle_driver() {
    let (input, mut peer) = tokio::io::duplex(64);
    let (output, other) = tokio::io::duplex(64);
    let mut buffered = tokio::io::BufWriter::new(output);
    buffered.write_all(b"pending").await.unwrap();
    drop(other);
    let config = Config::builder()
        .close_timeout(1)
        .auto_ping(false)
        .idle_timeout(0)
        .build();
    let (mut reader, mut writer) =
        WebSocketStream::client(tokio::io::join(input, buffered), config).split();
    tokio::task::yield_now().await;
    peer.write_all(b"\x82\x01x").await.unwrap();
    assert!(writer.flush().await.is_err());
    assert_eq!(reader.next().await.unwrap().unwrap().as_bytes(), b"x");
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    assert!(peer.write_all(b"\x82\x01y").await.is_err());
    assert!(reader.next().await.is_none());
}

macro_rules! split_control_cases {
    ($module:ident, $client:expr) => {
        mod $module {
            use super::*;
            use std::time::Duration;
            use tokio::io::AsyncReadExt;
            use tokio::time::timeout;

            #[rstest::rstest]
            #[case::open(false)]
            #[case::draining(true)]
            #[tokio::test]
            async fn close_ends_input_before_the_next_read(#[case] draining: bool) {
                // Two immediately ready reads, with no driver turn between calls.
                let input = (&b"\x88\x00"[..]).chain(&b"\x82\x01x"[..]);
                let (output, peer) = tokio::io::duplex(64);
                let (mut reader, mut writer) =
                    ($client)(tokio::io::join(input, output), Config::default()).split();
                let mut peer = Some(peer);
                if draining {
                    drop(peer.take());
                    assert!(writer.send_text("fail").await.is_err());
                }
                assert!(reader.next().await.unwrap().unwrap().is_close());
                // Cancelling a wait for the reply must not reopen input.
                assert!(futures_util::poll!(std::pin::pin!(reader.next())).is_pending());
                assert!(reader.next().await.is_none());
                if let Some(mut peer) = peer {
                    let mut reply = Vec::new();
                    peer.read_to_end(&mut reply).await.unwrap();
                    assert_eq!(reply.len(), 6);
                    assert_eq!(reply[0], 0x88);
                }
            }

            #[rstest::rstest]
            #[case::waiting(false)]
            #[case::cancelled(true)]
            #[tokio::test]
            async fn failed_send_releases_a_waiting_control_handoff(#[case] cancel: bool) {
                let (input, mut peer) = tokio::io::duplex(512);
                let (output, other) = tokio::io::duplex(64);
                drop(other);
                let (mut reader, mut writer) =
                    ($client)(tokio::io::join(input, output), Config::default()).split();
                for i in 0..64 {
                    peer.write_all(&[0x8a, 1, i]).await.unwrap();
                }
                // Fill the queue without letting the driver consume it.
                tokio::task::unconstrained(async {
                    for i in 0..64 {
                        let mut next = Box::pin(reader.next());
                        if futures_util::poll!(&mut next).is_pending() {
                            assert!(writer.send_text("fail").await.is_err());
                            if cancel {
                                drop(next);
                                next = Box::pin(reader.next());
                            }
                            let msg = timeout(Duration::from_secs(1), next).await.unwrap();
                            assert_eq!(msg.unwrap().unwrap().as_bytes(), &[i]);
                            return;
                        }
                    }
                    panic!("expected a waiting hand-off");
                })
                .await;
            }

            #[tokio::test]
            async fn failed_send_drains_controls_and_stops_at_pending() {
                let (input, mut peer) = tokio::io::duplex(512);
                let (output, other) = tokio::io::duplex(64);
                drop(other);
                let (mut reader, mut writer) =
                    ($client)(tokio::io::join(input, output), Config::default()).split();
                peer.write_all(&b"\x89\x00\x8a\x00".repeat(40))
                    .await
                    .unwrap();
                assert!(writer.send_text("fail").await.is_err());
                timeout(Duration::from_secs(1), async {
                    for _ in 0..40 {
                        assert!(reader.next().await.unwrap().unwrap().is_ping());
                        assert!(reader.next().await.unwrap().unwrap().is_pong());
                    }
                    assert!(reader.next().await.is_none());
                })
                .await
                .unwrap();
            }
        }
    };
}

split_control_cases!(plain, WebSocketStream::client);

#[cfg(feature = "permessage-deflate")]
split_control_cases!(compressed, |io, config| {
    sockudo_ws::CompressedWebSocketStream::client(io, config, Default::default())
});

#[cfg(feature = "permessage-deflate")]
#[tokio::test]
async fn accepted_close_truncates_a_malformed_batch_after_write_failure() {
    let (io, mut peer) = tokio::io::duplex(64);
    let (mut reader, mut writer) =
        sockudo_ws::CompressedWebSocketStream::client(io, Config::default(), Default::default())
            .split();
    peer.write_all(b"\x82\x01a\x88\x00\x83\x00").await.unwrap();
    drop(peer);
    assert!(writer.send_text("fail").await.is_err());
    assert_eq!(reader.next().await.unwrap().unwrap().as_bytes(), b"a");
    assert!(reader.next().await.unwrap().unwrap().is_close());
    assert!(reader.next().await.is_none());
}

#[cfg(feature = "permessage-deflate")]
#[tokio::test]
async fn failed_pong_preserves_controls_before_a_parse_error() {
    use tokio::io::AsyncReadExt;

    let (input, mut peer) = tokio::io::duplex(64);
    let (output, other) = tokio::io::duplex(64);
    drop(other);
    let (mut reader, _writer) = sockudo_ws::CompressedWebSocketStream::client(
        tokio::io::join(input, output),
        Config::default(),
        Default::default(),
    )
    .split();
    peer.write_all(b"\x89\x011\x89\x012\x82\x01a\x83\x00")
        .await
        .unwrap();
    assert_eq!(reader.next().await.unwrap().unwrap().as_bytes(), b"1");
    // Wait until the driver has released the transport before taking the tail.
    assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
    assert_eq!(reader.next().await.unwrap().unwrap().as_bytes(), b"2");
    assert_eq!(reader.next().await.unwrap().unwrap().as_bytes(), b"a");
    assert!(matches!(
        reader.next().await,
        Some(Err(Error::InvalidFrame(_)))
    ));
    assert!(reader.next().await.is_none());
}

#[rstest::rstest]
#[case::zero(0)]
#[case::late_driver(1)]
#[tokio::test(start_paused = true)]
async fn drain_budget_starts_at_write_failure(#[case] seconds: u32) {
    use std::time::Duration;

    let (io, mut peer) = tokio::io::duplex(64);
    let config = Config::builder()
        .auto_ping(false)
        .idle_timeout(0)
        .close_timeout(seconds)
        .build();
    let (mut reader, mut writer) = WebSocketStream::client(io, config).split();
    peer.write_all(b"\x82\x01a\x82\x01b").await.unwrap();
    drop(peer);
    assert_eq!(reader.next().await.unwrap().unwrap().as_bytes(), b"a");
    tokio::time::advance(Duration::from_micros(500)).await;
    let mut send = std::pin::pin!(writer.send_text("fail"));
    if seconds == 0 {
        // No driver turn yet. Even buffered input must be unavailable.
        assert!(futures_util::poll!(&mut send).is_pending());
        assert!(futures_util::poll!(std::pin::pin!(reader.next())).is_pending());
        assert!(send.await.is_err());
    } else {
        assert!(send.await.is_err());
        // Move time before the driver handles the failure.
        tokio::time::advance(Duration::from_secs(2)).await;
    }
    assert!(reader.next().await.is_none());
}

#[cfg(feature = "permessage-deflate")]
#[tokio::test(start_paused = true)]
async fn drain_expiry_preserves_the_prefix_of_an_already_parsed_error() {
    let (io, mut peer) = tokio::io::duplex(64);
    let config = Config::builder()
        .auto_ping(false)
        .idle_timeout(0)
        .close_timeout(1)
        .build();
    let (mut reader, mut writer) =
        sockudo_ws::CompressedWebSocketStream::client(io, config, Default::default()).split();
    peer.write_all(b"\x82\x01a\x89\x01p\x82\x01b\x83\x00")
        .await
        .unwrap();
    drop(peer);
    assert!(writer.send_text("fail").await.is_err());
    assert_eq!(reader.next().await.unwrap().unwrap().as_bytes(), b"a");
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    assert!(reader.next().await.unwrap().unwrap().is_ping());
    assert_eq!(reader.next().await.unwrap().unwrap().as_bytes(), b"b");
    assert!(matches!(
        reader.next().await,
        Some(Err(Error::InvalidFrame(_)))
    ));
    assert!(reader.next().await.is_none());
}
