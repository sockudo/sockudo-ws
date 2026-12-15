#![cfg(feature = "tokio-runtime")]

use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use futures_util::FutureExt;
use sockudo_ws::{Config, Error, WebSocketStream};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, ReadBuf};
use tokio::sync::Notify;

struct WriteGate {
    remaining: AtomicUsize,
    flush_polls: AtomicUsize,
    bytes: Mutex<Vec<u8>>,
    blocked: Notify,
    shutdown_started: Notify,
    dropped: AtomicBool,
}

struct GatedIo {
    input: DuplexStream,
    fail_flush: bool,
    panic_on_write: bool,
    drop_gate: Option<(Arc<Notify>, std::sync::mpsc::Receiver<()>)>,
    gate: Arc<WriteGate>,
}

impl AsyncRead for GatedIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.input).poll_read(cx, buf)
    }
}

impl AsyncWrite for GatedIo {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        assert!(!self.panic_on_write, "injected control write panic");
        let count = bytes.len().min(self.gate.remaining.load(Ordering::Relaxed));
        if count == 0 {
            self.gate.blocked.notify_one();
            return Poll::Pending;
        }
        self.gate
            .bytes
            .lock()
            .unwrap()
            .extend_from_slice(&bytes[..count]);
        self.gate.remaining.fetch_sub(count, Ordering::Relaxed);
        Poll::Ready(Ok(count))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        assert!(!self.panic_on_write, "injected flush panic");
        let polls = self.gate.flush_polls.fetch_add(1, Ordering::Relaxed);
        if !self.fail_flush {
            return Poll::Ready(Ok(()));
        }
        if polls == 0 {
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.gate.shutdown_started.notify_one();
        Poll::Pending
    }
}

impl Drop for GatedIo {
    fn drop(&mut self) {
        if let Some((started, release)) = self.drop_gate.take() {
            started.notify_one();
            let _ = release.recv_timeout(Duration::from_secs(5));
        }
        self.gate.dropped.store(true, Ordering::Relaxed);
    }
}

fn connection(write_limit: usize) -> (GatedIo, DuplexStream, Arc<WriteGate>) {
    let (input, peer) = tokio::io::duplex(4096);
    let gate = Arc::new(WriteGate {
        remaining: AtomicUsize::new(write_limit),
        flush_polls: AtomicUsize::new(0),
        bytes: Mutex::new(Vec::new()),
        blocked: Notify::new(),
        shutdown_started: Notify::new(),
        dropped: AtomicBool::new(false),
    });
    (
        GatedIo {
            input,
            fail_flush: false,
            panic_on_write: false,
            drop_gate: None,
            gate: gate.clone(),
        },
        peer,
        gate,
    )
}

#[rstest::rstest]
#[case::before_first_poll(false)]
#[case::during_pong(true)]
fn losing_the_driver_releases_io_and_stops_both_halves(#[case] started: bool) {
    let (io, mut peer, gate) = connection(0);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (mut reader, mut writer) = {
        let _entered = runtime.enter();
        WebSocketStream::client(io, Config::default()).split()
    };
    if started {
        runtime.block_on(async {
            peer.write_all(b"\x89\x00").await.unwrap();
            assert!(reader.next().await.unwrap().unwrap().is_ping());
            gate.blocked.notified().await;
        });
    }
    drop(runtime);
    assert!(gate.dropped.load(Ordering::Relaxed));
    assert!(reader.is_closed() && writer.is_closed());
    assert!(matches!(reader.next().now_or_never(), Some(None)));
    assert!(matches!(
        writer.send_text("late").now_or_never(),
        Some(Err(Error::ConnectionClosed))
    ));
}

#[cfg(panic = "unwind")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn panicking_flush_reports_io_error_to_the_other_task() {
    let (mut io, _peer, gate) = connection(64);
    io.panic_on_write = true;
    let (mut reader, mut writer) = WebSocketStream::client(io, Config::default()).split();
    // Keep the writer alive so its destructor cannot close the connection
    // between poisoning the transport and polling the reader.
    let writer = tokio::spawn(async move {
        let flush = std::panic::AssertUnwindSafe(writer.flush());
        assert!(flush.catch_unwind().await.is_err());
        writer
    })
    .await
    .unwrap();
    assert!(matches!(
        reader.next().now_or_never(),
        Some(Some(Err(Error::Io(_))))
    ));
    assert!(reader.next().await.is_none());
    assert!(writer.is_closed());
    assert!(gate.dropped.load(Ordering::Relaxed));
}

#[tokio::test]
async fn driver_exit_stops_new_io_before_transport_destruction() {
    let (mut io, _peer, gate) = connection(64);
    let started = Arc::new(Notify::new());
    let (release, wait) = std::sync::mpsc::channel();
    io.drop_gate = Some((started.clone(), wait));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let (reader, mut writer) = {
        let _entered = runtime.enter();
        WebSocketStream::client(io, Config::default()).split()
    };
    let exit = tokio::task::spawn_blocking(move || drop(runtime));
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .unwrap();
    assert!(reader.is_closed() && writer.is_closed());
    assert!(!gate.dropped.load(Ordering::Relaxed));
    assert!(writer.flush().now_or_never().is_none());
    release.send(()).unwrap();
    exit.await.unwrap();
    assert!(matches!(writer.flush().await, Err(Error::ConnectionClosed)));
}

#[cfg(panic = "unwind")]
#[tokio::test(start_paused = true)]
async fn panicking_pong_releases_the_poisoned_transport_and_wakes_the_reader() {
    let (mut io, mut peer, gate) = connection(64);
    io.panic_on_write = true;
    let (mut reader, _writer) = WebSocketStream::client(io, Config::default()).split();
    peer.write_all(b"\x89\x00").await.unwrap();
    assert!(reader.next().await.unwrap().unwrap().is_ping());
    assert!(
        tokio::time::timeout(Duration::from_secs(1), reader.next())
            .await
            .unwrap()
            .is_none()
    );
    assert!(gate.dropped.load(Ordering::Relaxed));
}

#[cfg(feature = "test-util")]
#[test]
fn losing_the_driver_during_shutdown_preserves_the_timeout() {
    let (io, _peer, gate) = connection(usize::MAX);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap();
    let (mut reader, _writer) = runtime.block_on(async {
        let config = Config::builder().auto_ping(false).idle_timeout(1).build();
        let halves = WebSocketStream::client(io, config).split();
        gate.shutdown_started.notified().await;
        halves
    });
    drop(runtime);
    assert!(gate.dropped.load(Ordering::Relaxed));
    assert!(matches!(
        reader.next().now_or_never(),
        Some(Some(Err(Error::IdleTimeout)))
    ));
}

#[tokio::test]
async fn dropping_the_reader_prevents_flush_before_the_driver_runs() {
    let (io, _peer, gate) = connection(64);
    let (reader, mut writer) = WebSocketStream::client(io, Config::default()).split();
    drop(reader);
    assert!(writer.is_closed());
    assert!(matches!(writer.flush().await, Err(Error::ConnectionClosed)));
    assert_eq!(gate.flush_polls.load(Ordering::Relaxed), 0);
}

#[cfg(feature = "permessage-deflate")]
#[tokio::test]
async fn dropping_compressed_reader_stops_writes_before_the_driver_runs() {
    let (io, _peer, gate) = connection(64);
    let (reader, mut writer) =
        sockudo_ws::CompressedWebSocketStream::client(io, Config::default(), Default::default())
            .split();
    drop(reader);
    assert!(writer.is_closed());
    assert!(matches!(writer.flush().await, Err(Error::ConnectionClosed)));
    assert_eq!(gate.flush_polls.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn cancelling_a_pending_flush_prevents_a_second_transport_poll() {
    let (mut io, _peer, gate) = connection(64);
    io.fail_flush = true;
    let (reader, mut writer) = WebSocketStream::client(io, Config::default()).split();
    let mut flush = std::pin::pin!(writer.flush());
    assert!(futures_util::poll!(&mut flush).is_pending());
    drop(reader);
    assert!(matches!(flush.await, Err(Error::ConnectionClosed)));
    assert_eq!(gate.flush_polls.load(Ordering::Relaxed), 1);
}

#[cfg(feature = "permessage-deflate")]
#[rstest::rstest]
#[case::peer_close(b"\x88\x00")]
#[case::pending_parse_error(b"\x82\x01a\x83\x00")]
#[tokio::test(start_paused = true)]
async fn failed_flush_during_read_close_stops_output_and_releases_io(#[case] bytes: &[u8]) {
    let (mut io, mut peer, gate) = connection(64);
    io.fail_flush = true;
    let config = Config::builder().auto_ping(false).idle_timeout(0).build();
    let (mut reader, mut writer) =
        sockudo_ws::CompressedWebSocketStream::client(io, config, Default::default()).split();
    let mut flush = std::pin::pin!(writer.flush());
    assert!(futures_util::poll!(&mut flush).is_pending());
    peer.write_all(bytes).await.unwrap();
    let first = reader.next().await.unwrap().unwrap();
    let failed = async {
        assert!(matches!(flush.await, Err(Error::ConnectionClosed)));
        assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
    };
    tokio::time::timeout(Duration::from_secs(1), failed)
        .await
        .unwrap();
    assert!(gate.dropped.load(Ordering::Relaxed));
    assert_eq!(gate.flush_polls.load(Ordering::Relaxed), 2);
    assert!(gate.bytes.lock().unwrap().is_empty());
    if first.is_binary() {
        assert!(matches!(
            reader.next().await,
            Some(Err(Error::InvalidFrame(_)))
        ));
    } else {
        assert!(first.is_close());
    }
    assert!(reader.next().await.is_none());
}

#[tokio::test(start_paused = true)]
async fn dropping_writer_interrupts_peer_close_shutdown() {
    let (io, mut peer, gate) = connection(64);
    let (mut reader, writer) = WebSocketStream::client(io, Config::default()).split();
    peer.write_all(b"\x88\x00").await.unwrap();
    assert!(reader.next().await.unwrap().unwrap().is_close());
    gate.shutdown_started.notified().await;
    drop(writer);
    let end = tokio::time::timeout(Duration::from_secs(1), reader.next()).await;
    assert!(end.unwrap().is_none());
    assert!(gate.dropped.load(Ordering::Relaxed));
}

#[cfg(feature = "test-util")]
#[tokio::test(start_paused = true)]
async fn dropping_reader_interrupts_shutdown_without_replacing_idle_timeout() {
    let (io, _peer, gate) = connection(64);
    let config = Config::builder().auto_ping(false).idle_timeout(1).build();
    let (reader, mut writer) = WebSocketStream::client(io, config).split();
    gate.shutdown_started.notified().await;
    drop(reader);
    let result = tokio::time::timeout(Duration::from_secs(1), writer.flush()).await;
    assert!(matches!(result.unwrap(), Err(Error::IdleTimeout)));
    assert!(gate.dropped.load(Ordering::Relaxed));
}

#[tokio::test(start_paused = true)]
async fn dropping_reader_interrupts_wait_for_inflight_send_after_parse_error() {
    let (io, mut peer, gate) = connection(1);
    let (mut reader, mut writer) = WebSocketStream::client(io, Config::default()).split();
    // Keep the sink locked without polling the send again after cancellation.
    let mut send = std::pin::pin!(writer.send_text("partial"));
    assert!(futures_util::poll!(&mut send).is_pending());
    peer.write_all(b"\x83\x00").await.unwrap();
    assert!(matches!(
        reader.next().await,
        Some(Err(Error::InvalidFrame(_)))
    ));
    // Paused time advances only after the driver has exhausted its ready work.
    tokio::time::sleep(Duration::from_millis(1)).await;
    drop(reader);
    let mut byte = [0];
    let eof = tokio::time::timeout(Duration::from_secs(1), peer.read(&mut byte)).await;
    assert_eq!(eof.unwrap().unwrap(), 0);
    assert!(gate.dropped.load(Ordering::Relaxed));
}

#[rstest::rstest]
#[case::idle(false, false)]
#[case::drain(true, false)]
#[case::local_close(false, true)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terminal_waiters_stay_pending_until_drop_completes(
    #[case] drain: bool,
    #[case] local_close: bool,
) {
    let (mut io, mut peer, gate) = connection(64);
    let started = Arc::new(Notify::new());
    let (release, wait) = std::sync::mpsc::channel();
    io.drop_gate = Some((started.clone(), wait));
    io.fail_flush = drain;
    let config = Config::builder()
        .auto_ping(false)
        .idle_timeout(if drain || local_close { 0 } else { 1 })
        .close_timeout(if drain || local_close { 1 } else { 0 })
        .build();
    let (mut reader, mut writer) = WebSocketStream::client(io, config).split();
    if drain {
        assert!(matches!(writer.flush().await, Err(Error::ConnectionClosed)));
    } else if local_close {
        peer.write_all(b"\x82\x01a\x82\x01b").await.unwrap();
        assert!(reader.next().await.unwrap().unwrap().is_binary());
        writer.close(1000, "done").await.unwrap();
    }
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .unwrap();
    let mut read = std::pin::pin!(reader.next());
    let mut write = std::pin::pin!(writer.flush());
    assert!(futures_util::poll!(&mut read).is_pending());
    assert!(futures_util::poll!(&mut write).is_pending());
    release.send(()).unwrap();
    if drain || local_close {
        assert!(read.await.is_none());
        assert!(matches!(write.await, Err(Error::ConnectionClosed)));
    } else {
        assert!(matches!(read.await, Some(Err(Error::IdleTimeout))));
        assert!(matches!(write.await, Err(Error::IdleTimeout)));
    }
    assert!(gate.dropped.load(Ordering::Relaxed));
}

struct FailedRead;

impl AsyncRead for FailedRead {
    fn poll_read(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        _: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Poll::Ready(Err(io::Error::other("read failed")))
    }
}

#[rstest::rstest]
#[case::before_split(true)]
#[case::after_split(false)]
#[tokio::test(start_paused = true)]
async fn read_failure_releases_transport_with_live_handles(#[case] before_split: bool) {
    use futures_util::StreamExt;

    let (output, mut peer) = tokio::io::duplex(64);
    let config = Config::builder().auto_ping(false).idle_timeout(0).build();
    let mut ws = WebSocketStream::client(tokio::io::join(FailedRead, output), config);
    if before_split {
        assert!(matches!(ws.next().await, Some(Err(Error::Io(_)))));
    }
    let (mut reader, _writer) = ws.split();
    if !before_split {
        assert!(matches!(reader.next().await, Some(Err(Error::Io(_)))));
    }
    let mut buf = [0];
    let read = tokio::time::timeout(Duration::from_secs(1), peer.read(&mut buf))
        .await
        .unwrap();
    assert_eq!(read.unwrap(), 0);
    assert!(reader.next().await.is_none());
}

fn decode_client_frame(bytes: &[u8]) -> (u8, Vec<u8>) {
    assert!(bytes.len() >= 6);
    let payload_len = usize::from(bytes[1] & 0x7f);
    assert_eq!(bytes.len(), 6 + payload_len);
    assert_ne!(bytes[1] & 0x80, 0);
    let mask = &bytes[2..6];
    let payload = bytes[6..]
        .iter()
        .enumerate()
        .map(|(index, byte)| byte ^ mask[index % 4])
        .collect();
    (bytes[0] & 0x0f, payload)
}

#[cfg_attr(not(feature = "test-util"), ignore = "requires test-util clock")]
#[tokio::test(start_paused = true)]
async fn idle_timeout_releases_transport_before_reporting_terminal_error() {
    let (io, _peer, gate) = connection(3);
    let config = Config::builder().auto_ping(false).idle_timeout(1).build();
    let (mut reader, mut writer) = WebSocketStream::client(io, config).split();
    let read_gate = gate.clone();
    let read = tokio::spawn(async move {
        let result = reader.next().await;
        assert!(read_gate.dropped.load(Ordering::Relaxed));
        (reader, result)
    });
    let send = tokio::spawn(async move {
        let result = writer.send_text("incomplete frame").await;
        (writer, result)
    });

    gate.blocked.notified().await;
    tokio::time::advance(Duration::from_millis(1001)).await;

    let (_reader, result) = read.await.unwrap();
    assert!(matches!(result, Some(Err(Error::IdleTimeout))));
    let (mut writer, result) = send.await.unwrap();
    assert!(matches!(result, Err(Error::IdleTimeout)));
    assert_eq!(gate.bytes.lock().unwrap().len(), 3);
    assert!(matches!(
        writer.send_text("late").await,
        Err(Error::IdleTimeout)
    ));
}

#[cfg_attr(not(feature = "test-util"), ignore = "requires test-util clock")]
#[tokio::test(start_paused = true)]
async fn idle_timeout_closes_an_idle_sink_before_waking_a_queued_sender() {
    let (io, _peer, gate) = connection(usize::MAX);
    let config = Config::builder()
        .auto_ping(false)
        .idle_timeout(1)
        .close_timeout(1)
        .build();
    let (mut reader, mut writer) = WebSocketStream::client(io, config).split();
    let read_gate = gate.clone();
    let read = tokio::spawn(async move {
        let result = reader.next().await;
        assert!(read_gate.dropped.load(Ordering::Relaxed));
        result
    });

    tokio::time::advance(Duration::from_millis(1001)).await;
    gate.shutdown_started.notified().await;
    let send = tokio::spawn(async move { writer.send_text("late").await });
    tokio::task::yield_now().await;
    assert!(!send.is_finished());
    tokio::time::advance(Duration::from_millis(1001)).await;

    assert!(matches!(read.await.unwrap(), Some(Err(Error::IdleTimeout))));
    assert!(matches!(send.await.unwrap(), Err(Error::IdleTimeout)));
    assert!(gate.dropped.load(Ordering::Relaxed));
    let bytes = gate.bytes.lock().unwrap();
    let (opcode, payload) = decode_client_frame(&bytes);
    assert_eq!(opcode, 0x08);
    assert_eq!(&payload[..2], &1001u16.to_be_bytes());
    assert_eq!(&payload[2..], b"Connection idle timeout");
}

#[cfg_attr(not(feature = "test-util"), ignore = "requires test-util clock")]
#[tokio::test(start_paused = true)]
async fn peer_eof_during_timeout_shutdown_does_not_replace_the_timeout_cause() {
    let (io, peer, gate) = connection(usize::MAX);
    let config = Config::builder()
        .auto_ping(false)
        .idle_timeout(1)
        .close_timeout(1)
        .build();
    let (mut reader, _writer) = WebSocketStream::client(io, config).split();
    let read_gate = gate.clone();
    let read = tokio::spawn(async move {
        let result = reader.next().await;
        assert!(read_gate.dropped.load(Ordering::Relaxed));
        result
    });

    tokio::time::advance(Duration::from_millis(1001)).await;
    gate.shutdown_started.notified().await;
    drop(peer);
    tokio::task::yield_now().await;
    assert!(!read.is_finished());

    tokio::time::advance(Duration::from_millis(1001)).await;
    assert!(matches!(read.await.unwrap(), Some(Err(Error::IdleTimeout))));
    assert!(gate.dropped.load(Ordering::Relaxed));
}

#[tokio::test(start_paused = true)]
async fn local_close_deadline_releases_transport_with_live_handles() {
    let (io, _peer, gate) = connection(usize::MAX);
    let config = Config::builder()
        .auto_ping(false)
        .idle_timeout(0)
        .close_timeout(1)
        .build();
    let (mut reader, mut writer) = WebSocketStream::client(io, config).split();

    writer.close(1000, "done").await.unwrap();
    tokio::time::advance(Duration::from_millis(1001)).await;
    gate.shutdown_started.notified().await;

    assert!(reader.next().await.is_none());
    assert!(gate.dropped.load(Ordering::Relaxed));
}

#[cfg(feature = "permessage-deflate")]
#[cfg_attr(not(feature = "test-util"), ignore = "requires test-util clock")]
#[tokio::test(start_paused = true)]
async fn compressed_idle_timeout_releases_transport_with_live_handles() {
    let (io, _peer, gate) = connection(3);
    let config = Config::builder().auto_ping(false).idle_timeout(1).build();
    let (_reader, mut writer) = sockudo_ws::CompressedWebSocketStream::client(
        io,
        config,
        sockudo_ws::deflate::DeflateConfig::default(),
    )
    .split();
    let send = tokio::spawn(async move {
        let result = writer.send_text("compressed text".repeat(100)).await;
        (writer, result)
    });

    gate.blocked.notified().await;
    tokio::time::advance(Duration::from_millis(1001)).await;

    let (_writer, result) = send.await.unwrap();
    assert!(matches!(result, Err(Error::IdleTimeout)));
    assert!(gate.dropped.load(Ordering::Relaxed));
    assert_eq!(gate.bytes.lock().unwrap().len(), 3);
}
