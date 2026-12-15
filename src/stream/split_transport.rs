//! Shared ownership for a split transport that the driver can release on timeout.

use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

struct SharedTransport<S> {
    stream: Mutex<Option<S>>,
    is_write_vectored: bool,
}

// Only synchronous I/O polls hold the mutex. After the driver takes the
// stream, public I/O stays pending. Its callers also poll the terminal or
// cancellation signal, which wakes them once the driver releases the stream.
pub(super) struct SplitTransport<S> {
    shared: Arc<SharedTransport<S>>,
}

impl<S> SplitTransport<S> {
    pub(super) fn pair(stream: S) -> (Self, Self)
    where
        S: AsyncWrite,
    {
        let is_write_vectored = stream.is_write_vectored();
        let reader = Self {
            shared: Arc::new(SharedTransport {
                stream: Mutex::new(Some(stream)),
                is_write_vectored,
            }),
        };
        let writer = reader.clone();
        (reader, writer)
    }

    fn poll_io<T>(
        &self,
        poll: impl FnOnce(Pin<&mut S>) -> Poll<io::Result<T>>,
    ) -> Poll<io::Result<T>>
    where
        S: Unpin,
    {
        // A panic can leave both handles alive. Unlike driver shutdown,
        // poisoning alone does not guarantee a later wakeup.
        let mut slot = self
            .shared
            .stream
            .lock()
            .map_err(|_| io::Error::other("split transport panicked during I/O"))?;
        match slot.as_mut() {
            Some(stream) => poll(Pin::new(stream)),
            None => Poll::Pending,
        }
    }

    pub(super) fn take_for_shutdown(&self) -> Option<S> {
        // Leave a poisoned stream for release without polling it again.
        let mut slot = self.shared.stream.lock().ok()?;
        Some(slot.take().expect("the driver takes the stream once"))
    }

    pub(super) fn release(&self) {
        // A panicking I/O operation may have poisoned the mutex. Only take
        // the stream for disposal in that case, never resume public I/O.
        let stream = {
            let mut slot = self.shared.stream.lock().unwrap_or_else(|error| {
                self.shared.stream.clear_poison();
                error.into_inner()
            });
            slot.take()
        };
        drop(stream);
    }
}

impl<S> Clone for SplitTransport<S> {
    fn clone(&self) -> Self {
        Self {
            shared: self.shared.clone(),
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for SplitTransport<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.poll_io(|stream| stream.poll_read(cx, buf))
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for SplitTransport<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.poll_io(|stream| stream.poll_write(cx, buf))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_io(|stream| stream.poll_flush(cx))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_io(|stream| stream.poll_shutdown(cx))
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        self.poll_io(|stream| stream.poll_write_vectored(cx, bufs))
    }

    fn is_write_vectored(&self) -> bool {
        self.shared.is_write_vectored
    }
}
