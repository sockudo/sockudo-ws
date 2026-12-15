use std::cell::{Cell, RefCell};
use std::io;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll, Wake, Waker};

use tokio::io::AsyncWrite;
use tokio_util::sync::CancellationToken;

use super::{TerminalCause, WebSocketStream, write_split_bytes};
use crate::{Config, Error, Message};

#[derive(Default)]
struct WakeCount(AtomicUsize);

impl Wake for WakeCount {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

struct PausingWriter {
    bytes: Vec<u8>,
    released: Rc<Cell<bool>>,
    pause_flush: bool,
    flush_polls: usize,
    io_polls: Rc<Cell<usize>>,
    readiness: Rc<RefCell<Option<Waker>>>,
}

impl AsyncWrite for PausingWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.io_polls.set(self.io_polls.get() + 1);
        if !self.pause_flush && !self.released.get() && !self.bytes.is_empty() {
            *self.readiness.borrow_mut() = Some(cx.waker().clone());
            return Poll::Pending;
        }
        let count = if self.pause_flush || self.released.get() {
            bytes.len()
        } else {
            bytes.len().min(2)
        };
        self.bytes.extend_from_slice(&bytes[..count]);
        Poll::Ready(Ok(count))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.io_polls.set(self.io_polls.get() + 1);
        self.flush_polls += 1;
        if self.pause_flush && !self.released.get() {
            *self.readiness.borrow_mut() = Some(cx.waker().clone());
            Poll::Pending
        } else {
            Poll::Ready(Ok(()))
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[rstest::rstest]
#[case::partial_write(false, b"ab".as_slice())]
#[case::flush(true, b"abcdef".as_slice())]
#[tokio::test]
async fn cancellation_wakes_a_blocked_split_write_without_more_io(
    #[case] pause_flush: bool,
    #[case] expected: &[u8],
) {
    let io_polls = Rc::new(Cell::new(0));
    let mut writer = PausingWriter {
        bytes: Vec::new(),
        released: Rc::new(Cell::new(false)),
        pause_flush,
        flush_polls: 0,
        io_polls: io_polls.clone(),
        readiness: Rc::default(),
    };
    let cancel = CancellationToken::new();
    let wakes = Arc::new(WakeCount::default());
    let waker = Waker::from(wakes.clone());
    let mut cx = Context::from_waker(&waker);
    {
        let mut write = std::pin::pin!(write_split_bytes(&mut writer, b"abcdef", &cancel));
        assert!(std::future::Future::poll(write.as_mut(), &mut cx).is_pending());
        let polls_before_cancel = io_polls.get();

        cancel.cancel();

        assert!(wakes.0.load(Ordering::Relaxed) > 0);
        assert!(matches!(
            std::future::Future::poll(write.as_mut(), &mut cx),
            Poll::Ready(Err(Error::ConnectionClosed))
        ));
        assert_eq!(io_polls.get(), polls_before_cancel);
    }
    assert_eq!(writer.bytes, expected);
}

#[tokio::test]
async fn resumed_split_write_keeps_its_accepted_prefix() {
    let released = Rc::new(Cell::new(false));
    let readiness = Rc::new(RefCell::new(None));
    let mut writer = PausingWriter {
        bytes: Vec::new(),
        released: released.clone(),
        pause_flush: false,
        flush_polls: 0,
        io_polls: Rc::new(Cell::new(0)),
        readiness: readiness.clone(),
    };
    let cancel = CancellationToken::new();
    let wakes = Arc::new(WakeCount::default());
    let waker = Waker::from(wakes.clone());
    let mut cx = Context::from_waker(&waker);
    {
        let mut write = std::pin::pin!(write_split_bytes(&mut writer, b"abcdef", &cancel));
        assert!(std::future::Future::poll(write.as_mut(), &mut cx).is_pending());

        released.set(true);
        readiness.borrow_mut().take().unwrap().wake();

        assert_eq!(wakes.0.load(Ordering::Relaxed), 1);
        assert!(matches!(
            std::future::Future::poll(write.as_mut(), &mut cx),
            Poll::Ready(Ok(()))
        ));
    }

    assert_eq!(writer.bytes, b"abcdef");
    assert_eq!(writer.flush_polls, 1);
}

struct PartialWrite(Arc<AtomicUsize>);

impl AsyncWrite for PartialWrite {
    fn poll_write(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.0.fetch_add(1, Ordering::Relaxed) {
            0 => Poll::Ready(Ok(1)),
            1 => Poll::Ready(Err(io::ErrorKind::BrokenPipe.into())),
            _ => Poll::Ready(Ok(buf.len())),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Poll::Ready(Ok(()))
    }
}

#[cfg(panic = "unwind")]
#[tokio::test]
async fn poisoned_reader_prevents_flush_and_orderly_shutdown() {
    use futures_util::FutureExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    struct PanickingRead;

    impl tokio::io::AsyncRead for PanickingRead {
        fn poll_read(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            _: &mut tokio::io::ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            panic!("injected read panic")
        }
    }

    let calls = Arc::new(AtomicUsize::new(0));
    let io = tokio::io::join(PanickingRead, PartialWrite(calls.clone()));
    let (mut reader, mut writer) = super::SplitTransport::pair(io);
    let read = std::panic::AssertUnwindSafe(reader.read_u8());
    assert!(read.catch_unwind().await.is_err());
    assert!(matches!(writer.flush().now_or_never(), Some(Err(_))));
    assert!(writer.take_for_shutdown().is_none());
    assert_eq!(calls.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn queued_flush_skips_the_transport_after_a_partial_write_fails() {
    let calls = Arc::new(AtomicUsize::new(0));
    let io = tokio::io::join(tokio::io::empty(), PartialWrite(calls.clone()));
    let (_reader, writer) = WebSocketStream::client(io, Config::default()).split();
    let mut sink = writer.core.sink.lock().await;
    let mut flush = std::pin::pin!(writer.core.flush());
    assert!(futures_util::poll!(&mut flush).is_pending());

    let result = sink
        .write_frame(&writer.core.shared, |encoder, buf| {
            encoder.encode_message(&Message::text("partial"), buf)
        })
        .await;
    assert!(matches!(result, Err(Error::ConnectionClosed)));
    drop(sink);

    assert!(matches!(flush.await, Err(Error::ConnectionClosed)));
    assert_eq!(calls.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn encoding_failure_stops_output_without_draining_ready_input() {
    let calls = Arc::new(AtomicUsize::new(0));
    let io = tokio::io::join(&b"\x82\x01x"[..], PartialWrite(calls.clone()));
    let (mut reader, mut writer) = WebSocketStream::client(io, Config::default()).split();
    let mut sink = writer.core.sink.lock().await;
    let result = sink
        .write_application_frame(&writer.core.shared, |_, _| {
            Err(Error::InvalidFrame("encoding failed"))
        })
        .await;
    assert!(matches!(
        result,
        Err(Error::InvalidFrame("encoding failed"))
    ));
    drop(sink);

    assert!(writer.is_closed());
    assert!(matches!(writer.flush().await, Err(Error::ConnectionClosed)));
    assert!(reader.next().await.is_none());
    assert_eq!(calls.load(Ordering::Relaxed), 0);
}

#[rstest::rstest]
#[case::timeout(false)]
#[case::pong_after_eof(true)]
#[tokio::test]
async fn no_control_io_follows_a_failed_partial_send(#[case] eof: bool) {
    use super::{
        SplitControlFrame, SplitShared, SplitSink, SplitTransport, timeout_close,
        write_split_control,
    };
    use crate::{Role, protocol::Protocol};

    let calls = Arc::new(AtomicUsize::new(0));
    let (transport, writer) = SplitTransport::pair(PartialWrite(calls.clone()));
    let shared = SplitShared::new(false, false, 1);
    let sink = Arc::new(tokio::sync::Mutex::new(SplitSink::new(
        writer,
        Protocol::new(Role::Server, 1024, 1024),
        64,
    )));
    let mut guard = sink.lock().await;
    let mut pong = std::pin::pin!(write_split_control(
        sink.clone(),
        SplitControlFrame::Pong("p".into()),
        &shared,
    ));
    if eof {
        assert!(futures_util::poll!(&mut pong).is_pending());
    }
    let result = guard
        .write_application_frame(&shared, |encoder, buf| {
            encoder.encode_message(&Message::text("partial"), buf)
        })
        .await;
    assert!(result.is_err());
    assert!(shared.is_draining());
    if eof {
        shared.terminate(TerminalCause::ConnectionClosed);
    }
    drop(guard);

    if eof {
        let _ = pong.await;
    } else {
        // The deadline was selected before the failed sender released the sink.
        timeout_close(
            &transport,
            &sink,
            &Config::default(),
            (1001, "idle", TerminalCause::IdleTimeout),
            &shared,
            &mut TerminalCause::ConnectionClosed,
        )
        .await;
    }
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    assert!(eof || shared.is_draining());
}

// Exercise the point between taking the transport and publishing the timeout
// without relying on preemption during a real destructor.
struct FailingDuringDrop(Arc<super::SplitShared>);

impl tokio::io::AsyncRead for FailingDuringDrop {
    fn poll_read(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        _: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        unreachable!("the timeout owns the transport")
    }
}

impl Drop for FailingDuringDrop {
    fn drop(&mut self) {
        self.0.write_failed();
        assert!(!self.0.is_draining());
        assert_eq!(self.0.terminal_cause(), None);
    }
}

#[rstest::rstest]
#[case::idle(TerminalCause::IdleTimeout)]
#[case::heartbeat(TerminalCause::HeartbeatTimeout)]
#[tokio::test]
async fn timeout_owns_the_cause_while_a_busy_sink_fails(#[case] cause: TerminalCause) {
    use super::{SplitDriver, SplitShared, SplitSink, SplitTransport, timeout_close};
    use crate::{Role, protocol::Protocol};
    let shared = SplitShared::new(false, false, 1);
    let io = tokio::io::join(FailingDuringDrop(shared.clone()), tokio::io::sink());
    let (transport, writer) = SplitTransport::pair(io);
    let sink = Arc::new(tokio::sync::Mutex::new(SplitSink::new(
        writer,
        Protocol::new(Role::Server, 1024, 1024),
        64,
    )));
    let _busy = sink.lock().await;
    let mut driver = SplitDriver::new(transport, shared.clone());
    assert!(
        timeout_close(
            &driver.transport,
            &sink,
            &Config::default(),
            (1001, "timeout", cause),
            &shared,
            &mut driver.terminal.cause,
        )
        .await
    );
    drop(driver);
    assert_eq!(shared.terminal_cause(), Some(cause));
}
