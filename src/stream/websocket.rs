//! WebSocket stream implementation
//!
//! This module provides the main `WebSocketStream` type.

use std::future::Future;
use std::io;
use std::io::IoSlice;
use std::pin::Pin;
use std::task::{Context, Poll, Wake, Waker};
use std::time::Duration;

use bytes::{Buf, Bytes, BytesMut};
use futures_core::Stream;
use futures_sink::Sink;
use pin_project_lite::pin_project;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use crate::Config;
use crate::cork::CorkBuffer;
use crate::error::{CloseReason, Error, Result};
use crate::frame::{OpCode, encode_frame_header};
use crate::heartbeat::{Deadline, Heartbeat, bounded_close_reason};
use crate::protocol::{Message, Protocol, Role};

/// Default high water mark for backpressure (64KB)
const DEFAULT_HIGH_WATER_MARK: usize = 64 * 1024;

/// Default low water mark for backpressure (16KB)
const DEFAULT_LOW_WATER_MARK: usize = 16 * 1024;

/// Maximum number of IoSlices handed to one vectored write (stack allocated)
const MAX_WRITE_SLICES: usize = 16;

pin_project! {
    /// A WebSocket stream over an async transport
    ///
    /// This type implements both `Stream<Item = Result<Message>>` for receiving
    /// and `Sink<Message>` for sending messages.
    ///
    /// Each receive call normally parses only through the next complete message.
    /// After a Ping, the already-buffered tail is parsed so a buffered Close can
    /// suppress the automatic Pong; accepted messages remain in wire order.
    /// Writes remain allowed until an error is discovered, and heartbeat deadlines
    /// take precedence over an unparsed buffered tail. After `split()`, the
    /// connection driver handles control output asynchronously; the reader does
    /// not wait for a Pong to flush before parsing another frame.
    ///
    /// # Backpressure
    ///
    /// The stream supports backpressure monitoring through `is_backpressured()` and
    /// `write_buffer_len()` methods. When the write buffer exceeds the high water mark,
    /// producers should pause sending until the buffer drains below the low water mark.
    ///
    /// # Example
    ///
    /// ```ignore
    /// use futures_util::{SinkExt, StreamExt};
    /// use sockudo_ws::WebSocketStream;
    ///
    /// async fn handle(mut ws: WebSocketStream<TcpStream>) {
    ///     while let Some(msg) = ws.next().await {
    ///         match msg {
    ///             Ok(Message::Text(text)) => {
    ///                 // Check backpressure before sending
    ///                 if ws.is_backpressured() {
    ///                     ws.flush().await?;
    ///                 }
    ///                 ws.send(Message::Text(text)).await?;
    ///             }
    ///             Ok(Message::Close(_)) => break,
    ///             _ => {}
    ///         }
    ///     }
    /// }
    /// ```
    pub struct WebSocketStream<S> {
        #[pin]
        inner: S,
        protocol: Protocol,
        read_buf: BytesMut,
        read_window: super::receive_window::ReceiveWindow,
        // Process handshake leftovers and unread frame tails before another read.
        has_unprocessed_read_data: bool,
        output: UnifiedOutput,
        state: StreamState,
        closing_deadline: Option<u64>,
        post_expiry_read_attempted: bool,
        immediate_write_shutdown: bool,
        write_shutdown_state: WriteShutdownState,
        config: Config,
        // At most one message accepted for delivery by the read path.
        pending_message: Option<Message>,
        // Messages parsed after a Ping while checking for a buffered Close.
        pending_ping_batch: Vec<Message>,
        // Deliver successfully parsed messages before a later parse failure.
        pending_parse_error: Option<Error>,
        // Close waits for its response; Ping may be delivered while output is blocked.
        pending_control_message: Option<Message>,
        pending_terminal_error: Option<Error>,
        flush_on_read: bool,
        close_after_flush: bool,
        clock_epoch: super::clock::Instant,
        heartbeat: Heartbeat,
        heartbeat_sleep: Option<super::clock::HeartbeatTimer>,
        // Backpressure thresholds
        high_water_mark: usize,
        low_water_mark: usize,
    }
}

/// The unified stream half that is waiting on shared readiness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Half {
    Stream,
    Sink,
}

/// Tasks waiting on transport or timer readiness, one slot per half.
///
/// A transport keeps only the most recent waker per direction, a timer keeps
/// only one, and the Stream and Sink halves may be polled by different tasks.
/// Transport I/O and the shared timer therefore receive a proxy waker that
/// wakes each waiting slot, so neither half depends on the other's task
/// polling again (or polling at all, after a dropped future).
#[derive(Default)]
struct HalfWakers {
    // Indexed by `Half`, like `UnifiedOutput::registered`.
    slots: [HalfSlot; 2],
}

#[derive(Default)]
struct HalfSlot {
    waker: parking_lot::Mutex<Option<Waker>>,
    // Mirrors `waker.is_some()`, changed only under the lock, so the owner can
    // skip relocking an unchanged registration on every poll.
    armed: AtomicBool,
    // Set before every registration and cleared once a Sink poll completes,
    // so readiness the reader waits on does not wake an idle writer's task.
    // The Stream half stays waiting after its first registration. Skipping a
    // half leaves its registration and `armed` intact for its next poll.
    //
    // A wake that a registration is waiting for comes from a transport or
    // timer that observed that registration, which happens after this store,
    // so a Relaxed load cannot skip it. A stale `true` costs one spurious wake.
    waiting: AtomicBool,
}

impl HalfWakers {
    fn slot(&self, half: Half) -> &HalfSlot {
        &self.slots[half as usize]
    }

    fn take(&self, half: Half) -> Option<Waker> {
        let slot = self.slot(half);
        if !slot.waiting.load(Ordering::Relaxed) {
            return None;
        }
        // Taking the waker limits a half that stopped waiting to one spurious wake.
        let mut waker = slot.waker.lock();
        slot.armed.store(false, Ordering::Relaxed);
        waker.take()
    }

    fn wake(&self, half: Half) {
        if let Some(waker) = self.take(half) {
            waker.wake();
        }
    }

    fn wake_both(&self) {
        let stream = self.take(Half::Stream);
        let sink = self.take(Half::Sink);
        match (stream, sink) {
            // One task waiting on both halves needs a single wake.
            (Some(stream), Some(sink)) if stream.will_wake(&sink) => stream.wake(),
            (stream, sink) => stream.into_iter().chain(sink).for_each(Waker::wake),
        }
    }
}

impl Wake for HalfWakers {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.wake_both();
    }
}

/// Output state shared by the uncompressed and compressed unified streams.
///
/// Either half may drain it, so the write loop, Pong coalescing, waker proxy
/// and Ping flush accounting must stay identical across both stream types.
struct UnifiedOutput {
    write_buf: CorkBuffer,
    // Only an unencoded Pong can be replaced; partially written frames stay in write_buf.
    pending_pong: Option<Bytes>,
    // A queued automatic Ping starts its Pong deadline once a flush covers it.
    ping_flush_pending: bool,
    ready_flush_pending: bool,
    // Transport I/O and the shared timer use `waker`, which wakes each waiting
    // half's waker.
    wakers: Arc<HalfWakers>,
    waker: Waker,
    // The waker each half last stored in `wakers`, indexed by `Half`.
    registered: [Option<Waker>; 2],
}

impl UnifiedOutput {
    fn new(write_buffer_size: usize) -> Self {
        let wakers = Arc::new(HalfWakers::default());
        let waker = Waker::from(wakers.clone());
        Self {
            write_buf: CorkBuffer::with_capacity(write_buffer_size),
            pending_pong: None,
            ping_flush_pending: false,
            ready_flush_pending: false,
            wakers,
            waker,
            registered: [None, None],
        }
    }

    #[inline]
    fn register(&mut self, half: Half, waker: &Waker) {
        let slot = self.wakers.slot(half);
        if !slot.waiting.load(Ordering::Relaxed) {
            slot.waiting.store(true, Ordering::Relaxed);
        }
        let registered = &self.registered[half as usize];
        // A stale `armed` means a concurrent wake just took this same task's
        // waker. That wake re-polls the task, which then relocks here before
        // polling the transport again, so the Relaxed load cannot lose a wake.
        if slot.armed.load(Ordering::Relaxed)
            && registered
                .as_ref()
                .is_some_and(|stored| stored.will_wake(waker))
        {
            return;
        }
        self.register_slow(half, waker);
    }

    #[cold]
    #[inline(never)]
    fn register_slow(&mut self, half: Half, waker: &Waker) {
        let slot = self.wakers.slot(half);
        let registered = &mut self.registered[half as usize];
        {
            let mut stored = slot.waker.lock();
            *stored = Some(waker.clone());
            slot.armed.store(true, Ordering::Relaxed);
        }
        match registered {
            Some(stored) => stored.clone_from(waker),
            None => *registered = Some(waker.clone()),
        }
    }

    /// Stop routing readiness wakes to a Sink whose poll has completed.
    ///
    /// Every Sink `Pending` first registers through `poll_drain` or
    /// `poll_shutdown`, so a Sink that then polls the timer is still waiting.
    #[inline]
    fn settle<T>(&self, half: Half, poll: Poll<T>) -> Poll<T> {
        if half == Half::Sink && poll.is_ready() {
            self.wakers
                .slot(half)
                .waiting
                .store(false, Ordering::Relaxed);
        }
        poll
    }

    fn needs_drain_before_send(&self, threshold: usize) -> bool {
        // Reader-driven partial writes can keep the buffer below the threshold.
        // Stop admitting data until the pending Pong drains, or later messages
        // can keep the buffer nonempty forever and starve the control response.
        self.ready_flush_pending
            || self.pending_pong.is_some()
            || self.write_buf.pending_bytes() >= threshold
    }

    /// Write every pending frame to the transport and flush it.
    ///
    /// Errors leave terminal state handling to the caller.
    fn poll_drain<S: AsyncWrite + Unpin>(
        &mut self,
        inner: &mut S,
        half: Half,
        waker: &Waker,
        heartbeat: &mut Heartbeat,
        clock_epoch: super::clock::Instant,
        encode_pong: impl FnMut(&[u8], &mut BytesMut),
    ) -> Poll<Result<()>> {
        self.register(half, waker);
        let result = self.drain(inner, half, heartbeat, clock_epoch, encode_pong);
        self.settle(half, result)
    }

    fn drain<S: AsyncWrite + Unpin>(
        &mut self,
        inner: &mut S,
        half: Half,
        heartbeat: &mut Heartbeat,
        clock_epoch: super::clock::Instant,
        mut encode_pong: impl FnMut(&[u8], &mut BytesMut),
    ) -> Poll<Result<()>> {
        let cx = &mut Context::from_waker(&self.waker);

        // Write all pending data
        while self.write_buf.has_data() || self.pending_pong.is_some() {
            if !self.write_buf.has_data() {
                match Pin::new(&mut *inner).poll_flush(cx) {
                    Poll::Ready(Ok(())) => {}
                    Poll::Ready(Err(error)) => return Poll::Ready(Err(error.into())),
                    Poll::Pending => return Poll::Pending,
                }
                // This flush covers a queued Ping even if the Pong write then blocks.
                Self::record_ping_flush(
                    &mut self.ping_flush_pending,
                    &self.wakers,
                    half,
                    heartbeat,
                    clock_epoch,
                );
                let payload = self
                    .pending_pong
                    .take()
                    .expect("pending Pong keeps the drain active");
                encode_pong(&payload, self.write_buf.buffer_mut());
            }
            let result = if self.write_buf.has_segments() && inner.is_write_vectored() {
                let mut slices = [IoSlice::new(&[]); MAX_WRITE_SLICES];
                let count = self.write_buf.fill_write_slices(&mut slices);
                Pin::new(&mut *inner).poll_write_vectored(cx, &slices[..count])
            } else {
                Pin::new(&mut *inner).poll_write(cx, self.write_buf.chunk())
            };
            match result {
                Poll::Ready(Ok(0)) => return Poll::Ready(Err(Error::ConnectionClosed)),
                Poll::Ready(Ok(n)) => {
                    self.write_buf.consume(n);
                }
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e.into())),
                Poll::Pending => {
                    return Poll::Pending;
                }
            }
        }

        // Flush underlying stream
        match Pin::new(inner).poll_flush(cx) {
            Poll::Ready(Ok(())) => {
                Self::record_ping_flush(
                    &mut self.ping_flush_pending,
                    &self.wakers,
                    half,
                    heartbeat,
                    clock_epoch,
                );
                // A read-side or explicit flush can finish a cancelled readiness drain.
                self.ready_flush_pending = false;
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(e)) => Poll::Ready(Err(e.into())),
            Poll::Pending => Poll::Pending,
        }
    }

    #[inline]
    fn record_ping_flush(
        ping_flush_pending: &mut bool,
        wakers: &HalfWakers,
        half: Half,
        heartbeat: &mut Heartbeat,
        clock_epoch: super::clock::Instant,
    ) {
        if *ping_flush_pending {
            Self::record_ping_flush_slow(ping_flush_pending, wakers, half, heartbeat, clock_epoch);
        }
    }

    #[cold]
    #[inline(never)]
    fn record_ping_flush_slow(
        ping_flush_pending: &mut bool,
        wakers: &HalfWakers,
        half: Half,
        heartbeat: &mut Heartbeat,
        clock_epoch: super::clock::Instant,
    ) {
        *ping_flush_pending = false;
        // The Pong deadline is earlier than the armed one; the
        // timer is reset on the next poll.
        heartbeat.ping_flushed(clock_epoch.elapsed().as_millis() as u64);
        if half == Half::Sink {
            // Only the reader polls heartbeat deadlines; wake it for that poll.
            wakers.wake(Half::Stream);
        }
    }

    fn poll_shutdown<S: AsyncWrite + Unpin>(
        &mut self,
        inner: &mut S,
        half: Half,
        waker: &Waker,
    ) -> Poll<io::Result<()>> {
        self.register(half, waker);
        let result = Pin::new(inner).poll_shutdown(&mut Context::from_waker(&self.waker));
        self.settle(half, result)
    }

    fn poll_read<S: AsyncRead + Unpin>(
        &mut self,
        inner: Pin<&mut S>,
        waker: &Waker,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        // A transport read may also wait on write readiness; keep the proxy installed.
        self.register(Half::Stream, waker);
        inner.poll_read(&mut Context::from_waker(&self.waker), buf)
    }

    /// Poll the shared timer through the proxy. Callers register their half first.
    fn poll_timer(
        &self,
        timer: &mut super::clock::HeartbeatTimer,
        deadline: super::clock::Instant,
    ) -> Poll<()> {
        timer.poll(deadline, &mut Context::from_waker(&self.waker))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamState {
    /// Normal operation
    Open,
    /// A read error is known, but accepted messages still need to be delivered.
    ReadErrorPending,
    /// Flushing write buffer
    Flushing,
    /// Close frame sent
    CloseSent,
    /// Connection closed
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteShutdownState {
    NotStarted,
    Pending,
    Complete,
    Failed,
}

impl WriteShutdownState {
    fn can_poll(self) -> bool {
        matches!(self, Self::NotStarted | Self::Pending)
    }

    fn is_complete(self) -> bool {
        self == Self::Complete
    }
}

impl<S> WebSocketStream<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    /// Create a new WebSocket stream from an already-upgraded connection
    pub fn from_raw(inner: S, role: Role, config: Config) -> Self {
        Self::from_raw_with_leftover(inner, role, config, None)
    }

    /// Create a WebSocket stream with bytes already read after the HTTP handshake.
    pub fn from_raw_with_leftover(
        inner: S,
        role: Role,
        config: Config,
        leftover: Option<Bytes>,
    ) -> Self {
        let protocol = Protocol::new(role, config.max_frame_size, config.max_message_size)
            .with_text_utf8_validation(config.validate_text_utf8);
        let read_window = super::receive_window::ReceiveWindow::new(config.read_buffer_size);
        let mut read_buf = read_window.allocate();
        if let Some(leftover) = leftover {
            read_buf.extend_from_slice(&leftover);
        }
        let has_unprocessed_read_data = !read_buf.is_empty();
        let clock_epoch = super::clock::Instant::now();
        let heartbeat = Heartbeat::new(&config, 0);

        Self {
            inner,
            protocol,
            read_buf,
            read_window,
            has_unprocessed_read_data,
            output: UnifiedOutput::new(config.write_buffer_size),
            state: StreamState::Open,
            closing_deadline: None,
            post_expiry_read_attempted: false,
            immediate_write_shutdown: false,
            write_shutdown_state: WriteShutdownState::NotStarted,
            config,
            pending_message: None,
            pending_ping_batch: Vec::new(),
            pending_parse_error: None,
            pending_control_message: None,
            pending_terminal_error: None,
            flush_on_read: false,
            close_after_flush: false,
            clock_epoch,
            heartbeat,
            heartbeat_sleep: None,
            high_water_mark: DEFAULT_HIGH_WATER_MARK,
            low_water_mark: DEFAULT_LOW_WATER_MARK,
        }
    }

    /// Create a server-side WebSocket stream
    pub fn server(inner: S, config: Config) -> Self {
        Self::from_raw(inner, Role::Server, config)
    }

    /// Create a client-side WebSocket stream
    pub fn client(inner: S, config: Config) -> Self {
        Self::from_raw(inner, Role::Client, config)
    }

    /// End the transport send half immediately after an explicit WebSocket Close.
    ///
    /// Use this for multiplexed transports such as HTTP/2 and HTTP/3, where a
    /// stream released without END_STREAM can discard its queued Close frame.
    /// TCP and TLS streams should keep the default and wait for the peer Close.
    pub fn with_immediate_write_shutdown(mut self) -> Self {
        self.immediate_write_shutdown = true;
        self
    }

    /// Get a reference to the underlying stream
    pub fn get_ref(&self) -> &S {
        &self.inner
    }

    /// Get a mutable reference to the underlying stream
    pub fn get_mut(&mut self) -> &mut S {
        &mut self.inner
    }

    /// Consume the WebSocket stream and return the underlying stream
    pub fn into_inner(self) -> S {
        self.inner
    }

    /// Check if the connection is closed
    pub fn is_closed(&self) -> bool {
        self.state == StreamState::Closed
    }

    // ========================================================================
    // Backpressure API
    // ========================================================================

    /// Check if the write buffer is backpressured
    ///
    /// Returns `true` when the write buffer has exceeded the high water mark.
    /// Producers should pause sending new messages until `is_write_buffer_low()`
    /// returns `true` or until the buffer is flushed.
    /// With batching enabled, Sink readiness drains at the smaller of this
    /// high-water mark and [`Config::max_backpressure`]. A true result does
    /// not necessarily mean `poll_ready` will wait: a drain may finish immediately.
    ///
    /// # Example
    ///
    /// ```ignore
    /// if ws.is_backpressured() {
    ///     // Wait for buffer to drain before sending more
    ///     ws.flush().await?;
    /// }
    /// ```
    #[inline]
    pub fn is_backpressured(&self) -> bool {
        self.output.write_buf.pending_bytes() > self.high_water_mark
    }

    /// Check if the write buffer is below the low water mark
    ///
    /// Returns `true` when the write buffer has drained below the low water mark.
    /// This can be used to resume sending after backpressure was detected.
    #[inline]
    pub fn is_write_buffer_low(&self) -> bool {
        self.output.write_buf.pending_bytes() <= self.low_water_mark
    }

    /// Get the current write buffer size in bytes
    ///
    /// Useful for monitoring and debugging backpressure issues.
    #[inline]
    pub fn write_buffer_len(&self) -> usize {
        self.output.write_buf.pending_bytes()
    }

    /// Get the current read buffer size in bytes
    ///
    /// Useful for monitoring memory usage and debugging.
    #[inline]
    pub fn read_buffer_len(&self) -> usize {
        self.read_buf.len()
    }

    /// Set the high water mark for backpressure
    ///
    /// When the write buffer exceeds this threshold, `is_backpressured()` returns `true`.
    /// Sink readiness also drains at this mark when batching is enabled,
    /// unless [`Config::max_backpressure`] triggers earlier. Default is 64KB.
    #[inline]
    pub fn set_high_water_mark(&mut self, size: usize) {
        self.high_water_mark = size;
    }

    /// Set the low water mark for backpressure
    ///
    /// When the write buffer drops below this threshold, `is_write_buffer_low()` returns `true`.
    /// Default is 16KB.
    #[inline]
    pub fn set_low_water_mark(&mut self, size: usize) {
        self.low_water_mark = size;
    }

    /// Get the current high water mark
    #[inline]
    pub fn high_water_mark(&self) -> usize {
        self.high_water_mark
    }

    /// Get the current low water mark
    #[inline]
    pub fn low_water_mark(&self) -> usize {
        self.low_water_mark
    }

    /// Send a close frame.
    ///
    /// TCP/TLS keep the write half open until the peer's Close; multiplexed
    /// transports configured with `with_immediate_write_shutdown` end it now.
    /// The read half remains available for the peer's closing response.
    /// Keep polling `next()` to drive the handshake. One `close_timeout`
    /// budget covers writes, the peer response, and best-effort shutdown;
    /// a silent peer yields `ConnectionClosed` once and then ends the stream.
    ///
    /// The code and reason are sent as given: the caller must pass a code
    /// accepted by [`crate::error::CloseReason::is_valid_code`] and a reason
    /// of at most 123 bytes.
    pub async fn close(&mut self, code: u16, reason: &str) -> Result<()> {
        if self.state != StreamState::Open {
            return Ok(());
        }

        let close = Message::Close(Some(CloseReason::new(code, reason)));
        self.protocol
            .encode_message(&close, self.output.write_buf.buffer_mut())?;
        self.state = StreamState::CloseSent;
        let closing_at = self.begin_closing();

        // Flush the close frame
        let deadline = self.clock_epoch + Duration::from_millis(closing_at);
        let result = super::clock::timeout_at(deadline, async {
            self.flush_write_buf().await?;
            if self.immediate_write_shutdown {
                // Finish the send half so multiplexed transports retain queued frames.
                self.write_shutdown_state = WriteShutdownState::Pending;
                match self.inner.shutdown().await {
                    Ok(()) => self.write_shutdown_state = WriteShutdownState::Complete,
                    Err(error) => {
                        self.write_shutdown_state = WriteShutdownState::Failed;
                        return Err(error.into());
                    }
                }
            }
            Ok(())
        })
        .await
        .unwrap_or(Err(Error::ConnectionClosed));
        if result.is_err() {
            self.finish_read_close(None);
        }
        result
    }

    /// Flush the write buffer to the underlying stream
    async fn flush_write_buf(&mut self) -> Result<()> {
        use tokio::io::AsyncWriteExt;

        while self.output.write_buf.has_data() {
            let n = if self.output.write_buf.has_segments() && self.inner.is_write_vectored() {
                let mut slices = [IoSlice::new(&[]); MAX_WRITE_SLICES];
                let count = self.output.write_buf.fill_write_slices(&mut slices);
                self.inner.write_vectored(&slices[..count]).await?
            } else {
                self.inner.write(self.output.write_buf.chunk()).await?
            };
            if n == 0 {
                return Err(Error::ConnectionClosed);
            }
            self.output.write_buf.consume(n);
        }

        self.inner.flush().await?;
        Ok(())
    }

    /// Read more data from the underlying stream
    fn poll_read_more(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
        let this = self.project();

        this.read_window.prepare(this.read_buf, true);

        // Get a slice of uninitialized memory
        let buf_len = this.read_buf.len();
        let mut read_buf = ReadBuf::uninit(this.read_buf.spare_capacity_mut());

        match this.output.poll_read(this.inner, cx.waker(), &mut read_buf) {
            Poll::Ready(Ok(())) => {
                let n = read_buf.filled().len();
                // SAFETY: ReadBuf guarantees that its filled bytes are initialized.
                unsafe {
                    this.read_buf.set_len(buf_len + n);
                }
                this.read_window.record_read(this.read_buf.len(), n);
                if n == 0 {
                    Poll::Ready(Ok(0))
                } else {
                    Poll::Ready(Ok(n))
                }
            }
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
            Poll::Pending => Poll::Pending,
        }
    }

    /// Process buffered frames only through the next complete message.
    #[inline(always)]
    fn process_read_buf(&mut self) -> Result<Option<Message>> {
        debug_assert!(self.pending_message.is_none());
        debug_assert!(self.pending_ping_batch.is_empty());
        let mut accepted_fragment = false;
        let result = self
            .protocol
            .process_next_with_activity(&mut self.read_buf, &mut accepted_fragment);
        if accepted_fragment && self.heartbeat.tracks_inbound_activity() {
            self.heartbeat
                .on_inbound(self.clock_epoch.elapsed().as_millis() as u64, None);
        }
        self.has_unprocessed_read_data = false;
        let message = result?;
        // Keep unread frames for the next call. None means the parser needs
        // more transport input, even if it retains a partial frame payload.
        self.has_unprocessed_read_data = message.is_some() && !self.read_buf.is_empty();
        Ok(message)
    }

    /// Parse only the bytes already buffered after an accepted Ping.
    fn process_buffered_after_ping(&mut self) {
        debug_assert!(self.pending_ping_batch.is_empty());
        debug_assert!(self.has_unprocessed_read_data);
        let mut accepted_fragment = false;
        let result = self.protocol.process_into_with_activity(
            &mut self.read_buf,
            &mut self.pending_ping_batch,
            &mut accepted_fragment,
        );
        if accepted_fragment && self.heartbeat.tracks_inbound_activity() {
            self.heartbeat
                .on_inbound(self.clock_epoch.elapsed().as_millis() as u64, None);
        }
        self.has_unprocessed_read_data = false;
        self.pending_ping_batch.reverse();
        if let Err(error) = result {
            self.pending_parse_error = Some(error);
            if self.state == StreamState::Open {
                self.state = StreamState::ReadErrorPending;
            }
        }
    }

    /// Get the next pending message (moved out, no clone)
    #[inline]
    fn next_pending_message(&mut self) -> Option<Message> {
        self.pending_message
            .take()
            .or_else(|| self.pending_ping_batch.pop())
    }

    fn poll_transport_shutdown(&mut self, half: Half, cx: &Context<'_>) -> Poll<io::Result<()>> {
        self.write_shutdown_state = WriteShutdownState::Pending;
        let result = self.output.poll_shutdown(&mut self.inner, half, cx.waker());
        if let Poll::Ready(result) = &result {
            self.write_shutdown_state = if result.is_ok() {
                WriteShutdownState::Complete
            } else {
                WriteShutdownState::Failed
            };
        }
        result
    }

    fn begin_closing(&mut self) -> u64 {
        self.output.pending_pong = None;
        self.heartbeat.stop();
        if self.closing_deadline.is_none() {
            // Replace, rather than lazily reuse, the old heartbeat deadline.
            self.heartbeat_sleep = None;
        }
        *self.closing_deadline.get_or_insert_with(|| {
            self.clock_epoch.elapsed().as_millis() as u64
                + u64::from(self.config.close_timeout) * 1000
        })
    }

    // Every terminal transition wakes both halves: neither may keep waiting on
    // transport or timer readiness that no longer matters.
    #[cold]
    fn close_terminal(&mut self) {
        self.state = StreamState::Closed;
        self.heartbeat.stop();
        self.heartbeat_sleep = None;
        self.output.pending_pong = None;
        self.output.wakers.wake_both();
    }

    // Cleanup cannot replace an accepted Close or the original timeout cause.
    #[cold]
    fn finish_read_close(&mut self, fallback: Option<Error>) -> Option<Result<Message>> {
        if self.write_shutdown_state == WriteShutdownState::Pending {
            // Terminal cleanup must not restart an unfinished transport shutdown.
            self.write_shutdown_state = WriteShutdownState::Failed;
        }
        self.close_terminal();
        self.flush_on_read = false;
        self.close_after_flush = false;
        self.output.ping_flush_pending = false;
        self.pending_message = None;
        self.pending_ping_batch.clear();
        let close = self
            .pending_control_message
            .take()
            .filter(Message::is_close);
        self.pending_terminal_error
            .take()
            .map(Err)
            .or_else(|| close.map(Ok))
            .or_else(|| fallback.map(Err))
    }

    /// Callers register their half's waker before polling the shared timer.
    fn poll_closing_expired(&mut self) -> bool {
        let Some(deadline) = self.closing_deadline else {
            return false;
        };
        // Ready inbound traffic must not starve the timer driver's turn.
        self.clock_epoch.elapsed().as_millis() as u64 >= deadline
            || self.poll_heartbeat_timer(deadline).is_ready()
    }

    /// Poll the heartbeat timer for `deadline_ms`, (re)arming it only when needed.
    ///
    /// Inbound traffic only ever moves the deadline later, so the timer is left
    /// untouched on every message and re-armed lazily when it fires. It is reset
    /// eagerly only when the deadline moves earlier (e.g. a Pong deadline starts).
    fn poll_heartbeat_timer(&mut self, deadline_ms: u64) -> Poll<()> {
        let deadline = self.clock_epoch + Duration::from_millis(deadline_ms);
        let timer = self
            .heartbeat_sleep
            .get_or_insert_with(|| super::clock::HeartbeatTimer::new(deadline));
        self.output.poll_timer(timer, deadline)
    }

    // Keep the transport write/flush machinery out of the readiness fast path.
    #[cold]
    #[inline(never)]
    fn poll_ready_drain(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<()>> {
        // Partial writes may bring queued bytes below the threshold before the
        // transport is drained. Continue that flush across subsequent polls.
        self.output.ready_flush_pending = true;
        self.get_mut().poll_write_out(Half::Sink, cx)
    }

    /// Write every pending frame to the transport and flush it.
    fn poll_write_out(&mut self, half: Half, cx: &Context<'_>) -> Poll<Result<()>> {
        let protocol = &mut self.protocol;
        let result = self.output.poll_drain(
            &mut self.inner,
            half,
            cx.waker(),
            &mut self.heartbeat,
            self.clock_epoch,
            |payload, buf| protocol.encode_pong(payload, buf),
        );
        if let Poll::Ready(Err(_)) = &result {
            self.close_terminal();
        }
        result
    }
}

impl<S> Stream for WebSocketStream<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    type Item = Result<Message>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        // A timer firing behind a blocked control write must advance the
        // deadline state before that write is retried.
        let mut expired_deadline = None;
        // Recheck deadlines before delivering a newly parsed message. Only a
        // suspension needs to transfer it into the cross-poll pending slot.
        let mut parsed_message = None;
        'poll: loop {
            // Check for connection closed before retrying any cleanup.
            if self.state == StreamState::Closed {
                return Poll::Ready(None);
            }

            // Control responses and automatic pings must be driven by the read path.
            if self.flush_on_read && expired_deadline.is_none() {
                match self.as_mut().get_mut().poll_write_out(Half::Stream, cx) {
                    Poll::Ready(Ok(())) => {
                        let this = self.as_mut().get_mut();
                        if this.close_after_flush && !this.write_shutdown_state.is_complete() {
                            match this.poll_transport_shutdown(Half::Stream, cx) {
                                Poll::Ready(Ok(())) => {}
                                Poll::Ready(Err(_)) => {}
                                Poll::Pending => {
                                    if this.poll_closing_expired() {
                                        return Poll::Ready(this.finish_read_close(None));
                                    }
                                    if let Some(message) = parsed_message.take() {
                                        this.pending_message = Some(message);
                                    }
                                    return Poll::Pending;
                                }
                            }
                        }
                        if this.close_after_flush {
                            return Poll::Ready(this.finish_read_close(None));
                        }
                        this.flush_on_read = false;

                        if let Some(msg) = this.pending_control_message.take() {
                            return Poll::Ready(Some(Ok(msg)));
                        }
                    }
                    Poll::Ready(Err(e)) => {
                        return Poll::Ready(self.as_mut().get_mut().finish_read_close(Some(e)));
                    }
                    Poll::Pending => {
                        let this = self.as_mut().get_mut();
                        if this.poll_closing_expired() {
                            return Poll::Ready(
                                this.finish_read_close(Some(Error::ConnectionClosed)),
                            );
                        }
                        if let Some(deadline) = this.heartbeat.next_hard_deadline()
                            && this.poll_heartbeat_timer(deadline.at()).is_ready()
                        {
                            expired_deadline = Some(deadline);
                            continue;
                        }
                        if this.closing_deadline.is_some() {
                            if let Some(message) = parsed_message.take() {
                                this.pending_message = Some(message);
                            }
                            return Poll::Pending;
                        }
                        if let Some(message) = this.pending_control_message.take() {
                            return Poll::Ready(Some(Ok(message)));
                        }
                        // A blocked control write must not prevent the open connection from reading.
                    }
                }
            }

            if parsed_message.is_none()
                && self.pending_message.is_none()
                && self.pending_ping_batch.is_empty()
                && let Some(error) = self.as_mut().get_mut().pending_parse_error.take()
            {
                let this = self.as_mut().get_mut();
                // A protocol failure abandons queued output. Releasing it also
                // permits transport shutdown without retrying a partial frame.
                this.output.write_buf.clear();
                this.close_terminal();
                return Poll::Ready(Some(Err(error)));
            }

            // Heartbeat deadlines are based on inbound inactivity. A Pong
            // deadline starts only after the corresponding Ping is flushed.
            let deadline = expired_deadline.take().or_else(|| {
                self.pending_parse_error
                    .is_none()
                    .then(|| self.heartbeat.next_deadline())
                    .flatten()
            });
            if let Some(deadline) = deadline {
                let now = self.clock_epoch.elapsed().as_millis() as u64;
                if deadline.at() <= now {
                    let this = self.as_mut().get_mut();
                    match deadline {
                        Deadline::Ping(_) => {
                            if let Some(payload) = this.heartbeat.ping_due(now) {
                                if let Err(e) = this.protocol.encode_message(
                                    &Message::Ping(payload),
                                    this.output.write_buf.buffer_mut(),
                                ) {
                                    this.close_terminal();
                                    return Poll::Ready(Some(Err(e)));
                                }
                                this.output.ping_flush_pending = true;
                                this.flush_on_read = true;
                            }
                        }
                        Deadline::Pong(_) | Deadline::Idle(_) => {
                            let (code, reason, error) = match deadline {
                                Deadline::Pong(_) => (
                                    this.config.pong_timeout_close_code,
                                    bounded_close_reason(&this.config.pong_timeout_close_reason),
                                    Error::HeartbeatTimeout,
                                ),
                                Deadline::Idle(_) => (
                                    CloseReason::GOING_AWAY,
                                    "Connection idle timeout".to_string(),
                                    Error::IdleTimeout,
                                ),
                                Deadline::Ping(_) => unreachable!(),
                            };
                            let close = Message::Close(Some(CloseReason::new(code, reason)));
                            if let Err(e) = this
                                .protocol
                                .encode_message(&close, this.output.write_buf.buffer_mut())
                            {
                                this.close_terminal();
                                return Poll::Ready(Some(Err(e)));
                            }
                            this.begin_closing();
                            this.state = StreamState::CloseSent;
                            this.pending_terminal_error = Some(error);
                            this.flush_on_read = true;
                            this.close_after_flush = true;
                        }
                    }
                    this.heartbeat_sleep = None;
                    continue;
                }
            }

            // First, return any pending messages
            if let Some(msg) = parsed_message
                .take()
                .or_else(|| self.as_mut().get_mut().next_pending_message())
            {
                let this = self.as_mut().get_mut();
                if this.heartbeat.tracks_inbound_activity() {
                    let now = this.clock_epoch.elapsed().as_millis() as u64;
                    let pong = match &msg {
                        Message::Pong(payload) => Some(payload),
                        _ => None,
                    };
                    // Inbound traffic only pushes deadlines later; the armed timer is
                    // left alone and re-armed lazily when it fires.
                    this.heartbeat.on_inbound(now, pong);
                }

                // Handle control frames
                match &msg {
                    Message::Ping(data) => {
                        // Queue pong response
                        let this = self.as_mut().get_mut();
                        if this.has_unprocessed_read_data {
                            debug_assert!(this.pending_ping_batch.is_empty());
                            this.process_buffered_after_ping();
                        }
                        if this.write_shutdown_state.is_complete()
                            || this.poll_closing_expired()
                            || this.pending_ping_batch.iter().any(Message::is_close)
                        {
                            // END_STREAM forbids a Pong, but the read half must
                            // still deliver this Ping and the following Close.
                            // Expiry permits draining accepted input, not new writes.
                            return Poll::Ready(Some(Ok(msg)));
                        }
                        this.output.pending_pong = Some(data.clone());
                        this.pending_control_message = Some(msg);
                        this.flush_on_read = true;
                        continue;
                    }
                    Message::Close(reason) => {
                        let this = self.as_mut().get_mut();
                        this.begin_closing();
                        this.pending_message = None;
                        this.pending_ping_batch.clear();
                        this.pending_parse_error = None;
                        this.read_buf.clear();
                        if matches!(
                            this.state,
                            StreamState::Open | StreamState::ReadErrorPending
                        ) {
                            // Send close response
                            this.protocol
                                .encode_close_response(this.output.write_buf.buffer_mut());
                        }
                        this.pending_control_message = Some(Message::Close(reason.clone()));
                        this.flush_on_read = true;
                        this.close_after_flush = true;
                        continue;
                    }
                    _ => {}
                }

                return Poll::Ready(Some(Ok(msg)));
            }

            // Process buffered input before waiting for more transport data.
            loop {
                let buffered_input = self.has_unprocessed_read_data;
                if !buffered_input {
                    // Try to read more data
                    // Drain the finite accepted batch before checking the I/O budget.
                    // Every budget permits one nonwaiting read poll after expiry, shared
                    // across subsequent next() calls rather than renewed by each call.
                    let closing_expired = self.as_mut().get_mut().poll_closing_expired();
                    if closing_expired && self.post_expiry_read_attempted {
                        let this = self.as_mut().get_mut();
                        // No pending frame may be flushed through transport cleanup.
                        // At expiry shutdown gets one poll, without a new waiting budget.
                        if this.write_shutdown_state.can_poll()
                            && !this.output.write_buf.has_data()
                            && let Poll::Ready(Ok(())) =
                                this.poll_transport_shutdown(Half::Stream, cx)
                        {
                            debug_assert!(this.write_shutdown_state.is_complete());
                        }
                        return Poll::Ready(this.finish_read_close(Some(Error::ConnectionClosed)));
                    }
                    // Write out frames queued by feed() before waiting on the transport,
                    // so replies do not wait for new input after this read batch ends.
                    if self.output.write_buf.has_data() {
                        match self.as_mut().get_mut().poll_write_out(Half::Stream, cx) {
                            Poll::Ready(Ok(())) => {}
                            Poll::Ready(Err(e)) => return Poll::Ready(Some(Err(e))),
                            Poll::Pending => {
                                let this = self.as_mut().get_mut();
                                if this.poll_closing_expired() {
                                    return Poll::Ready(
                                        this.finish_read_close(Some(Error::ConnectionClosed)),
                                    );
                                }
                                if this.pending_parse_error.is_none()
                                    && let Some(deadline) = this.heartbeat.next_deadline()
                                    && this.poll_heartbeat_timer(deadline.at()).is_ready()
                                {
                                    expired_deadline = Some(deadline);
                                    continue 'poll;
                                }
                                if this.closing_deadline.is_some() {
                                    return Poll::Pending;
                                }
                            }
                        }
                    }

                    if closing_expired {
                        self.post_expiry_read_attempted = true;
                    }
                    match self.as_mut().poll_read_more(cx) {
                        Poll::Ready(Ok(0)) => {
                            // EOF - connection closed
                            self.as_mut().get_mut().close_terminal();
                            return Poll::Ready(None);
                        }
                        Poll::Ready(Ok(_n)) => {}
                        Poll::Ready(Err(e)) => {
                            self.as_mut().get_mut().close_terminal();
                            return Poll::Ready(Some(Err(e.into())));
                        }
                        Poll::Pending => {
                            // No more data available right now. A post-expiry attempt
                            // must terminate instead of waiting for another wakeup.
                            let this = self.as_mut().get_mut();
                            if this.poll_closing_expired() {
                                return Poll::Ready(
                                    this.finish_read_close(Some(Error::ConnectionClosed)),
                                );
                            }
                            if this.pending_parse_error.is_none()
                                && let Some(deadline) = this.heartbeat.next_deadline()
                                && this.poll_heartbeat_timer(deadline.at()).is_ready()
                            {
                                // Fired: loop back to re-evaluate the (possibly moved) deadline.
                                expired_deadline = Some(deadline);
                                continue 'poll;
                            }
                            return Poll::Pending;
                        }
                    }
                }

                match self.as_mut().get_mut().process_read_buf() {
                    Ok(message) => {
                        if message.is_some() || !buffered_input {
                            parsed_message = message;
                            continue 'poll;
                        }
                        // An incomplete buffered tail proceeds straight to I/O.
                        // Fresh input instead rechecks deadlines in the outer loop.
                    }
                    Err(e) => {
                        let this = self.as_mut().get_mut();
                        this.pending_parse_error = Some(e);
                        if this.state == StreamState::Open {
                            this.state = StreamState::ReadErrorPending;
                        }
                        continue 'poll;
                    }
                }
            }
        }
    }
}

impl<S> Sink<Message> for WebSocketStream<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    type Error = Error;

    fn poll_ready(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<()>> {
        if self.state != StreamState::Open {
            return Poll::Ready(Err(Error::ConnectionClosed));
        }
        // Drain before accepting more data; a single message may exceed the
        // threshold. Readiness, rather than flush, controls batching.
        // CorkBuffer never retains empty segments: pending_bytes() > 0 is
        // equivalent to has_data(), so max(1) also handles a zero threshold.
        let threshold = if self.config.write_coalescing {
            self.high_water_mark
                .min(self.config.max_backpressure)
                .max(1)
        } else {
            1
        };
        if self.output.needs_drain_before_send(threshold) {
            return self.poll_ready_drain(cx);
        }
        Poll::Ready(Ok(()))
    }

    fn start_send(self: Pin<&mut Self>, item: Message) -> Result<()> {
        let this = self.get_mut();

        if this.state != StreamState::Open {
            return Err(Error::ConnectionClosed);
        }

        // Track close frame sending
        if item.is_close() {
            this.state = StreamState::CloseSent;
            this.begin_closing();
        }

        // Large unmasked data payloads are queued by reference behind their
        // header instead of being copied into the cork buffer; the vectored
        // write picks both up in order.
        if this.protocol.role == Role::Server {
            match &item {
                Message::Text(payload) | Message::Binary(payload)
                    if payload.len() >= crate::cork::ZERO_COPY_MIN =>
                {
                    let opcode = if item.is_text() {
                        OpCode::Text
                    } else {
                        OpCode::Binary
                    };
                    encode_frame_header(
                        this.output.write_buf.buffer_mut(),
                        opcode,
                        payload.len(),
                        true,
                        None,
                    );
                    this.output.write_buf.push_segment(payload.clone());
                    return Ok(());
                }
                _ => {}
            }
        }

        // Encode message into write buffer
        this.protocol
            .encode_message_into(&item, this.output.write_buf.buffer_mut());
        Ok(())
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<()>> {
        if self.state == StreamState::Closed {
            return Poll::Ready(Err(Error::ConnectionClosed));
        }
        // Construct success directly without forwarding storage for an error payload.
        match self.as_mut().get_mut().poll_write_out(Half::Sink, cx) {
            Poll::Ready(Ok(())) => Poll::Ready(Ok(())),
            Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
            Poll::Pending => {
                if self.as_mut().get_mut().poll_closing_expired() {
                    self.as_mut().get_mut().finish_read_close(None);
                    return Poll::Ready(Err(Error::ConnectionClosed));
                }
                Poll::Pending
            }
        }
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<()>> {
        if self.state == StreamState::Closed || self.write_shutdown_state.is_complete() {
            let this = self.as_mut().get_mut();
            // A read error can end the WebSocket before the transport send half
            // is shut down. Do not flush an abandoned partial frame during cleanup.
            if this.write_shutdown_state.can_poll() && !this.output.write_buf.has_data() {
                this.begin_closing();
                match this.poll_transport_shutdown(Half::Sink, cx) {
                    Poll::Ready(result) => {
                        this.finish_read_close(None);
                        return Poll::Ready(result.map_err(Into::into));
                    }
                    Poll::Pending if !this.poll_closing_expired() => return Poll::Pending,
                    Poll::Pending => {
                        this.finish_read_close(None);
                        return Poll::Ready(Err(Error::ConnectionClosed));
                    }
                }
            }
            this.finish_read_close(None);
            return Poll::Ready(Ok(()));
        }
        // Send close frame if not already sent
        if self.state == StreamState::Open {
            let close = Message::Close(Some(CloseReason::new(1000, "")));
            if let Err(e) = self.as_mut().start_send(close) {
                return Poll::Ready(Err(e));
            }
        }
        self.as_mut().get_mut().begin_closing();

        // Flush pending data
        let result = match self.as_mut().get_mut().poll_write_out(Half::Sink, cx) {
            Poll::Ready(Ok(())) => {
                // Shutdown the underlying stream
                self.as_mut()
                    .get_mut()
                    .poll_transport_shutdown(Half::Sink, cx)
                    .map_err(Into::into)
            }
            other => other,
        };
        match result {
            Poll::Ready(result) => {
                let this = self.as_mut().get_mut();
                this.finish_read_close(None);
                Poll::Ready(result)
            }
            Poll::Pending => {
                let this = self.as_mut().get_mut();
                if this.poll_closing_expired() {
                    this.finish_read_close(None);
                    Poll::Ready(Err(Error::ConnectionClosed))
                } else {
                    Poll::Pending
                }
            }
        }
    }
}

/// Builder for WebSocket streams
pub struct WebSocketStreamBuilder {
    config: Config,
    role: Role,
    high_water_mark: usize,
    low_water_mark: usize,
}

impl WebSocketStreamBuilder {
    /// Create a new builder with default configuration
    pub fn new() -> Self {
        Self {
            config: Config::default(),
            role: Role::Server,
            high_water_mark: DEFAULT_HIGH_WATER_MARK,
            low_water_mark: DEFAULT_LOW_WATER_MARK,
        }
    }

    /// Set the endpoint role
    pub fn role(mut self, role: Role) -> Self {
        self.role = role;
        self
    }

    /// Set the maximum message size
    pub fn max_message_size(mut self, size: usize) -> Self {
        self.config.max_message_size = size;
        self
    }

    /// Set the maximum frame size
    pub fn max_frame_size(mut self, size: usize) -> Self {
        self.config.max_frame_size = size;
        self
    }

    /// Set the write buffer size
    pub fn write_buffer_size(mut self, size: usize) -> Self {
        self.config.write_buffer_size = size;
        self
    }

    /// Set the high water mark for backpressure
    ///
    /// When the write buffer exceeds this threshold, `is_backpressured()` returns `true`.
    /// With write coalescing enabled, Sink readiness drains at the smaller of
    /// this threshold and `Config::max_backpressure`; a zero threshold drains
    /// any pending output. With coalescing disabled, readiness always drains
    /// pending output before accepting another frame. Default is 64 KiB.
    pub fn high_water_mark(mut self, size: usize) -> Self {
        self.high_water_mark = size;
        self
    }

    /// Set the low water mark for backpressure
    ///
    /// When the write buffer drops below this threshold, `is_write_buffer_low()` returns `true`.
    /// Default is 16KB.
    pub fn low_water_mark(mut self, size: usize) -> Self {
        self.low_water_mark = size;
        self
    }

    /// Build the WebSocket stream
    pub fn build<S>(self, stream: S) -> WebSocketStream<S>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let mut ws = WebSocketStream::from_raw(stream, self.role, self.config);
        ws.high_water_mark = self.high_water_mark;
        ws.low_water_mark = self.low_water_mark;
        ws
    }
}

impl Default for WebSocketStreamBuilder {
    fn default() -> Self {
        Self::new()
    }
}

// ============================================================================
// Split stream implementation
// ============================================================================
//
// A background driver handles RFC control work from a bounded queue, sharing
// the writer and encoder with application sends through an async sink mutex.
// This lets Ping/Pong/Close progress when the application performs zero writes.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};

use super::split_transport::SplitTransport;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

const SPLIT_CONTROL_CAPACITY: usize = 32;
const SPLIT_OPEN: u8 = 0;
const SPLIT_LOCAL_CLOSING: u8 = 1;
const SPLIT_PEER_CLOSING: u8 = 2;
const SPLIT_READ_ERROR_PENDING: u8 = 3;
const SPLIT_DRAINING: u8 = 4;
// Only the driver publishes a terminal cause, after releasing the transport.
const SPLIT_FINISHING: u8 = 5;
const SPLIT_CLOSED: u8 = 6;
const SPLIT_CLOSED_HEARTBEAT: u8 = 7;
const SPLIT_CLOSED_IDLE: u8 = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum TerminalCause {
    ConnectionClosed = SPLIT_CLOSED,
    HeartbeatTimeout = SPLIT_CLOSED_HEARTBEAT,
    IdleTimeout = SPLIT_CLOSED_IDLE,
}

impl TerminalCause {
    fn error(self) -> Error {
        match self {
            Self::ConnectionClosed => Error::ConnectionClosed,
            Self::HeartbeatTimeout => Error::HeartbeatTimeout,
            Self::IdleTimeout => Error::IdleTimeout,
        }
    }
}

#[derive(Debug, Clone)]
enum ControlRequest {
    Ping(Bytes, super::clock::Instant),
    Pong(Bytes, super::clock::Instant),
    PeerClose(Option<CloseReason>),
    /// Start one closing budget before the application writes its Close frame.
    LocalCloseStarted(tokio::time::Instant),
    /// The application wrote a Close frame through the shared sink.
    LocalCloseSent,
    /// Stop the writer after earlier automatic control responses are flushed.
    ReadError,
}

struct SplitShared {
    status: AtomicU8,
    // The drain deadline is published once and retained across later wakeups.
    terminal_tx: watch::Sender<Option<tokio::time::Instant>>,
    close_timeout: u32,
    cancel: CancellationToken,
    /// Clock epoch shared by the reader and the writer driver
    epoch: super::clock::Instant,
    /// Milliseconds since `epoch` of the last inbound data frame (reader -> driver)
    last_inbound_ms: AtomicU64,
    /// Snapshot of the unified heartbeat's activity tracking state at split time.
    tracks_inbound_activity: bool,
}

impl SplitShared {
    fn new(closed: bool, tracks_inbound_activity: bool, close_timeout: u32) -> Arc<Self> {
        let (terminal_tx, _) = watch::channel(None);
        Arc::new(Self {
            status: AtomicU8::new(if closed { SPLIT_CLOSED } else { SPLIT_OPEN }),
            terminal_tx,
            close_timeout,
            cancel: CancellationToken::new(),
            epoch: super::clock::Instant::now(),
            last_inbound_ms: AtomicU64::new(0),
            tracks_inbound_activity,
        })
    }

    #[inline]
    fn note_inbound(&self) {
        if !self.tracks_inbound_activity {
            return;
        }
        let now_ms = self.epoch.elapsed().as_millis() as u64;
        // Heartbeats use millisecond precision. Most messages in a burst have
        // the same timestamp: avoid a locked read-modify-write in that case.
        // The reader is the sole publisher (next requires &mut self); the
        // driver only loads this field. A relaxed store is sufficient even
        // when the two tasks run on different threads. Keep the comparison
        // so the timestamp never regresses and repeated messages do not write
        // the shared cache line. Do not call this from the writer driver.
        if now_ms > self.last_inbound_ms.load(Ordering::Relaxed) {
            self.last_inbound_ms.store(now_ms, Ordering::Relaxed);
        }
    }

    fn transition_from_open(&self, next: u8) -> bool {
        self.status
            .compare_exchange(SPLIT_OPEN, next, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    // Cancellation always publishes FINISHING or a terminal state first.
    // write_split_bytes checks the token if encoding races a drop.
    fn can_write(&self) -> bool {
        matches!(
            self.status.load(Ordering::Acquire),
            SPLIT_OPEN | SPLIT_LOCAL_CLOSING | SPLIT_PEER_CLOSING | SPLIT_READ_ERROR_PENDING
        )
    }

    // A timeout may claim the connection while a frame is being decoded.
    // Only an accepted Close or parse error can take precedence over release.
    fn accept_read_end(&self, next: u8) -> bool {
        if self.transition_from_open(next) || self.is_local_closing() {
            return true;
        }
        self.is_draining() && !self.read_stopped() && self.request_finish()
    }

    fn is_local_closing(&self) -> bool {
        self.status.load(Ordering::Acquire) == SPLIT_LOCAL_CLOSING
    }

    // Called under the sink lock. A failed transport must never be flushed
    // again, even if the reader started closing during the write.
    fn write_failed(&self) {
        // A reader observing DRAINING can borrow the deadline immediately:
        // the watch write lock covers both the transition and the timestamp.
        if self.close_timeout == 0
            || !self.terminal_tx.send_if_modified(|deadline| {
                if !self.transition_from_open(SPLIT_DRAINING) {
                    return false;
                }
                *deadline = Some(
                    tokio::time::Instant::now() + Duration::from_secs(self.close_timeout.into()),
                );
                true
            })
        {
            self.request_finish();
        }
    }

    fn drain_deadline(&self) -> tokio::time::Instant {
        self.terminal_tx.borrow().expect("draining has a deadline")
    }

    #[inline]
    fn read_stopped(&self) -> bool {
        let status = self.status.load(Ordering::Acquire);
        if status == SPLIT_DRAINING && tokio::time::Instant::now() >= self.drain_deadline() {
            self.request_finish();
            return true;
        }
        status >= SPLIT_FINISHING
    }

    fn is_draining(&self) -> bool {
        self.status.load(Ordering::Acquire) == SPLIT_DRAINING
    }

    fn request_finish(&self) -> bool {
        let requested = self
            .status
            .try_update(Ordering::AcqRel, Ordering::Acquire, |status| {
                (status < SPLIT_FINISHING).then_some(SPLIT_FINISHING)
            })
            .is_ok();
        if requested {
            self.terminal_tx.send_modify(|_| {});
        }
        requested
    }

    fn cancel_connection(&self) {
        // Stop new I/O before waking operations that already hold the sink.
        self.request_finish();
        self.cancel.cancel();
    }

    // Closing includes acquiring the sink as well as flushing and shutting
    // down the stream. Dropping a half interrupts any of those waits.
    async fn close_until<F: Future>(
        &self,
        deadline: tokio::time::Instant,
        work: F,
    ) -> Option<F::Output> {
        tokio::select! {
            biased;
            () = self.cancel.cancelled() => None,
            result = tokio::time::timeout_at(deadline, work) => result.ok(),
        }
    }

    fn terminate(&self, cause: TerminalCause) {
        // Publish the first cause before notifying waiters.
        if self
            .status
            .try_update(Ordering::AcqRel, Ordering::Acquire, |status| {
                (status < SPLIT_CLOSED).then_some(cause as u8)
            })
            .is_ok()
        {
            self.terminal_tx.send_modify(|_| {});
        }
    }

    async fn wait_for_terminal(&self) -> TerminalCause {
        if let Some(cause) = self.terminal_cause() {
            return cause;
        }
        let mut rx = self.terminal_tx.subscribe();
        let _ = rx.wait_for(|_| self.terminal_cause().is_some()).await;
        self.terminal_cause()
            .expect("the driver published the terminal cause")
    }

    fn terminal_cause(&self) -> Option<TerminalCause> {
        match self.status.load(Ordering::Acquire) {
            SPLIT_OPEN
            | SPLIT_LOCAL_CLOSING
            | SPLIT_PEER_CLOSING
            | SPLIT_READ_ERROR_PENDING
            | SPLIT_DRAINING
            | SPLIT_FINISHING => None,
            SPLIT_CLOSED => Some(TerminalCause::ConnectionClosed),
            SPLIT_CLOSED_HEARTBEAT => Some(TerminalCause::HeartbeatTimeout),
            SPLIT_CLOSED_IDLE => Some(TerminalCause::IdleTimeout),
            _ => unreachable!("invalid split connection state"),
        }
    }

    fn is_open(&self) -> bool {
        self.status.load(Ordering::Acquire) == SPLIT_OPEN
    }
}

trait SplitEncoder: 'static {
    fn encode_message(&mut self, msg: &Message, buf: &mut BytesMut) -> Result<()>;
    fn encode_pong(&mut self, payload: &[u8], buf: &mut BytesMut);
    fn encode_close_response(
        &mut self,
        reason: Option<CloseReason>,
        buf: &mut BytesMut,
    ) -> Result<()>;
}

/// The transport writer and its encoder, shared between the application's
/// write handle and the connection's control driver.
///
/// Each side locks it only for one frame write, so application frames and
/// automatic Pong/Ping/Close frames interleave at frame boundaries without a
/// channel hop or a task wakeup per message. An uncontended lock is an atomic
/// operation and allocates nothing.
struct SplitSink<W, E> {
    writer: W,
    encoder: E,
    buf: BytesMut,
}

type SharedSink<W, E> = Arc<tokio::sync::Mutex<SplitSink<W, E>>>;

impl<W, E> SplitSink<W, E>
where
    W: AsyncWrite + Unpin,
    E: SplitEncoder,
{
    fn new(writer: W, encoder: E, capacity: usize) -> Self {
        Self {
            writer,
            encoder,
            buf: BytesMut::with_capacity(capacity),
        }
    }

    fn encode_frame(
        &mut self,
        encode: impl FnOnce(&mut E, &mut BytesMut) -> Result<()>,
    ) -> Result<()> {
        self.buf.clear();
        encode(&mut self.encoder, &mut self.buf)
    }

    /// Encode one frame with `encode` and write it out, unless cancelled.
    async fn write_frame(
        &mut self,
        shared: &SplitShared,
        encode: impl FnOnce(&mut E, &mut BytesMut) -> Result<()>,
    ) -> Result<()> {
        // A control writer may have waited for a cancelled application send.
        if !shared.can_write() {
            return Err(Error::ConnectionClosed);
        }
        if let Err(error) = self.encode_frame(encode) {
            shared.request_finish();
            return Err(error);
        }
        let result = write_split_bytes(&mut self.writer, &self.buf, &shared.cancel).await;
        // Publish the write barrier before releasing the sink.
        if result.is_err() && !shared.cancel.is_cancelled() {
            shared.write_failed();
        }
        self.buf.clear();
        result
    }

    async fn write_application_frame(
        &mut self,
        shared: &SplitShared,
        encode: impl FnOnce(&mut E, &mut BytesMut) -> Result<()>,
    ) -> Result<()> {
        let mut cancellation = SplitSendGuard {
            shared,
            completed: false,
        };
        let result = self.write_frame(shared, encode).await;
        cancellation.completed = true;
        result
    }
}

/// A cancelled send may have written a frame prefix or advanced compression
/// state. Close before releasing the sink so no subsequent frame can follow it.
struct SplitSendGuard<'a> {
    shared: &'a SplitShared,
    completed: bool,
}

impl Drop for SplitSendGuard<'_> {
    fn drop(&mut self) {
        if !self.completed {
            self.shared.cancel_connection();
        }
    }
}

/// Application write handle shared by the plain and compressed split writers.
struct SplitWriterCore<W, E> {
    sink: SharedSink<W, E>,
    control_tx: mpsc::Sender<ControlRequest>,
    shared: Arc<SplitShared>,
}

impl<W, E> Drop for SplitWriterCore<W, E> {
    fn drop(&mut self) {
        self.shared.cancel_connection();
    }
}

impl<W, E> SplitWriterCore<W, E>
where
    W: AsyncWrite + Unpin,
    E: SplitEncoder,
{
    async fn send(&self, msg: Message) -> Result<()> {
        if !self.shared.is_open() {
            return Err(self.current_error().await);
        }
        let is_close = msg.is_close();
        if is_close {
            let Ok(permit) = self.control_tx.reserve().await else {
                return Err(self.current_error().await);
            };
            if !self.shared.transition_from_open(SPLIT_LOCAL_CLOSING) {
                return Err(self.current_error().await);
            }
            let started = tokio::time::Instant::now();
            if self.shared.close_timeout == 0 {
                let Ok(mut sink) = self.sink.try_lock() else {
                    self.shared.cancel_connection();
                    return Err(Error::ConnectionClosed);
                };
                // Keep zero-timeout behavior independent of which runtime task
                // wins the next poll: try this already-available sink exactly
                // once before applying the expired budget.
                let result = {
                    let write = sink.write_application_frame(&self.shared, |encoder, buf| {
                        encoder.encode_message(&msg, buf)
                    });
                    tokio::pin!(write);
                    std::future::poll_fn(|cx| {
                        std::task::Poll::Ready(std::future::Future::poll(write.as_mut(), cx))
                    })
                    .await
                };
                drop(sink);
                return match result {
                    std::task::Poll::Ready(Ok(())) => {
                        permit.send(ControlRequest::LocalCloseSent);
                        Ok(())
                    }
                    std::task::Poll::Ready(Err(error)) => Err(error),
                    // SplitSendGuard stops further writes before unlocking.
                    std::task::Poll::Pending => Err(Error::ConnectionClosed),
                };
            }
            // Publish before waiting for the sink: a blocked control write must
            // use the same closing budget as the application Close behind it.
            permit.send(ControlRequest::LocalCloseStarted(started));
        }
        let mut sink = self.sink.lock().await;
        // Re-check under the lock: the control driver may have closed meanwhile.
        let status = self.shared.status.load(Ordering::Acquire);
        if status != SPLIT_OPEN && !(is_close && status == SPLIT_LOCAL_CLOSING) {
            drop(sink);
            return Err(self.current_error().await);
        }
        let result = sink
            .write_application_frame(&self.shared, |encoder, buf| {
                encoder.encode_message(&msg, buf)
            })
            .await;
        drop(sink);
        if let Err(error) = result {
            return Err(self.preferred_write_error(error).await);
        }
        if is_close {
            let _ = self.control_tx.send(ControlRequest::LocalCloseSent).await;
        }
        Ok(())
    }

    /// Encode consecutive non-Close messages into the sink buffer and write
    /// them with one transport write and flush. A Close goes through `send`
    /// after the frames before it, so the closing handshake is unchanged.
    async fn send_batch(&self, msgs: &[Message]) -> Result<()> {
        let mut rest = msgs;
        while !rest.is_empty() {
            let run = rest
                .iter()
                .position(Message::is_close)
                .unwrap_or(rest.len());
            if run == 0 {
                self.send(rest[0].clone()).await?;
                rest = &rest[1..];
                continue;
            }
            let (frames, tail) = rest.split_at(run);
            rest = tail;
            if !self.shared.is_open() {
                return Err(self.current_error().await);
            }
            let mut sink = self.sink.lock().await;
            if !self.shared.is_open() {
                drop(sink);
                return Err(self.current_error().await);
            }
            let result = sink
                .write_application_frame(&self.shared, |encoder, buf| {
                    for msg in frames {
                        encoder.encode_message(msg, buf)?;
                    }
                    Ok(())
                })
                .await;
            drop(sink);
            if let Err(error) = result {
                return Err(self.preferred_write_error(error).await);
            }
        }
        Ok(())
    }

    async fn flush(&self) -> Result<()> {
        if !self.shared.is_open() {
            return Err(self.current_error().await);
        }
        let mut sink = self.sink.lock().await;
        if !self.shared.is_open() {
            drop(sink);
            return Err(self.current_error().await);
        }
        // Register a cancellation waker only if the transport would wait.
        // Check cancellation before every poll, including after a wakeup.
        let mut cancelled = std::pin::pin!(self.shared.cancel.cancelled());
        let result = std::future::poll_fn(|cx| {
            if self.shared.cancel.is_cancelled() {
                return Poll::Ready(Err(Error::ConnectionClosed));
            }
            match Pin::new(&mut sink.writer).poll_flush(cx) {
                Poll::Ready(result) => Poll::Ready(result.map_err(Into::into)),
                Poll::Pending => cancelled
                    .as_mut()
                    .poll(cx)
                    .map(|()| Err(Error::ConnectionClosed)),
            }
        })
        .await;
        if result.is_err() && !self.shared.cancel.is_cancelled() {
            self.shared.write_failed();
        }
        drop(sink);
        match result {
            Ok(()) => Ok(()),
            Err(error) => Err(self.preferred_write_error(error).await),
        }
    }

    fn is_closed(&self) -> bool {
        !self.shared.is_open()
    }

    async fn current_error(&self) -> Error {
        self.preferred_write_error(Error::ConnectionClosed).await
    }

    async fn preferred_write_error(&self, error: Error) -> Error {
        // A timeout may already own the transport without having published
        // its cause. Never wait for the driver while holding the sink.
        let cause = if self.shared.status.load(Ordering::Acquire) == SPLIT_FINISHING {
            Some(self.shared.wait_for_terminal().await)
        } else {
            self.shared.terminal_cause()
        };
        match cause {
            Some(TerminalCause::ConnectionClosed) | None => error,
            Some(cause) => cause.error(),
        }
    }
}

impl SplitEncoder for Protocol {
    fn encode_message(&mut self, msg: &Message, buf: &mut BytesMut) -> Result<()> {
        Protocol::encode_message_into(self, msg, buf);
        Ok(())
    }

    fn encode_pong(&mut self, payload: &[u8], buf: &mut BytesMut) {
        Protocol::encode_pong(self, payload, buf);
    }

    fn encode_close_response(
        &mut self,
        reason: Option<CloseReason>,
        buf: &mut BytesMut,
    ) -> Result<()> {
        self.encode_split_close_response(reason, buf);
        Ok(())
    }
}

// A control message stays here across a cancelled channel reservation. Once
// Close is delivered, only driver completion may follow it, even if another
// transport read would be immediately ready.
enum SplitReadState {
    Reading,
    Pending(ControlRequest),
    PeerClosed,
    Done,
}

impl SplitReadState {
    async fn resume(
        &mut self,
        shared: &SplitShared,
        tx: &mpsc::Sender<ControlRequest>,
        before_parse_error: bool,
    ) -> Option<Result<Message>> {
        match self {
            Self::Done => return None,
            Self::PeerClosed | Self::Reading => return self.finish(shared).await,
            Self::Pending(_) => {}
        }
        let permit = if shared.can_write() {
            tx.reserve().await.ok()
        } else {
            None
        };
        let Self::Pending(request) = std::mem::replace(self, Self::Reading) else {
            unreachable!("control delivery requires a pending frame");
        };
        // The driver closes the queue when output fails. Previously accepted
        // controls still belong to the reader, including a valid prefix of a
        // batch that ended in a parse error.
        if !before_parse_error
            && !matches!(request, ControlRequest::PeerClose(_))
            && (shared.read_stopped() || (permit.is_none() && !shared.is_draining()))
        {
            return self.finish(shared).await;
        }
        if let Some(permit) = permit {
            permit.send(request.clone());
        }
        Some(Ok(match request {
            ControlRequest::Ping(data, _) => Message::Ping(data),
            ControlRequest::Pong(data, _) => Message::Pong(data),
            ControlRequest::PeerClose(reason) => {
                *self = Self::PeerClosed;
                Message::Close(reason)
            }
            _ => unreachable!("only received control frames are delivered"),
        }))
    }

    async fn finish(&mut self, shared: &SplitShared) -> Option<Result<Message>> {
        let cause = shared.wait_for_terminal().await;
        *self = Self::Done;
        match cause {
            TerminalCause::ConnectionClosed => None,
            _ => Some(Err(cause.error())),
        }
    }
}

/// The read half of a split WebSocket stream.
pub struct SplitReader<S> {
    reader: SplitTransport<S>,
    protocol: Protocol,
    read_buf: BytesMut,
    read_window: super::receive_window::ReceiveWindow,
    has_unprocessed_read_data: bool,
    pending_message: Option<Message>,
    // Messages parsed by the unified reader after a Ping and moved through split().
    pending_ping_batch: Vec<Message>,
    // Deliver successfully parsed messages before a later parse failure.
    pending_parse_error: Option<Error>,
    read_state: SplitReadState,
    control_tx: mpsc::Sender<ControlRequest>,
    terminal_rx: watch::Receiver<Option<tokio::time::Instant>>,
    shared: Arc<SplitShared>,
}

/// The write half of a split WebSocket stream.
///
/// Application writes share the transport writer and encoder with the
/// per-connection control driver through an async sink mutex.
pub struct SplitWriter<S> {
    core: SplitWriterCore<SplitTransport<S>, Protocol>,
}

impl<S> WebSocketStream<S>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    /// Split into concurrently usable read and write handles.
    ///
    /// This starts one connection-scoped Tokio task for control writes, serialized
    /// with application writes through a shared async sink mutex. Keep the
    /// runtime running while using the halves. Dropping either half cancels
    /// the connection, including waits during the closing handshake.
    ///
    /// Dropping the writer ends any drain and discards buffered messages,
    /// including a peer Close the reader has buffered but has yet to accept.
    /// To observe the peer's Close, keep the writer alive and call
    /// [`SplitReader::next`] until it returns a Close, an error or `None`.
    /// An already accepted Close and a detected parse error with its valid
    /// prefix remain deliverable.
    ///
    /// If the runtime drops the task, the driver releases the transport and
    /// wakes both halves. A failed operation or a true `is_closed()` result
    /// can precede transport release.
    ///
    /// Queued output is not transferred: finish flushing any fed messages before
    /// splitting. A control message retained by a cancelled read is not transferred
    /// either; flushing output alone does not recover that pending delivery.
    pub fn split(self) -> (SplitReader<S>, SplitWriter<S>) {
        let (reader, writer) = SplitTransport::pair(self.inner);
        let transport = reader.clone();
        let (control_tx, control_rx) = mpsc::channel(SPLIT_CONTROL_CAPACITY);
        let shared = SplitShared::new(
            !matches!(
                self.state,
                StreamState::Open | StreamState::ReadErrorPending
            ),
            self.heartbeat.tracks_inbound_activity(),
            self.config.close_timeout,
        );
        // Splitting must not reopen application writes after a known parse error.
        // A preceding accepted Close still needs its automatic response.
        if self.pending_parse_error.is_some() {
            shared.transition_from_open(SPLIT_READ_ERROR_PENDING);
        }
        let terminal_rx = shared.terminal_tx.subscribe();
        // Receive progress, including partial UTF-8 validation, belongs to the reader.
        let (reader_protocol, writer_protocol) = self
            .protocol
            .split(self.config.max_frame_size, self.config.max_message_size);
        let sink: SharedSink<SplitTransport<S>, Protocol> = Arc::new(tokio::sync::Mutex::new(
            SplitSink::new(writer, writer_protocol, self.config.write_buffer_size),
        ));

        tokio::spawn(split_writer_driver(
            SplitDriver::new(transport, shared.clone()),
            sink.clone(),
            self.config,
            control_rx,
        ));

        (
            SplitReader {
                reader,
                protocol: reader_protocol,
                read_buf: self.read_buf,
                read_window: self.read_window,
                has_unprocessed_read_data: self.has_unprocessed_read_data,
                pending_message: self.pending_message,
                pending_ping_batch: self.pending_ping_batch,
                pending_parse_error: self.pending_parse_error,
                read_state: SplitReadState::Reading,
                control_tx: control_tx.clone(),
                terminal_rx,
                shared: shared.clone(),
            },
            SplitWriter {
                core: SplitWriterCore {
                    sink,
                    control_tx,
                    shared,
                },
            },
        )
    }
}

impl<S> SplitReader<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    /// Receive the next message.
    ///
    /// Newly read frames are parsed through one message at a time. A terminal
    /// idle or heartbeat timeout takes precedence over an unparsed tail and
    /// is reported once. Cancelling a pending call retains parser and fragment
    /// state. Ping and Pong frames remain visible to the application.
    ///
    /// If a transport write or flush fails on an open connection, keep both
    /// halves alive and poll until `None` to drain complete, immediately
    /// readable messages. Draining stops at a read that would wait, EOF, a
    /// read error, a peer Close, or [`Config::close_timeout`] from the write
    /// failure. Zero disables draining. Dropping either half cancels it.
    ///
    /// A detected parse error, including one carried over from before splitting,
    /// follows its valid prefix even after transport release. A peer Close ends
    /// delivery and suppresses any later frames or error.
    pub async fn next(&mut self) -> Option<Result<Message>> {
        loop {
            if !matches!(self.read_state, SplitReadState::Reading)
                || (self.pending_parse_error.is_none() && self.shared.read_stopped())
            {
                return self
                    .read_state
                    .resume(
                        &self.shared,
                        &self.control_tx,
                        self.pending_parse_error.is_some(),
                    )
                    .await;
            }

            let message = if let Some(msg) = self
                .pending_message
                .take()
                .or_else(|| self.pending_ping_batch.pop())
            {
                Some(msg)
            } else if self.pending_parse_error.is_none() && self.has_unprocessed_read_data {
                self.has_unprocessed_read_data = false;
                let mut accepted_fragment = false;
                match self
                    .protocol
                    .process_next_with_activity(&mut self.read_buf, &mut accepted_fragment)
                {
                    Ok(message) => {
                        // A timeout can win while decoding a buffered frame.
                        if self.shared.read_stopped() {
                            continue;
                        }
                        if accepted_fragment {
                            self.shared.note_inbound();
                        }
                        self.has_unprocessed_read_data =
                            message.is_some() && !self.read_buf.is_empty();
                        message
                    }
                    Err(error) => {
                        if self.shared.accept_read_end(SPLIT_READ_ERROR_PENDING) {
                            self.pending_parse_error = Some(error);
                        }
                        continue;
                    }
                }
            } else {
                None
            };

            if let Some(msg) = message {
                let request = match msg {
                    Message::Ping(data) => ControlRequest::Ping(data, super::clock::Instant::now()),
                    Message::Pong(data) => ControlRequest::Pong(data, super::clock::Instant::now()),
                    Message::Close(reason) => {
                        if self.pending_parse_error.is_none()
                            && !self.shared.accept_read_end(SPLIT_PEER_CLOSING)
                        {
                            continue;
                        }
                        self.pending_ping_batch.clear();
                        self.pending_parse_error = None;
                        self.read_buf.clear();
                        ControlRequest::PeerClose(reason)
                    }
                    _ => {
                        self.shared.note_inbound();
                        return Some(Ok(msg));
                    }
                };
                self.read_state = SplitReadState::Pending(request);
                continue;
            }

            if self.pending_parse_error.is_some() {
                // Keep the error until the driver is notified, so a cancelled
                // wait reports it on the next call.
                if let Ok(permit) = self.control_tx.reserve().await {
                    permit.send(ControlRequest::ReadError);
                }
                self.read_state = SplitReadState::Done;
                return self.pending_parse_error.take().map(Err);
            }

            self.read_window.prepare(&mut self.read_buf, true);

            tokio::select! {
                biased;
                result = self.reader.read_buf(&mut self.read_buf) => {
                    // The loop rechecks terminal state before decoding new bytes.
                    match result {
                        Ok(0) => {
                            self.shared.request_finish();
                        }
                        Ok(read) => {
                            self.read_window.record_read(self.read_buf.len(), read);
                            self.has_unprocessed_read_data = true;
                        },
                        Err(error) => {
                            if !self.shared.read_stopped() && self.shared.request_finish() {
                                return Some(Err(error.into()));
                            }
                        }
                    }
                }
                changed = self.terminal_rx.changed() => {
                    // The read would wait and the write side has failed.
                    if changed.is_err() || self.shared.is_draining() {
                        self.shared.request_finish();
                    }
                }
            }
        }
    }

    /// Check whether the connection is closing or closed. This can be true
    /// while draining and false while a parse error is pending. Use
    /// [`Self::next`] until `None` to consume all remaining messages.
    pub fn is_closed(&self) -> bool {
        matches!(self.read_state, SplitReadState::Done)
            || (self.pending_parse_error.is_none() && !self.shared.is_open())
    }
}

impl<S> Drop for SplitReader<S> {
    fn drop(&mut self) {
        self.shared.cancel_connection();
    }
}

impl<S> SplitWriter<S>
where
    S: AsyncWrite + Unpin,
{
    /// Send a message.
    ///
    /// The frame is written directly to the transport; automatic Pong, Ping
    /// and Close frames from the connection driver interleave at frame
    /// boundaries.
    ///
    /// Cancelling after acquiring the write sink closes the connection: a
    /// partially written frame cannot safely be followed by another frame.
    /// This also applies when the transport has not accepted any bytes yet.
    /// Once the frame is flushed, cancellation of a pending Close notification
    /// does not abort the transport.
    /// Use a retained send future when racing it with other work; dropping it
    /// through `timeout` or `select!` abandons the connection at this boundary.
    ///
    /// A transport failure on an open connection stops further writes.
    /// Keep this handle alive to let the reader drain ready input as described
    /// in [`SplitReader::next`]. Explicit Close, cancellation and encoding
    /// failures do not start a drain.
    pub async fn send(&mut self, msg: Message) -> Result<()> {
        self.core.send(msg).await
    }

    /// Send several messages with as few transport writes as possible.
    ///
    /// Consecutive non-Close messages are encoded into one buffer and written
    /// with a single write and flush, in order. A Close in `msgs` is sent as by
    /// [`Self::send`] after the frames before it; frames after a Close fail
    /// like any send on a closing connection. Automatic Pong, Ping and Close
    /// frames from the connection driver interleave only between batches.
    ///
    /// The whole run is buffered before writing, so callers should bound the
    /// batch (by count or bytes). Cancellation and draining after a transport
    /// failure follow [`Self::send`].
    pub async fn send_batch(&mut self, msgs: &[Message]) -> Result<()> {
        self.core.send_batch(msgs).await
    }

    /// Send a text message.
    pub async fn send_text(&mut self, text: impl Into<String>) -> Result<()> {
        self.send(Message::text(text)).await
    }

    /// Send a binary message.
    pub async fn send_binary(&mut self, data: Bytes) -> Result<()> {
        self.send(Message::Binary(data)).await
    }

    /// Send a local Close frame.
    ///
    /// Once this starts the closing budget, cancelling the future does not
    /// reopen the connection. If the frame has not finished writing, it is not
    /// retried and the peer may observe transport termination without a
    /// WebSocket Close frame.
    ///
    /// The code and reason are sent as given: the caller must pass a code
    /// accepted by [`crate::error::CloseReason::is_valid_code`] and a reason
    /// of at most 123 bytes.
    pub async fn close(&mut self, code: u16, reason: &str) -> Result<()> {
        self.send(Message::Close(Some(CloseReason::new(code, reason))))
            .await
    }

    /// Flush the transport. A failure on an open connection stops writes
    /// and allows the same bounded drain as [`Self::send`].
    pub async fn flush(&mut self) -> Result<()> {
        self.core.flush().await
    }

    /// Check whether the connection is closing or closed. This includes
    /// draining, when the reader may still have messages to deliver.
    pub fn is_closed(&self) -> bool {
        self.core.is_closed()
    }
}

/// Control writes stay in the driver's select loop while waiting for the sink
/// or transport, so neither phase suppresses heartbeats or peer control work.
enum SplitControlFrame {
    Ping(Bytes),
    Pong(Bytes),
    Close(Option<CloseReason>),
}

async fn write_split_control<W, E>(
    sink: SharedSink<W, E>,
    frame: SplitControlFrame,
    shared: &SplitShared,
) -> (SplitControlFrame, Result<()>)
where
    W: AsyncWrite + Unpin,
    E: SplitEncoder,
{
    let result = tokio::select! {
        biased;
        _ = shared.cancel.cancelled() => Err(Error::ConnectionClosed),
        result = async {
            let mut guard = sink.lock().await;
            guard.write_frame(shared, |encoder, buf| {
                match &frame {
                    SplitControlFrame::Ping(payload) => {
                        encoder.encode_message(&Message::Ping(payload.clone()), buf)
                    }
                    SplitControlFrame::Pong(payload) => {
                        encoder.encode_pong(payload, buf);
                        Ok(())
                    }
                    SplitControlFrame::Close(reason) => {
                        // The reader owns the received Close; the writer's
                        // protocol snapshot may predate it.
                        encoder.encode_close_response(reason.clone(), buf)
                    }
                }
            })
            .await
        } => result,
    };
    (frame, result)
}

// Construct this before spawning: a runtime may discard the task without
// polling it. A stream taken for shutdown lives in the borrowing future and
// is dropped before this guard, including on cancellation.
struct SplitDriver<S> {
    transport: SplitTransport<S>,
    terminal: SplitTerminal,
}

struct SplitTerminal {
    shared: Arc<SplitShared>,
    cause: TerminalCause,
}

impl<S> SplitDriver<S> {
    fn new(transport: SplitTransport<S>, shared: Arc<SplitShared>) -> Self {
        Self {
            transport,
            terminal: SplitTerminal {
                shared,
                cause: TerminalCause::ConnectionClosed,
            },
        }
    }

    // Called with the sink locked, after a Close exchange or its deadline.
    async fn finish_handshake(&self, deadline: tokio::time::Instant)
    where
        S: AsyncWrite + Unpin,
    {
        let shared = &self.terminal.shared;
        if shared.can_write()
            && shared.request_finish()
            && let Some(mut stream) = self.transport.take_for_shutdown()
        {
            bounded_shutdown_until(&mut stream, deadline, shared).await;
        }
    }
}

impl<S> Drop for SplitDriver<S> {
    fn drop(&mut self) {
        // Stop admission before the stream's destructor can block or unwind.
        self.terminal.shared.request_finish();
        self.transport.release();
    }
}

// Field destruction runs after SplitDriver::drop, even if the stream's
// destructor unwinds. Publish the cause before signalling cancellation.
impl Drop for SplitTerminal {
    fn drop(&mut self) {
        self.shared.terminate(self.cause);
        self.shared.cancel.cancel();
    }
}

async fn split_writer_driver<S, E>(
    mut driver: SplitDriver<S>,
    sink: SharedSink<SplitTransport<S>, E>,
    config: Config,
    mut control_rx: mpsc::Receiver<ControlRequest>,
) where
    S: AsyncWrite + Unpin,
    E: SplitEncoder,
{
    let shared = &driver.terminal.shared;
    let transport = &driver.transport;
    let epoch = shared.epoch;
    let mut heartbeat = Heartbeat::new(&config, 0);
    let mut closing_deadline = None;
    let mut local_close_sent = false;
    let mut peer_close = false;
    let mut peer_close_reason = None;
    let mut pending_pong = None;
    let mut ping_payload = None;
    let mut early_pong_ms = None;
    let mut read_error = false;
    let pending_write = None;
    tokio::pin!(pending_write);

    // One timer for the whole connection: re-armed lazily when it fires or when
    // the deadline moves earlier, never per message.
    let mut heartbeat_sleep = super::clock::HeartbeatTimer::new(epoch + Duration::from_secs(3600));
    let mut last_synced_inbound_ms = 0u64;

    let mut terminal_rx = shared.terminal_tx.subscribe();
    loop {
        let status = shared.status.load(Ordering::Acquire);
        if status >= SPLIT_FINISHING {
            break;
        }
        if status == SPLIT_DRAINING {
            pending_write.set(None);
            // Release any reader waiting for control capacity. It can deliver
            // buffered frames locally once automatic writes have stopped.
            control_rx.close();
            tokio::select! {
                biased;
                () = shared.cancel.cancelled() => {}
                _ = terminal_rx.wait_for(|_| !shared.is_draining()) => {}
                () = tokio::time::sleep_until(shared.drain_deadline()) => {}
            }
            shared.request_finish();
            break;
        }
        // Pick up data-frame activity published by the reader without a channel.
        let observed_inbound = shared.last_inbound_ms.load(Ordering::Relaxed);
        if observed_inbound > last_synced_inbound_ms {
            last_synced_inbound_ms = observed_inbound;
            heartbeat.on_inbound(observed_inbound, None);
        }

        if pending_write.is_none() {
            if read_error {
                // A send that acquired the sink before the parse error may still
                // be writing a frame. Prefer its boundary, but do not let an
                // unresponsive peer outlive the connection's closing budget.
                let deadline = closing_deadline.expect("a read error has a closing deadline");
                let _guard = shared.close_until(deadline, sink.lock()).await;
                break;
            } else if peer_close {
                if local_close_sent {
                    let deadline =
                        closing_deadline.expect("a Close handshake has a closing deadline");
                    // Include acquiring the sink in the original closing budget.
                    if let Some(_guard) = shared.close_until(deadline, sink.lock()).await {
                        driver.finish_handshake(deadline).await;
                    }
                    return;
                }
                if !shared.is_local_closing() {
                    pending_write.set(Some(write_split_control(
                        sink.clone(),
                        SplitControlFrame::Close(peer_close_reason.take()),
                        shared,
                    )));
                }
            } else if let Some(payload) = pending_pong.take() {
                pending_write.set(Some(write_split_control(
                    sink.clone(),
                    SplitControlFrame::Pong(payload),
                    shared,
                )));
            }
        }

        let heartbeat_deadline = if pending_write.is_some() {
            heartbeat.next_hard_deadline()
        } else {
            heartbeat.next_deadline()
        };
        let close_delay = closing_deadline
            .map(|deadline: tokio::time::Instant| {
                deadline.saturating_duration_since(tokio::time::Instant::now())
            })
            .unwrap_or(Duration::from_secs(365 * 24 * 60 * 60));

        tokio::select! {
            biased;
            () = shared.cancel.cancelled() => break,
            // An application write can fail while the driver is idle.
            _ = terminal_rx.changed() => {},
            request = control_rx.recv() => {
                let Some(request) = request else { break };
                match request {
                    ControlRequest::Ping(payload, received_at) => {
                        heartbeat.on_inbound(
                            received_at.saturating_duration_since(epoch).as_millis() as u64,
                            None,
                        );
                        // RFC 6455 allows replying only to the latest Ping when
                        // earlier replies are still pending. Keep this bounded.
                        pending_pong = Some(payload);
                    }
                    ControlRequest::Pong(payload, received_at) => {
                        let received_ms =
                            received_at.saturating_duration_since(epoch).as_millis() as u64;
                        if ping_payload.as_ref() == Some(&payload) {
                            // The peer may see the Ping before our transport's flush
                            // finishes. Apply its acknowledgement after ping_flushed.
                            early_pong_ms = Some(received_ms);
                        }
                        heartbeat.on_inbound(received_ms, Some(&payload));
                    }
                    ControlRequest::PeerClose(reason) => {
                        heartbeat.stop();
                        peer_close = true;
                        peer_close_reason = reason;
                        // A local Close owns its original deadline and response.
                        // Wait for its notification instead of scheduling a
                        // second Close or replacing its budget.
                        if !shared.is_local_closing() {
                            closing_deadline.get_or_insert_with(|| {
                                tokio::time::Instant::now()
                                    + Duration::from_secs(config.close_timeout.into())
                            });
                        }
                    }
                    ControlRequest::LocalCloseStarted(started) => {
                        heartbeat.stop();
                        closing_deadline.get_or_insert(
                            started + Duration::from_secs(config.close_timeout.into()),
                        );
                    }
                    ControlRequest::LocalCloseSent => {
                        heartbeat.stop();
                        local_close_sent = true;
                        closing_deadline.get_or_insert_with(|| {
                            tokio::time::Instant::now()
                                + Duration::from_secs(config.close_timeout.into())
                        });
                    }
                    ControlRequest::ReadError => {
                        heartbeat.stop();
                        read_error = true;
                        closing_deadline.get_or_insert_with(|| {
                            tokio::time::Instant::now()
                                + Duration::from_secs(config.close_timeout.into())
                        });
                    }
                }
            }
            _ = tokio::time::sleep(close_delay), if closing_deadline.is_some() => {
                if let Ok(_guard) = sink.try_lock() {
                    let deadline = closing_deadline.expect("enabled close timer has a deadline");
                    // The closing budget has expired. Poll shutdown once so an
                    // immediately ready transport still gets an orderly close.
                    driver.finish_handshake(deadline).await;
                }
                break;
            }
            _ = std::future::poll_fn(|cx| match heartbeat_deadline {
                Some(deadline) => heartbeat_sleep.poll(epoch + Duration::from_millis(deadline.at()), cx),
                None => Poll::Pending,
            }), if heartbeat_deadline.is_some() && shared.is_open() => {
                // Activity may have arrived while the driver waited on this timer.
                // Refresh it before deciding whether the old deadline expired.
                let observed_inbound = shared.last_inbound_ms.load(Ordering::Relaxed);
                if observed_inbound > last_synced_inbound_ms {
                    last_synced_inbound_ms = observed_inbound;
                    heartbeat.on_inbound(observed_inbound, None);
                }
                let now_ms = epoch.elapsed().as_millis() as u64;
                let deadline = if pending_write.is_some() {
                    heartbeat.next_hard_deadline()
                } else {
                    heartbeat.next_deadline()
                };
                let (code, reason, cause) = match deadline {
                    Some(Deadline::Ping(at)) if at <= now_ms => {
                        if let Some(payload) = heartbeat.ping_due(now_ms) {
                            ping_payload = Some(payload.clone());
                            pending_write.set(Some(write_split_control(
                                sink.clone(),
                                SplitControlFrame::Ping(payload),
                                shared,
                            )));
                        }
                        continue;
                    }
                    Some(Deadline::Pong(at)) if at <= now_ms => (
                        config.pong_timeout_close_code,
                        config.pong_timeout_close_reason.as_str(),
                        TerminalCause::HeartbeatTimeout,
                    ),
                    Some(Deadline::Idle(at)) if at <= now_ms => (
                        CloseReason::GOING_AWAY,
                        "Connection idle timeout",
                        TerminalCause::IdleTimeout,
                    ),
                    _ => continue,
                };
                if timeout_close(
                    transport,
                    &sink,
                    &config,
                    (code, reason, cause),
                    shared,
                    &mut driver.terminal.cause,
                ).await {
                    return;
                }
            }
            (frame, result) = async { pending_write.as_mut().as_pin_mut().unwrap().await }, if pending_write.is_some() => {
                pending_write.set(None);
                if result.is_err() {
                    if shared.is_draining() {
                        continue;
                    }
                    break;
                }
                match frame {
                    SplitControlFrame::Ping(payload) => {
                        heartbeat.ping_flushed(epoch.elapsed().as_millis() as u64);
                        if let Some(received_ms) = early_pong_ms.take() {
                            heartbeat.on_inbound(received_ms, Some(&payload));
                        }
                        ping_payload = None;
                    },
                    SplitControlFrame::Close(_) => local_close_sent = true,
                    SplitControlFrame::Pong(_) => {}
                }
            }
        }
    }
}

async fn write_split_bytes<W>(
    writer: &mut W,
    bytes: &[u8],
    cancel: &CancellationToken,
) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    if cancel.is_cancelled() {
        return Err(Error::ConnectionClosed);
    }

    let mut write = std::pin::pin!(async {
        writer.write_all(bytes).await?;
        writer.flush().await
    });
    // A ready write needs no cancellation waiter. Keep this same future after
    // Pending: recreating write_all would resend its already accepted prefix.
    if let Poll::Ready(result) =
        std::future::poll_fn(|cx| Poll::Ready(write.as_mut().poll(cx))).await
    {
        return result.map_err(Into::into);
    }

    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(Error::ConnectionClosed),
        result = &mut write => result.map_err(Into::into),
    }
}

async fn bounded_shutdown_until<W>(
    writer: &mut W,
    deadline: tokio::time::Instant,
    shared: &SplitShared,
) where
    W: AsyncWrite + Unpin,
{
    // Cleanup errors cannot replace an accepted Close or a timeout.
    let _ = shared
        .close_until(deadline, async {
            writer.flush().await?;
            writer.shutdown().await
        })
        .await;
}

async fn timeout_close<S, E>(
    transport: &SplitTransport<S>,
    sink: &SharedSink<SplitTransport<S>, E>,
    config: &Config,
    (code, reason, cause): (u16, &str, TerminalCause),
    shared: &SplitShared,
    terminal: &mut TerminalCause,
) -> bool
where
    S: AsyncWrite + Unpin,
    E: SplitEncoder,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(config.close_timeout.into());
    // Try the sink before claiming the timeout. Reversing these steps could
    // hide a concurrent write failure behind FINISHING, then acquire the
    // released sink and append a Close to a partial frame.
    let guard = sink.try_lock();
    // Stop reads before shutdown so EOF cannot replace the timeout.
    if !shared.transition_from_open(SPLIT_FINISHING) {
        return false;
    }
    *terminal = cause;
    // A held sink may contain a partial frame. Do not append Close to it.
    if let Ok(mut guard) = guard
        && let Some(mut stream) = transport.take_for_shutdown()
    {
        let close = Message::Close(Some(CloseReason::new(code, bounded_close_reason(reason))));
        if guard
            .encode_frame(|encoder, buf| encoder.encode_message(&close, buf))
            .is_ok()
            && matches!(
                tokio::time::timeout_at(
                    deadline,
                    write_split_bytes(&mut stream, &guard.buf, &shared.cancel),
                )
                .await,
                Ok(Ok(()))
            )
        {
            bounded_shutdown_until(&mut stream, deadline, shared).await;
        }
        guard.buf.clear();
    }
    true
}

// ============================================================================
// Compressed WebSocket Stream (permessage-deflate)
// ============================================================================

#[cfg(feature = "permessage-deflate")]
pin_project! {
    /// A WebSocket stream with permessage-deflate compression (RFC 7692)
    ///
    /// This type mirrors `WebSocketStream` but uses `CompressedProtocol` for
    /// automatic compression/decompression of messages.
    pub struct CompressedWebSocketStream<S> {
        #[pin]
        inner: S,
        protocol: crate::protocol::CompressedProtocol,
        read_buf: BytesMut,
        read_window: super::receive_window::ReceiveWindow,
        // Leftover handshake bytes must be processed once before the first read.
        has_unprocessed_read_data: bool,
        output: UnifiedOutput,
        state: StreamState,
        closing_deadline: Option<u64>,
        post_expiry_read_attempted: bool,
        // Cached once per parsed batch, including prefixes before parse errors.
        batch_has_close: bool,
        immediate_write_shutdown: bool,
        write_shutdown_complete: bool,
        config: Config,
        pending_messages: Vec<Message>,
        // Deliver successfully parsed messages before a later parse failure.
        pending_parse_error: Option<Error>,
        // Close waits for its response; Ping may be delivered while output is blocked.
        pending_control_message: Option<Message>,
        pending_terminal_error: Option<Error>,
        flush_on_read: bool,
        close_after_flush: bool,
        clock_epoch: super::clock::Instant,
        heartbeat: Heartbeat,
        heartbeat_sleep: Option<super::clock::HeartbeatTimer>,
        high_water_mark: usize,
        low_water_mark: usize,
    }
}

#[cfg(feature = "permessage-deflate")]
impl<S> CompressedWebSocketStream<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    /// Create a new compressed WebSocket stream for server role
    pub fn server(inner: S, config: Config, deflate_config: crate::deflate::DeflateConfig) -> Self {
        Self::server_with_leftover(inner, config, deflate_config, None)
    }

    /// Create a server-side compressed stream with bytes already read after the HTTP handshake.
    pub fn server_with_leftover(
        inner: S,
        config: Config,
        deflate_config: crate::deflate::DeflateConfig,
        leftover: Option<Bytes>,
    ) -> Self {
        let protocol = crate::protocol::CompressedProtocol::server(
            config.max_frame_size,
            config.max_message_size,
            deflate_config,
        )
        .with_text_utf8_validation(config.validate_text_utf8);

        let read_window = super::receive_window::ReceiveWindow::new(config.read_buffer_size);
        let mut read_buf = read_window.allocate();
        if let Some(leftover) = leftover {
            read_buf.extend_from_slice(&leftover);
        }
        let has_unprocessed_read_data = !read_buf.is_empty();
        let clock_epoch = super::clock::Instant::now();
        let heartbeat = Heartbeat::new(&config, 0);
        Self {
            inner,
            protocol,
            read_buf,
            read_window,
            has_unprocessed_read_data,
            output: UnifiedOutput::new(config.write_buffer_size),
            state: StreamState::Open,
            closing_deadline: None,
            post_expiry_read_attempted: false,
            batch_has_close: false,
            immediate_write_shutdown: false,
            write_shutdown_complete: false,
            config,
            pending_messages: Vec::new(),
            pending_parse_error: None,
            pending_control_message: None,
            pending_terminal_error: None,
            flush_on_read: false,
            close_after_flush: false,
            clock_epoch,
            heartbeat,
            heartbeat_sleep: None,
            high_water_mark: DEFAULT_HIGH_WATER_MARK,
            low_water_mark: DEFAULT_LOW_WATER_MARK,
        }
    }

    /// Create a new compressed WebSocket stream for client role
    pub fn client(inner: S, config: Config, deflate_config: crate::deflate::DeflateConfig) -> Self {
        Self::client_with_leftover(inner, config, deflate_config, None)
    }

    /// Create a client-side compressed stream with bytes already read after the HTTP handshake.
    pub fn client_with_leftover(
        inner: S,
        config: Config,
        deflate_config: crate::deflate::DeflateConfig,
        leftover: Option<Bytes>,
    ) -> Self {
        let protocol = crate::protocol::CompressedProtocol::client(
            config.max_frame_size,
            config.max_message_size,
            deflate_config,
        )
        .with_text_utf8_validation(config.validate_text_utf8);

        let read_window = super::receive_window::ReceiveWindow::new(config.read_buffer_size);
        let mut read_buf = read_window.allocate();
        if let Some(leftover) = leftover {
            read_buf.extend_from_slice(&leftover);
        }
        let has_unprocessed_read_data = !read_buf.is_empty();
        let clock_epoch = super::clock::Instant::now();
        let heartbeat = Heartbeat::new(&config, 0);
        Self {
            inner,
            protocol,
            read_buf,
            read_window,
            has_unprocessed_read_data,
            output: UnifiedOutput::new(config.write_buffer_size),
            state: StreamState::Open,
            closing_deadline: None,
            post_expiry_read_attempted: false,
            batch_has_close: false,
            immediate_write_shutdown: false,
            write_shutdown_complete: false,
            config,
            pending_messages: Vec::new(),
            pending_parse_error: None,
            pending_control_message: None,
            pending_terminal_error: None,
            flush_on_read: false,
            close_after_flush: false,
            clock_epoch,
            heartbeat,
            heartbeat_sleep: None,
            high_water_mark: DEFAULT_HIGH_WATER_MARK,
            low_water_mark: DEFAULT_LOW_WATER_MARK,
        }
    }

    /// Check if the connection is closed
    #[inline]
    pub fn is_closed(&self) -> bool {
        self.state == StreamState::Closed || self.protocol.is_closed()
    }

    /// End the transport send half immediately after an explicit WebSocket Close.
    ///
    /// Use this for multiplexed transports such as HTTP/2 and HTTP/3. TCP and
    /// TLS streams should keep the default and wait for the peer Close.
    pub fn with_immediate_write_shutdown(mut self) -> Self {
        self.immediate_write_shutdown = true;
        self
    }

    /// Check if backpressure should be applied
    ///
    /// Uses the high-water mark, not [`Config::max_backpressure`]. This is a
    /// monitoring/coalescing signal, not a prediction that Sink readiness will wait.
    #[inline]
    pub fn is_backpressured(&self) -> bool {
        self.output.write_buf.pending_bytes() > self.high_water_mark
    }

    /// Get the current write buffer length
    #[inline]
    pub fn write_buffer_len(&self) -> usize {
        self.output.write_buf.pending_bytes()
    }

    /// Send a close frame.
    ///
    /// TCP/TLS keep the write half open until the peer's Close; multiplexed
    /// transports configured with `with_immediate_write_shutdown` end it now.
    /// The read half remains available for the peer's closing response.
    /// Keep polling `next()` to drive the handshake. One `close_timeout`
    /// budget covers writes, the peer response, and best-effort shutdown;
    /// a silent peer yields `ConnectionClosed` once and then ends the stream.
    ///
    /// The code and reason are sent as given: the caller must pass a code
    /// accepted by [`crate::error::CloseReason::is_valid_code`] and a reason
    /// of at most 123 bytes.
    pub async fn close(&mut self, code: u16, reason: &str) -> Result<()> {
        if self.state != StreamState::Open {
            return Ok(());
        }

        let close = Message::Close(Some(CloseReason::new(code, reason)));
        self.protocol
            .encode_message(&close, self.output.write_buf.buffer_mut())?;
        self.state = StreamState::CloseSent;
        let closing_at = self.begin_closing();

        let deadline = self.clock_epoch + Duration::from_millis(closing_at);
        let result = super::clock::timeout_at(deadline, async {
            self.flush_write_buf().await?;
            if self.immediate_write_shutdown {
                // Finish the send half so multiplexed transports retain queued frames.
                self.inner.shutdown().await?;
                self.write_shutdown_complete = true;
            }
            Ok(())
        })
        .await
        .unwrap_or(Err(Error::ConnectionClosed));
        if result.is_err() {
            self.finish_read_close(None);
        }
        result
    }

    /// Flush the write buffer to the underlying stream
    async fn flush_write_buf(&mut self) -> Result<()> {
        use tokio::io::AsyncWriteExt;

        while self.output.write_buf.has_data() {
            let n = if self.output.write_buf.has_segments() && self.inner.is_write_vectored() {
                let mut slices = [IoSlice::new(&[]); MAX_WRITE_SLICES];
                let count = self.output.write_buf.fill_write_slices(&mut slices);
                self.inner.write_vectored(&slices[..count]).await?
            } else {
                self.inner.write(self.output.write_buf.chunk()).await?
            };
            if n == 0 {
                return Err(Error::ConnectionClosed);
            }
            self.output.write_buf.consume(n);
        }

        self.inner.flush().await?;
        Ok(())
    }

    /// Read more data from the underlying stream
    fn poll_read_more(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
        let this = self.project();

        this.read_window.prepare(this.read_buf, false);

        let buf_len = this.read_buf.len();
        let mut read_buf = ReadBuf::uninit(this.read_buf.spare_capacity_mut());

        match this.output.poll_read(this.inner, cx.waker(), &mut read_buf) {
            Poll::Ready(Ok(())) => {
                let n = read_buf.filled().len();
                // SAFETY: ReadBuf guarantees that its filled bytes are initialized.
                unsafe {
                    this.read_buf.set_len(buf_len + n);
                }
                this.read_window.record_read(this.read_buf.len(), n);
                if n == 0 {
                    Poll::Ready(Ok(0))
                } else {
                    Poll::Ready(Ok(n))
                }
            }
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
            Poll::Pending => Poll::Pending,
        }
    }

    /// Process read buffer and extract messages
    fn process_read_buf(&mut self) -> Result<()> {
        if self.read_buf.is_empty() {
            return Ok(());
        }

        // Reuse the message Vec across reads (no allocation per read). Messages
        // are popped from the back, so store them in reverse order.
        debug_assert!(self.pending_messages.is_empty());
        let mut accepted_fragment = false;
        let result = self.protocol.process_into_with_activity(
            &mut self.read_buf,
            &mut self.pending_messages,
            &mut accepted_fragment,
        );
        if accepted_fragment && self.heartbeat.tracks_inbound_activity() {
            self.heartbeat
                .on_inbound(self.clock_epoch.elapsed().as_millis() as u64, None);
        }
        // process_into preserves accepted messages even when a later frame fails.
        self.batch_has_close = self.pending_messages.iter().any(Message::is_close);
        self.pending_messages.reverse();
        result
    }

    /// Get the next pending message (moved out, no clone)
    #[inline]
    fn next_pending_message(&mut self) -> Option<Message> {
        self.pending_messages.pop()
    }

    fn begin_closing(&mut self) -> u64 {
        self.output.pending_pong = None;
        self.heartbeat.stop();
        if self.closing_deadline.is_none() {
            // Replace, rather than lazily reuse, the old heartbeat deadline.
            self.heartbeat_sleep = None;
        }
        *self.closing_deadline.get_or_insert_with(|| {
            self.clock_epoch.elapsed().as_millis() as u64
                + u64::from(self.config.close_timeout) * 1000
        })
    }

    /// See [`WebSocketStream::close_terminal`].
    #[cold]
    fn close_terminal(&mut self) {
        self.state = StreamState::Closed;
        self.heartbeat.stop();
        self.heartbeat_sleep = None;
        self.output.pending_pong = None;
        self.output.wakers.wake_both();
    }

    // Cleanup cannot replace an accepted Close or the original timeout cause.
    fn finish_read_close(&mut self, fallback: Option<Error>) -> Option<Result<Message>> {
        self.close_terminal();
        self.flush_on_read = false;
        self.close_after_flush = false;
        self.output.ping_flush_pending = false;
        self.pending_messages.clear();
        let close = self
            .pending_control_message
            .take()
            .filter(Message::is_close);
        self.pending_terminal_error
            .take()
            .map(Err)
            .or_else(|| close.map(Ok))
            .or_else(|| fallback.map(Err))
    }

    /// Callers register their half's waker before polling the shared timer.
    fn poll_closing_expired(&mut self) -> bool {
        let Some(deadline) = self.closing_deadline else {
            return false;
        };
        // Ready inbound traffic must not starve the timer driver's turn.
        self.clock_epoch.elapsed().as_millis() as u64 >= deadline
            || self.poll_heartbeat_timer(deadline).is_ready()
    }

    /// See [`WebSocketStream::poll_heartbeat_timer`].
    fn poll_heartbeat_timer(&mut self, deadline_ms: u64) -> Poll<()> {
        let deadline = self.clock_epoch + Duration::from_millis(deadline_ms);
        let timer = self
            .heartbeat_sleep
            .get_or_insert_with(|| super::clock::HeartbeatTimer::new(deadline));
        self.output.poll_timer(timer, deadline)
    }

    // Keep the transport write/flush machinery out of the readiness fast path.
    #[cold]
    #[inline(never)]
    fn poll_ready_drain(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<()>> {
        // Partial writes may bring queued bytes below the threshold before the
        // transport is drained. Continue that flush across subsequent polls.
        self.output.ready_flush_pending = true;
        self.get_mut().poll_write_out(Half::Sink, cx)
    }

    /// Write every pending frame to the transport and flush it.
    fn poll_write_out(&mut self, half: Half, cx: &Context<'_>) -> Poll<Result<()>> {
        let protocol = &mut self.protocol;
        let result = self.output.poll_drain(
            &mut self.inner,
            half,
            cx.waker(),
            &mut self.heartbeat,
            self.clock_epoch,
            |payload, buf| protocol.encode_pong(payload, buf),
        );
        if let Poll::Ready(Err(_)) = &result {
            self.close_terminal();
        }
        result
    }

    fn poll_transport_shutdown(&mut self, half: Half, cx: &Context<'_>) -> Poll<io::Result<()>> {
        let result = self.output.poll_shutdown(&mut self.inner, half, cx.waker());
        if let Poll::Ready(Ok(())) = result {
            self.write_shutdown_complete = true;
        }
        result
    }
}

#[cfg(feature = "permessage-deflate")]
impl<S> Stream for CompressedWebSocketStream<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    type Item = Result<Message>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        // A timer firing behind a blocked control write must advance the
        // deadline state before that write is retried.
        let mut expired_deadline = None;
        loop {
            // Check for connection closed before retrying any cleanup.
            if self.state == StreamState::Closed {
                return Poll::Ready(None);
            }

            if self.flush_on_read && expired_deadline.is_none() {
                match self.as_mut().get_mut().poll_write_out(Half::Stream, cx) {
                    Poll::Ready(Ok(())) => {
                        let this = self.as_mut().get_mut();
                        if this.close_after_flush && !this.write_shutdown_complete {
                            match this.poll_transport_shutdown(Half::Stream, cx) {
                                Poll::Ready(Ok(())) => {}
                                Poll::Ready(Err(_)) => {}
                                Poll::Pending => {
                                    if this.poll_closing_expired() {
                                        return Poll::Ready(this.finish_read_close(None));
                                    }
                                    return Poll::Pending;
                                }
                            }
                        }
                        if this.close_after_flush {
                            return Poll::Ready(this.finish_read_close(None));
                        }
                        this.flush_on_read = false;

                        if let Some(msg) = this.pending_control_message.take() {
                            return Poll::Ready(Some(Ok(msg)));
                        }
                    }
                    Poll::Ready(Err(e)) => {
                        return Poll::Ready(self.as_mut().get_mut().finish_read_close(Some(e)));
                    }
                    Poll::Pending => {
                        let this = self.as_mut().get_mut();
                        if this.poll_closing_expired() {
                            return Poll::Ready(
                                this.finish_read_close(Some(Error::ConnectionClosed)),
                            );
                        }
                        if let Some(deadline) = this.heartbeat.next_hard_deadline()
                            && this.poll_heartbeat_timer(deadline.at()).is_ready()
                        {
                            expired_deadline = Some(deadline);
                            continue;
                        }
                        if this.closing_deadline.is_some() {
                            return Poll::Pending;
                        }
                        if let Some(message) = this.pending_control_message.take() {
                            return Poll::Ready(Some(Ok(message)));
                        }
                        // A blocked control write must not prevent the open connection from reading.
                    }
                }
            }

            if self.pending_messages.is_empty()
                && let Some(error) = self.as_mut().get_mut().pending_parse_error.take()
            {
                self.as_mut().get_mut().close_terminal();
                return Poll::Ready(Some(Err(error)));
            }

            let deadline = expired_deadline.take().or_else(|| {
                self.pending_parse_error
                    .is_none()
                    .then(|| self.heartbeat.next_deadline())
                    .flatten()
            });
            if let Some(deadline) = deadline {
                let now = self.clock_epoch.elapsed().as_millis() as u64;
                if deadline.at() <= now {
                    let this = self.as_mut().get_mut();
                    match deadline {
                        Deadline::Ping(_) => {
                            if let Some(payload) = this.heartbeat.ping_due(now) {
                                if let Err(e) = this.protocol.encode_message(
                                    &Message::Ping(payload),
                                    this.output.write_buf.buffer_mut(),
                                ) {
                                    this.close_terminal();
                                    return Poll::Ready(Some(Err(e)));
                                }
                                this.output.ping_flush_pending = true;
                                this.flush_on_read = true;
                            }
                        }
                        Deadline::Pong(_) | Deadline::Idle(_) => {
                            let (code, reason, error) = match deadline {
                                Deadline::Pong(_) => (
                                    this.config.pong_timeout_close_code,
                                    bounded_close_reason(&this.config.pong_timeout_close_reason),
                                    Error::HeartbeatTimeout,
                                ),
                                Deadline::Idle(_) => (
                                    CloseReason::GOING_AWAY,
                                    "Connection idle timeout".to_string(),
                                    Error::IdleTimeout,
                                ),
                                Deadline::Ping(_) => unreachable!(),
                            };
                            let close = Message::Close(Some(CloseReason::new(code, reason)));
                            if let Err(e) = this
                                .protocol
                                .encode_message(&close, this.output.write_buf.buffer_mut())
                            {
                                this.close_terminal();
                                return Poll::Ready(Some(Err(e)));
                            }
                            this.begin_closing();
                            this.state = StreamState::CloseSent;
                            this.pending_terminal_error = Some(error);
                            this.flush_on_read = true;
                            this.close_after_flush = true;
                        }
                    }
                    this.heartbeat_sleep = None;
                    continue;
                }
            }

            if let Some(msg) = self.as_mut().get_mut().next_pending_message() {
                let this = self.as_mut().get_mut();
                if this.heartbeat.tracks_inbound_activity() {
                    let now = this.clock_epoch.elapsed().as_millis() as u64;
                    let pong = match &msg {
                        Message::Pong(payload) => Some(payload),
                        _ => None,
                    };
                    // Inbound traffic only pushes deadlines later; the armed timer is
                    // left alone and re-armed lazily when it fires.
                    this.heartbeat.on_inbound(now, pong);
                }

                match &msg {
                    Message::Ping(data) => {
                        let this = self.as_mut().get_mut();
                        if this.write_shutdown_complete
                            || this.batch_has_close
                            || this.poll_closing_expired()
                        {
                            // END_STREAM forbids a Pong, but the read half must
                            // still deliver this Ping and the following Close.
                            // RFC 6455 §5.5.2 also permits skipping Pong once Close
                            // has been received; a blocked Pong must not hide it.
                            // Expiry permits draining accepted input, not new writes.
                            return Poll::Ready(Some(Ok(msg)));
                        }
                        this.output.pending_pong = Some(data.clone());
                        this.pending_control_message = Some(msg);
                        this.flush_on_read = true;
                        continue;
                    }
                    Message::Close(reason) => {
                        let this = self.as_mut().get_mut();
                        this.begin_closing();
                        this.pending_messages.clear();
                        this.pending_parse_error = None;
                        this.read_buf.clear();
                        if matches!(
                            this.state,
                            StreamState::Open | StreamState::ReadErrorPending
                        ) {
                            this.protocol
                                .encode_close_response(this.output.write_buf.buffer_mut());
                        }
                        this.pending_control_message = Some(Message::Close(reason.clone()));
                        this.flush_on_read = true;
                        this.close_after_flush = true;
                        continue;
                    }
                    _ => {}
                }

                return Poll::Ready(Some(Ok(msg)));
            }

            // Process handshake leftover once before waiting for transport data.
            if self.has_unprocessed_read_data {
                self.as_mut().get_mut().has_unprocessed_read_data = false;
                match self.as_mut().get_mut().process_read_buf() {
                    Ok(()) if !self.pending_messages.is_empty() => continue,
                    Ok(()) => {}
                    Err(e) => {
                        let this = self.as_mut().get_mut();
                        this.pending_parse_error = Some(e);
                        if this.state == StreamState::Open {
                            this.state = StreamState::ReadErrorPending;
                        }
                        continue;
                    }
                }
            }

            // Drain the finite accepted batch before checking the I/O budget.
            // Every budget permits one nonwaiting read poll after expiry, shared
            // across subsequent next() calls rather than renewed by each call.
            let closing_expired = self.as_mut().get_mut().poll_closing_expired();
            if closing_expired && self.post_expiry_read_attempted {
                let this = self.as_mut().get_mut();
                // No pending frame may be flushed through transport cleanup.
                // At expiry shutdown gets one poll, without a new waiting budget.
                if !this.write_shutdown_complete && !this.output.write_buf.has_data() {
                    let _ = this.poll_transport_shutdown(Half::Stream, cx);
                }
                return Poll::Ready(this.finish_read_close(Some(Error::ConnectionClosed)));
            }
            // Write out frames queued by feed() before waiting on the transport,
            // so replies do not wait for new input after this read batch ends.
            if self.output.write_buf.has_data() {
                match self.as_mut().get_mut().poll_write_out(Half::Stream, cx) {
                    Poll::Ready(Ok(())) => {}
                    Poll::Ready(Err(e)) => return Poll::Ready(Some(Err(e))),
                    Poll::Pending => {
                        let this = self.as_mut().get_mut();
                        if this.poll_closing_expired() {
                            return Poll::Ready(
                                this.finish_read_close(Some(Error::ConnectionClosed)),
                            );
                        }
                        if this.pending_parse_error.is_none()
                            && let Some(deadline) = this.heartbeat.next_deadline()
                            && this.poll_heartbeat_timer(deadline.at()).is_ready()
                        {
                            expired_deadline = Some(deadline);
                            continue;
                        }
                        if this.closing_deadline.is_some() {
                            return Poll::Pending;
                        }
                    }
                }
            }

            if closing_expired {
                self.post_expiry_read_attempted = true;
            }
            match self.as_mut().poll_read_more(cx) {
                Poll::Ready(Ok(0)) => {
                    self.as_mut().get_mut().close_terminal();
                    return Poll::Ready(None);
                }
                Poll::Ready(Ok(_n)) => match self.as_mut().get_mut().process_read_buf() {
                    Ok(()) => continue,
                    Err(e) => {
                        let this = self.as_mut().get_mut();
                        this.pending_parse_error = Some(e);
                        if this.state == StreamState::Open {
                            this.state = StreamState::ReadErrorPending;
                        }
                        continue;
                    }
                },
                Poll::Ready(Err(e)) => {
                    self.as_mut().get_mut().close_terminal();
                    return Poll::Ready(Some(Err(e.into())));
                }
                Poll::Pending => {
                    let this = self.as_mut().get_mut();
                    if this.poll_closing_expired() {
                        return Poll::Ready(this.finish_read_close(Some(Error::ConnectionClosed)));
                    }
                    if this.pending_parse_error.is_none()
                        && let Some(deadline) = this.heartbeat.next_deadline()
                        && this.poll_heartbeat_timer(deadline.at()).is_ready()
                    {
                        // Fired: loop back to re-evaluate the (possibly moved) deadline.
                        expired_deadline = Some(deadline);
                        continue;
                    }
                    return Poll::Pending;
                }
            }
        }
    }
}

#[cfg(feature = "permessage-deflate")]
impl<S> Sink<Message> for CompressedWebSocketStream<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    type Error = Error;

    fn poll_ready(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<()>> {
        if self.state != StreamState::Open {
            return Poll::Ready(Err(Error::ConnectionClosed));
        }
        // Drain before accepting more data; a single message may exceed the
        // threshold. Readiness, rather than flush, controls batching.
        // CorkBuffer never retains empty segments: pending_bytes() > 0 is
        // equivalent to has_data(), so max(1) also handles a zero threshold.
        let threshold = if self.config.write_coalescing {
            self.high_water_mark
                .min(self.config.max_backpressure)
                .max(1)
        } else {
            1
        };
        if self.output.needs_drain_before_send(threshold) {
            return self.poll_ready_drain(cx);
        }
        Poll::Ready(Ok(()))
    }

    fn start_send(self: Pin<&mut Self>, item: Message) -> Result<()> {
        let this = self.get_mut();

        if this.state != StreamState::Open {
            return Err(Error::ConnectionClosed);
        }

        if item.is_close() {
            this.state = StreamState::CloseSent;
            this.begin_closing();
        }

        this.protocol
            .encode_message(&item, this.output.write_buf.buffer_mut())?;
        Ok(())
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<()>> {
        if self.state == StreamState::Closed {
            return Poll::Ready(Err(Error::ConnectionClosed));
        }
        let result = self.as_mut().get_mut().poll_write_out(Half::Sink, cx);
        if result.is_pending() && self.as_mut().get_mut().poll_closing_expired() {
            self.as_mut().get_mut().finish_read_close(None);
            return Poll::Ready(Err(Error::ConnectionClosed));
        }
        result
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<()>> {
        if self.state == StreamState::Closed || self.write_shutdown_complete {
            self.as_mut().get_mut().finish_read_close(None);
            return Poll::Ready(Ok(()));
        }
        // Send close frame if not already sent
        if self.state == StreamState::Open {
            let close = Message::Close(Some(CloseReason::new(1000, "")));
            if let Err(e) = self.as_mut().start_send(close) {
                return Poll::Ready(Err(e));
            }
        }
        self.as_mut().get_mut().begin_closing();

        // Flush pending data
        let result = match self.as_mut().get_mut().poll_write_out(Half::Sink, cx) {
            Poll::Ready(Ok(())) => {
                // Shutdown the underlying stream
                self.as_mut()
                    .get_mut()
                    .poll_transport_shutdown(Half::Sink, cx)
                    .map_err(Into::into)
            }
            other => other,
        };
        match result {
            Poll::Ready(result) => {
                let this = self.as_mut().get_mut();
                this.finish_read_close(None);
                Poll::Ready(result)
            }
            Poll::Pending => {
                let this = self.as_mut().get_mut();
                if this.poll_closing_expired() {
                    this.finish_read_close(None);
                    Poll::Ready(Err(Error::ConnectionClosed))
                } else {
                    Poll::Pending
                }
            }
        }
    }
}

// ============================================================================
// Compressed Split Reader/Writer (permessage-deflate)
// ============================================================================

/// The read half of a split compressed WebSocket stream
///
/// Created by calling `split()` on a `CompressedWebSocketStream`.
/// This half owns the decoder and shares the transport with the writer.
#[cfg(feature = "permessage-deflate")]
pub struct CompressedSplitReader<S> {
    /// Read half of the underlying stream
    reader: SplitTransport<S>,
    /// Protocol for decoding with decompression
    protocol: crate::protocol::CompressedReaderProtocol,
    /// Read buffer
    read_buf: BytesMut,
    read_window: super::receive_window::ReceiveWindow,
    has_unprocessed_read_data: bool,
    /// Pending messages from last decode
    pending_messages: Vec<Message>,
    // Deliver successfully parsed messages before a later parse failure.
    pending_parse_error: Option<Error>,
    read_state: SplitReadState,
    control_tx: mpsc::Sender<ControlRequest>,
    terminal_rx: watch::Receiver<Option<tokio::time::Instant>>,
    shared: Arc<SplitShared>,
}

/// The write half of a split compressed WebSocket stream
///
/// Created by calling `split()` on a `CompressedWebSocketStream`.
/// Application and control frames share the encoder and transport writer.
#[cfg(feature = "permessage-deflate")]
pub struct CompressedSplitWriter<S> {
    core: SplitWriterCore<SplitTransport<S>, crate::protocol::CompressedWriterProtocol>,
}

#[cfg(feature = "permessage-deflate")]
impl SplitEncoder for crate::protocol::CompressedWriterProtocol {
    fn encode_message(&mut self, msg: &Message, buf: &mut BytesMut) -> Result<()> {
        crate::protocol::CompressedWriterProtocol::encode_message(self, msg, buf)
    }

    fn encode_pong(&mut self, payload: &[u8], buf: &mut BytesMut) {
        crate::protocol::CompressedWriterProtocol::encode_pong(self, payload, buf);
    }

    fn encode_close_response(
        &mut self,
        reason: Option<CloseReason>,
        buf: &mut BytesMut,
    ) -> Result<()> {
        self.encode_message(&Message::Close(reason), buf)
    }
}

#[cfg(feature = "permessage-deflate")]
impl<S> CompressedWebSocketStream<S>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    /// Split the compressed WebSocket stream into separate read and write halves
    ///
    /// This allows concurrent reading and writing from different tasks. The
    /// transport is synchronized only while polling individual I/O operations,
    /// matching Tokio's generic split behavior.
    /// The driver lifetime and cancellation rules are the same as for
    /// [uncompressed streams](WebSocketStream::split).
    ///
    /// Dropping the writer can discard even a fully buffered Close. To
    /// observe the peer's Close, keep the writer alive and call
    /// [`CompressedSplitReader::next`] until it returns a Close, an error
    /// or `None`. An already accepted Close remains deliverable. Batch
    /// decoding can detect a parse error before returning the first message.
    /// In that case the reader preserves the valid prefix and the error.
    ///
    /// Both halves maintain compression/decompression state independently:
    /// - Reader has the decoder for decompressing incoming messages
    /// - Writer has the encoder for compressing outgoing messages
    ///
    /// Queued output is not transferred: finish flushing any fed messages before
    /// splitting. A control message retained by a cancelled read is not transferred
    /// either; flushing output alone does not recover that pending delivery.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let (mut reader, mut writer) = compressed_ws.split();
    ///
    /// // Receive in a separate task.
    /// tokio::spawn(async move {
    ///     while let Some(msg) = reader.next().await {
    ///         println!("Got: {:?}", msg);
    ///     }
    /// });
    ///
    /// // Send in the current task.
    /// writer.send(Message::Text("Hello".into())).await?;
    /// ```
    pub fn split(self) -> (CompressedSplitReader<S>, CompressedSplitWriter<S>) {
        // Share the transport so the driver can release it while handles live.
        let (reader, writer) = SplitTransport::pair(self.inner);
        let transport = reader.clone();

        let (control_tx, control_rx) = mpsc::channel(SPLIT_CONTROL_CAPACITY);
        let shared = SplitShared::new(
            !matches!(
                self.state,
                StreamState::Open | StreamState::ReadErrorPending
            ),
            self.heartbeat.tracks_inbound_activity(),
            self.config.close_timeout,
        );
        // Splitting must not reopen application writes after a known parse error.
        // A preceding accepted Close still needs its automatic response.
        if self.pending_parse_error.is_some() {
            shared.transition_from_open(SPLIT_READ_ERROR_PENDING);
        }
        let terminal_rx = shared.terminal_tx.subscribe();

        // Split the protocol into reader and writer halves
        let (reader_protocol, writer_protocol) = self
            .protocol
            .split(self.config.max_frame_size, self.config.max_message_size);
        let sink = Arc::new(tokio::sync::Mutex::new(SplitSink::new(
            writer,
            writer_protocol,
            self.config.write_buffer_size,
        )));

        tokio::spawn(split_writer_driver(
            SplitDriver::new(transport, shared.clone()),
            sink.clone(),
            self.config,
            control_rx,
        ));

        (
            CompressedSplitReader {
                reader,
                protocol: reader_protocol,
                read_buf: self.read_buf,
                read_window: self.read_window,
                has_unprocessed_read_data: self.has_unprocessed_read_data,
                pending_messages: self.pending_messages,
                pending_parse_error: self.pending_parse_error,
                read_state: SplitReadState::Reading,
                control_tx: control_tx.clone(),
                terminal_rx,
                shared: shared.clone(),
            },
            CompressedSplitWriter {
                core: SplitWriterCore {
                    sink,
                    control_tx,
                    shared,
                },
            },
        )
    }
}

#[cfg(feature = "permessage-deflate")]
impl<S> CompressedSplitReader<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    /// Receive the next message. A read can decode a batch of messages.
    ///
    /// After a transport write failure, keep both halves alive and poll until
    /// `None` to drain ready input. The limits in [`SplitReader::next`] apply.
    /// If decoding found a parse error, the valid prefix and error remain
    /// deliverable in order after release. A peer Close ends delivery.
    pub async fn next(&mut self) -> Option<Result<Message>> {
        loop {
            if !matches!(self.read_state, SplitReadState::Reading)
                || (self.pending_parse_error.is_none() && self.shared.read_stopped())
            {
                return self
                    .read_state
                    .resume(
                        &self.shared,
                        &self.control_tx,
                        self.pending_parse_error.is_some(),
                    )
                    .await;
            }

            if let Some(msg) = self.pending_messages.pop() {
                let request = match msg {
                    Message::Ping(data) => ControlRequest::Ping(data, super::clock::Instant::now()),
                    Message::Pong(data) => ControlRequest::Pong(data, super::clock::Instant::now()),
                    Message::Close(reason) => {
                        if self.pending_parse_error.is_none()
                            && !self.shared.accept_read_end(SPLIT_PEER_CLOSING)
                        {
                            continue;
                        }
                        self.pending_messages.clear();
                        self.pending_parse_error = None;
                        self.read_buf.clear();
                        ControlRequest::PeerClose(reason)
                    }
                    _ => {
                        self.shared.note_inbound();
                        return Some(Ok(msg));
                    }
                };
                self.read_state = SplitReadState::Pending(request);
                continue;
            }

            if self.pending_parse_error.is_some() {
                // Keep the error until the driver is notified, so a cancelled
                // wait reports it on the next call.
                if let Ok(permit) = self.control_tx.reserve().await {
                    permit.send(ControlRequest::ReadError);
                }
                self.read_state = SplitReadState::Done;
                return self.pending_parse_error.take().map(Err);
            }

            if self.has_unprocessed_read_data {
                self.has_unprocessed_read_data = false;
                debug_assert!(self.pending_messages.is_empty());
                let mut accepted_fragment = false;
                match self.protocol.process_into_with_activity(
                    &mut self.read_buf,
                    &mut self.pending_messages,
                    &mut accepted_fragment,
                ) {
                    Ok(()) => {
                        if accepted_fragment {
                            self.shared.note_inbound();
                        }
                    }
                    Err(error) => {
                        if self.shared.accept_read_end(SPLIT_READ_ERROR_PENDING) {
                            self.pending_parse_error = Some(error);
                        }
                    }
                }
                self.pending_messages.reverse();
                continue;
            }

            self.read_window.prepare(&mut self.read_buf, false);

            tokio::select! {
                biased;
                result = self.reader.read_buf(&mut self.read_buf) => {
                    // A terminal cause published during this poll takes
                    // precedence over data, EOF and transport errors.
                    if self.shared.read_stopped() {
                        continue;
                    }
                    match result {
                        Ok(0) => {
                            self.shared.request_finish();
                        }
                        Ok(read) => {
                            self.read_window.record_read(self.read_buf.len(), read);
                            self.has_unprocessed_read_data = true;
                        },
                        Err(error) => {
                            if self.shared.request_finish() {
                                return Some(Err(error.into()));
                            }
                        }
                    }
                }
                changed = self.terminal_rx.changed() => {
                    // The read would wait and the write side has failed.
                    if changed.is_err() || self.shared.is_draining() {
                        self.shared.request_finish();
                    }
                }
            }
        }
    }

    /// Check whether the connection is closing or closed. This can be true
    /// while draining and false while a parse error is pending. Use
    /// [`Self::next`] until `None` to consume all remaining messages.
    pub fn is_closed(&self) -> bool {
        matches!(self.read_state, SplitReadState::Done)
            || (self.pending_parse_error.is_none() && !self.shared.is_open())
    }
}

#[cfg(feature = "permessage-deflate")]
impl<S> Drop for CompressedSplitReader<S> {
    fn drop(&mut self) {
        self.shared.cancel_connection();
    }
}

#[cfg(feature = "permessage-deflate")]
impl<S> CompressedSplitWriter<S>
where
    S: AsyncWrite + Unpin,
{
    /// Send a message (compressed when the negotiated parameters say so).
    ///
    /// Cancelling after acquiring the write sink closes the connection, since
    /// the frame or compression state may already have advanced.
    /// Zero transport progress does not make cancellation recoverable. Retain
    /// the send future across `select!` if the connection must remain usable.
    ///
    /// A transport failure on an open connection stops further writes.
    /// Keep this handle alive to let the reader drain ready input as described
    /// in [`SplitReader::next`]. Explicit Close, cancellation and encoding
    /// failures do not start a drain.
    pub async fn send(&mut self, msg: Message) -> Result<()> {
        self.core.send(msg).await
    }

    /// Send several messages with as few transport writes as possible.
    ///
    /// Consecutive non-Close messages are encoded into one buffer and written
    /// with a single write and flush, in order. A Close in `msgs` is sent as by
    /// [`Self::send`] after the frames before it; frames after a Close fail
    /// like any send on a closing connection. Automatic Pong, Ping and Close
    /// frames from the connection driver interleave only between batches.
    ///
    /// The whole run is buffered before writing, so callers should bound the
    /// batch (by count or bytes). Cancellation and draining after a transport
    /// failure follow [`Self::send`].
    pub async fn send_batch(&mut self, msgs: &[Message]) -> Result<()> {
        self.core.send_batch(msgs).await
    }

    /// Send a text message
    pub async fn send_text(&mut self, text: impl Into<String>) -> Result<()> {
        self.send(Message::text(text)).await
    }

    /// Send a binary message
    pub async fn send_binary(&mut self, data: bytes::Bytes) -> Result<()> {
        self.send(Message::Binary(data)).await
    }

    /// Send a close frame
    ///
    /// Once this starts the closing budget, cancelling the future does not
    /// reopen the connection. If the frame has not finished writing, it is not
    /// retried and the peer may observe transport termination without a
    /// WebSocket Close frame.
    ///
    /// The code and reason are sent as given: the caller must pass a code
    /// accepted by [`crate::error::CloseReason::is_valid_code`] and a reason
    /// of at most 123 bytes.
    pub async fn close(&mut self, code: u16, reason: &str) -> Result<()> {
        self.send(Message::Close(Some(CloseReason::new(code, reason))))
            .await
    }

    /// Check whether the connection is closing or closed. This includes
    /// draining, when the reader may still have messages to deliver.
    pub fn is_closed(&self) -> bool {
        self.core.is_closed()
    }

    /// Flush the transport. A failure on an open connection stops writes
    /// and allows the same bounded drain as [`Self::send`].
    pub async fn flush(&mut self) -> Result<()> {
        self.core.flush().await
    }
}

#[cfg(test)]
#[path = "terminal_publication_tests.rs"]
mod terminal_publication_tests;

#[cfg(test)]
#[path = "split_write_tests.rs"]
mod split_write_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[cfg(not(feature = "test-util"))]
    #[test]
    fn split_activity_preserves_millisecond_precision_and_monotonicity() {
        let (clock, mock) = quanta::Clock::mock();
        quanta::with_clock(&clock, || {
            let shared = SplitShared::new(false, true, 1);
            mock.increment(Duration::from_micros(999));
            shared.note_inbound();
            assert_eq!(shared.last_inbound_ms.load(Ordering::Relaxed), 0);
            mock.increment(Duration::from_micros(1));
            shared.note_inbound();
            assert_eq!(shared.last_inbound_ms.load(Ordering::Relaxed), 1);
            for _ in 0..100 {
                shared.note_inbound();
            }
            assert_eq!(shared.last_inbound_ms.load(Ordering::Relaxed), 1);
            mock.increment(Duration::from_millis(37));
            shared.note_inbound();
            assert_eq!(shared.last_inbound_ms.load(Ordering::Relaxed), 38);
            // A stale observation must never move the inactivity deadline back.
            shared.last_inbound_ms.store(39, Ordering::Relaxed);
            shared.note_inbound();
            assert_eq!(shared.last_inbound_ms.load(Ordering::Relaxed), 39);

            let disabled = SplitShared::new(false, false, 1);
            mock.increment(Duration::from_secs(1));
            disabled.note_inbound();
            assert_eq!(disabled.last_inbound_ms.load(Ordering::Relaxed), 0);
        });
    }

    struct FailingWriter {
        polls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl AsyncWrite for FailingWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            _: &[u8],
        ) -> Poll<io::Result<usize>> {
            self.polls.fetch_add(1, Ordering::Relaxed);
            Poll::Ready(Err(io::Error::other("write failed")))
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            self.polls.fetch_add(1, Ordering::Relaxed);
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    async fn read_masked_control_payload(
        io: &mut tokio::io::DuplexStream,
        expected_opcode: u8,
    ) -> Vec<u8> {
        let mut header = [0; 2];
        io.read_exact(&mut header).await.unwrap();
        assert_eq!(header[0], 0x80 | expected_opcode);
        assert_ne!(header[1] & 0x80, 0, "client frames must be masked");

        let payload_len = usize::from(header[1] & 0x7f);
        let mut mask = [0; 4];
        io.read_exact(&mut mask).await.unwrap();
        let mut payload = vec![0; payload_len];
        io.read_exact(&mut payload).await.unwrap();
        for (index, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[index % 4];
        }
        payload
    }

    async fn read_masked_control_frame(
        io: &mut tokio::io::DuplexStream,
        expected_opcode: u8,
        expected_payload: &[u8],
    ) {
        let payload = read_masked_control_payload(io, expected_opcode).await;
        assert_eq!(payload, expected_payload);
    }

    // Tests would require a mock async transport
    // For now, we just verify the types compile correctly

    #[test]
    fn test_builder() {
        let _builder = WebSocketStreamBuilder::new()
            .role(Role::Server)
            .max_message_size(1024 * 1024)
            .max_frame_size(64 * 1024);
    }

    #[tokio::test]
    async fn read_only_stream_flushes_automatic_pong() {
        let (client_io, mut server_io) = tokio::io::duplex(1024);
        let mut ws = WebSocketStream::client(client_io, Config::default());

        server_io
            .write_all(&[0x89, 0x03, b'p', b'i', b'n'])
            .await
            .unwrap();

        let message = ws.next().await.unwrap().unwrap();
        assert!(matches!(message, Message::Ping(data) if data == b"pin"[..]));
        read_masked_control_frame(&mut server_io, 0x0a, b"pin").await;
    }

    #[tokio::test]
    async fn read_only_stream_flushes_close_response() {
        let (client_io, mut server_io) = tokio::io::duplex(1024);
        let mut ws = WebSocketStream::client(client_io, Config::default());

        server_io
            .write_all(&[0x88, 0x02, 0x03, 0xe8])
            .await
            .unwrap();

        let message = ws.next().await.unwrap().unwrap();
        assert!(matches!(message, Message::Close(Some(reason)) if reason.code == 1000));
        read_masked_control_frame(&mut server_io, 0x08, &[0x03, 0xe8]).await;
        assert!(ws.is_closed());
    }

    #[cfg_attr(not(feature = "test-util"), ignore = "requires test-util clock")]
    #[tokio::test(start_paused = true)]
    async fn auto_ping_uses_configured_interval_on_read_path() {
        let (client_io, mut server_io) = tokio::io::duplex(1024);
        let config = Config::builder()
            .auto_ping(true)
            .ping_interval(1)
            .idle_timeout(0)
            .build();
        let mut ws = WebSocketStream::client(client_io, config);

        let read_task = tokio::spawn(async move { ws.next().await });
        tokio::time::advance(Duration::from_secs(1)).await;
        let payload = read_masked_control_payload(&mut server_io, 0x09).await;
        assert_eq!(payload.len(), 8);
        read_task.abort();
    }

    #[cfg_attr(not(feature = "test-util"), ignore = "requires test-util clock")]
    #[tokio::test(start_paused = true)]
    async fn split_driver_pings_without_application_writes_and_correlates_pong() {
        let (client_io, mut server_io) = tokio::io::duplex(1024);
        let config = Config::builder()
            .ping_interval(1)
            .pong_timeout(1)
            .idle_timeout(0)
            .build();
        let ws = WebSocketStream::client(client_io, config);
        let (mut reader, _writer) = ws.split();

        tokio::time::advance(Duration::from_secs(1)).await;
        let first_ping = read_masked_control_payload(&mut server_io, 0x09).await;
        assert_eq!(first_ping.len(), 8);

        let mut pong = vec![0x8a, first_ping.len() as u8];
        pong.extend_from_slice(&first_ping);
        server_io.write_all(&pong).await.unwrap();
        assert!(matches!(
            reader.next().await,
            Some(Ok(Message::Pong(payload))) if payload == first_ping
        ));

        tokio::time::advance(Duration::from_secs(1)).await;
        let second_ping = read_masked_control_payload(&mut server_io, 0x09).await;
        assert_eq!(second_ping.len(), 8);
        assert_ne!(first_ping, second_ping);
    }

    #[cfg_attr(not(feature = "test-util"), ignore = "requires test-util clock")]
    #[tokio::test(start_paused = true)]
    async fn split_driver_times_out_with_configured_close_and_typed_cause() {
        let (client_io, mut server_io) = tokio::io::duplex(1024);
        let config = Config::builder()
            .ping_interval(1)
            .pong_timeout(1)
            .idle_timeout(0)
            .close_timeout(1)
            .pong_timeout_close(4201, "Pong reply not received in time")
            .build();
        let ws = WebSocketStream::client(client_io, config);
        let (mut reader, mut writer) = ws.split();

        tokio::time::advance(Duration::from_secs(1)).await;
        let _ = read_masked_control_payload(&mut server_io, 0x09).await;
        tokio::time::advance(Duration::from_secs(1)).await;
        let close = read_masked_control_payload(&mut server_io, 0x08).await;
        assert_eq!(u16::from_be_bytes([close[0], close[1]]), 4201);
        assert_eq!(&close[2..], b"Pong reply not received in time");

        assert!(matches!(
            reader.next().await,
            Some(Err(Error::HeartbeatTimeout))
        ));
        assert!(matches!(
            writer.send_text("too late").await,
            Err(Error::HeartbeatTimeout)
        ));
    }

    #[tokio::test]
    async fn split_driver_replies_to_peer_ping_without_writer_activity() {
        let (client_io, mut server_io) = tokio::io::duplex(1024);
        let config = Config::builder().auto_ping(false).idle_timeout(0).build();
        let ws = WebSocketStream::client(client_io, config);
        let (mut reader, _writer) = ws.split();

        server_io
            .write_all(&[0x89, 0x03, b'p', b'i', b'n'])
            .await
            .unwrap();
        assert!(matches!(
            reader.next().await,
            Some(Ok(Message::Ping(payload))) if payload == b"pin"[..]
        ));
        read_masked_control_frame(&mut server_io, 0x0a, b"pin").await;
    }

    #[tokio::test]
    async fn split_driver_replies_to_peer_close_without_writer_activity() {
        let (client_io, mut server_io) = tokio::io::duplex(1024);
        let config = Config::builder().auto_ping(false).idle_timeout(0).build();
        let ws = WebSocketStream::client(client_io, config);
        let (mut reader, mut writer) = ws.split();

        server_io
            .write_all(&[0x88, 0x02, 0x03, 0xe8])
            .await
            .unwrap();
        assert!(matches!(
            reader.next().await,
            Some(Ok(Message::Close(Some(reason)))) if reason.code == 1000
        ));
        read_masked_control_frame(&mut server_io, 0x08, b"\x03\xe8").await;
        assert!(matches!(
            writer.send_text("too late").await,
            Err(Error::ConnectionClosed)
        ));
    }

    #[cfg_attr(not(feature = "test-util"), ignore = "requires test-util clock")]
    #[tokio::test(start_paused = true)]
    async fn split_hard_idle_timeout_is_typed_and_closes_once() {
        let (client_io, mut server_io) = tokio::io::duplex(1024);
        let config = Config::builder()
            .auto_ping(false)
            .idle_timeout(1)
            .close_timeout(1)
            .build();
        let ws = WebSocketStream::client(client_io, config);
        let (mut reader, mut writer) = ws.split();

        tokio::time::advance(Duration::from_secs(1)).await;
        let close = read_masked_control_payload(&mut server_io, 0x08).await;
        assert_eq!(
            u16::from_be_bytes([close[0], close[1]]),
            CloseReason::GOING_AWAY
        );
        assert!(matches!(reader.next().await, Some(Err(Error::IdleTimeout))));
        assert!(matches!(
            writer.send_text("after idle").await,
            Err(Error::IdleTimeout)
        ));
        assert!(reader.next().await.is_none());
    }

    #[tokio::test]
    async fn dropping_either_split_half_cancels_the_connection() {
        let (client_io, _peer_io) = tokio::io::duplex(64);
        let config = Config::builder().auto_ping(false).idle_timeout(0).build();
        let (reader, mut writer) = WebSocketStream::client(client_io, config).split();
        drop(reader);
        tokio::task::yield_now().await;
        assert!(matches!(
            writer.send_text("cancelled").await,
            Err(Error::ConnectionClosed)
        ));

        let (client_io, _peer_io) = tokio::io::duplex(64);
        let config = Config::builder().auto_ping(false).idle_timeout(0).build();
        let (mut reader, writer) = WebSocketStream::client(client_io, config).split();
        drop(writer);
        assert!(reader.next().await.is_none());
    }

    #[rstest::rstest]
    #[case::before_encoding(false)]
    #[case::during_encoding(true)]
    #[tokio::test]
    async fn cancelled_frame_write_stops_before_transport_io(#[case] during_encoding: bool) {
        let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut sink = SplitSink::new(
            FailingWriter {
                polls: polls.clone(),
            },
            Protocol::new(Role::Server, 1024, 1024),
            64,
        );
        let shared = SplitShared::new(false, true, 1);
        if !during_encoding {
            shared.cancel_connection();
        }
        let mut encoded = false;

        let result = sink
            .write_frame(&shared, |encoder, buf| {
                encoded = true;
                shared.cancel_connection();
                encoder.encode_message(&Message::text("cancelled"), buf)
            })
            .await;

        assert!(matches!(result, Err(Error::ConnectionClosed)));
        assert_eq!(encoded, during_encoding);
        assert_eq!(polls.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn cancelled_split_write_does_not_poll_the_transport() {
        let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut writer = FailingWriter {
            polls: polls.clone(),
        };
        let cancel = CancellationToken::new();
        cancel.cancel();

        let result = write_split_bytes(&mut writer, b"cancelled", &cancel).await;

        assert!(matches!(result, Err(Error::ConnectionClosed)));
        assert_eq!(polls.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn split_send_preserves_transport_error_while_draining() {
        let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let shared = SplitShared::new(false, true, 1);
        let (control_tx, _control_rx) = mpsc::channel(1);
        let core = SplitWriterCore {
            sink: Arc::new(tokio::sync::Mutex::new(SplitSink::new(
                FailingWriter {
                    polls: polls.clone(),
                },
                Protocol::new(Role::Server, 1024, 1024),
                64,
            ))),
            control_tx,
            shared: shared.clone(),
        };

        let result = core.send(Message::text("payload")).await;

        assert!(matches!(result, Err(Error::Io(error)) if error.kind() == io::ErrorKind::Other));
        assert_eq!(polls.load(Ordering::Relaxed), 1);
        assert!(!shared.cancel.is_cancelled());
        assert!(shared.is_draining());
    }

    #[tokio::test]
    async fn cancelling_a_flushed_close_does_not_abort_its_transport() {
        let (io, mut peer) = tokio::io::duplex(64);
        let shared = SplitShared::new(false, true, 1);
        let (control_tx, _control_rx) = mpsc::channel(2);
        // Leave room for the reserved start notification, then keep the final
        // LocalCloseSent notification pending after the frame is flushed.
        control_tx.try_send(ControlRequest::LocalCloseSent).unwrap();
        let core = SplitWriterCore {
            sink: Arc::new(tokio::sync::Mutex::new(SplitSink::new(
                io,
                Protocol::new(Role::Server, 1024, 1024),
                64,
            ))),
            control_tx,
            shared: shared.clone(),
        };

        {
            let send = core.send(Message::Close(Some(CloseReason::new(1000, ""))));
            tokio::pin!(send);
            assert!(futures_util::poll!(&mut send).is_pending());
            let mut wire = [0; 4];
            peer.read_exact(&mut wire).await.unwrap();
            assert_eq!(wire, [0x88, 2, 3, 232]);
            // Only notification is pending: the entire frame has been flushed.
        }

        assert!(!shared.cancel.is_cancelled());
        assert_eq!(shared.status.load(Ordering::Acquire), SPLIT_LOCAL_CLOSING);
    }

    #[tokio::test]
    async fn blocked_split_writer_is_cancelled_when_reader_drops() {
        let (client_io, _peer_io) = tokio::io::duplex(64);
        let config = Config::builder().auto_ping(false).idle_timeout(0).build();
        let (reader, mut writer) = WebSocketStream::client(client_io, config).split();
        let send = tokio::spawn(async move {
            writer
                .send_binary(Bytes::from(vec![0_u8; 1024 * 1024]))
                .await
        });

        tokio::task::yield_now().await;
        drop(reader);
        assert!(matches!(send.await.unwrap(), Err(Error::ConnectionClosed)));
    }

    #[cfg(feature = "permessage-deflate")]
    #[cfg_attr(not(feature = "test-util"), ignore = "requires test-util clock")]
    #[tokio::test(start_paused = true)]
    async fn compressed_split_driver_sends_uncompressed_native_ping() {
        let (client_io, mut server_io) = tokio::io::duplex(1024);
        let config = Config::builder()
            .ping_interval(1)
            .pong_timeout(1)
            .idle_timeout(0)
            .build();
        let ws = CompressedWebSocketStream::client(
            client_io,
            config,
            crate::deflate::DeflateConfig::default(),
        );
        let (_reader, _writer) = ws.split();

        tokio::time::advance(Duration::from_secs(1)).await;
        let payload = read_masked_control_payload(&mut server_io, 0x09).await;
        assert_eq!(payload.len(), 8);
    }

    /// Transport wrapper that counts successful write calls.
    struct CountingIo<T> {
        inner: T,
        writes: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl<T: AsyncRead + Unpin> AsyncRead for CountingIo<T> {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }

    impl<T: AsyncWrite + Unpin> AsyncWrite for CountingIo<T> {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            let result = Pin::new(&mut self.inner).poll_write(cx, buf);
            if matches!(result, Poll::Ready(Ok(n)) if n > 0) {
                self.writes.fetch_add(1, Ordering::Relaxed);
            }
            result
        }

        fn poll_write_vectored(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            bufs: &[IoSlice<'_>],
        ) -> Poll<io::Result<usize>> {
            let result = Pin::new(&mut self.inner).poll_write_vectored(cx, bufs);
            if matches!(result, Poll::Ready(Ok(n)) if n > 0) {
                self.writes.fetch_add(1, Ordering::Relaxed);
            }
            result
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_flush(cx)
        }

        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    /// Encode `messages` as a client would (masked) into one buffer.
    fn client_frames(messages: &[Message]) -> BytesMut {
        let mut protocol = Protocol::new(Role::Client, 1 << 20, 1 << 20);
        let mut buf = BytesMut::new();
        for msg in messages {
            protocol.encode_message(msg, &mut buf).unwrap();
        }
        buf
    }

    /// Read `count` server messages from `io` with a client-side protocol.
    async fn read_server_messages<T: AsyncRead + Unpin>(io: &mut T, count: usize) -> Vec<Message> {
        let mut protocol = Protocol::new(Role::Client, 1 << 20, 1 << 20);
        let mut buf = BytesMut::with_capacity(64 * 1024);
        let mut out = Vec::new();
        while out.len() < count {
            let n = io.read_buf(&mut buf).await.unwrap();
            assert!(n > 0, "peer closed early");
            out.extend(protocol.process(&mut buf).unwrap());
        }
        out
    }

    async fn echo_batch_write_count(coalesce: bool) -> usize {
        let (client_io, server_io) = tokio::io::duplex(1 << 20);
        let writes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counting = CountingIo {
            inner: server_io,
            writes: writes.clone(),
        };
        let config = Config::builder()
            .auto_ping(false)
            .idle_timeout(0)
            .write_coalescing(coalesce)
            .build();
        let mut server = WebSocketStream::server(counting, config);

        let batch: Vec<Message> = (0..3)
            .map(|i| Message::text(format!("message {i}")))
            .collect();
        let frames = client_frames(&batch);
        let (mut client_io, server_task) = {
            let mut client_io = client_io;
            client_io.write_all(&frames).await.unwrap();
            let task = tokio::spawn(async move {
                for _ in 0..3 {
                    let msg = server.next().await.unwrap().unwrap();
                    server.feed(msg).await.unwrap();
                }
                server.flush().await.unwrap();
                server
            });
            (client_io, task)
        };

        let echoed = read_server_messages(&mut client_io, 3).await;
        for (i, msg) in echoed.iter().enumerate() {
            assert_eq!(msg.as_text(), Some(format!("message {i}").as_str()));
        }
        let _server = server_task.await.unwrap();
        writes.load(Ordering::Relaxed)
    }

    #[tokio::test]
    async fn read_batch_answered_with_feeds_is_one_write_when_coalescing() {
        // Three frames arrive in one read; three feed() calls and a flush answer them.
        assert_eq!(echo_batch_write_count(true).await, 1);
        assert_eq!(echo_batch_write_count(false).await, 3);
    }

    #[tokio::test]
    async fn coalesced_frames_are_written_before_waiting_on_the_transport() {
        // The reply to the last message of a batch must not wait for more
        // inbound data: the server task blocks in next() afterwards, so the
        // client only receives the echoes if poll_next flushed first.
        let (mut client_io, server_io) = tokio::io::duplex(1 << 20);
        let config = Config::builder().auto_ping(false).idle_timeout(0).build();
        let mut server = WebSocketStream::server(server_io, config);
        client_io
            .write_all(&client_frames(&[Message::text("a"), Message::text("b")]))
            .await
            .unwrap();
        let task = tokio::spawn(async move {
            for _ in 0..2 {
                let msg = server.next().await.unwrap().unwrap();
                server.feed(msg).await.unwrap();
            }
            // Wait for a third message that only arrives after the client saw
            // both echoes.
            let msg = server.next().await.unwrap().unwrap();
            server.send(msg).await.unwrap();
        });
        let echoed = tokio::time::timeout(
            Duration::from_secs(2),
            read_server_messages(&mut client_io, 2),
        )
        .await
        .expect("echoes for the batch were not flushed before the next read");
        assert_eq!(echoed[0].as_text(), Some("a"));
        assert_eq!(echoed[1].as_text(), Some("b"));
        client_io
            .write_all(&client_frames(&[Message::text("c")]))
            .await
            .unwrap();
        let third = read_server_messages(&mut client_io, 1).await;
        assert_eq!(third[0].as_text(), Some("c"));
        task.await.unwrap();
    }

    #[tokio::test]
    async fn large_payloads_are_queued_by_reference_in_order() {
        let (mut client_io, server_io) = tokio::io::duplex(1 << 20);
        let config = Config::builder().auto_ping(false).idle_timeout(0).build();
        let mut server = WebSocketStream::server(server_io, config);

        let big: Bytes = (0..(crate::cork::ZERO_COPY_MIN * 3 + 17))
            .map(|i| (i % 251) as u8)
            .collect::<Vec<u8>>()
            .into();
        let big_ptr = big.as_ptr();

        // Two inbound messages so both replies are coalesced into one flush:
        // header, large payload segment, then the small frame, in that order.
        client_io
            .write_all(&client_frames(&[Message::text("x"), Message::text("y")]))
            .await
            .unwrap();
        let big_for_task = big.clone();
        let task = tokio::spawn(async move {
            let _ = server.next().await.unwrap().unwrap();
            server.feed(Message::Binary(big_for_task)).await.unwrap();
            let _ = server.next().await.unwrap().unwrap();
            server.feed(Message::text("small")).await.unwrap();
            server
                .send(Message::Binary(Bytes::from_static(b"tail")))
                .await
                .unwrap();
        });
        let got = read_server_messages(&mut client_io, 3).await;
        assert!(matches!(&got[0], Message::Binary(b) if b == &big));
        assert_eq!(got[1].as_text(), Some("small"));
        assert!(matches!(&got[2], Message::Binary(b) if &b[..] == b"tail"));
        task.await.unwrap();
        // The payload was not copied on the sending side.
        assert_eq!(big.as_ptr(), big_ptr);
    }
}
