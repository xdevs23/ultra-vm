// SPDX-License-Identifier: MIT

//! Non-blocking Wayland wire protocol framing and argument readers/writers.

use std::collections::VecDeque;
use std::error::Error;
use std::fmt;
use std::io::{self, IoSlice, IoSliceMut};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::str::Utf8Error;

use rustix::io::Errno;
use rustix::net::{
    recvmsg, sendmsg, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags,
    SendAncillaryBuffer, SendAncillaryMessage, SendFlags,
};

use crate::{FlushStatus, ReadStatus};

/// Fixed byte length of a Wayland wire message header.
pub const HEADER_LEN: usize = 8;

/// Maximum byte length of a Wayland wire message payload (header excluded).
pub const MAX_PAYLOAD_LEN: usize = (u16::MAX as usize) - HEADER_LEN;

/// Maximum number of file descriptors accepted or sent in a single `sendmsg`/`recvmsg` call.
pub const MAX_FDS_PER_MESSAGE: usize = 28;

/// Maximum client-allocated Wayland object ID (`WL_MAP_MAX_OBJECTS` in `libwayland-server`).
pub const WL_MAP_MAX_OBJECTS: u32 = 0x00F0_0000;

/// First server-allocated Wayland object ID (`WL_SERVER_ID_START` in `libwayland-server`).
pub const SERVER_ID_START: u32 = 0xFF00_0000;

const RECV_CHUNK_LEN: usize = 16 * 1024;
const MAX_READ_BUFFER_BEFORE_YIELD: usize = 256 * 1024;
const COMPACT_THRESHOLD: usize = 4096;

/// Parsed 8-byte header of a Wayland wire message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WireHeader {
    /// Target Wayland object ID.
    pub object_id: u32,
    /// Interface-relative request or event opcode.
    pub opcode: u16,
    /// Byte length of the message payload (total message size minus 8).
    pub payload_len: usize,
}

/// Complete Wayland wire message with its raw payload bytes and associated file descriptors.
#[derive(Debug)]
pub struct WireMessage {
    /// Target Wayland object ID.
    pub object_id: u32,
    /// Interface-relative request or event opcode.
    pub opcode: u16,
    /// Native-endian payload bytes (length is always a multiple of 4).
    pub payload: Vec<u8>,
    /// File descriptors transferred alongside this message in argument order.
    pub fds: Vec<OwnedFd>,
}

/// Errors produced by Wayland wire framing or argument encoding/decoding.
#[derive(Debug)]
pub enum WireError {
    /// Underlying socket I/O failure.
    Io(io::Error),
    /// A `sendmsg` returned 0 bytes written.
    WriteZero,
    /// Ancillary control data was truncated (`MSG_CTRUNC`), indicating dropped file descriptors.
    ControlTruncated,
    /// The 8-byte header advertised a size smaller than 8 or not a multiple of 4.
    InvalidMessageSize(u16),
    /// Outgoing message payload was not 4-byte aligned or exceeded `u16::MAX - 8`.
    PayloadTooLargeOrUnaligned(usize),
    /// Outgoing message carried more file descriptors than [`MAX_FDS_PER_MESSAGE`].
    TooManyFds {
        /// Number of file descriptors supplied.
        count: usize,
        /// Maximum supported per message.
        max: usize,
    },
    /// Peer closed the connection mid-message.
    UnexpectedEof,
    /// Fewer file descriptors arrived than required by the message schema.
    MissingFd {
        /// Number of file descriptors required.
        expected: usize,
        /// Number currently queued.
        available: usize,
    },
    /// Payload ended before an argument could be completely read.
    TruncatedArgument,
    /// A Wayland string length or padding overflowed `usize`/`u32`.
    LengthOverflow,
    /// A non-empty Wayland string did not end with a NUL byte.
    MissingNulTerminator,
    /// A Wayland string contained an interior NUL byte.
    InteriorNul,
    /// A Wayland string was not valid UTF-8.
    InvalidUtf8(Utf8Error),
    /// A non-nullable Wayland string was encoded with length 0 (NULL).
    UnexpectedNullString,
    /// Unconsumed bytes remained at the end of a message payload.
    TrailingBytes {
        /// Number of trailing bytes left unread.
        remaining: usize,
    },
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(_) => f.write_str("Wayland socket I/O error"),
            Self::WriteZero => f.write_str("Wayland socket write returned zero bytes"),
            Self::ControlTruncated => {
                f.write_str("Wayland ancillary control buffer was truncated (MSG_CTRUNC)")
            }
            Self::InvalidMessageSize(size) => {
                write!(f, "invalid Wayland wire message size: {size}")
            }
            Self::PayloadTooLargeOrUnaligned(len) => {
                write!(
                    f,
                    "Wayland wire payload length {len} is unaligned or exceeds maximum"
                )
            }
            Self::TooManyFds { count, max } => {
                write!(
                    f,
                    "Wayland message carries {count} file descriptors (maximum {max})"
                )
            }
            Self::UnexpectedEof => f.write_str("Wayland peer closed connection mid-message"),
            Self::MissingFd {
                expected,
                available,
            } => write!(
                f,
                "Wayland message requires {expected} file descriptors, only {available} queued"
            ),
            Self::TruncatedArgument => f.write_str("Wayland message payload truncated"),
            Self::LengthOverflow => f.write_str("Wayland argument length overflow"),
            Self::MissingNulTerminator => {
                f.write_str("Wayland string argument missing trailing NUL terminator")
            }
            Self::InteriorNul => f.write_str("Wayland string argument contained interior NUL byte"),
            Self::InvalidUtf8(_) => f.write_str("Wayland string argument is not valid UTF-8"),
            Self::UnexpectedNullString => {
                f.write_str("unexpected NULL string for non-nullable Wayland argument")
            }
            Self::TrailingBytes { remaining } => {
                write!(
                    f,
                    "Wayland message payload had {remaining} trailing unconsumed bytes"
                )
            }
        }
    }
}

impl Error for WireError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::InvalidUtf8(err) => Some(err),
            Self::WriteZero
            | Self::ControlTruncated
            | Self::InvalidMessageSize(_)
            | Self::PayloadTooLargeOrUnaligned(_)
            | Self::TooManyFds { .. }
            | Self::UnexpectedEof
            | Self::MissingFd { .. }
            | Self::TruncatedArgument
            | Self::LengthOverflow
            | Self::MissingNulTerminator
            | Self::InteriorNul
            | Self::UnexpectedNullString
            | Self::TrailingBytes { .. } => None,
        }
    }
}

/// Incremental non-blocking reader for Wayland `AF_UNIX` `SOCK_STREAM` sockets with `SCM_RIGHTS`.
#[derive(Debug)]
pub struct WireReader {
    buf: Vec<u8>,
    read_pos: usize,
    fds: VecDeque<OwnedFd>,
    eof: bool,
    pending_error: Option<io::Error>,
}

impl WireReader {
    /// Creates an empty Wayland wire reader.
    #[must_use]
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            read_pos: 0,
            fds: VecDeque::new(),
            eof: false,
            pending_error: None,
        }
    }

    /// Returns whether the peer closed its write half.
    #[must_use]
    pub const fn is_eof(&self) -> bool {
        self.eof
    }

    /// Returns the number of unread payload/header bytes currently buffered.
    #[must_use]
    pub fn buffered_bytes(&self) -> usize {
        self.buf.len().saturating_sub(self.read_pos)
    }

    /// Returns the number of queued incoming file descriptors.
    #[must_use]
    pub fn pending_fds(&self) -> usize {
        self.fds.len()
    }

    /// Reads available bytes and `SCM_RIGHTS` file descriptors from a non-blocking `fd`.
    ///
    /// Drains until `WouldBlock`, `Eof`, or the internal buffer reaches a high-water mark so
    /// the caller can process buffered messages with backpressure.
    ///
    /// # Errors
    ///
    /// Fails on socket I/O errors or if ancillary control data was truncated (`MSG_CTRUNC`).
    pub fn read_from(&mut self, fd: BorrowedFd<'_>) -> Result<ReadStatus, WireError> {
        if let Some(err) = self.pending_error.take() {
            return Err(WireError::Io(err));
        }
        self.compact_if_needed();
        let mut total_read = 0usize;
        let mut scratch = [0u8; RECV_CHUNK_LEN];
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS_PER_MESSAGE))];

        loop {
            if self.buffered_bytes() >= MAX_READ_BUFFER_BEFORE_YIELD {
                return Ok(if total_read > 0 {
                    ReadStatus::Progress(total_read)
                } else {
                    ReadStatus::WouldBlock
                });
            }

            let mut iov = [IoSliceMut::new(&mut scratch)];
            let mut control = RecvAncillaryBuffer::new(&mut space);

            match recvmsg(fd, &mut iov, &mut control, RecvFlags::CMSG_CLOEXEC) {
                Ok(received) => {
                    // Always drain ancillary fds first so OwnedFd RAII prevents leaks on errors.
                    let mut chunk_fds = Vec::new();
                    for cmsg in control.drain() {
                        if let RecvAncillaryMessage::ScmRights(rights) = cmsg {
                            chunk_fds.extend(rights);
                        }
                    }

                    if received.flags.contains(ReturnFlags::CTRUNC) {
                        return Err(WireError::ControlTruncated);
                    }

                    if received.bytes == 0 {
                        self.eof = true;
                        return Ok(if total_read > 0 {
                            ReadStatus::Progress(total_read)
                        } else {
                            ReadStatus::Eof
                        });
                    }

                    self.buf.extend_from_slice(&scratch[..received.bytes]);
                    self.fds.extend(chunk_fds);
                    total_read = total_read.saturating_add(received.bytes);
                }
                Err(Errno::INTR) => {}
                Err(err) if err == Errno::AGAIN || err == Errno::WOULDBLOCK => {
                    return Ok(if total_read > 0 {
                        ReadStatus::Progress(total_read)
                    } else {
                        ReadStatus::WouldBlock
                    });
                }
                Err(err) => {
                    if total_read > 0 {
                        self.pending_error = Some(err.into());
                        return Ok(ReadStatus::Progress(total_read));
                    }
                    return Err(WireError::Io(err.into()));
                }
            }
        }
    }

    /// Peeks the header of the next buffered Wayland message without consuming it.
    ///
    /// # Errors
    ///
    /// Returns [`WireError::InvalidMessageSize`] if the header size is `< 8` or not 4-byte
    /// aligned, or [`WireError::UnexpectedEof`] if EOF was reached with partial header bytes.
    pub fn peek_header(&self) -> Result<Option<WireHeader>, WireError> {
        let slice = &self.buf[self.read_pos..];
        if slice.len() < HEADER_LEN {
            if self.eof && !slice.is_empty() {
                return Err(WireError::UnexpectedEof);
            }
            return Ok(None);
        }
        let header = parse_header(&slice[..HEADER_LEN])?;
        Ok(Some(header))
    }

    /// Pops the next complete Wayland message and `expected_fds` queued file descriptors.
    ///
    /// # Errors
    ///
    /// Fails if the message header is invalid, EOF occurred mid-message, or fewer than
    /// `expected_fds` file descriptors are queued.
    pub fn pop_message(&mut self, expected_fds: usize) -> Result<Option<WireMessage>, WireError> {
        let Some(header) = self.peek_header()? else {
            return Ok(None);
        };
        let total_len = HEADER_LEN + header.payload_len;
        if self.buffered_bytes() < total_len {
            if self.eof {
                return Err(WireError::UnexpectedEof);
            }
            return Ok(None);
        }
        if self.fds.len() < expected_fds {
            return Err(WireError::MissingFd {
                expected: expected_fds,
                available: self.fds.len(),
            });
        }

        let payload_start = self.read_pos + HEADER_LEN;
        let payload_end = self.read_pos + total_len;
        let payload = self.buf[payload_start..payload_end].to_vec();
        self.read_pos = payload_end;
        self.compact_if_needed();

        let mut fds = Vec::with_capacity(expected_fds);
        for _ in 0..expected_fds {
            if let Some(fd) = self.fds.pop_front() {
                fds.push(fd);
            }
        }

        Ok(Some(WireMessage {
            object_id: header.object_id,
            opcode: header.opcode,
            payload,
            fds,
        }))
    }

    /// Pops `count` queued file descriptors in FIFO order.
    ///
    /// # Errors
    ///
    /// Returns [`WireError::MissingFd`] if fewer than `count` descriptors are queued.
    pub fn take_fds(&mut self, count: usize) -> Result<Vec<OwnedFd>, WireError> {
        if self.fds.len() < count {
            return Err(WireError::MissingFd {
                expected: count,
                available: self.fds.len(),
            });
        }
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            if let Some(fd) = self.fds.pop_front() {
                out.push(fd);
            }
        }
        Ok(out)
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

impl Default for WireReader {
    fn default() -> Self {
        Self::new()
    }
}

fn parse_header(bytes: &[u8]) -> Result<WireHeader, WireError> {
    let object_id = u32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let size_and_opcode = u32::from_ne_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    let opcode = (size_and_opcode & 0xFFFF) as u16;
    let size = (size_and_opcode >> 16) as u16;
    let size_usize = usize::from(size);
    if size_usize < HEADER_LEN || !size_usize.is_multiple_of(4) {
        return Err(WireError::InvalidMessageSize(size));
    }
    Ok(WireHeader {
        object_id,
        opcode,
        payload_len: size_usize - HEADER_LEN,
    })
}

#[derive(Debug)]
struct PendingChunk {
    bytes: Vec<u8>,
    offset: usize,
    fds: Vec<OwnedFd>,
}

/// Non-blocking writer for Wayland `AF_UNIX` `SOCK_STREAM` sockets with `SCM_RIGHTS`.
#[derive(Debug)]
pub struct WireWriter {
    queue: VecDeque<PendingChunk>,
}

impl WireWriter {
    /// Creates an empty Wayland wire writer.
    #[must_use]
    pub fn new() -> Self {
        Self {
            queue: VecDeque::new(),
        }
    }

    /// Returns whether there are queued messages waiting to be flushed.
    #[must_use]
    pub fn has_pending(&self) -> bool {
        !self.queue.is_empty()
    }

    /// Encodes and queues a Wayland wire message for non-blocking transmission.
    ///
    /// # Errors
    ///
    /// Fails if `msg.payload` is unaligned or exceeds [`MAX_PAYLOAD_LEN`], or if `msg.fds`
    /// exceeds [`MAX_FDS_PER_MESSAGE`].
    pub fn enqueue(&mut self, msg: WireMessage) -> Result<(), WireError> {
        if !msg.payload.len().is_multiple_of(4) || msg.payload.len() > MAX_PAYLOAD_LEN {
            return Err(WireError::PayloadTooLargeOrUnaligned(msg.payload.len()));
        }
        if msg.fds.len() > MAX_FDS_PER_MESSAGE {
            return Err(WireError::TooManyFds {
                count: msg.fds.len(),
                max: MAX_FDS_PER_MESSAGE,
            });
        }

        let total_len = HEADER_LEN + msg.payload.len();
        let size = u16::try_from(total_len)
            .map_err(|_| WireError::PayloadTooLargeOrUnaligned(msg.payload.len()))?;
        let size_and_opcode = (u32::from(size) << 16) | u32::from(msg.opcode);

        let mut bytes = Vec::with_capacity(total_len);
        bytes.extend_from_slice(&msg.object_id.to_ne_bytes());
        bytes.extend_from_slice(&size_and_opcode.to_ne_bytes());
        bytes.extend_from_slice(&msg.payload);

        self.queue.push_back(PendingChunk {
            bytes,
            offset: 0,
            fds: msg.fds,
        });
        Ok(())
    }

    /// Flushes queued messages to a non-blocking `fd` using `sendmsg` + `SendFlags::NOSIGNAL`.
    ///
    /// Ancillary `SCM_RIGHTS` descriptors are sent with the first accepted byte of each
    /// message and dropped from the queue immediately once accepted by the kernel, so
    /// partial writes never duplicate file descriptors and `EAGAIN` never drops them.
    ///
    /// # Errors
    ///
    /// Fails on socket I/O error or a zero-length write.
    pub fn flush(&mut self, fd: BorrowedFd<'_>) -> Result<FlushStatus, WireError> {
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS_PER_MESSAGE))];

        while let Some(front) = self.queue.front_mut() {
            let iov = [IoSlice::new(&front.bytes[front.offset..])];
            let send_result = if front.fds.is_empty() {
                let mut control = SendAncillaryBuffer::default();
                sendmsg(fd, &iov, &mut control, SendFlags::NOSIGNAL)
            } else {
                let borrowed: Vec<BorrowedFd<'_>> = front.fds.iter().map(AsFd::as_fd).collect();
                let mut control = SendAncillaryBuffer::new(&mut space);
                if !control.push(SendAncillaryMessage::ScmRights(&borrowed)) {
                    return Err(WireError::TooManyFds {
                        count: front.fds.len(),
                        max: MAX_FDS_PER_MESSAGE,
                    });
                }
                sendmsg(fd, &iov, &mut control, SendFlags::NOSIGNAL)
            };

            match send_result {
                Ok(0) => return Err(WireError::WriteZero),
                Ok(sent) => {
                    // Kernel consumed the SCM_RIGHTS descriptors along with the first accepted bytes.
                    front.fds.clear();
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
                Err(err) => return Err(WireError::Io(err.into())),
            }
        }

        Ok(FlushStatus::Drained)
    }
}

impl Default for WireWriter {
    fn default() -> Self {
        Self::new()
    }
}

/// Cursor for decoding typed Wayland wire arguments from a message payload.
#[derive(Clone, Debug)]
pub struct ArgReader<'a> {
    payload: &'a [u8],
    offset: usize,
}

impl<'a> ArgReader<'a> {
    /// Creates a reader positioned at the beginning of `payload`.
    #[must_use]
    pub const fn new(payload: &'a [u8]) -> Self {
        Self { payload, offset: 0 }
    }

    /// Returns the number of unread bytes remaining in the payload.
    #[must_use]
    pub const fn remaining(&self) -> usize {
        self.payload.len() - self.offset
    }

    /// Returns `true` when every byte of the payload has been consumed.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.offset == self.payload.len()
    }

    /// Reads a signed 32-bit integer (`int`).
    ///
    /// # Errors
    ///
    /// Returns [`WireError::TruncatedArgument`] if fewer than 4 bytes remain.
    pub fn read_i32(&mut self) -> Result<i32, WireError> {
        let bytes = self.take_exact::<4>()?;
        Ok(i32::from_ne_bytes(bytes))
    }

    /// Reads an unsigned 32-bit integer (`uint`, `object`, or typed `new_id`).
    ///
    /// # Errors
    ///
    /// Returns [`WireError::TruncatedArgument`] if fewer than 4 bytes remain.
    pub fn read_u32(&mut self) -> Result<u32, WireError> {
        let bytes = self.take_exact::<4>()?;
        Ok(u32::from_ne_bytes(bytes))
    }

    /// Reads a Wayland 24.8 signed fixed-point value (`fixed`) in raw wire representation.
    ///
    /// # Errors
    ///
    /// Returns [`WireError::TruncatedArgument`] if fewer than 4 bytes remain.
    pub fn read_fixed(&mut self) -> Result<i32, WireError> {
        self.read_i32()
    }

    /// Reads a nullable Wayland string (`allow-null="true"`).
    ///
    /// Length `0` decodes as `Ok(None)`. Non-zero lengths must be NUL-terminated UTF-8
    /// without interior NUL bytes, padded to a 4-byte boundary.
    ///
    /// # Errors
    ///
    /// Fails on truncation, length overflow, missing/interior NUL, or invalid UTF-8.
    pub fn read_optional_string(&mut self) -> Result<Option<&'a str>, WireError> {
        let raw_len = self.read_u32()?;
        if raw_len == 0 {
            return Ok(None);
        }
        let len = usize::try_from(raw_len).map_err(|_| WireError::LengthOverflow)?;
        let padded = round_up_4(len)?;
        let raw = self.take_slice(padded)?;
        let bytes = &raw[..len];
        if *bytes.last().ok_or(WireError::MissingNulTerminator)? != 0 {
            return Err(WireError::MissingNulTerminator);
        }
        let content = &bytes[..len - 1];
        if content.contains(&0) {
            return Err(WireError::InteriorNul);
        }
        let text = std::str::from_utf8(content).map_err(WireError::InvalidUtf8)?;
        Ok(Some(text))
    }

    /// Reads a non-nullable Wayland string.
    ///
    /// # Errors
    ///
    /// Fails on NULL string (`len == 0`) or any error from [`Self::read_optional_string`].
    pub fn read_string(&mut self) -> Result<&'a str, WireError> {
        self.read_optional_string()?
            .ok_or(WireError::UnexpectedNullString)
    }

    /// Reads a Wayland byte array (`array`).
    ///
    /// # Errors
    ///
    /// Fails on truncation or length overflow.
    pub fn read_array(&mut self) -> Result<&'a [u8], WireError> {
        let raw_len = self.read_u32()?;
        let len = usize::try_from(raw_len).map_err(|_| WireError::LengthOverflow)?;
        let padded = round_up_4(len)?;
        let raw = self.take_slice(padded)?;
        Ok(&raw[..len])
    }

    /// Reads an untyped `new_id` triple: `(interface_name, version, object_id)`.
    ///
    /// # Errors
    ///
    /// Fails if the interface string, version, or object ID cannot be decoded.
    pub fn read_new_id_untyped(&mut self) -> Result<(&'a str, u32, u32), WireError> {
        let interface = self.read_string()?;
        let version = self.read_u32()?;
        let id = self.read_u32()?;
        Ok((interface, version, id))
    }

    /// Verifies that no unread trailing bytes remain in the payload.
    ///
    /// # Errors
    ///
    /// Returns [`WireError::TrailingBytes`] if any bytes remain unconsumed.
    pub const fn finish(&self) -> Result<(), WireError> {
        let remaining = self.remaining();
        if remaining == 0 {
            Ok(())
        } else {
            Err(WireError::TrailingBytes { remaining })
        }
    }

    /// Validates and skips a single 32-bit scalar argument (`int`, `uint`, or `fixed`).
    ///
    /// # Errors
    ///
    /// Returns [`WireError::TruncatedArgument`] if fewer than 4 bytes remain.
    pub fn skip_word(&mut self) -> Result<(), WireError> {
        self.advance(4)
    }

    /// Validates and skips a nullable Wayland string argument.
    ///
    /// # Errors
    ///
    /// Fails on any error reported by [`Self::read_optional_string`].
    pub fn skip_optional_string(&mut self) -> Result<(), WireError> {
        self.read_optional_string().map(|_| ())
    }

    /// Validates and skips a non-nullable Wayland string argument.
    ///
    /// # Errors
    ///
    /// Fails on any error reported by [`Self::read_string`].
    pub fn skip_string(&mut self) -> Result<(), WireError> {
        self.read_string().map(|_| ())
    }

    /// Validates and skips a Wayland byte array argument.
    ///
    /// # Errors
    ///
    /// Fails on truncation or length overflow.
    pub fn skip_array(&mut self) -> Result<(), WireError> {
        let raw_len = self.read_u32()?;
        let len = usize::try_from(raw_len).map_err(|_| WireError::LengthOverflow)?;
        let padded = round_up_4(len)?;
        self.advance(padded)
    }

    fn advance(&mut self, len: usize) -> Result<(), WireError> {
        let end = self
            .offset
            .checked_add(len)
            .ok_or(WireError::LengthOverflow)?;
        if end > self.payload.len() {
            return Err(WireError::TruncatedArgument);
        }
        self.offset = end;
        Ok(())
    }

    fn take_slice(&mut self, len: usize) -> Result<&'a [u8], WireError> {
        let end = self
            .offset
            .checked_add(len)
            .ok_or(WireError::LengthOverflow)?;
        let slice = self
            .payload
            .get(self.offset..end)
            .ok_or(WireError::TruncatedArgument)?;
        self.offset = end;
        Ok(slice)
    }

    fn take_exact<const N: usize>(&mut self) -> Result<[u8; N], WireError> {
        let slice = self.take_slice(N)?;
        let mut arr = [0u8; N];
        arr.copy_from_slice(slice);
        Ok(arr)
    }
}

/// Builder for encoding typed Wayland wire arguments into a message payload.
#[derive(Clone, Debug, Default)]
pub struct ArgWriter {
    buf: Vec<u8>,
}

impl ArgWriter {
    /// Creates an empty argument writer.
    #[must_use]
    pub fn new() -> Self {
        Self { buf: Vec::new() }
    }

    /// Borrows the encoded payload bytes written so far.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.buf
    }

    /// Consumes the writer and returns the encoded payload bytes.
    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        self.buf
    }

    /// Appends a signed 32-bit integer (`int`).
    pub fn write_i32(&mut self, value: i32) {
        self.buf.extend_from_slice(&value.to_ne_bytes());
    }

    /// Appends an unsigned 32-bit integer (`uint`, `object`, or typed `new_id`).
    pub fn write_u32(&mut self, value: u32) {
        self.buf.extend_from_slice(&value.to_ne_bytes());
    }

    /// Appends a Wayland 24.8 signed fixed-point value (`fixed`).
    pub fn write_fixed(&mut self, value: i32) {
        self.write_i32(value);
    }

    /// Appends a non-nullable Wayland string (length including NUL, UTF-8 bytes, NUL, 4-byte pad).
    ///
    /// # Errors
    ///
    /// Fails if `value` contains an interior NUL byte or its wire length overflows `u32`.
    pub fn write_string(&mut self, value: &str) -> Result<(), WireError> {
        if value.as_bytes().contains(&0) {
            return Err(WireError::InteriorNul);
        }
        let len_with_nul = value
            .len()
            .checked_add(1)
            .ok_or(WireError::LengthOverflow)?;
        let wire_len = u32::try_from(len_with_nul).map_err(|_| WireError::LengthOverflow)?;
        let padded = round_up_4(len_with_nul)?;
        self.write_u32(wire_len);
        self.buf.extend_from_slice(value.as_bytes());
        self.buf.push(0);
        let pad_len = padded - len_with_nul;
        self.buf.resize(self.buf.len() + pad_len, 0);
        Ok(())
    }

    /// Appends a nullable Wayland string (`None` is encoded as length `0`).
    ///
    /// # Errors
    ///
    /// Fails if a `Some` value contains an interior NUL byte or overflows `u32`.
    pub fn write_optional_string(&mut self, value: Option<&str>) -> Result<(), WireError> {
        if let Some(text) = value {
            self.write_string(text)
        } else {
            self.write_u32(0);
            Ok(())
        }
    }

    /// Appends a Wayland byte array (`array`), 4-byte padded.
    ///
    /// # Errors
    ///
    /// Fails if `bytes.len()` overflows `u32` or padding overflows `usize`.
    pub fn write_array(&mut self, bytes: &[u8]) -> Result<(), WireError> {
        let wire_len = u32::try_from(bytes.len()).map_err(|_| WireError::LengthOverflow)?;
        let padded = round_up_4(bytes.len())?;
        self.write_u32(wire_len);
        self.buf.extend_from_slice(bytes);
        let pad_len = padded - bytes.len();
        self.buf.resize(self.buf.len() + pad_len, 0);
        Ok(())
    }

    /// Appends an untyped `new_id` triple: `(interface, version, id)`.
    ///
    /// # Errors
    ///
    /// Fails if `interface` contains an interior NUL byte or overflows `u32`.
    pub fn write_new_id_untyped(
        &mut self,
        interface: &str,
        version: u32,
        id: u32,
    ) -> Result<(), WireError> {
        self.write_string(interface)?;
        self.write_u32(version);
        self.write_u32(id);
        Ok(())
    }
}

fn round_up_4(len: usize) -> Result<usize, WireError> {
    len.checked_add(3)
        .map(|n| n & !3usize)
        .ok_or(WireError::LengthOverflow)
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::io::{self, Write};
    use std::os::fd::{AsFd, OwnedFd};
    use std::os::unix::net::UnixStream;

    use super::{ArgReader, ArgWriter, WireError, WireMessage, WireReader, WireWriter};
    use crate::{FlushStatus, ReadStatus};

    #[test]
    fn arg_reader_and_writer_round_trip() -> Result<(), Box<dyn Error>> {
        let mut writer = ArgWriter::new();
        writer.write_i32(-42);
        writer.write_u32(0xDEAD_BEEF);
        writer.write_fixed(12345);
        writer.write_string("wl_compositor")?;
        writer.write_optional_string(None)?;
        writer.write_optional_string(Some("abc"))?;
        writer.write_array(&[1, 2, 3, 4, 5])?;
        writer.write_new_id_untyped("xdg_wm_base", 6, 17)?;

        let bytes = writer.into_bytes();
        assert_eq!(bytes.len() % 4, 0);

        let mut reader = ArgReader::new(&bytes);
        assert_eq!(reader.read_i32()?, -42);
        assert_eq!(reader.read_u32()?, 0xDEAD_BEEF);
        assert_eq!(reader.read_fixed()?, 12345);
        assert_eq!(reader.read_string()?, "wl_compositor");
        assert_eq!(reader.read_optional_string()?, None);
        assert_eq!(reader.read_optional_string()?, Some("abc"));
        assert_eq!(reader.read_array()?, &[1, 2, 3, 4, 5]);
        assert_eq!(reader.read_new_id_untyped()?, ("xdg_wm_base", 6, 17));
        reader.finish()?;
        Ok(())
    }

    #[test]
    fn arg_reader_rejects_malformed_strings_and_trailing_bytes() -> Result<(), Box<dyn Error>> {
        // NULL string rejected by read_string.
        let null_str = 0u32.to_ne_bytes();
        let mut r = ArgReader::new(&null_str);
        assert!(matches!(r.read_string(), Err(WireError::UnexpectedNullString)));

        // Missing NUL terminator.
        let mut bad = Vec::new();
        bad.extend_from_slice(&4u32.to_ne_bytes());
        bad.extend_from_slice(b"abcd");
        let mut r = ArgReader::new(&bad);
        assert!(matches!(r.read_string(), Err(WireError::MissingNulTerminator)));

        // Interior NUL.
        let mut interior = Vec::new();
        interior.extend_from_slice(&4u32.to_ne_bytes());
        interior.extend_from_slice(b"a\0b\0");
        let mut r = ArgReader::new(&interior);
        assert!(matches!(r.read_string(), Err(WireError::InteriorNul)));

        // Writer also rejects interior NUL.
        let mut w = ArgWriter::new();
        assert!(matches!(
            w.write_string("hi\0there"),
            Err(WireError::InteriorNul)
        ));

        // Trailing bytes detected by finish.
        let extra = [0u8; 8];
        let mut r = ArgReader::new(&extra);
        let val = r.read_u32()?;
        assert_eq!(val, 0);
        assert!(matches!(
            r.finish(),
            Err(WireError::TrailingBytes { remaining: 4 })
        ));
        Ok(())
    }

    #[test]
    fn wire_reader_and_writer_pass_messages_and_scm_rights() -> Result<(), Box<dyn Error>> {
        let (sock_a, sock_b) = UnixStream::pair()?;
        sock_a.set_nonblocking(true)?;
        sock_b.set_nonblocking(true)?;

        let (mut pipe_tx, pipe_rx) = UnixStream::pair()?;
        pipe_tx.write_all(b"fd-payload")?;
        drop(pipe_tx);

        let mut args = ArgWriter::new();
        args.write_u32(42);
        args.write_i32(4096);

        let mut writer = WireWriter::new();
        writer.enqueue(WireMessage {
            object_id: 5,
            opcode: 0,
            payload: args.into_bytes(),
            fds: vec![OwnedFd::from(pipe_rx)],
        })?;
        assert!(writer.has_pending());
        assert_eq!(writer.flush(sock_a.as_fd())?, FlushStatus::Drained);
        assert!(!writer.has_pending());

        let mut reader = WireReader::new();
        assert!(matches!(
            reader.read_from(sock_b.as_fd())?,
            ReadStatus::Progress(_)
        ));
        assert_eq!(reader.pending_fds(), 1);

        let header = reader.peek_header()?;
        assert!(header.is_some());
        let msg = reader.pop_message(1)?;
        let Some(msg) = msg else {
            return Err("expected a complete WireMessage".into());
        };
        assert_eq!(msg.object_id, 5);
        assert_eq!(msg.opcode, 0);
        assert_eq!(msg.fds.len(), 1);

        let mut ar = ArgReader::new(&msg.payload);
        assert_eq!(ar.read_u32()?, 42);
        assert_eq!(ar.read_i32()?, 4096);
        ar.finish()?;

        let mut received_bytes = [0u8; 10];
        let n = rustix::io::read(msg.fds[0].as_fd(), &mut received_bytes)?;
        assert_eq!(&received_bytes[..n], b"fd-payload");

        drop(sock_a);
        assert_eq!(reader.read_from(sock_b.as_fd())?, ReadStatus::Eof);
        assert!(reader.is_eof());
        assert!(reader.pop_message(0)?.is_none());
        Ok(())
    }

    #[test]
    fn wire_reader_handles_partial_reads_and_would_block() -> Result<(), Box<dyn Error>> {
        let (mut sock_a, sock_b) = UnixStream::pair()?;
        sock_b.set_nonblocking(true)?;

        let mut reader = WireReader::new();
        assert_eq!(reader.read_from(sock_b.as_fd())?, ReadStatus::WouldBlock);

        // Build a 12-byte message (header 8 + payload 4) and send it 3 bytes at a time.
        let mut frame = Vec::new();
        frame.extend_from_slice(&1u32.to_ne_bytes());
        let size_op = (12u32 << 16) | 1u32;
        frame.extend_from_slice(&size_op.to_ne_bytes());
        frame.extend_from_slice(&99u32.to_ne_bytes());

        sock_a.write_all(&frame[..5])?;
        assert!(matches!(
            reader.read_from(sock_b.as_fd())?,
            ReadStatus::Progress(5)
        ));
        assert!(reader.peek_header()?.is_none());

        sock_a.write_all(&frame[5..10])?;
        assert!(matches!(
            reader.read_from(sock_b.as_fd())?,
            ReadStatus::Progress(5)
        ));
        assert!(reader.peek_header()?.is_some());
        assert!(reader.pop_message(0)?.is_none());

        sock_a.write_all(&frame[10..])?;
        assert!(matches!(
            reader.read_from(sock_b.as_fd())?,
            ReadStatus::Progress(2)
        ));
        let Some(msg) = reader.pop_message(0)? else {
            return Err("expected completed message".into());
        };
        assert_eq!(msg.object_id, 1);
        assert_eq!(msg.opcode, 1);
        assert_eq!(msg.payload, 99u32.to_ne_bytes());

        // Missing fd detection when schema expects an fd that did not arrive.
        sock_a.write_all(&frame)?;
        assert!(matches!(
            reader.read_from(sock_b.as_fd())?,
            ReadStatus::Progress(12)
        ));
        assert!(matches!(
            reader.pop_message(1),
            Err(WireError::MissingFd {
                expected: 1,
                available: 0
            })
        ));
        Ok(())
    }

    #[test]
    fn wire_reader_preserves_buffered_bytes_before_connreset() -> Result<(), Box<dyn Error>> {
        let (mut peer, mut client) = UnixStream::pair()?;
        client.set_nonblocking(true)?;

        let mut err_args = ArgWriter::new();
        err_args.write_u32(7);
        err_args.write_u32(2);
        err_args.write_string("protocol error")?;
        let payload = err_args.into_bytes();
        let total = u32::try_from(8 + payload.len())?;
        let mut frame = Vec::new();
        frame.extend_from_slice(&1u32.to_ne_bytes());
        frame.extend_from_slice(&(total << 16).to_ne_bytes());
        frame.extend_from_slice(&payload);

        // Unread client bytes in peer's recv buffer trigger ECONNRESET when peer closes,
        // right after peer has queued a wl_display.error event for the client.
        client.write_all(b"unread-client-request")?;
        peer.write_all(&frame)?;
        drop(peer);

        let mut reader = WireReader::new();
        assert_eq!(
            reader.read_from(client.as_fd())?,
            ReadStatus::Progress(frame.len())
        );
        let Some(msg) = reader.pop_message(0)? else {
            return Err("expected buffered wl_display.error before ECONNRESET".into());
        };
        assert_eq!((msg.object_id, msg.opcode), (1, 0));
        let mut ar = ArgReader::new(&msg.payload);
        assert_eq!(ar.read_u32()?, 7);
        assert_eq!(ar.read_u32()?, 2);
        assert_eq!(ar.read_string()?, "protocol error");
        ar.finish()?;

        let next = reader.read_from(client.as_fd());
        assert!(matches!(
            next,
            Err(WireError::Io(ref err)) if err.kind() == io::ErrorKind::ConnectionReset
        ));
        Ok(())
    }
}
