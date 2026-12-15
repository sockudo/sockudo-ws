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

    pub(super) fn take_for_shutdown(&self) -> S {
        self.shared
            .stream
            .lock()
            .unwrap()
            .take()
            .expect("only the driver takes the stream for shutdown")
    }

    pub(super) fn release(&self) {
        // A panicking control write may have poisoned the mutex. Only take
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
        match &mut *self.shared.stream.lock().unwrap() {
            Some(stream) => Pin::new(stream).poll_read(cx, buf),
            None => Poll::Pending,
        }
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for SplitTransport<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match &mut *self.shared.stream.lock().unwrap() {
            Some(stream) => Pin::new(stream).poll_write(cx, buf),
            None => Poll::Pending,
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self.shared.stream.lock().unwrap() {
            Some(stream) => Pin::new(stream).poll_flush(cx),
            None => Poll::Pending,
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self.shared.stream.lock().unwrap() {
            Some(stream) => Pin::new(stream).poll_shutdown(cx),
            None => Poll::Pending,
        }
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        match &mut *self.shared.stream.lock().unwrap() {
            Some(stream) => Pin::new(stream).poll_write_vectored(cx, bufs),
            None => Poll::Pending,
        }
    }

    fn is_write_vectored(&self) -> bool {
        self.shared.is_write_vectored
    }
}
