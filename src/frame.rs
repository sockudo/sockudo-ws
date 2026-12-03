//! WebSocket frame parsing and serialization
//!
//! This module implements RFC 6455 WebSocket frame handling with:
//! - Zero-copy parsing using buffer views
//! - Fast-path for small messages (< 126 bytes)
//! - SIMD-accelerated masking
//! - Minimal allocations in the hot path

use bytes::{Buf, BufMut, Bytes, BytesMut};

use std::mem::MaybeUninit;

use crate::error::{CloseReason, Error, Result};
use crate::simd::{apply_mask, apply_mask_offset};
use crate::utf8::validate_utf8;
use crate::{MEDIUM_MESSAGE_THRESHOLD, SMALL_MESSAGE_THRESHOLD};

/// WebSocket opcode
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum OpCode {
    /// Continuation frame
    Continuation = 0x0,
    /// Text frame
    Text = 0x1,
    /// Binary frame
    Binary = 0x2,
    /// Connection close
    Close = 0x8,
    /// Ping
    Ping = 0x9,
    /// Pong
    Pong = 0xA,
}

impl OpCode {
    /// Parse opcode from byte
    #[inline]
    pub fn from_u8(byte: u8) -> Option<Self> {
        match byte {
            0x0 => Some(OpCode::Continuation),
            0x1 => Some(OpCode::Text),
            0x2 => Some(OpCode::Binary),
            0x8 => Some(OpCode::Close),
            0x9 => Some(OpCode::Ping),
            0xA => Some(OpCode::Pong),
            _ => None,
        }
    }

    /// Check if this is a control frame
    #[inline]
    pub fn is_control(&self) -> bool {
        (*self as u8) >= 0x8
    }

    /// Check if this is a data frame
    #[inline]
    pub fn is_data(&self) -> bool {
        (*self as u8) <= 0x2
    }
}

/// A parsed WebSocket frame header
#[derive(Debug, Clone)]
pub struct FrameHeader {
    /// Final fragment flag
    pub fin: bool,
    /// RSV1 (used for compression)
    pub rsv1: bool,
    /// RSV2 (reserved)
    pub rsv2: bool,
    /// RSV3 (reserved)
    pub rsv3: bool,
    /// Frame opcode
    pub opcode: OpCode,
    /// Mask flag (must be true for client->server)
    pub masked: bool,
    /// Payload length
    pub payload_len: u64,
    /// Masking key (if masked)
    pub mask: Option<[u8; 4]>,
}

impl FrameHeader {
    /// Get the total header size in bytes
    #[inline]
    pub fn header_size(&self) -> usize {
        let mut size = 2; // Base header

        // Extended payload length
        if self.payload_len > MEDIUM_MESSAGE_THRESHOLD as u64 {
            size += 8;
        } else if self.payload_len > SMALL_MESSAGE_THRESHOLD as u64 {
            size += 2;
        }

        // Mask
        if self.masked {
            size += 4;
        }

        size
    }

    /// Encode the frame header into a buffer
    #[inline]
    pub fn encode(&self, buf: &mut BytesMut) {
        // First byte: FIN, RSV1-3, opcode
        let mut b0 = self.opcode as u8;
        if self.fin {
            b0 |= 0x80;
        }
        if self.rsv1 {
            b0 |= 0x40;
        }
        if self.rsv2 {
            b0 |= 0x20;
        }
        if self.rsv3 {
            b0 |= 0x10;
        }
        buf.put_u8(b0);

        // Second byte: mask flag, payload length
        let mask_bit = if self.masked { 0x80 } else { 0x00 };

        if self.payload_len <= SMALL_MESSAGE_THRESHOLD as u64 {
            buf.put_u8(mask_bit | self.payload_len as u8);
        } else if self.payload_len <= MEDIUM_MESSAGE_THRESHOLD as u64 {
            buf.put_u8(mask_bit | 126);
            buf.put_u16(self.payload_len as u16);
        } else {
            buf.put_u8(mask_bit | 127);
            buf.put_u64(self.payload_len);
        }

        // Masking key
        if let Some(mask) = self.mask {
            buf.put_slice(&mask);
        }
    }
}

/// A complete WebSocket frame
#[derive(Debug, Clone)]
pub struct Frame {
    /// Frame header
    pub header: FrameHeader,
    /// Frame payload (already unmasked)
    pub payload: Bytes,
}

impl Frame {
    /// Create a new frame
    pub fn new(opcode: OpCode, payload: Bytes, fin: bool) -> Self {
        Self {
            header: FrameHeader {
                fin,
                rsv1: false,
                rsv2: false,
                rsv3: false,
                opcode,
                masked: false,
                payload_len: payload.len() as u64,
                mask: None,
            },
            payload,
        }
    }

    /// Create a text frame
    #[inline]
    pub fn text(data: impl Into<Bytes>) -> Self {
        Self::new(OpCode::Text, data.into(), true)
    }

    /// Create a binary frame
    #[inline]
    pub fn binary(data: impl Into<Bytes>) -> Self {
        Self::new(OpCode::Binary, data.into(), true)
    }

    /// Create a ping frame
    #[inline]
    pub fn ping(data: impl Into<Bytes>) -> Self {
        Self::new(OpCode::Ping, data.into(), true)
    }

    /// Create a pong frame
    #[inline]
    pub fn pong(data: impl Into<Bytes>) -> Self {
        Self::new(OpCode::Pong, data.into(), true)
    }

    /// Create a close frame
    #[inline]
    pub fn close(code: u16, reason: &str) -> Self {
        let mut payload = BytesMut::with_capacity(2 + reason.len());
        payload.put_u16(code);
        payload.put_slice(reason.as_bytes());
        Self::new(OpCode::Close, payload.freeze(), true)
    }

    /// Create an empty close frame
    #[inline]
    pub fn close_empty() -> Self {
        Self::new(OpCode::Close, Bytes::new(), true)
    }

    /// Check if this is a control frame
    #[inline]
    pub fn is_control(&self) -> bool {
        self.header.opcode.is_control()
    }

    /// Check if this is the final fragment
    #[inline]
    pub fn is_final(&self) -> bool {
        self.header.fin
    }

    /// Get the payload as a string (for text frames)
    pub fn as_text(&self) -> Result<&str> {
        if !validate_utf8(&self.payload) {
            return Err(Error::InvalidUtf8);
        }
        // SAFETY: We just validated UTF-8
        Ok(unsafe { std::str::from_utf8_unchecked(&self.payload) })
    }

    /// Parse close frame payload
    pub fn parse_close(&self) -> Option<CloseReason> {
        if self.payload.len() < 2 {
            return None;
        }
        let code = u16::from_be_bytes([self.payload[0], self.payload[1]]);
        let reason = if self.payload.len() > 2 {
            String::from_utf8_lossy(&self.payload[2..]).into_owned()
        } else {
            String::new()
        };
        Some(CloseReason::new(code, reason))
    }
}

/// Frame parser state machine
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParseState {
    /// Waiting for header bytes
    Header,
    /// Waiting for extended payload length (2 bytes)
    ExtendedLen16,
    /// Waiting for extended payload length (8 bytes)
    ExtendedLen64,
    /// Waiting for mask (4 bytes)
    Mask,
    /// Waiting for payload
    Payload,
    /// A limit change rejected an already accepted header.
    #[cfg(feature = "permessage-deflate")]
    FrameTooLarge,
}

/// High-performance frame parser
///
/// Designed for zero-copy parsing with minimal allocations.
/// Uses a state machine to handle partial reads efficiently.
pub struct FrameParser {
    state: ParseState,
    /// Partial header data
    header_buf: [u8; 14],
    header_len: usize,
    /// Parsed header (once complete)
    header: Option<FrameHeader>,
    /// Maximum frame size
    max_frame_size: usize,
    /// Whether to expect masked frames (server mode)
    expect_masked: bool,
    /// Whether RSV1 is allowed on text and binary frames (compression enabled)
    allow_rsv1: bool,
    /// Number of payload bytes at the front of the caller's buffer that have
    /// already been unmasked while waiting for the rest of the frame.
    payload_ready: usize,
}

/// Description of a frame whose header has been parsed but whose payload has
/// not fully arrived yet.
///
/// `ready` bytes at the front of the caller's buffer are already unmasked and
/// can be inspected (for example, for incremental UTF-8 validation) before the
/// frame completes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingPayload {
    /// Frame opcode
    pub opcode: OpCode,
    /// Final fragment flag
    pub fin: bool,
    /// RSV1 (compressed) flag
    pub rsv1: bool,
    /// Payload bytes already available and unmasked at the front of the buffer
    pub ready: usize,
    /// Total payload length of the frame
    pub total: usize,
}

impl FrameParser {
    /// Whether the next byte of input starts a new frame: no partial header or
    /// payload is held by the parser.
    #[inline]
    pub(crate) fn at_frame_boundary(&self) -> bool {
        self.state == ParseState::Header && self.header_len == 0 && self.payload_ready == 0
    }

    #[inline]
    pub(crate) fn expects_masked(&self) -> bool {
        self.expect_masked
    }

    #[inline]
    pub(crate) fn frame_limit(&self) -> usize {
        self.max_frame_size
    }

    /// Create a new frame parser
    pub fn new(max_frame_size: usize, expect_masked: bool) -> Self {
        Self {
            state: ParseState::Header,
            header_buf: [0; 14],
            header_len: 0,
            header: None,
            max_frame_size,
            expect_masked,
            allow_rsv1: false,
            payload_ready: 0,
        }
    }

    /// Create a new frame parser with compression support.
    ///
    /// RSV1 is accepted only on text and binary frames; control and continuation
    /// frames with RSV1 are rejected as soon as the base header is available.
    pub fn with_compression(max_frame_size: usize, expect_masked: bool) -> Self {
        Self {
            state: ParseState::Header,
            header_buf: [0; 14],
            header_len: 0,
            header: None,
            max_frame_size,
            expect_masked,
            allow_rsv1: true,
            payload_ready: 0,
        }
    }

    /// Describe the frame currently waiting for the rest of its payload.
    ///
    /// Returns `None` unless a header has been fully parsed and the payload is
    /// still incomplete. The first `ready` bytes of the buffer passed to the
    /// last [`FrameParser::parse`] call are the unmasked payload prefix.
    #[inline]
    pub fn pending_payload(&self) -> Option<PendingPayload> {
        if self.state != ParseState::Payload {
            return None;
        }
        let header = self.header.as_ref()?;
        Some(PendingPayload {
            opcode: header.opcode,
            fin: header.fin,
            rsv1: header.rsv1,
            ready: self.payload_ready,
            total: header.payload_len as usize,
        })
    }

    /// Update the reader limit without losing a partially received frame.
    #[cfg(feature = "permessage-deflate")]
    pub(crate) fn set_max_frame_size(&mut self, max_frame_size: usize) {
        self.max_frame_size = max_frame_size;
        // Splitting a compressed protocol can lower the frame limit after a
        // header was accepted. Check once here, not on every payload read.
        if self
            .header
            .as_ref()
            .is_some_and(|header| header.payload_len > max_frame_size as u64)
        {
            self.state = ParseState::FrameTooLarge;
        }
    }

    /// Enable or disable RSV1 (compression) support on text and binary frames.
    pub fn set_compression(&mut self, enabled: bool) {
        self.allow_rsv1 = enabled;
    }

    /// Reset parser state for next frame
    #[inline]
    fn reset(&mut self) {
        self.state = ParseState::Header;
        self.header_len = 0;
        self.header = None;
        self.payload_ready = 0;
    }

    /// Parse a frame from the buffer
    ///
    /// Returns:
    /// - Ok(Some(frame)) if a complete frame was parsed
    /// - Ok(None) if more data is needed
    /// - Err(e) if parsing failed
    #[inline(always)]
    pub fn parse(&mut self, buf: &mut BytesMut) -> Result<Option<Frame>> {
        if let Some((opcode, payload)) = self.try_parse_complete_unmasked_data(buf) {
            return Ok(Some(Frame {
                header: FrameHeader {
                    fin: true,
                    rsv1: false,
                    rsv2: false,
                    rsv3: false,
                    opcode,
                    masked: false,
                    payload_len: payload.len() as u64,
                    mask: None,
                },
                payload,
            }));
        }
        self.parse_after_complete_data_miss(buf)
    }

    /// Continue after the complete-data fast path misses, without classifying it twice.
    /// Typed readers share this path when they extract complete payloads directly.
    #[inline(always)]
    pub(crate) fn parse_after_complete_data_miss(
        &mut self,
        buf: &mut BytesMut,
    ) -> Result<Option<Frame>> {
        // Ultra-fast path for small unmasked frames (server->client)
        // This handles the common case without any state machine overhead
        if self.state == ParseState::Header && !self.expect_masked && buf.len() >= 2 {
            let b0 = buf[0];
            let b1 = buf[1];
            let len_byte = b1 & 0x7F;

            // Check: small frame, not masked, no extended length
            if len_byte <= 125 && (b1 & 0x80) == 0 {
                let payload_len = len_byte as usize;
                let total_len = 2 + payload_len;

                if buf.len() >= total_len {
                    // We have a complete small frame - parse it inline
                    let fin = b0 & 0x80 != 0;
                    let rsv1 = b0 & 0x40 != 0;
                    let rsv2 = b0 & 0x20 != 0;
                    let rsv3 = b0 & 0x10 != 0;

                    // Quick RSV validation
                    if (rsv1 && (!self.allow_rsv1 || !matches!(b0 & 0x0F, 0x1 | 0x2)))
                        || rsv2
                        || rsv3
                    {
                        return self.parse_slow(buf);
                    }

                    if let Some(opcode) = OpCode::from_u8(b0 & 0x0F) {
                        // Control frame fragmentation check
                        if opcode.is_control() && !fin {
                            return Err(Error::Protocol("control frame must not be fragmented"));
                        }

                        if payload_len > self.max_frame_size {
                            return Err(Error::FrameTooLarge);
                        }

                        // Extract payload
                        buf.advance(2);
                        let payload = buf.split_to(payload_len).freeze();

                        return Ok(Some(Frame {
                            header: FrameHeader {
                                fin,
                                rsv1,
                                rsv2,
                                rsv3,
                                opcode,
                                masked: false,
                                payload_len: payload_len as u64,
                                mask: None,
                            },
                            payload,
                        }));
                    }
                }
            }
        }

        // Ultra-fast path for small MASKED frames (client->server)
        // This handles the common case of small client messages efficiently
        if self.state == ParseState::Header && self.expect_masked && buf.len() >= 6 {
            let b0 = buf[0];
            let b1 = buf[1];
            let len_byte = b1 & 0x7F;

            // Check: small frame, masked, no extended length
            if len_byte <= 125 && (b1 & 0x80) != 0 {
                let payload_len = len_byte as usize;
                let total_len = 2 + 4 + payload_len; // header + mask + payload

                if buf.len() >= total_len {
                    // We have a complete small masked frame - parse it inline
                    let fin = b0 & 0x80 != 0;
                    let rsv1 = b0 & 0x40 != 0;
                    let rsv2 = b0 & 0x20 != 0;
                    let rsv3 = b0 & 0x10 != 0;

                    // Quick RSV validation
                    if (rsv1 && (!self.allow_rsv1 || !matches!(b0 & 0x0F, 0x1 | 0x2)))
                        || rsv2
                        || rsv3
                    {
                        return self.parse_slow(buf);
                    }

                    if let Some(opcode) = OpCode::from_u8(b0 & 0x0F) {
                        // Control frame fragmentation check
                        if opcode.is_control() && !fin {
                            return Err(Error::Protocol("control frame must not be fragmented"));
                        }

                        if payload_len > self.max_frame_size {
                            return Err(Error::FrameTooLarge);
                        }

                        // Extract mask
                        let mask = [buf[2], buf[3], buf[4], buf[5]];

                        // Extract and unmask payload
                        buf.advance(6);
                        let mut payload = buf.split_to(payload_len);
                        apply_mask(&mut payload, mask);

                        return Ok(Some(Frame {
                            header: FrameHeader {
                                fin,
                                rsv1,
                                rsv2,
                                rsv3,
                                opcode,
                                masked: true,
                                payload_len: payload_len as u64,
                                mask: Some(mask),
                            },
                            payload: payload.freeze(),
                        }));
                    }
                }
            }
        }

        self.parse_slow(buf)
    }

    /// Extract a complete, final, uncompressed Text/Binary payload for typed readers.
    /// A miss leaves both the input and incremental parser state untouched.
    #[inline(always)]
    pub(crate) fn try_parse_complete_unmasked_data(
        &mut self,
        buf: &mut BytesMut,
    ) -> Option<(OpCode, Bytes)> {
        if self.state != ParseState::Header || self.expect_masked || buf.len() < 2 {
            return None;
        }
        let b0 = buf[0];
        if !matches!(b0, 0x81 | 0x82) {
            return None;
        }
        // Complete unmasked text/binary frames with a 16-bit length
        // need no incremental parser state. All other headers retain the
        // slow path's validation order and partial-read behavior.
        let (header_len, payload_len) = match buf[1] {
            length @ 0..=125 => (2, length as usize),
            126 if buf.len() >= 4 => {
                let length = u16::from_be_bytes([buf[2], buf[3]]) as usize;
                if length < 126 {
                    return None;
                }
                (4, length)
            }
            _ => return None,
        };
        if payload_len > self.max_frame_size || buf.len() < header_len + payload_len {
            return None;
        }
        buf.advance(header_len);
        let payload = buf.split_to(payload_len).freeze();
        let opcode = if b0 == 0x81 {
            OpCode::Text
        } else {
            OpCode::Binary
        };
        Some((opcode, payload))
    }

    /// Slow path for frame parsing - handles all edge cases
    fn parse_slow(&mut self, buf: &mut BytesMut) -> Result<Option<Frame>> {
        const DEBUG: bool = false;
        loop {
            if DEBUG && !buf.is_empty() {
                eprintln!(
                    "[PARSER] State: {:?}, buf_len: {}, header_len: {}",
                    self.state,
                    buf.len(),
                    self.header_len
                );
            }
            match self.state {
                #[cfg(feature = "permessage-deflate")]
                ParseState::FrameTooLarge => return Err(Error::FrameTooLarge),
                ParseState::Header => {
                    if buf.len() < 2 {
                        return Ok(None);
                    }

                    // Fast path: try to parse header in one go
                    let b0 = buf[0];
                    let b1 = buf[1];

                    // Parse first byte
                    let fin = b0 & 0x80 != 0;
                    let rsv1 = b0 & 0x40 != 0;
                    let rsv2 = b0 & 0x20 != 0;
                    let rsv3 = b0 & 0x10 != 0;

                    // Check RSV bits (must be 0 unless extension negotiated)
                    // RSV1 is allowed only on the first data frame when compression is enabled.
                    if rsv1 && !self.allow_rsv1 {
                        return Err(Error::Protocol(
                            "RSV1 must be 0 (compression not negotiated)",
                        ));
                    }
                    if rsv2 || rsv3 {
                        return Err(Error::Protocol("RSV2 and RSV3 must be 0"));
                    }

                    let opcode =
                        OpCode::from_u8(b0 & 0x0F).ok_or(Error::InvalidFrame("invalid opcode"))?;
                    if rsv1 && !matches!(opcode, OpCode::Text | OpCode::Binary) {
                        return Err(Error::Protocol("RSV1 on control or continuation frame"));
                    }

                    // Control frames must not be fragmented
                    if opcode.is_control() && !fin {
                        return Err(Error::Protocol("control frame must not be fragmented"));
                    }

                    // Parse second byte
                    let masked = b1 & 0x80 != 0;
                    let len_byte = b1 & 0x7F;

                    // Validate masking
                    if self.expect_masked && !masked {
                        return Err(Error::Protocol("client frames must be masked"));
                    }
                    if !self.expect_masked && masked {
                        return Err(Error::Protocol("server frames must not be masked"));
                    }

                    // Determine payload length
                    let (payload_len, header_size) = if len_byte <= 125 {
                        (len_byte as u64, 2)
                    } else if len_byte == 126 {
                        if buf.len() < 4 {
                            // Need more data for extended length
                            self.header_buf[0] = b0;
                            self.header_buf[1] = b1;
                            self.header_len = 2;
                            buf.advance(2); // Consume the 2 bytes we saved
                            self.state = ParseState::ExtendedLen16;
                            return Ok(None);
                        }
                        let len = u16::from_be_bytes([buf[2], buf[3]]) as u64;
                        // Validate minimum length for 16-bit encoding
                        if len < 126 {
                            return Err(Error::Protocol("payload length not minimal"));
                        }
                        (len, 4)
                    } else {
                        // len_byte == 127
                        if buf.len() < 10 {
                            self.header_buf[0] = b0;
                            self.header_buf[1] = b1;
                            self.header_len = 2;
                            buf.advance(2); // Consume the 2 bytes we saved
                            self.state = ParseState::ExtendedLen64;
                            return Ok(None);
                        }
                        let len = u64::from_be_bytes([
                            buf[2], buf[3], buf[4], buf[5], buf[6], buf[7], buf[8], buf[9],
                        ]);
                        // Validate minimum length for 64-bit encoding
                        if len <= 0xFFFF {
                            return Err(Error::Protocol("payload length not minimal"));
                        }
                        // Validate MSB is 0
                        if len >> 63 != 0 {
                            return Err(Error::Protocol("payload length MSB must be 0"));
                        }
                        (len, 10)
                    };

                    // Control frame length check
                    if opcode.is_control() && payload_len > 125 {
                        return Err(Error::Protocol("control frame too large"));
                    }

                    // Frame size check
                    if payload_len > self.max_frame_size as u64 {
                        return Err(Error::FrameTooLarge);
                    }

                    // Get mask if needed
                    let total_header = header_size + if masked { 4 } else { 0 };
                    if buf.len() < total_header {
                        // Save partial header and advance buffer
                        let to_copy = buf.len().min(14);
                        self.header_buf[..to_copy].copy_from_slice(&buf[..to_copy]);
                        self.header_len = to_copy;
                        buf.advance(to_copy);

                        // Create header without mask before transitioning to Mask state
                        self.header = Some(FrameHeader {
                            fin,
                            rsv1,
                            rsv2,
                            rsv3,
                            opcode,
                            masked,
                            payload_len,
                            mask: None,
                        });

                        self.state = ParseState::Mask;
                        return Ok(None);
                    }

                    let mask = if masked {
                        Some([
                            buf[header_size],
                            buf[header_size + 1],
                            buf[header_size + 2],
                            buf[header_size + 3],
                        ])
                    } else {
                        None
                    };

                    // We have the complete header
                    buf.advance(total_header);

                    let header = FrameHeader {
                        fin,
                        rsv1,
                        rsv2,
                        rsv3,
                        opcode,
                        masked,
                        payload_len,
                        mask,
                    };
                    // Complete frames need no intermediate parser state. All
                    // length and header checks above also apply to this path.
                    let payload_len = payload_len as usize;
                    if buf.len() >= payload_len {
                        let mut payload = buf.split_to(payload_len);
                        if let Some(mask) = mask {
                            apply_mask(&mut payload, mask);
                        }
                        return Ok(Some(Frame {
                            header,
                            payload: payload.freeze(),
                        }));
                    }

                    self.header = Some(header);
                    self.state = ParseState::Payload;
                }

                ParseState::ExtendedLen16 => {
                    // Need bytes 2 and 3 for 16-bit length (total 4 bytes for header so far)
                    let target_len = 4;
                    let needed = target_len - self.header_len;
                    if buf.len() < needed {
                        // Copy what we have and advance buffer
                        let to_copy = buf.len();
                        self.header_buf[self.header_len..self.header_len + to_copy]
                            .copy_from_slice(&buf[..to_copy]);
                        self.header_len += to_copy;
                        buf.advance(to_copy);
                        return Ok(None);
                    }

                    // Copy remaining length bytes
                    self.header_buf[self.header_len..target_len].copy_from_slice(&buf[..needed]);
                    buf.advance(needed);
                    self.header_len = target_len;

                    let payload_len =
                        u16::from_be_bytes([self.header_buf[2], self.header_buf[3]]) as u64;

                    if payload_len < 126 {
                        return Err(Error::Protocol("payload length not minimal"));
                    }

                    // Continue to mask parsing
                    self.parse_header_with_len(payload_len)?;

                    if self.header.as_ref().unwrap().masked {
                        self.state = ParseState::Mask;
                    } else {
                        self.state = ParseState::Payload;
                    }
                }

                ParseState::ExtendedLen64 => {
                    // Need bytes 2-9 for 64-bit length (total 10 bytes for header so far)
                    let target_len = 10;
                    let needed = target_len - self.header_len;
                    if buf.len() < needed {
                        // Copy what we have and advance buffer
                        let to_copy = buf.len();
                        self.header_buf[self.header_len..self.header_len + to_copy]
                            .copy_from_slice(&buf[..to_copy]);
                        self.header_len += to_copy;
                        buf.advance(to_copy);
                        return Ok(None);
                    }

                    self.header_buf[self.header_len..target_len].copy_from_slice(&buf[..needed]);
                    buf.advance(needed);
                    self.header_len = target_len;

                    let payload_len = u64::from_be_bytes([
                        self.header_buf[2],
                        self.header_buf[3],
                        self.header_buf[4],
                        self.header_buf[5],
                        self.header_buf[6],
                        self.header_buf[7],
                        self.header_buf[8],
                        self.header_buf[9],
                    ]);

                    if payload_len <= 0xFFFF {
                        return Err(Error::Protocol("payload length not minimal"));
                    }
                    if payload_len >> 63 != 0 {
                        return Err(Error::Protocol("payload length MSB must be 0"));
                    }

                    self.parse_header_with_len(payload_len)?;

                    if self.header.as_ref().unwrap().masked {
                        self.state = ParseState::Mask;
                    } else {
                        self.state = ParseState::Payload;
                    }
                }

                ParseState::Mask => {
                    let header = self.header.as_mut().unwrap();
                    // Calculate base header size (before mask)
                    let header_base = if header.payload_len > MEDIUM_MESSAGE_THRESHOLD as u64 {
                        10 // 2 + 8 bytes for 64-bit length
                    } else if header.payload_len > SMALL_MESSAGE_THRESHOLD as u64 {
                        4 // 2 + 2 bytes for 16-bit length
                    } else {
                        2 // just the 2 base bytes
                    };
                    // Total header with mask is header_base + 4
                    let target_len = header_base + 4;
                    let needed = target_len - self.header_len;

                    if DEBUG {
                        eprintln!(
                            "[PARSER] Mask state: header_base={}, target_len={}, header_len={}, needed={}, payload_len={}",
                            header_base, target_len, self.header_len, needed, header.payload_len
                        );
                        eprintln!(
                            "[PARSER] header_buf so far: {:?}",
                            &self.header_buf[..self.header_len]
                        );
                    }

                    if buf.len() < needed {
                        // Copy what we have and advance buffer
                        let to_copy = buf.len();
                        self.header_buf[self.header_len..self.header_len + to_copy]
                            .copy_from_slice(&buf[..to_copy]);
                        self.header_len += to_copy;
                        buf.advance(to_copy);
                        return Ok(None);
                    }

                    // Copy remaining bytes needed to complete the mask
                    self.header_buf[self.header_len..target_len].copy_from_slice(&buf[..needed]);
                    buf.advance(needed);
                    self.header_len = target_len;

                    // Extract mask from header_buf at the correct position
                    header.mask = Some([
                        self.header_buf[header_base],
                        self.header_buf[header_base + 1],
                        self.header_buf[header_base + 2],
                        self.header_buf[header_base + 3],
                    ]);

                    self.state = ParseState::Payload;
                }

                ParseState::Payload => {
                    let header = self.header.as_ref().unwrap();
                    let payload_len = header.payload_len as usize;

                    if DEBUG {
                        eprintln!(
                            "[PARSER] Payload state: need {} bytes, have {} bytes (opcode: {:?}, fin: {}, rsv1: {})",
                            payload_len,
                            buf.len(),
                            header.opcode,
                            header.fin,
                            header.rsv1
                        );
                        if !buf.is_empty() {
                            eprintln!(
                                "[PARSER] First 16 bytes of buffer: {:?}",
                                &buf[..buf.len().min(16)]
                            );
                        }
                    }

                    if buf.len() < payload_len {
                        if DEBUG {
                            eprintln!("[PARSER] Not enough payload data, waiting...");
                        }
                        // Streaming unmask: make the bytes that already arrived
                        // readable so callers can validate them before the frame
                        // completes (fail-fast UTF-8) and so the final unmask only
                        // touches the tail.
                        let available = buf.len();
                        let ready = self.payload_ready;
                        if available > ready {
                            if let Some(mask) = header.mask {
                                apply_mask_offset(&mut buf[ready..available], mask, ready);
                            }
                            self.payload_ready = available;
                        }
                        return Ok(None);
                    }

                    if DEBUG {
                        eprintln!(
                            "[PARSER] Extracting payload of {} bytes, buf will have {} bytes remaining",
                            payload_len,
                            buf.len() - payload_len
                        );
                    }

                    // Extract and unmask the part of the payload that was not
                    // already unmasked while streaming.
                    let mask = header.mask;
                    let ready = self.payload_ready;
                    let mut payload = buf.split_to(payload_len);

                    if let Some(mask) = mask
                        && ready < payload_len
                    {
                        apply_mask_offset(&mut payload[ready..], mask, ready);
                    }

                    let frame = Frame {
                        header: self.header.take().unwrap(),
                        payload: payload.freeze(),
                    };

                    if DEBUG {
                        eprintln!(
                            "[PARSER] Frame complete! Resetting parser state. Buffer now has {} bytes",
                            buf.len()
                        );
                    }

                    self.reset();
                    return Ok(Some(frame));
                }
            }
        }
    }

    /// Parse header from saved buffer with known length
    fn parse_header_with_len(&mut self, payload_len: u64) -> Result<()> {
        let b0 = self.header_buf[0];
        let b1 = self.header_buf[1];

        let fin = b0 & 0x80 != 0;
        let rsv1 = b0 & 0x40 != 0;
        let rsv2 = b0 & 0x20 != 0;
        let rsv3 = b0 & 0x10 != 0;
        let opcode = OpCode::from_u8(b0 & 0x0F).ok_or(Error::InvalidFrame("invalid opcode"))?;
        let masked = b1 & 0x80 != 0;

        if opcode.is_control() && payload_len > 125 {
            return Err(Error::Protocol("control frame too large"));
        }

        if payload_len > self.max_frame_size as u64 {
            return Err(Error::FrameTooLarge);
        }

        self.header = Some(FrameHeader {
            fin,
            rsv1,
            rsv2,
            rsv3,
            opcode,
            masked,
            payload_len,
            mask: None,
        });

        Ok(())
    }
}

/// Encode a frame into a buffer
///
/// This is the fast path for frame encoding. For masked frames (client mode),
/// the payload will be copied and masked.
#[inline(always)]
pub fn encode_frame(
    buf: &mut BytesMut,
    opcode: OpCode,
    payload: &[u8],
    fin: bool,
    mask: Option<[u8; 4]>,
) {
    encode_frame_with_rsv(buf, opcode, payload, fin, mask, false)
}

/// Encode only a WebSocket frame header into a buffer.
///
/// This is useful for zero-copy writes where the header and payload are sent
/// with vectored I/O instead of copying the payload into a combined buffer.
#[inline]
pub fn encode_frame_header(
    buf: &mut BytesMut,
    opcode: OpCode,
    payload_len: usize,
    fin: bool,
    mask: Option<[u8; 4]>,
) {
    encode_frame_header_with_rsv(buf, opcode, payload_len, fin, mask, false)
}

/// Encode only a WebSocket frame header with RSV1 bit control.
#[inline]
pub fn encode_frame_header_with_rsv(
    buf: &mut BytesMut,
    opcode: OpCode,
    payload_len: usize,
    fin: bool,
    mask: Option<[u8; 4]>,
    rsv1: bool,
) {
    let header = FrameHeader {
        fin,
        rsv1,
        rsv2: false,
        rsv3: false,
        opcode,
        masked: mask.is_some(),
        payload_len: payload_len as u64,
        mask,
    };
    header.encode(buf);
}

/// Encode a frame with RSV1 bit control (for compression)
///
/// When `rsv1` is true, sets the RSV1 bit indicating compressed data.
#[inline(always)]
pub fn encode_frame_with_rsv(
    buf: &mut BytesMut,
    opcode: OpCode,
    payload: &[u8],
    fin: bool,
    mask: Option<[u8; 4]>,
    rsv1: bool,
) {
    let payload_len = payload.len();

    // Calculate header size
    let ext_len_size = if payload_len > MEDIUM_MESSAGE_THRESHOLD {
        8
    } else if payload_len > SMALL_MESSAGE_THRESHOLD {
        2
    } else {
        0
    };
    let mask_size = if mask.is_some() { 4 } else { 0 };
    let header_size = 2 + ext_len_size + mask_size;
    let total_size = header_size + payload_len;

    // Reserve space for header + payload
    buf.reserve(total_size);

    // SAFETY: We just reserved enough space, and we'll set the length after writing
    unsafe {
        let base = buf.as_mut_ptr().add(buf.len());
        let mut offset = 0;

        // First byte: FIN + RSV1 + opcode
        let mut b0 = opcode as u8;
        if fin {
            b0 |= 0x80;
        }
        if rsv1 {
            b0 |= 0x40;
        }
        base.add(offset).write(b0);
        offset += 1;

        // Second byte: mask flag + length
        let mask_bit = if mask.is_some() { 0x80u8 } else { 0x00u8 };

        if payload_len <= SMALL_MESSAGE_THRESHOLD {
            base.add(offset).write(mask_bit | payload_len as u8);
            offset += 1;
        } else if payload_len <= MEDIUM_MESSAGE_THRESHOLD {
            base.add(offset).write(mask_bit | 126);
            offset += 1;
            let len_bytes = (payload_len as u16).to_be_bytes();
            std::ptr::copy_nonoverlapping(len_bytes.as_ptr(), base.add(offset), 2);
            offset += 2;
        } else {
            base.add(offset).write(mask_bit | 127);
            offset += 1;
            let len_bytes = (payload_len as u64).to_be_bytes();
            std::ptr::copy_nonoverlapping(len_bytes.as_ptr(), base.add(offset), 8);
            offset += 8;
        }

        // Mask and payload
        if let Some(m) = mask {
            // Write mask
            std::ptr::copy_nonoverlapping(m.as_ptr(), base.add(offset), 4);
            offset += 4;

            // Copy and mask payload in a single pass
            let payload_dst = base.add(offset);
            // SAFETY: The reserved destination is disjoint from payload. Its
            // spare capacity is writable but must not be read before initialization.
            let destination =
                std::slice::from_raw_parts_mut(payload_dst.cast::<MaybeUninit<u8>>(), payload_len);
            encode_payload_masked_inline(destination, payload, m);
        } else {
            // Fast path: just copy payload
            std::ptr::copy_nonoverlapping(payload.as_ptr(), base.add(offset), payload_len);
        }

        // Update buffer length
        buf.set_len(buf.len() + total_size);
    }
}

/// Inline masking during copy - single pass for masked frames.
///
/// Disjoint slices expose the copy's aliasing contract to the optimizer. Like
/// `apply_mask_words`, fixed-size blocks leave vectorization and unrolling to
/// LLVM. The destination may be uninitialized: only stores may access it.
#[inline(always)]
fn encode_payload_masked_inline(dst: &mut [MaybeUninit<u8>], src: &[u8], mask: [u8; 4]) {
    if src.len() >= 256 {
        copy_mask_long(dst, src, mask);
    } else {
        copy_mask_words(dst, src, mask);
    }
}

// Keep the long vector loop out of frame-encoding call sites while allowing
// short payloads to retain caller specialization.
#[inline(never)]
fn copy_mask_long(dst: &mut [MaybeUninit<u8>], src: &[u8], mask: [u8; 4]) {
    assert_eq!(dst.len(), src.len());
    let mask_u32 = u32::from_ne_bytes(mask);
    let mask_u64 = u64::from(mask_u32) | (u64::from(mask_u32) << 32);
    let (dst_blocks, dst_tail) = dst.as_chunks_mut::<256>();
    let (src_blocks, src_tail) = src.as_chunks::<256>();
    for (dst, src) in dst_blocks.iter_mut().zip(src_blocks) {
        copy_mask_block(dst, src, mask_u64);
    }
    // Full blocks preserve mask phase zero; reuse the short path for the tail.
    copy_mask_words(dst_tail, src_tail, mask);
}

#[inline(always)]
fn copy_mask_words(dst: &mut [MaybeUninit<u8>], src: &[u8], mask: [u8; 4]) {
    assert_eq!(dst.len(), src.len());
    let mask_u32 = u32::from_ne_bytes(mask);
    let mask_u64 = u64::from(mask_u32) | (u64::from(mask_u32) << 32);
    let (dst_blocks, mut dst_tail) = dst.as_chunks_mut::<64>();
    let (src_blocks, mut src_tail) = src.as_chunks::<64>();
    for (dst, src) in dst_blocks.iter_mut().zip(src_blocks) {
        copy_mask_block(dst, src, mask_u64);
    }

    // Fixed-size tails avoid a vector loop with a runtime lane mask for just
    // one or two words. Each block preserves mask phase zero.
    if let Some((src, rest)) = src_tail.split_first_chunk::<32>() {
        let (dst, tail) = dst_tail
            .split_first_chunk_mut::<32>()
            .expect("equal copy lengths");
        copy_mask_block(dst, src, mask_u64);
        src_tail = rest;
        dst_tail = tail;
    }
    if let Some((src, rest)) = src_tail.split_first_chunk::<16>() {
        let (dst, tail) = dst_tail
            .split_first_chunk_mut::<16>()
            .expect("equal copy lengths");
        copy_mask_block(dst, src, mask_u64);
        src_tail = rest;
        dst_tail = tail;
    }
    // Process 8-byte chunk if remaining.
    if let Some((src, rest)) = src_tail.split_first_chunk::<8>() {
        let (dst, tail) = dst_tail
            .split_first_chunk_mut::<8>()
            .expect("equal copy lengths");
        copy_mask_block(dst, src, mask_u64);
        src_tail = rest;
        dst_tail = tail;
    }

    // Process 4-byte chunk if remaining.
    let (dst_words, dst_tail) = dst_tail.as_chunks_mut::<4>();
    let (src_words, src_tail) = src_tail.as_chunks::<4>();
    for (dst, src) in dst_words.iter_mut().zip(src_words) {
        let word = (u32::from_ne_bytes(*src) ^ u32::from_ne_bytes(mask)).to_ne_bytes();
        for (dst, byte) in dst.iter_mut().zip(word) {
            dst.write(byte);
        }
    }

    // Process remaining bytes.
    for (i, (dst, src)) in dst_tail.iter_mut().zip(src_tail).enumerate() {
        dst.write(src ^ mask[i]);
    }
}

/// Mask complete words without reading the possibly uninitialized destination.
#[inline]
fn copy_mask_block<const N: usize>(dst: &mut [MaybeUninit<u8>; N], src: &[u8; N], mask: u64) {
    for (dst, src) in dst
        .as_chunks_mut::<8>()
        .0
        .iter_mut()
        .zip(src.as_chunks::<8>().0)
    {
        let word = (u64::from_ne_bytes(*src) ^ mask).to_ne_bytes();
        for (dst, byte) in dst.iter_mut().zip(word) {
            dst.write(byte);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_mask_preserves_destination_boundaries() {
        let mask = [0x37, 0xfa, 0x21, 0x3d];
        for len in 0..=513 {
            for offset in 0..16 {
                // The payload ends at the allocation boundary, without readable padding.
                let source: Box<[u8]> = (0..offset + len).map(|i| (i * 37 + 17) as u8).collect();
                let payload = &source[offset..];
                let mut destination = vec![MaybeUninit::new(0xa5); offset + len + 16];
                encode_payload_masked_inline(&mut destination[offset..offset + len], payload, mask);
                // SAFETY: Sentinels were initialized above; the helper writes every
                // byte of the payload range.
                let destination: Vec<_> = destination
                    .into_iter()
                    .map(|b| unsafe { b.assume_init() })
                    .collect();
                let expected: Vec<_> = payload
                    .iter()
                    .enumerate()
                    .map(|(i, b)| b ^ mask[i & 3])
                    .collect();
                assert_eq!(&destination[offset..offset + len], expected);
                assert!(destination[..offset].iter().all(|b| *b == 0xa5));
                assert!(destination[offset + len..].iter().all(|b| *b == 0xa5));
            }
        }
    }

    #[test]
    fn copy_mask_initializes_exact_destination() {
        let mask = [0x37, 0xfa, 0x21, 0x3d];
        for len in 0..=513 {
            let source: Box<[u8]> = (0..len).map(|i| (i * 37 + 17) as u8).collect();
            let mut destination = Box::<[u8]>::new_uninit_slice(len);
            encode_payload_masked_inline(&mut destination, &source, mask);
            // SAFETY: The helper initializes every byte, including all remainders.
            let destination = unsafe { destination.assume_init() };
            let expected: Vec<_> = source
                .iter()
                .enumerate()
                .map(|(i, b)| b ^ mask[i & 3])
                .collect();
            assert_eq!(&*destination, expected);
        }
    }

    #[test]
    fn test_opcode() {
        assert!(OpCode::Ping.is_control());
        assert!(OpCode::Pong.is_control());
        assert!(OpCode::Close.is_control());
        assert!(!OpCode::Text.is_control());
        assert!(!OpCode::Binary.is_control());
        assert!(OpCode::Text.is_data());
        assert!(OpCode::Binary.is_data());
        assert!(OpCode::Continuation.is_data());
    }

    #[test]
    fn test_parse_small_unmasked() {
        let mut parser = FrameParser::new(1024 * 1024, false);
        let mut buf = BytesMut::from(&[0x81, 0x05, b'h', b'e', b'l', b'l', b'o'][..]);

        let frame = parser.parse(&mut buf).unwrap().unwrap();
        assert!(frame.header.fin);
        assert_eq!(frame.header.opcode, OpCode::Text);
        assert_eq!(frame.payload.as_ref(), b"hello");
    }

    #[test]
    fn test_parse_small_masked() {
        let mut parser = FrameParser::new(1024 * 1024, true);
        let mask = [0x37, 0xfa, 0x21, 0x3d];

        // "Hello" masked with the above key
        let mut payload = *b"Hello";
        apply_mask(&mut payload, mask);

        let mut buf = BytesMut::new();
        buf.put_u8(0x81); // FIN + Text
        buf.put_u8(0x85); // Masked + length 5
        buf.put_slice(&mask);
        buf.put_slice(&payload);

        let frame = parser.parse(&mut buf).unwrap().unwrap();
        assert_eq!(frame.payload.as_ref(), b"Hello");
    }

    #[test]
    fn test_parse_medium_length() {
        let mut parser = FrameParser::new(1024 * 1024, false);
        let payload = vec![0x42u8; 200];

        let mut buf = BytesMut::new();
        buf.put_u8(0x82); // FIN + Binary
        buf.put_u8(126); // Extended length marker
        buf.put_u16(200); // Actual length
        buf.put_slice(&payload);

        let frame = parser.parse(&mut buf).unwrap().unwrap();
        assert_eq!(frame.header.opcode, OpCode::Binary);
        assert_eq!(frame.payload.len(), 200);
    }

    #[test]
    fn test_encode_frame() {
        let mut buf = BytesMut::new();
        encode_frame(&mut buf, OpCode::Text, b"hello", true, None);

        assert_eq!(buf[0], 0x81); // FIN + Text
        assert_eq!(buf[1], 0x05); // Length 5
        assert_eq!(&buf[2..], b"hello");
    }

    #[test]
    fn test_encode_frame_header_matches_frame_prefix() {
        let payload = vec![0x42; 8192];
        let mut frame = BytesMut::new();
        let mut header = BytesMut::new();

        encode_frame(&mut frame, OpCode::Binary, &payload, true, None);
        encode_frame_header(&mut header, OpCode::Binary, payload.len(), true, None);

        assert_eq!(&frame[..header.len()], &header[..]);
        assert_eq!(&frame[header.len()..], &payload);
    }

    #[test]
    fn test_encode_frame_masked() {
        let mask = [0x01, 0x02, 0x03, 0x04];
        let mut buf = BytesMut::new();
        encode_frame(&mut buf, OpCode::Text, b"test", true, Some(mask));

        assert_eq!(buf[0], 0x81); // FIN + Text
        assert_eq!(buf[1], 0x84); // Masked + Length 4
        assert_eq!(&buf[2..6], &mask);

        // Unmask and verify
        let mut payload = buf[6..].to_vec();
        apply_mask(&mut payload, mask);
        assert_eq!(&payload, b"test");
    }

    #[test]
    fn test_control_frame_fragmentation() {
        let mut parser = FrameParser::new(1024, false);
        let mut buf = BytesMut::from(&[0x09, 0x00][..]); // Ping, FIN=0 (invalid)
        buf[0] = 0x09; // Ping without FIN

        let result = parser.parse(&mut buf);
        assert!(result.is_err());
    }

    #[test]
    fn test_close_frame() {
        let frame = Frame::close(1000, "goodbye");
        assert_eq!(frame.header.opcode, OpCode::Close);

        let close = frame.parse_close().unwrap();
        assert_eq!(close.code, 1000);
        assert_eq!(close.reason, "goodbye");
    }
}
