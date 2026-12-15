//! Axum integration for sockudo-ws
//!
//! This module provides seamless integration with the Axum web framework,
//! allowing you to use sockudo-ws's high-performance WebSocket implementation
//! with Axum's routing and middleware system.
//!
//! # Example
//!
//! ```ignore
//! use axum::{Router, routing::get, response::IntoResponse};
//! use sockudo_ws::axum_integration::{WebSocketUpgrade, WebSocket};
//! use futures_util::{SinkExt, StreamExt};
//!
//! async fn ws_handler(ws: WebSocketUpgrade) -> impl IntoResponse {
//!     ws.on_upgrade(handle_socket)
//! }
//!
//! async fn handle_socket(mut socket: WebSocket) {
//!     while let Some(msg) = socket.next().await {
//!         if let Ok(msg) = msg {
//!             if socket.send(msg).await.is_err() {
//!                 break;
//!             }
//!         }
//!     }
//! }
//!
//! #[tokio::main]
//! async fn main() {
//!     let app = Router::new().route("/ws", get(ws_handler));
//!     let listener = tokio::net::TcpListener::bind("0.0.0.0:3000").await.unwrap();
//!     axum::serve(listener, app).await.unwrap();
//! }
//! ```

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

use axum::body::Body;
use axum::http::{Method, Response, StatusCode, header};
use axum::response::IntoResponse;
use futures_core::Stream;
use futures_sink::Sink;
use hyper::upgrade::OnUpgrade;
use hyper_util::rt::TokioIo;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use crate::Config;
use crate::error::{CloseReason, Error, Result};
use crate::handshake::generate_accept_key;
use crate::protocol::{Message, Role};
use crate::stream::WebSocketStream;
use crate::{SplitReader, SplitWriter};

#[cfg(feature = "permessage-deflate")]
use crate::deflate::DeflateConfig;
#[cfg(feature = "permessage-deflate")]
use crate::stream::{CompressedSplitReader, CompressedSplitWriter, CompressedWebSocketStream};

/// WebSocket upgrade extractor for Axum
///
/// This extractor validates the WebSocket upgrade request and provides
/// a method to upgrade the connection.
pub struct WebSocketUpgrade {
    key: String,
    protocol: Option<String>,
    extensions: Option<String>,
    config: Config,
    on_upgrade: OnUpgrade,
}

impl WebSocketUpgrade {
    /// Set a custom configuration
    pub fn config(mut self, config: Config) -> Self {
        self.config = config;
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

    /// Upgrade the connection and call the provided handler
    pub fn on_upgrade<F, Fut>(self, handler: F) -> WebSocketUpgradeResponse
    where
        F: FnOnce(WebSocket) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let accept_key = generate_accept_key(&self.key);
        let handler_config = self.config.clone();
        let protocol = self.protocol;
        let on_upgrade = self.on_upgrade;

        // Negotiate permessage-deflate if enabled
        // Priority: explicit deflate config > compression mode
        #[cfg(feature = "permessage-deflate")]
        let (extensions, negotiated_deflate) = {
            // Get deflate config from either explicit config or compression mode
            let deflate_config = handler_config
                .deflate
                .clone()
                .or_else(|| handler_config.compression.to_deflate_config());

            match deflate_config {
                Some(server_config) => {
                    // Accept only a client offer compatible with the server policy, then use the
                    // same negotiated parameters for the response and compression codec.
                    let negotiated = self.extensions.as_deref().and_then(|offers| {
                        crate::deflate::negotiate_server_deflate(offers, &server_config)
                    });

                    match negotiated {
                        Some(negotiation) => (
                            Some(negotiation.to_response_header()),
                            Some(negotiation.config),
                        ),
                        None => (None, None),
                    }
                }
                None => (None, None),
            }
        };

        #[cfg(not(feature = "permessage-deflate"))]
        let extensions: Option<String> = None;
        let config_for_response = handler_config.clone();

        WebSocketUpgradeResponse {
            accept_key,
            protocol,
            extensions,
            config: config_for_response,
            on_upgrade,
            #[cfg(feature = "permessage-deflate")]
            handler: Box::new(move |stream| {
                let ws = if let Some(deflate_config) = negotiated_deflate {
                    WebSocket::new_compressed(stream, handler_config, deflate_config)
                } else {
                    WebSocket::new(stream, handler_config)
                };
                Box::pin(handler(ws))
            }),
            #[cfg(not(feature = "permessage-deflate"))]
            handler: Box::new(move |stream| {
                let ws = WebSocket::new(stream, handler_config);
                Box::pin(handler(ws))
            }),
        }
    }
}

use axum::extract::FromRequestParts;
use axum::http::request::Parts;

impl<S> FromRequestParts<S> for WebSocketUpgrade
where
    S: Send + Sync,
{
    type Rejection = WebSocketUpgradeRejection;

    async fn from_request_parts(
        parts: &mut Parts,
        _state: &S,
    ) -> std::result::Result<Self, Self::Rejection> {
        // Check method
        if parts.method != Method::GET {
            return Err(WebSocketUpgradeRejection::MethodNotGet);
        }

        // Check Upgrade header
        let upgrade = parts
            .headers
            .get(header::UPGRADE)
            .and_then(|v| v.to_str().ok())
            .ok_or(WebSocketUpgradeRejection::MissingUpgradeHeader)?;

        if !upgrade.to_ascii_lowercase().contains("websocket") {
            return Err(WebSocketUpgradeRejection::InvalidUpgradeHeader);
        }

        // Check Connection header
        let connection = parts
            .headers
            .get(header::CONNECTION)
            .and_then(|v| v.to_str().ok())
            .ok_or(WebSocketUpgradeRejection::MissingConnectionHeader)?;

        if !connection.to_ascii_lowercase().contains("upgrade") {
            return Err(WebSocketUpgradeRejection::InvalidConnectionHeader);
        }

        // Check Sec-WebSocket-Key
        let key = parts
            .headers
            .get("sec-websocket-key")
            .and_then(|v| v.to_str().ok())
            .ok_or(WebSocketUpgradeRejection::MissingSecWebSocketKey)?
            .to_string();

        // Check Sec-WebSocket-Version
        let version = parts
            .headers
            .get("sec-websocket-version")
            .and_then(|v| v.to_str().ok())
            .ok_or(WebSocketUpgradeRejection::MissingSecWebSocketVersion)?;

        if version != "13" {
            return Err(WebSocketUpgradeRejection::UnsupportedVersion);
        }

        // Optional: Sec-WebSocket-Protocol
        let protocol = parts
            .headers
            .get("sec-websocket-protocol")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.split(',').next().unwrap_or("").trim().to_string());

        // Optional: Sec-WebSocket-Extensions
        let extensions = parts
            .headers
            .get("sec-websocket-extensions")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());

        // Extract OnUpgrade from extensions (placed there by Axum/Hyper)
        let on_upgrade = parts
            .extensions
            .remove::<OnUpgrade>()
            .ok_or(WebSocketUpgradeRejection::MissingUpgrade)?;

        Ok(WebSocketUpgrade {
            key,
            protocol,
            extensions,
            config: Config::default(),
            on_upgrade,
        })
    }
}

/// Rejection type for WebSocket upgrade
#[derive(Debug)]
pub enum WebSocketUpgradeRejection {
    MethodNotGet,
    MissingUpgradeHeader,
    InvalidUpgradeHeader,
    MissingConnectionHeader,
    InvalidConnectionHeader,
    MissingSecWebSocketKey,
    MissingSecWebSocketVersion,
    UnsupportedVersion,
    MissingUpgrade,
}

impl IntoResponse for WebSocketUpgradeRejection {
    fn into_response(self) -> Response<Body> {
        let (status, message) = match self {
            Self::MethodNotGet => (StatusCode::METHOD_NOT_ALLOWED, "Method must be GET"),
            Self::MissingUpgradeHeader => (StatusCode::BAD_REQUEST, "Missing Upgrade header"),
            Self::InvalidUpgradeHeader => (StatusCode::BAD_REQUEST, "Invalid Upgrade header"),
            Self::MissingConnectionHeader => (StatusCode::BAD_REQUEST, "Missing Connection header"),
            Self::InvalidConnectionHeader => (StatusCode::BAD_REQUEST, "Invalid Connection header"),
            Self::MissingSecWebSocketKey => (StatusCode::BAD_REQUEST, "Missing Sec-WebSocket-Key"),
            Self::MissingSecWebSocketVersion => {
                (StatusCode::BAD_REQUEST, "Missing Sec-WebSocket-Version")
            }
            Self::UnsupportedVersion => (StatusCode::BAD_REQUEST, "Unsupported WebSocket version"),
            Self::MissingUpgrade => (
                StatusCode::BAD_REQUEST,
                "Missing upgrade in request extensions",
            ),
        };

        Response::builder()
            .status(status)
            .body(Body::from(message))
            .unwrap()
    }
}

/// Handler type for WebSocket upgrade
type UpgradeHandler =
    Box<dyn FnOnce(UpgradedStream) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send>;

/// Response that performs the WebSocket upgrade
pub struct WebSocketUpgradeResponse {
    accept_key: String,
    protocol: Option<String>,
    extensions: Option<String>,
    config: Config,
    on_upgrade: OnUpgrade,
    handler: UpgradeHandler,
}

impl IntoResponse for WebSocketUpgradeResponse {
    fn into_response(self) -> Response<Body> {
        let handler = self.handler;
        let on_upgrade = self.on_upgrade;

        // Build the 101 Switching Protocols response
        let mut res = Response::builder()
            .status(StatusCode::SWITCHING_PROTOCOLS)
            .header(header::UPGRADE, "websocket")
            .header(header::CONNECTION, "Upgrade")
            .header("Sec-WebSocket-Accept", self.accept_key);

        if let Some(proto) = &self.protocol {
            res = res.header("Sec-WebSocket-Protocol", proto.as_str());
        }

        if let Some(ext) = &self.extensions {
            res = res.header("Sec-WebSocket-Extensions", ext.as_str());
        }

        // Spawn a task to handle the upgrade after the response is sent
        tokio::spawn(async move {
            match on_upgrade.await {
                Ok(upgraded) => {
                    // Wrap the upgraded connection with TokioIo for compatibility
                    let io = TokioIo::new(upgraded);
                    let stream = UpgradedStream {
                        inner: Box::new(io),
                    };
                    handler(stream).await;
                }
                Err(e) => {
                    eprintln!("WebSocket upgrade error: {}", e);
                }
            }
        });

        res.body(Body::empty()).unwrap()
    }
}

/// Wrapper around the upgraded stream for I/O
pub struct UpgradedStream {
    inner: Box<dyn AsyncReadWrite + Send + Unpin>,
}

trait AsyncReadWrite: AsyncRead + AsyncWrite {}
impl<T: AsyncRead + AsyncWrite> AsyncReadWrite for T {}

impl AsyncRead for UpgradedStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut *self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for UpgradedStream {
    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut *self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut *self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut *self.inner).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut *self.inner).poll_write_vectored(cx, bufs)
    }
}

/// Inner stream type that can be either compressed or uncompressed
#[cfg(feature = "permessage-deflate")]
// Keeping both stream variants inline avoids an allocation and pointer
// indirection on every upgraded connection.
#[allow(clippy::large_enum_variant)]
enum WebSocketInner {
    Plain(WebSocketStream<UpgradedStream>),
    Compressed(CompressedWebSocketStream<UpgradedStream>),
}

#[cfg(not(feature = "permessage-deflate"))]
enum WebSocketInner {
    Plain(WebSocketStream<UpgradedStream>),
}

/// WebSocket connection for Axum handlers
///
/// Implements both `Stream<Item = Result<Message>>` and `Sink<Message>`.
/// Automatically handles permessage-deflate compression when negotiated.
pub struct WebSocket {
    inner: WebSocketInner,
}

impl WebSocket {
    fn new(stream: UpgradedStream, config: Config) -> Self {
        Self {
            inner: WebSocketInner::Plain(WebSocketStream::from_raw(stream, Role::Server, config)),
        }
    }

    #[cfg(feature = "permessage-deflate")]
    fn new_compressed(
        stream: UpgradedStream,
        config: Config,
        deflate_config: DeflateConfig,
    ) -> Self {
        Self {
            inner: WebSocketInner::Compressed(CompressedWebSocketStream::server(
                stream,
                config,
                deflate_config,
            )),
        }
    }

    /// Create from a raw TCP stream (for standalone usage)
    pub fn from_tcp(stream: tokio::net::TcpStream, config: Config) -> Self {
        let upgraded = UpgradedStream {
            inner: Box::new(stream),
        };
        Self::new(upgraded, config)
    }

    /// Send a message
    pub async fn send(&mut self, msg: Message) -> Result<()> {
        use futures_sink::Sink;
        use std::future::poll_fn;

        poll_fn(|cx| Pin::new(&mut *self).poll_ready(cx)).await?;
        Pin::new(&mut *self).start_send(msg)?;
        poll_fn(|cx| Pin::new(&mut *self).poll_flush(cx)).await
    }

    /// Receive a message
    pub async fn recv(&mut self) -> Option<Result<Message>> {
        use futures_core::Stream;
        use std::future::poll_fn;

        poll_fn(|cx| Pin::new(&mut *self).poll_next(cx)).await
    }

    /// Close the connection
    ///
    /// The code and reason are sent as given: the caller must pass a code
    /// accepted by [`crate::error::CloseReason::is_valid_code`] and a reason
    /// of at most 123 bytes.
    pub async fn close(self, code: u16, reason: &str) -> Result<()> {
        match self.inner {
            WebSocketInner::Plain(mut ws) => ws.close(code, reason).await,
            #[cfg(feature = "permessage-deflate")]
            WebSocketInner::Compressed(mut ws) => ws.close(code, reason).await,
        }
    }

    /// Check if the connection is closed
    pub fn is_closed(&self) -> bool {
        match &self.inner {
            WebSocketInner::Plain(ws) => ws.is_closed(),
            #[cfg(feature = "permessage-deflate")]
            WebSocketInner::Compressed(ws) => ws.is_closed(),
        }
    }

    /// Split the WebSocket into separate reader and writer halves
    ///
    /// This allows reading and writing from separate tasks with TRUE concurrent I/O.
    /// Both compressed and uncompressed WebSocket connections support split().
    ///
    /// # Example
    ///
    /// ```ignore
    /// let (mut reader, mut writer) = socket.split();
    ///
    /// // Spawn reader task
    /// tokio::spawn(async move {
    ///     while let Some(msg) = reader.next().await {
    ///         // Handle message
    ///     }
    /// });
    ///
    /// // Write from current task
    /// writer.send(Message::Text("Hello".into())).await?;
    /// ```
    pub fn split(self) -> (WebSocketReader, WebSocketWriter) {
        match self.inner {
            WebSocketInner::Plain(ws) => {
                let (reader, writer) = ws.split();
                (
                    WebSocketReader {
                        inner: WebSocketReaderInner::Plain(reader),
                    },
                    WebSocketWriter {
                        inner: WebSocketWriterInner::Plain(writer),
                    },
                )
            }
            #[cfg(feature = "permessage-deflate")]
            WebSocketInner::Compressed(ws) => {
                let (reader, writer) = ws.split();
                (
                    WebSocketReader {
                        inner: WebSocketReaderInner::Compressed(reader),
                    },
                    WebSocketWriter {
                        inner: WebSocketWriterInner::Compressed(writer),
                    },
                )
            }
        }
    }
}

/// The read half of a split WebSocket connection
///
/// Created by calling `split()` on a `WebSocket`.
pub struct WebSocketReader {
    inner: WebSocketReaderInner,
}

enum WebSocketReaderInner {
    Plain(SplitReader<UpgradedStream>),
    #[cfg(feature = "permessage-deflate")]
    Compressed(CompressedSplitReader<UpgradedStream>),
}

impl WebSocketReader {
    /// Receive the next message
    ///
    /// After a transport write failure, keep both halves alive and poll until
    /// `None` to drain ready input. See [`crate::SplitReader::next`].
    pub async fn next(&mut self) -> Option<Result<Message>> {
        match &mut self.inner {
            WebSocketReaderInner::Plain(reader) => reader.next().await,
            #[cfg(feature = "permessage-deflate")]
            WebSocketReaderInner::Compressed(reader) => reader.next().await,
        }
    }

    /// Check whether the connection is closing or closed. Ready messages may
    /// remain available through [`Self::next`] during draining.
    pub fn is_closed(&self) -> bool {
        match &self.inner {
            WebSocketReaderInner::Plain(reader) => reader.is_closed(),
            #[cfg(feature = "permessage-deflate")]
            WebSocketReaderInner::Compressed(reader) => reader.is_closed(),
        }
    }
}

/// The write half of a split WebSocket connection
///
/// Created by calling `split()` on a `WebSocket`.
pub struct WebSocketWriter {
    inner: WebSocketWriterInner,
}

enum WebSocketWriterInner {
    Plain(SplitWriter<UpgradedStream>),
    #[cfg(feature = "permessage-deflate")]
    Compressed(CompressedSplitWriter<UpgradedStream>),
}

impl WebSocketWriter {
    /// Send a message. See [`crate::SplitWriter::send`] for cancellation
    /// and draining after transport failures.
    pub async fn send(&mut self, msg: Message) -> Result<()> {
        match &mut self.inner {
            WebSocketWriterInner::Plain(writer) => writer.send(msg).await,
            #[cfg(feature = "permessage-deflate")]
            WebSocketWriterInner::Compressed(writer) => writer.send(msg).await,
        }
    }

    /// Send several messages with one transport write per run of non-Close
    /// frames. See [`crate::SplitWriter::send_batch`].
    pub async fn send_batch(&mut self, msgs: &[Message]) -> Result<()> {
        match &mut self.inner {
            WebSocketWriterInner::Plain(writer) => writer.send_batch(msgs).await,
            #[cfg(feature = "permessage-deflate")]
            WebSocketWriterInner::Compressed(writer) => writer.send_batch(msgs).await,
        }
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
    /// The code and reason are sent as given: the caller must pass a code
    /// accepted by [`crate::error::CloseReason::is_valid_code`] and a reason
    /// of at most 123 bytes.
    pub async fn close(&mut self, code: u16, reason: &str) -> Result<()> {
        self.send(Message::Close(Some(CloseReason::new(code, reason))))
            .await
    }

    /// Returns true during closing and draining, even if input remains.
    pub fn is_closed(&self) -> bool {
        match &self.inner {
            WebSocketWriterInner::Plain(writer) => writer.is_closed(),
            #[cfg(feature = "permessage-deflate")]
            WebSocketWriterInner::Compressed(writer) => writer.is_closed(),
        }
    }

    /// Flush pending data. See [`crate::SplitWriter::flush`] for failure handling.
    pub async fn flush(&mut self) -> Result<()> {
        match &mut self.inner {
            WebSocketWriterInner::Plain(writer) => writer.flush().await,
            #[cfg(feature = "permessage-deflate")]
            WebSocketWriterInner::Compressed(writer) => writer.flush().await,
        }
    }
}

impl Stream for WebSocket {
    type Item = Result<Message>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        match &mut this.inner {
            WebSocketInner::Plain(ws) => Pin::new(ws).poll_next(cx),
            #[cfg(feature = "permessage-deflate")]
            WebSocketInner::Compressed(ws) => Pin::new(ws).poll_next(cx),
        }
    }
}

impl Sink<Message> for WebSocket {
    type Error = Error;

    fn poll_ready(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<()>> {
        let this = self.get_mut();
        match &mut this.inner {
            WebSocketInner::Plain(ws) => Pin::new(ws).poll_ready(cx),
            #[cfg(feature = "permessage-deflate")]
            WebSocketInner::Compressed(ws) => Pin::new(ws).poll_ready(cx),
        }
    }

    fn start_send(self: Pin<&mut Self>, item: Message) -> Result<()> {
        let this = self.get_mut();
        match &mut this.inner {
            WebSocketInner::Plain(ws) => Pin::new(ws).start_send(item),
            #[cfg(feature = "permessage-deflate")]
            WebSocketInner::Compressed(ws) => Pin::new(ws).start_send(item),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<()>> {
        let this = self.get_mut();
        match &mut this.inner {
            WebSocketInner::Plain(ws) => Pin::new(ws).poll_flush(cx),
            #[cfg(feature = "permessage-deflate")]
            WebSocketInner::Compressed(ws) => Pin::new(ws).poll_flush(cx),
        }
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<()>> {
        let this = self.get_mut();
        match &mut this.inner {
            WebSocketInner::Plain(ws) => Pin::new(ws).poll_close(cx),
            #[cfg(feature = "permessage-deflate")]
            WebSocketInner::Compressed(ws) => Pin::new(ws).poll_close(cx),
        }
    }
}

#[cfg(test)]
#[path = "../tests/support/vectored.rs"]
mod vectored_tests;

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "permessage-deflate")]
    use crate::DeflateWindowBits;

    #[test]
    fn upgraded_stream_preserves_zero_writes_and_errors() {
        vectored_tests::check_terminal_write_results(|inner| UpgradedStream {
            inner: Box::new(inner),
        });
    }

    #[test]
    fn upgraded_stream_preserves_vectored_capability_and_partial_writes() {
        vectored_tests::check_vectored_forwarding(|inner| UpgradedStream {
            inner: Box::new(inner),
        });
    }

    #[test]
    fn test_accept_key() {
        // RFC 6455 test vector
        let key = "dGhlIHNhbXBsZSBub25jZQ==";
        let accept = generate_accept_key(key);
        assert_eq!(accept, "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
    }

    #[test]
    fn test_websocket_split_compiles() {
        // This test verifies that the split() method signature is correct
        // and that SplitReader/SplitWriter types are properly accessible

        // Verify the types exist and are importable
        fn _takes_split_reader(_: crate::SplitReader<UpgradedStream>) {}
        fn _takes_split_writer(_: crate::SplitWriter<UpgradedStream>) {}
    }

    fn heartbeat_test_config() -> Config {
        Config::builder()
            .ping_interval(1)
            .pong_timeout(1)
            .idle_timeout(0)
            .close_timeout(1)
            .pong_timeout_close(4201, "Pong reply not received in time")
            .build()
    }

    #[derive(Default)]
    struct HeartbeatTestState {
        pong_seen: tokio::sync::Notify,
    }

    async fn plain_heartbeat_handler(
        axum::extract::State(state): axum::extract::State<std::sync::Arc<HeartbeatTestState>>,
        upgrade: WebSocketUpgrade,
    ) -> impl IntoResponse {
        upgrade
            .config(heartbeat_test_config())
            .on_upgrade(move |socket| async move {
                let (mut reader, _writer) = socket.split();
                while let Some(message) = reader.next().await {
                    if matches!(message, Ok(Message::Pong(_))) {
                        state.pong_seen.notify_one();
                    }
                }
            })
    }

    #[cfg(feature = "permessage-deflate")]
    async fn compressed_heartbeat_handler(
        axum::extract::State(state): axum::extract::State<std::sync::Arc<HeartbeatTestState>>,
        upgrade: WebSocketUpgrade,
    ) -> impl IntoResponse {
        let config = Config::builder()
            .ping_interval(1)
            .pong_timeout(1)
            .idle_timeout(0)
            .close_timeout(1)
            .pong_timeout_close(4201, "Pong reply not received in time")
            .enable_deflate()
            .build();
        upgrade.config(config).on_upgrade(move |socket| async move {
            let (mut reader, _writer) = socket.split();
            while let Some(message) = reader.next().await {
                if matches!(message, Ok(Message::Pong(_))) {
                    state.pong_seen.notify_one();
                }
            }
        })
    }

    async fn read_server_control_frame(
        stream: &mut tokio::net::TcpStream,
        expected_opcode: u8,
    ) -> Vec<u8> {
        use tokio::io::AsyncReadExt;

        let mut header = [0_u8; 2];
        stream.read_exact(&mut header).await.unwrap();
        assert_eq!(header[0], 0x80 | expected_opcode);
        assert_eq!(header[1] & 0x80, 0, "server frames must be unmasked");
        let len = usize::from(header[1] & 0x7f);
        assert!(len <= 125);
        let mut payload = vec![0; len];
        stream.read_exact(&mut payload).await.unwrap();
        payload
    }

    async fn send_masked_pong(stream: &mut tokio::net::TcpStream, payload: &[u8]) {
        use tokio::io::AsyncWriteExt;

        let mask = [0x11, 0x22, 0x33, 0x44];
        let mut frame = Vec::with_capacity(6 + payload.len());
        frame.push(0x8a);
        frame.push(0x80 | payload.len() as u8);
        frame.extend_from_slice(&mask);
        frame.extend(
            payload
                .iter()
                .enumerate()
                .map(|(index, byte)| byte ^ mask[index % 4]),
        );
        stream.write_all(&frame).await.unwrap();
        stream.flush().await.unwrap();
    }

    async fn connect_raw_websocket(
        address: std::net::SocketAddr,
        path: &str,
        deflate: bool,
    ) -> tokio::net::TcpStream {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
        let extension = if deflate {
            "Sec-WebSocket-Extensions: permessage-deflate; client_max_window_bits\r\n"
        } else {
            ""
        };
        let request = format!(
            "GET {path} HTTP/1.1\r\n\
             Host: {address}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Version: 13\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             {extension}\r\n"
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();

        let mut response = Vec::new();
        let mut byte = [0_u8; 1];
        while !response.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte).await.unwrap();
            response.push(byte[0]);
        }
        let response = String::from_utf8(response).unwrap();
        assert!(response.starts_with("HTTP/1.1 101"));
        if deflate {
            assert!(
                response
                    .to_ascii_lowercase()
                    .contains("sec-websocket-extensions: permessage-deflate")
            );
        }
        stream
    }

    async fn assert_axum_split_heartbeat(
        address: std::net::SocketAddr,
        path: &str,
        deflate: bool,
        state: &HeartbeatTestState,
    ) {
        let mut stream = connect_raw_websocket(address, path, deflate).await;

        // Keep real time while waiting for TCP: a paused clock can auto-advance
        // to the Pong deadline before the client even receives the Ping.
        let first_ping = read_server_control_frame(&mut stream, 0x09).await;
        assert_eq!(first_ping.len(), 8);
        send_masked_pong(&mut stream, &first_ping).await;
        state.pong_seen.notified().await;

        let second_ping = read_server_control_frame(&mut stream, 0x09).await;
        assert_eq!(second_ping.len(), 8);
        assert_ne!(first_ping, second_ping);

        let close = read_server_control_frame(&mut stream, 0x08).await;
        assert_eq!(u16::from_be_bytes([close[0], close[1]]), 4201);
        assert_eq!(&close[2..], b"Pong reply not received in time");
    }

    #[tokio::test]
    async fn axum_split_native_heartbeat_plain() {
        run_axum_split_heartbeat("/plain", false).await;
    }

    #[cfg(feature = "permessage-deflate")]
    #[tokio::test]
    async fn axum_split_native_heartbeat_deflate() {
        run_axum_split_heartbeat("/deflate", true).await;
    }

    async fn run_axum_split_heartbeat(path: &str, deflate: bool) {
        use axum::{Router, routing::get};

        let state = std::sync::Arc::new(HeartbeatTestState::default());
        let app = Router::new().route("/plain", get(plain_heartbeat_handler));
        #[cfg(feature = "permessage-deflate")]
        let app = app.route("/deflate", get(compressed_heartbeat_handler));
        let app = app.with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        // The exchange takes three one-second heartbeat intervals. Bound failures
        // so a missing frame or Pong notification cannot hang the test suite.
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            assert_axum_split_heartbeat(address, path, deflate, &state),
        )
        .await;
        server.abort();
        result.expect("Axum split heartbeat exchange timed out");
    }

    #[cfg(feature = "permessage-deflate")]
    #[test]
    fn test_deflate_negotiation_with_client_offer() {
        use crate::deflate::DeflateConfig;

        // Negotiate the client offer and verify both codec and response parameters.
        let client_extension = "permessage-deflate; client_max_window_bits";
        let server_config = DeflateConfig::default();
        let negotiated =
            crate::deflate::negotiate_server_deflate(client_extension, &server_config).unwrap();

        assert_eq!(negotiated.config, server_config);
        assert_eq!(negotiated.to_response_header(), "permessage-deflate");
    }

    #[cfg(feature = "permessage-deflate")]
    #[test]
    fn test_deflate_negotiation_with_parameters() {
        use crate::deflate::DeflateConfig;

        // Negotiate an offer with specific context and window constraints.
        let client_extension =
            "permessage-deflate; server_no_context_takeover; client_max_window_bits=10";
        let config =
            crate::deflate::negotiate_server_deflate(client_extension, &DeflateConfig::default())
                .unwrap();

        // Verify the negotiated codec values and generated response header.
        assert!(config.config.server_no_context_takeover);
        assert_eq!(
            config.config.client_max_window_bits,
            DeflateWindowBits::Bits10
        );
        assert_eq!(
            config.to_response_header(),
            "permessage-deflate; server_no_context_takeover; client_max_window_bits=10"
        );
    }

    #[cfg(feature = "permessage-deflate")]
    #[test]
    fn test_deflate_negotiation_without_client_offer() {
        // With no client offer, on_upgrade does not negotiate compression.
        let no_extension: Option<&str> = None;
        let server_config = crate::deflate::DeflateConfig::default();

        let negotiated = no_extension
            .and_then(|offers| crate::deflate::negotiate_server_deflate(offers, &server_config));

        assert!(negotiated.is_none());
    }

    #[cfg(feature = "permessage-deflate")]
    #[test]
    fn test_deflate_negotiation_with_non_deflate_extension() {
        // Extensions other than permessage-deflate are ignored by this negotiator.
        let other_extension = "some-other-extension";

        let negotiated = crate::deflate::negotiate_server_deflate(
            other_extension,
            &crate::deflate::DeflateConfig::default(),
        );

        assert!(negotiated.is_none());
    }

    #[cfg(feature = "permessage-deflate")]
    #[test]
    fn test_deflate_response_header_generation() {
        use crate::deflate::DeflateConfig;

        // Test default config response header
        let config = DeflateConfig::default();
        let header = config.to_response_header();
        assert_eq!(header, "permessage-deflate");

        // Test config with server_no_context_takeover
        let config = DeflateConfig {
            server_no_context_takeover: true,
            ..Default::default()
        };
        let header = config.to_response_header();
        assert!(header.contains("permessage-deflate"));
        assert!(header.contains("server_no_context_takeover"));

        // Test config with custom window bits
        let config = DeflateConfig {
            server_max_window_bits: DeflateWindowBits::Bits12,
            client_max_window_bits: DeflateWindowBits::Bits10,
            ..Default::default()
        };
        let header = config.to_response_header();
        assert!(header.contains("server_max_window_bits=12"));
        assert!(header.contains("client_max_window_bits=10"));
    }

    #[cfg(feature = "permessage-deflate")]
    #[test]
    fn test_deflate_config_enabled_vs_disabled() {
        use crate::deflate::DeflateConfig;

        // Test with deflate enabled
        let config = Config {
            deflate: Some(DeflateConfig::default()),
            ..Default::default()
        };

        assert!(config.deflate.is_some());

        // Test with deflate disabled
        let config = Config::default();
        // By default, deflate should be None
        assert!(config.deflate.is_none());
    }

    #[test]
    fn test_deflate_negotiation_logic_structure() {
        // This test verifies that the negotiation logic structure is correct
        // even when permessage-deflate feature is not enabled

        // Simulate the logic flow in on_upgrade method
        let _extensions: Option<String> = Some("permessage-deflate".to_string());

        // When feature is disabled, deflate field doesn't exist in Config
        #[cfg(not(feature = "permessage-deflate"))]
        {
            let _config = Config::default();
            // Just verify Config exists and compiles without deflate field
            assert_eq!(_config.max_message_size, 64 * 1024 * 1024);
        }

        // When feature is enabled, we can have deflate config
        #[cfg(feature = "permessage-deflate")]
        {
            use crate::deflate::DeflateConfig;
            let test_config = Config {
                deflate: Some(DeflateConfig::default()),
                ..Default::default()
            };
            assert!(test_config.deflate.is_some());
        }
    }

    #[cfg(feature = "permessage-deflate")]
    #[test]
    fn test_deflate_invalid_parameters() {
        use crate::deflate::DeflateConfig;

        // Reject window values that are too low, backend-unsupported, or too high,
        // as well as valueless, duplicate, and unknown parameters.
        for offer in [
            "permessage-deflate; server_max_window_bits=7",
            "permessage-deflate; server_max_window_bits=8",
            "permessage-deflate; server_max_window_bits=16",
            "permessage-deflate; server_max_window_bits",
            "permessage-deflate; server_max_window_bits=12; server_max_window_bits=11",
            "permessage-deflate; invalid_parameter",
        ] {
            let negotiated =
                crate::deflate::negotiate_server_deflate(offer, &DeflateConfig::default());
            assert!(negotiated.is_none(), "unexpectedly accepted {offer}");
        }
    }

    #[cfg(feature = "permessage-deflate")]
    #[test]
    fn test_deflate_full_negotiation_flow() {
        use crate::deflate::DeflateConfig;

        // Exercise parsing, validation, codec configuration, and response generation together.
        let client_offer =
            "permessage-deflate; client_no_context_takeover; client_max_window_bits=12";
        let negotiated =
            crate::deflate::negotiate_server_deflate(client_offer, &DeflateConfig::default())
                .unwrap();

        assert!(!negotiated.config.server_no_context_takeover);
        assert!(negotiated.config.client_no_context_takeover);
        assert_eq!(
            negotiated.config.client_max_window_bits,
            DeflateWindowBits::Bits12
        );
        assert_eq!(
            negotiated.to_response_header(),
            "permessage-deflate; client_no_context_takeover; client_max_window_bits=12"
        );
    }

    #[cfg(feature = "permessage-deflate")]
    #[test]
    fn test_compression_mode_to_deflate_config() {
        use crate::Compression;

        // Test Disabled mode
        assert!(Compression::Disabled.to_deflate_config().is_none());

        // Test Dedicated mode
        let config = Compression::Dedicated.to_deflate_config();
        assert!(config.is_some());
        let config = config.unwrap();
        assert_eq!(config.server_max_window_bits, DeflateWindowBits::Bits15);
        assert!(!config.server_no_context_takeover); // Context takeover enabled

        // Test Shared mode
        let config = Compression::Shared.to_deflate_config();
        assert!(config.is_some());
        let config = config.unwrap();
        assert_eq!(config.server_max_window_bits, DeflateWindowBits::Bits15);

        // Test Window1KB mode
        let config = Compression::Window1KB.to_deflate_config();
        assert!(config.is_some());
        let config = config.unwrap();
        assert_eq!(config.server_max_window_bits, DeflateWindowBits::Bits10);
        assert!(config.server_no_context_takeover);

        // Test Window2KB mode
        let config = Compression::Window2KB.to_deflate_config();
        assert!(config.is_some());
        let config = config.unwrap();
        assert_eq!(config.server_max_window_bits, DeflateWindowBits::Bits11);
        assert!(config.server_no_context_takeover);

        // Test Window4KB mode
        let config = Compression::Window4KB.to_deflate_config();
        assert!(config.is_some());
        let config = config.unwrap();
        assert_eq!(config.server_max_window_bits, DeflateWindowBits::Bits12);

        // Test Window8KB mode
        let config = Compression::Window8KB.to_deflate_config();
        assert!(config.is_some());
        let config = config.unwrap();
        assert_eq!(config.server_max_window_bits, DeflateWindowBits::Bits13);

        // Test Window16KB mode
        let config = Compression::Window16KB.to_deflate_config();
        assert!(config.is_some());
        let config = config.unwrap();
        assert_eq!(config.server_max_window_bits, DeflateWindowBits::Bits14);

        // Test Window32KB mode (max per RFC 7692)
        let config = Compression::Window32KB.to_deflate_config();
        assert!(config.is_some());
        let config = config.unwrap();
        assert_eq!(config.server_max_window_bits, DeflateWindowBits::Bits15);
    }

    #[cfg(feature = "permessage-deflate")]
    #[test]
    fn test_config_compression_mode_negotiation() {
        use crate::Compression;

        // Test that compression mode generates proper response headers
        let client_offer = "permessage-deflate; client_max_window_bits";

        for mode in [
            Compression::Dedicated,
            Compression::Shared,
            Compression::Window4KB,
            Compression::Window8KB,
            Compression::Window16KB,
            Compression::Window32KB,
        ] {
            let deflate_config = mode.to_deflate_config().unwrap();
            // Negotiate and generate a response for each supported compression policy.
            let negotiated =
                crate::deflate::negotiate_server_deflate(client_offer, &deflate_config).unwrap();

            assert_eq!(negotiated.config, deflate_config);
            assert!(
                negotiated
                    .to_response_header()
                    .starts_with("permessage-deflate")
            );
        }
    }

    #[cfg(feature = "permessage-deflate")]
    #[test]
    fn test_compression_priority_deflate_over_mode() {
        use crate::Compression;
        use crate::deflate::DeflateConfig;

        // When both deflate config and compression mode are set,
        // deflate config should take priority
        let config = Config {
            compression: Compression::Window4KB,
            deflate: Some(DeflateConfig {
                server_max_window_bits: DeflateWindowBits::Bits15,
                client_max_window_bits: DeflateWindowBits::Bits15,
                server_no_context_takeover: false,
                client_no_context_takeover: false,
                compression_level: 9,
                compression_threshold: 16,
            }),
            ..Default::default()
        };

        // Simulate the negotiation logic from on_upgrade
        let deflate_config = config
            .deflate
            .clone()
            .or_else(|| config.compression.to_deflate_config());

        assert!(deflate_config.is_some());
        let deflate_config = deflate_config.unwrap();

        // Should use explicit deflate config (15 bits), not Window4KB (12 bits)
        assert_eq!(
            deflate_config.server_max_window_bits,
            DeflateWindowBits::Bits15
        );
        assert_eq!(deflate_config.compression_level, 9);
    }
}
