// SPDX-License-Identifier: MIT

//! Binary length-prefixed vsock wire protocol between guest and host display proxies.
//!
//! Each frame is encoded on the wire as:
//! `[u32_le payload_len, u8 tag, payload...]`

use std::collections::VecDeque;
use std::error::Error;
use std::fmt;
use std::io;
use std::os::fd::BorrowedFd;
use std::str::Utf8Error;

use rustix::io::Errno;

use crate::redeem::DisplayToken;
use crate::wayland::wire::MAX_PAYLOAD_LEN as MAX_WL_PAYLOAD_LEN;
use crate::{FlushStatus, ReadStatus};

/// Current version of the guest-to-host display vsock protocol.
pub const PROTOCOL_VERSION: u32 = 1;

/// Fixed byte length of a frame header (`u32_le payload_len` + `u8 tag`).
pub const FRAME_HEADER_LEN: usize = 5;

/// Upper bound on a single vsock frame payload to reject corrupt framing lengths before allocating.
pub const MAX_FRAME_PAYLOAD_LEN: usize = 64 * 1024 * 1024;

const READ_CHUNK_LEN: usize = 16 * 1024;
const COMPACT_THRESHOLD: usize = 4096;

/// Messages sent from the guest Wayland proxy to the host display proxy over vsock.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GuestToHost {
    /// Initial handshake declaring the guest's protocol version.
    Hello {
        /// Supported protocol version ([`PROTOCOL_VERSION`]).
        protocol_version: u32,
    },
    /// Standard fd-free Wayland client-to-server request.
    WlMessage {
        /// Target Wayland object ID.
        object_id: u32,
        /// Interface-relative request opcode.
        opcode: u16,
        /// Native-endian Wayland payload bytes (4-byte aligned).
        payload: Vec<u8>,
    },
    /// Replacement for `zwp_linux_buffer_params_v1.add` carrying a `ftlproxy` token instead of an fd.
    DmabufAdd {
        /// `zwp_linux_buffer_params_v1` object ID.
        params_id: u32,
        /// Exported host `dma-buf` token from `/dev/ftlproxy-display`.
        token: DisplayToken,
        /// Plane index.
        plane_idx: u32,
        /// Plane byte offset.
        offset: u32,
        /// Plane row stride in bytes.
        stride: u32,
        /// High 32 bits of DRM format modifier.
        modifier_hi: u32,
        /// Low 32 bits of DRM format modifier.
        modifier_lo: u32,
    },
    /// Replacement for `wp_linux_drm_syncobj_manager_v1.import_timeline` carrying a token instead of an fd.
    SyncobjImportTimeline {
        /// `wp_linux_drm_syncobj_manager_v1` object ID.
        manager_id: u32,
        /// Newly allocated `wp_linux_drm_syncobj_timeline_v1` object ID.
        timeline_id: u32,
        /// Exported host `drm_syncobj` token from `/dev/ftlproxy-display`.
        token: DisplayToken,
    },
    /// Replacement for `wl_shm.create_pool` requesting a host-side backing memfd.
    ShmCreatePool {
        /// `wl_shm` object ID.
        shm_id: u32,
        /// Newly allocated `wl_shm_pool` object ID.
        pool_id: u32,
        /// Initial size of the shared memory pool in bytes.
        size: i32,
    },
    /// Copies pixel bytes written by the guest into the host-side backing memfd of a `wl_shm` `wl_buffer`.
    ShmBufferWrite {
        /// Target `wl_buffer` object ID created from a `wl_shm_pool`.
        buffer_id: u32,
        /// Byte offset inside the backing pool memfd.
        offset: u32,
        /// Raw bytes to write at `offset`.
        bytes: Vec<u8>,
    },
}

/// Messages sent from the host display proxy to the guest Wayland proxy over vsock.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostToGuest {
    /// Handshake acknowledgment from the host proxy.
    HelloAck {
        /// Negotiated protocol version ([`PROTOCOL_VERSION`]).
        protocol_version: u32,
    },
    /// Standard fd-free Wayland server-to-client event.
    WlMessage {
        /// Target Wayland object ID.
        object_id: u32,
        /// Interface-relative event opcode.
        opcode: u16,
        /// Native-endian Wayland payload bytes (4-byte aligned).
        payload: Vec<u8>,
    },
    /// Replacement for `wl_keyboard.keymap` carrying keymap contents inline instead of an fd.
    KeyboardKeymap {
        /// `wl_keyboard` object ID.
        keyboard_id: u32,
        /// Keymap format enum value (`wl_keyboard.keymap_format`).
        format: u32,
        /// Declared keymap size in bytes.
        size: u32,
        /// Raw keymap bytes to materialize into a guest memfd.
        bytes: Vec<u8>,
    },
    /// Replacement for `zwp_linux_dmabuf_feedback_v1.format_table` carrying table contents inline.
    DmabufFeedbackFormatTable {
        /// `zwp_linux_dmabuf_feedback_v1` object ID.
        feedback_id: u32,
        /// Declared table size in bytes.
        size: u32,
        /// Raw format-table bytes to materialize into a guest memfd.
        bytes: Vec<u8>,
    },
    /// Host rejected the connection or display request (e.g. policy `off` or user denial).
    Rejected {
        /// Human-readable rejection reason.
        reason: String,
    },
}

/// Errors produced while encoding, reading, writing, or decoding vsock frames.
#[derive(Debug)]
pub enum VsockProtoError {
    /// Underlying stream I/O error.
    Io(io::Error),
    /// A write returned 0 bytes.
    WriteZero,
    /// Peer closed the connection mid-frame.
    UnexpectedEof,
    /// Frame payload exceeded [`MAX_FRAME_PAYLOAD_LEN`].
    FrameTooLarge {
        /// Advertised or encoded payload length in bytes.
        len: usize,
        /// Maximum allowed payload length in bytes.
        max: usize,
    },
    /// Unrecognized frame tag byte.
    UnknownTag(u8),
    /// Frame payload length did not match the expected fixed or minimum layout for its tag.
    InvalidPayloadLength {
        /// Tag byte of the frame.
        tag: u8,
        /// Actual payload length in bytes.
        len: usize,
    },
    /// `WlMessage` payload was unaligned or exceeded Wayland's `u16::MAX - 8` payload limit.
    InvalidWaylandPayload(usize),
    /// `Rejected` reason was not valid UTF-8.
    InvalidUtf8(Utf8Error),
}

impl fmt::Display for VsockProtoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(_) => f.write_str("vsock stream I/O error"),
            Self::WriteZero => f.write_str("vsock write returned zero bytes"),
            Self::UnexpectedEof => f.write_str("vsock peer closed connection mid-frame"),
            Self::FrameTooLarge { len, max } => {
                write!(f, "vsock frame payload length {len} exceeds maximum {max}")
            }
            Self::UnknownTag(tag) => write!(f, "unknown vsock frame tag: {tag}"),
            Self::InvalidPayloadLength { tag, len } => {
                write!(f, "invalid payload length {len} for vsock frame tag {tag}")
            }
            Self::InvalidWaylandPayload(len) => {
                write!(
                    f,
                    "invalid embedded Wayland payload length {len} in vsock frame"
                )
            }
            Self::InvalidUtf8(_) => f.write_str("vsock UTF-8 string field is not valid UTF-8"),
        }
    }
}

impl Error for VsockProtoError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::InvalidUtf8(err) => Some(err),
            Self::WriteZero
            | Self::UnexpectedEof
            | Self::FrameTooLarge { .. }
            | Self::UnknownTag(_)
            | Self::InvalidPayloadLength { .. }
            | Self::InvalidWaylandPayload(_) => None,
        }
    }
}

/// Trait implemented by message enums framed over the vsock display channel.
pub trait FrameMessage: Sized {
    /// Returns the wire tag byte for this message variant.
    fn tag(&self) -> u8;

    /// Appends the raw payload bytes (without the 5-byte frame header) into `out`.
    ///
    /// # Errors
    ///
    /// Fails if an embedded Wayland payload is unaligned or exceeds maximum length.
    fn encode_payload(&self, out: &mut Vec<u8>) -> Result<(), VsockProtoError>;

    /// Decodes a message from its tag byte and payload slice.
    ///
    /// # Errors
    ///
    /// Fails if the tag is unknown or the payload is malformed.
    fn decode_payload(tag: u8, payload: &[u8]) -> Result<Self, VsockProtoError>;
}

const G2H_HELLO: u8 = 1;
const G2H_WL_MESSAGE: u8 = 2;
const G2H_DMABUF_ADD: u8 = 3;
const G2H_SYNCOBJ_IMPORT_TIMELINE: u8 = 4;
const G2H_SHM_CREATE_POOL: u8 = 5;
const G2H_SHM_BUFFER_WRITE: u8 = 6;

const H2G_HELLO_ACK: u8 = 1;
const H2G_WL_MESSAGE: u8 = 2;
const H2G_KEYBOARD_KEYMAP: u8 = 3;
const H2G_DMABUF_FEEDBACK_FORMAT_TABLE: u8 = 4;
const H2G_REJECTED: u8 = 5;

fn validate_wl_payload(len: usize) -> Result<(), VsockProtoError> {
    if !len.is_multiple_of(4) || len > MAX_WL_PAYLOAD_LEN {
        return Err(VsockProtoError::InvalidWaylandPayload(len));
    }
    Ok(())
}

fn read_u32_le(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

fn read_i32_le(bytes: &[u8], offset: usize) -> i32 {
    i32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

fn read_u16_le(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

impl FrameMessage for GuestToHost {
    fn tag(&self) -> u8 {
        match self {
            Self::Hello { .. } => G2H_HELLO,
            Self::WlMessage { .. } => G2H_WL_MESSAGE,
            Self::DmabufAdd { .. } => G2H_DMABUF_ADD,
            Self::SyncobjImportTimeline { .. } => G2H_SYNCOBJ_IMPORT_TIMELINE,
            Self::ShmCreatePool { .. } => G2H_SHM_CREATE_POOL,
            Self::ShmBufferWrite { .. } => G2H_SHM_BUFFER_WRITE,
        }
    }

    fn encode_payload(&self, out: &mut Vec<u8>) -> Result<(), VsockProtoError> {
        match self {
            Self::Hello { protocol_version } => {
                out.extend_from_slice(&protocol_version.to_le_bytes());
            }
            Self::WlMessage {
                object_id,
                opcode,
                payload,
            } => {
                validate_wl_payload(payload.len())?;
                out.extend_from_slice(&object_id.to_le_bytes());
                out.extend_from_slice(&opcode.to_le_bytes());
                out.extend_from_slice(payload);
            }
            Self::DmabufAdd {
                params_id,
                token,
                plane_idx,
                offset,
                stride,
                modifier_hi,
                modifier_lo,
            } => {
                out.extend_from_slice(&params_id.to_le_bytes());
                out.extend_from_slice(&token.0);
                out.extend_from_slice(&plane_idx.to_le_bytes());
                out.extend_from_slice(&offset.to_le_bytes());
                out.extend_from_slice(&stride.to_le_bytes());
                out.extend_from_slice(&modifier_hi.to_le_bytes());
                out.extend_from_slice(&modifier_lo.to_le_bytes());
            }
            Self::SyncobjImportTimeline {
                manager_id,
                timeline_id,
                token,
            } => {
                out.extend_from_slice(&manager_id.to_le_bytes());
                out.extend_from_slice(&timeline_id.to_le_bytes());
                out.extend_from_slice(&token.0);
            }
            Self::ShmCreatePool {
                shm_id,
                pool_id,
                size,
            } => {
                out.extend_from_slice(&shm_id.to_le_bytes());
                out.extend_from_slice(&pool_id.to_le_bytes());
                out.extend_from_slice(&size.to_le_bytes());
            }
            Self::ShmBufferWrite {
                buffer_id,
                offset,
                bytes,
            } => {
                out.extend_from_slice(&buffer_id.to_le_bytes());
                out.extend_from_slice(&offset.to_le_bytes());
                out.extend_from_slice(bytes);
            }
        }
        Ok(())
    }

    fn decode_payload(tag: u8, payload: &[u8]) -> Result<Self, VsockProtoError> {
        match tag {
            G2H_HELLO => {
                if payload.len() != 4 {
                    return Err(VsockProtoError::InvalidPayloadLength {
                        tag,
                        len: payload.len(),
                    });
                }
                Ok(Self::Hello {
                    protocol_version: read_u32_le(payload, 0),
                })
            }
            G2H_WL_MESSAGE => {
                if payload.len() < 6 {
                    return Err(VsockProtoError::InvalidPayloadLength {
                        tag,
                        len: payload.len(),
                    });
                }
                let wl_payload = &payload[6..];
                validate_wl_payload(wl_payload.len())?;
                Ok(Self::WlMessage {
                    object_id: read_u32_le(payload, 0),
                    opcode: read_u16_le(payload, 4),
                    payload: wl_payload.to_vec(),
                })
            }
            G2H_DMABUF_ADD => {
                if payload.len() != 40 {
                    return Err(VsockProtoError::InvalidPayloadLength {
                        tag,
                        len: payload.len(),
                    });
                }
                let mut raw = [0u8; DisplayToken::LEN];
                raw.copy_from_slice(&payload[4..20]);
                Ok(Self::DmabufAdd {
                    params_id: read_u32_le(payload, 0),
                    token: DisplayToken(raw),
                    plane_idx: read_u32_le(payload, 20),
                    offset: read_u32_le(payload, 24),
                    stride: read_u32_le(payload, 28),
                    modifier_hi: read_u32_le(payload, 32),
                    modifier_lo: read_u32_le(payload, 36),
                })
            }
            G2H_SYNCOBJ_IMPORT_TIMELINE => {
                if payload.len() != 24 {
                    return Err(VsockProtoError::InvalidPayloadLength {
                        tag,
                        len: payload.len(),
                    });
                }
                let mut raw = [0u8; DisplayToken::LEN];
                raw.copy_from_slice(&payload[8..24]);
                Ok(Self::SyncobjImportTimeline {
                    manager_id: read_u32_le(payload, 0),
                    timeline_id: read_u32_le(payload, 4),
                    token: DisplayToken(raw),
                })
            }
            G2H_SHM_CREATE_POOL => {
                if payload.len() != 12 {
                    return Err(VsockProtoError::InvalidPayloadLength {
                        tag,
                        len: payload.len(),
                    });
                }
                Ok(Self::ShmCreatePool {
                    shm_id: read_u32_le(payload, 0),
                    pool_id: read_u32_le(payload, 4),
                    size: read_i32_le(payload, 8),
                })
            }
            G2H_SHM_BUFFER_WRITE => {
                if payload.len() < 8 {
                    return Err(VsockProtoError::InvalidPayloadLength {
                        tag,
                        len: payload.len(),
                    });
                }
                Ok(Self::ShmBufferWrite {
                    buffer_id: read_u32_le(payload, 0),
                    offset: read_u32_le(payload, 4),
                    bytes: payload[8..].to_vec(),
                })
            }
            _ => Err(VsockProtoError::UnknownTag(tag)),
        }
    }
}

impl FrameMessage for HostToGuest {
    fn tag(&self) -> u8 {
        match self {
            Self::HelloAck { .. } => H2G_HELLO_ACK,
            Self::WlMessage { .. } => H2G_WL_MESSAGE,
            Self::KeyboardKeymap { .. } => H2G_KEYBOARD_KEYMAP,
            Self::DmabufFeedbackFormatTable { .. } => H2G_DMABUF_FEEDBACK_FORMAT_TABLE,
            Self::Rejected { .. } => H2G_REJECTED,
        }
    }

    fn encode_payload(&self, out: &mut Vec<u8>) -> Result<(), VsockProtoError> {
        match self {
            Self::HelloAck { protocol_version } => {
                out.extend_from_slice(&protocol_version.to_le_bytes());
            }
            Self::WlMessage {
                object_id,
                opcode,
                payload,
            } => {
                validate_wl_payload(payload.len())?;
                out.extend_from_slice(&object_id.to_le_bytes());
                out.extend_from_slice(&opcode.to_le_bytes());
                out.extend_from_slice(payload);
            }
            Self::KeyboardKeymap {
                keyboard_id,
                format,
                size,
                bytes,
            } => {
                out.extend_from_slice(&keyboard_id.to_le_bytes());
                out.extend_from_slice(&format.to_le_bytes());
                out.extend_from_slice(&size.to_le_bytes());
                out.extend_from_slice(bytes);
            }
            Self::DmabufFeedbackFormatTable {
                feedback_id,
                size,
                bytes,
            } => {
                out.extend_from_slice(&feedback_id.to_le_bytes());
                out.extend_from_slice(&size.to_le_bytes());
                out.extend_from_slice(bytes);
            }
            Self::Rejected { reason } => {
                out.extend_from_slice(reason.as_bytes());
            }
        }
        Ok(())
    }

    fn decode_payload(tag: u8, payload: &[u8]) -> Result<Self, VsockProtoError> {
        match tag {
            H2G_HELLO_ACK => {
                if payload.len() != 4 {
                    return Err(VsockProtoError::InvalidPayloadLength {
                        tag,
                        len: payload.len(),
                    });
                }
                Ok(Self::HelloAck {
                    protocol_version: read_u32_le(payload, 0),
                })
            }
            H2G_WL_MESSAGE => {
                if payload.len() < 6 {
                    return Err(VsockProtoError::InvalidPayloadLength {
                        tag,
                        len: payload.len(),
                    });
                }
                let wl_payload = &payload[6..];
                validate_wl_payload(wl_payload.len())?;
                Ok(Self::WlMessage {
                    object_id: read_u32_le(payload, 0),
                    opcode: read_u16_le(payload, 4),
                    payload: wl_payload.to_vec(),
                })
            }
            H2G_KEYBOARD_KEYMAP => {
                if payload.len() < 12 {
                    return Err(VsockProtoError::InvalidPayloadLength {
                        tag,
                        len: payload.len(),
                    });
                }
                Ok(Self::KeyboardKeymap {
                    keyboard_id: read_u32_le(payload, 0),
                    format: read_u32_le(payload, 4),
                    size: read_u32_le(payload, 8),
                    bytes: payload[12..].to_vec(),
                })
            }
            H2G_DMABUF_FEEDBACK_FORMAT_TABLE => {
                if payload.len() < 8 {
                    return Err(VsockProtoError::InvalidPayloadLength {
                        tag,
                        len: payload.len(),
                    });
                }
                Ok(Self::DmabufFeedbackFormatTable {
                    feedback_id: read_u32_le(payload, 0),
                    size: read_u32_le(payload, 4),
                    bytes: payload[8..].to_vec(),
                })
            }
            H2G_REJECTED => {
                let reason = std::str::from_utf8(payload)
                    .map_err(VsockProtoError::InvalidUtf8)?
                    .to_owned();
                Ok(Self::Rejected { reason })
            }
            _ => Err(VsockProtoError::UnknownTag(tag)),
        }
    }
}

/// Encodes a single frame (`[u32_le payload_len, u8 tag, payload...]`) into a `Vec<u8>`.
///
/// # Errors
///
/// Fails if encoding the payload fails or the payload exceeds [`MAX_FRAME_PAYLOAD_LEN`].
pub fn encode_frame<M: FrameMessage>(msg: &M) -> Result<Vec<u8>, VsockProtoError> {
    let mut frame = Vec::with_capacity(FRAME_HEADER_LEN + 32);
    frame.resize(FRAME_HEADER_LEN, 0);
    msg.encode_payload(&mut frame)?;
    let payload_len = frame.len() - FRAME_HEADER_LEN;
    if payload_len > MAX_FRAME_PAYLOAD_LEN {
        return Err(VsockProtoError::FrameTooLarge {
            len: payload_len,
            max: MAX_FRAME_PAYLOAD_LEN,
        });
    }
    let len_u32 = u32::try_from(payload_len).map_err(|_| VsockProtoError::FrameTooLarge {
        len: payload_len,
        max: MAX_FRAME_PAYLOAD_LEN,
    })?;
    frame[0..4].copy_from_slice(&len_u32.to_le_bytes());
    frame[4] = msg.tag();
    Ok(frame)
}

/// Incremental non-blocking reader for binary length-prefixed vsock frames.
#[derive(Debug)]
pub struct FrameReader {
    buf: Vec<u8>,
    read_pos: usize,
    max_payload_len: usize,
    eof: bool,
}

impl FrameReader {
    /// Creates a new frame reader with the default [`MAX_FRAME_PAYLOAD_LEN`] bound.
    #[must_use]
    pub fn new() -> Self {
        Self::with_max_payload_len(MAX_FRAME_PAYLOAD_LEN)
    }

    /// Creates a new frame reader with a custom maximum payload size.
    #[must_use]
    pub fn with_max_payload_len(max_payload_len: usize) -> Self {
        Self {
            buf: Vec::new(),
            read_pos: 0,
            max_payload_len,
            eof: false,
        }
    }

    /// Returns whether EOF has been reached on the underlying stream.
    #[must_use]
    pub const fn is_eof(&self) -> bool {
        self.eof
    }

    /// Returns the number of unread bytes currently buffered.
    #[must_use]
    pub fn buffered_bytes(&self) -> usize {
        self.buf.len().saturating_sub(self.read_pos)
    }

    /// Appends raw bytes into the internal buffer (useful for custom `Read` adapters and tests).
    pub fn push_bytes(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// Reads available bytes from a non-blocking `fd`.
    ///
    /// Stops once at least one complete frame is buffered, the stream would block, or EOF
    /// is reached. Validates the advertised frame length as soon as the 5-byte header arrives.
    ///
    /// # Errors
    ///
    /// Fails on I/O errors or if the incoming header advertises a payload larger than the limit.
    pub fn read_from(&mut self, fd: BorrowedFd<'_>) -> Result<ReadStatus, VsockProtoError> {
        self.compact_if_needed();
        let mut total_read = 0usize;
        let mut scratch = [0u8; READ_CHUNK_LEN];

        loop {
            if let Some(frame_len) = self.peek_frame_total_len()? {
                if self.buffered_bytes() >= frame_len {
                    return Ok(if total_read > 0 {
                        ReadStatus::Progress(total_read)
                    } else {
                        ReadStatus::WouldBlock
                    });
                }
            }

            match rustix::io::read(fd, &mut scratch) {
                Ok(0) => {
                    self.eof = true;
                    return Ok(if total_read > 0 {
                        ReadStatus::Progress(total_read)
                    } else {
                        ReadStatus::Eof
                    });
                }
                Ok(n) => {
                    self.buf.extend_from_slice(&scratch[..n]);
                    total_read = total_read.saturating_add(n);
                }
                Err(Errno::INTR) => {}
                Err(err) if err == Errno::AGAIN || err == Errno::WOULDBLOCK => {
                    return Ok(if total_read > 0 {
                        ReadStatus::Progress(total_read)
                    } else {
                        ReadStatus::WouldBlock
                    });
                }
                Err(err) => return Err(VsockProtoError::Io(err.into())),
            }
        }
    }

    /// Decodes and removes the next complete frame from the buffer.
    ///
    /// # Errors
    ///
    /// Fails if a frame exceeds the maximum size, EOF was hit mid-frame, or the payload is invalid.
    pub fn next_message<M: FrameMessage>(&mut self) -> Result<Option<M>, VsockProtoError> {
        let Some(total_len) = self.peek_frame_total_len()? else {
            if self.eof && self.buffered_bytes() > 0 {
                return Err(VsockProtoError::UnexpectedEof);
            }
            return Ok(None);
        };

        if self.buffered_bytes() < total_len {
            if self.eof {
                return Err(VsockProtoError::UnexpectedEof);
            }
            return Ok(None);
        }

        let start = self.read_pos;
        let tag = self.buf[start + 4];
        let payload = &self.buf[start + FRAME_HEADER_LEN..start + total_len];
        let decoded = M::decode_payload(tag, payload)?;
        self.read_pos = start + total_len;
        self.compact_if_needed();
        Ok(Some(decoded))
    }

    fn peek_frame_total_len(&self) -> Result<Option<usize>, VsockProtoError> {
        let slice = &self.buf[self.read_pos..];
        if slice.len() < FRAME_HEADER_LEN {
            return Ok(None);
        }
        let payload_len =
            usize::try_from(read_u32_le(slice, 0)).map_err(|_| VsockProtoError::FrameTooLarge {
                len: usize::MAX,
                max: self.max_payload_len,
            })?;
        if payload_len > self.max_payload_len {
            return Err(VsockProtoError::FrameTooLarge {
                len: payload_len,
                max: self.max_payload_len,
            });
        }
        let total = FRAME_HEADER_LEN
            .checked_add(payload_len)
            .ok_or(VsockProtoError::FrameTooLarge {
                len: payload_len,
                max: self.max_payload_len,
            })?;
        Ok(Some(total))
    }

    fn compact_if_needed(&mut self) {
        if self.read_pos == self.buf.len() {
            self.buf.clear();
            self.read_pos = 0;
        } else if self.read_pos >= COMPACT_THRESHOLD {
            let remaining = self.buf.len() - self.read_pos;
            self.buf.copy_within(self.read_pos.., 0);
            self.buf.truncate(remaining);
            self.read_pos = 0;
        }
    }
}

impl Default for FrameReader {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug)]
struct PendingFrame {
    bytes: Vec<u8>,
    offset: usize,
}

/// Incremental non-blocking writer for binary length-prefixed vsock frames.
#[derive(Debug)]
pub struct FrameWriter {
    queue: VecDeque<PendingFrame>,
}

impl FrameWriter {
    /// Creates an empty frame writer.
    #[must_use]
    pub fn new() -> Self {
        Self {
            queue: VecDeque::new(),
        }
    }

    /// Returns whether there are encoded frames waiting to be flushed.
    #[must_use]
    pub fn has_pending(&self) -> bool {
        !self.queue.is_empty()
    }

    /// Encodes and queues `msg` for non-blocking transmission.
    ///
    /// # Errors
    ///
    /// Fails if encoding the frame fails or the payload exceeds [`MAX_FRAME_PAYLOAD_LEN`].
    pub fn enqueue<M: FrameMessage>(&mut self, msg: &M) -> Result<(), VsockProtoError> {
        let bytes = encode_frame(msg)?;
        self.queue.push_back(PendingFrame { bytes, offset: 0 });
        Ok(())
    }

    /// Flushes queued frames to a non-blocking `fd`.
    ///
    /// # Errors
    ///
    /// Fails on I/O errors or a zero-length write.
    pub fn flush(&mut self, fd: BorrowedFd<'_>) -> Result<FlushStatus, VsockProtoError> {
        while let Some(front) = self.queue.front_mut() {
            match rustix::io::write(fd, &front.bytes[front.offset..]) {
                Ok(0) => return Err(VsockProtoError::WriteZero),
                Ok(sent) => {
                    front.offset += sent;
                    if front.offset == front.bytes.len() {
                        let completed = self.queue.pop_front();
                        debug_assert!(completed.is_some());
                    }
                }
                Err(Errno::INTR) => {}
                Err(err) if err == Errno::AGAIN || err == Errno::WOULDBLOCK => {
                    return Ok(FlushStatus::WouldBlock);
                }
                Err(err) => return Err(VsockProtoError::Io(err.into())),
            }
        }
        Ok(FlushStatus::Drained)
    }
}

impl Default for FrameWriter {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::io::Write;
    use std::os::fd::AsFd;
    use std::os::unix::net::UnixStream;

    use super::{
        encode_frame, FrameReader, FrameWriter, GuestToHost, HostToGuest, VsockProtoError,
        PROTOCOL_VERSION,
    };
    use crate::redeem::DisplayToken;
    use crate::{FlushStatus, ReadStatus};

    #[test]
    fn guest_to_host_all_variants_round_trip() -> Result<(), Box<dyn Error>> {
        let (sock_a, sock_b) = UnixStream::pair()?;
        sock_a.set_nonblocking(true)?;
        sock_b.set_nonblocking(true)?;

        let messages = vec![
            GuestToHost::Hello {
                protocol_version: PROTOCOL_VERSION,
            },
            GuestToHost::WlMessage {
                object_id: 7,
                opcode: 3,
                payload: vec![1, 2, 3, 4, 5, 6, 7, 8],
            },
            GuestToHost::DmabufAdd {
                params_id: 12,
                token: DisplayToken([0x42; 16]),
                plane_idx: 0,
                offset: 128,
                stride: 4096,
                modifier_hi: 0x0100_0000,
                modifier_lo: 0x0000_0001,
            },
            GuestToHost::SyncobjImportTimeline {
                manager_id: 9,
                timeline_id: 15,
                token: DisplayToken([0x99; 16]),
            },
            GuestToHost::ShmCreatePool {
                shm_id: 4,
                pool_id: 21,
                size: 1_048_576,
            },
            GuestToHost::ShmBufferWrite {
                buffer_id: 22,
                offset: 64,
                bytes: vec![0xAA, 0xBB, 0xCC, 0xDD, 0xEE],
            },
        ];

        let mut writer = FrameWriter::new();
        for msg in &messages {
            writer.enqueue(msg)?;
        }
        assert_eq!(writer.flush(sock_a.as_fd())?, FlushStatus::Drained);

        let mut reader = FrameReader::new();
        let mut decoded = Vec::new();
        while decoded.len() < messages.len() {
            match reader.read_from(sock_b.as_fd())? {
                ReadStatus::Progress(_) | ReadStatus::WouldBlock => {}
                ReadStatus::Eof => return Err("unexpected EOF".into()),
            }
            while let Some(msg) = reader.next_message::<GuestToHost>()? {
                decoded.push(msg);
            }
        }
        assert_eq!(decoded, messages);
        Ok(())
    }

    #[test]
    fn host_to_guest_all_variants_round_trip() -> Result<(), Box<dyn Error>> {
        let messages = vec![
            HostToGuest::HelloAck {
                protocol_version: PROTOCOL_VERSION,
            },
            HostToGuest::WlMessage {
                object_id: 1,
                opcode: 1,
                payload: 42u32.to_ne_bytes().to_vec(),
            },
            HostToGuest::KeyboardKeymap {
                keyboard_id: 8,
                format: 1,
                size: 5,
                bytes: b"xkb\0\n".to_vec(),
            },
            HostToGuest::DmabufFeedbackFormatTable {
                feedback_id: 11,
                size: 16,
                bytes: vec![0x11; 16],
            },
            HostToGuest::Rejected {
                reason: String::from("display policy is off"),
            },
        ];

        let mut reader = FrameReader::new();
        for msg in &messages {
            let frame = encode_frame(msg)?;
            // Push byte-by-byte to stress incremental header/payload reassembly.
            for &byte in &frame {
                reader.push_bytes(&[byte]);
            }
        }

        let mut decoded = Vec::new();
        while let Some(msg) = reader.next_message::<HostToGuest>()? {
            decoded.push(msg);
        }
        assert_eq!(decoded, messages);
        Ok(())
    }

    #[test]
    fn malformed_frames_and_truncated_eof_are_rejected() -> Result<(), Box<dyn Error>> {
        // Oversized payload rejected immediately on header inspection.
        let mut reader = FrameReader::with_max_payload_len(64);
        let mut oversized_hdr = [0u8; 5];
        oversized_hdr[0..4].copy_from_slice(&65u32.to_le_bytes());
        oversized_hdr[4] = 1;
        reader.push_bytes(&oversized_hdr);
        assert!(matches!(
            reader.next_message::<GuestToHost>(),
            Err(VsockProtoError::FrameTooLarge { len: 65, max: 64 })
        ));

        // Unknown tag rejected.
        let mut reader = FrameReader::new();
        reader.push_bytes(&[0, 0, 0, 0, 250]);
        assert!(matches!(
            reader.next_message::<GuestToHost>(),
            Err(VsockProtoError::UnknownTag(250))
        ));

        // Unaligned Wayland payload rejected on both encode and decode.
        let bad_wl = GuestToHost::WlMessage {
            object_id: 1,
            opcode: 0,
            payload: vec![1, 2, 3],
        };
        assert!(matches!(
            encode_frame(&bad_wl),
            Err(VsockProtoError::InvalidWaylandPayload(3))
        ));

        // Invalid UTF-8 in Rejected reason rejected.
        let mut reader = FrameReader::new();
        let mut bad_utf8 = Vec::new();
        bad_utf8.extend_from_slice(&2u32.to_le_bytes());
        bad_utf8.push(5); // H2G_REJECTED
        bad_utf8.extend_from_slice(&[0xFF, 0xFE]);
        reader.push_bytes(&bad_utf8);
        assert!(matches!(
            reader.next_message::<HostToGuest>(),
            Err(VsockProtoError::InvalidUtf8(_))
        ));

        // Truncated frame at EOF returns UnexpectedEof.
        let (mut writer_sock, reader_sock) = UnixStream::pair()?;
        reader_sock.set_nonblocking(true)?;
        writer_sock.write_all(&[10, 0, 0, 0, 1, 0, 0])?;
        drop(writer_sock);

        let mut reader = FrameReader::new();
        assert!(matches!(
            reader.read_from(reader_sock.as_fd())?,
            ReadStatus::Progress(7)
        ));
        assert_eq!(reader.read_from(reader_sock.as_fd())?, ReadStatus::Eof);
        assert!(matches!(
            reader.next_message::<GuestToHost>(),
            Err(VsockProtoError::UnexpectedEof)
        ));
        Ok(())
    }
}
