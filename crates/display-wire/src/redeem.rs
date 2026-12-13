// SPDX-License-Identifier: MIT

//! Safe Rust client for the `ftlproxy-display-redeem` `AF_UNIX` `SOCK_SEQPACKET` protocol.

use std::error::Error;
use std::fmt;
use std::io::{self, IoSlice, IoSliceMut};
use std::mem::MaybeUninit;
use std::num::NonZeroU32;
use std::os::fd::OwnedFd;
use std::path::Path;

use rustix::net::{
    connect, recvmsg, sendmsg, socket_with, AddressFamily, RecvAncillaryBuffer,
    RecvAncillaryMessage, RecvFlags, ReturnFlags, SendAncillaryBuffer, SendFlags, SocketAddrUnix,
    SocketFlags, SocketType,
};

/// Wire protocol version for `ftlproxy-display-redeem`.
pub const PROTOCOL_VERSION: u8 = 1;

/// Fixed byte length of a display redeem request packet.
pub const REQUEST_LEN: usize = 20;

/// Fixed byte length of a display redeem reply packet.
pub const REPLY_LEN: usize = 16;

/// Opaque 128-bit token identifying an exported host `dma-buf` or `drm_syncobj` timeline.
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(transparent)]
pub struct DisplayToken(pub [u8; Self::LEN]);

impl DisplayToken {
    /// Length of a display token in bytes.
    pub const LEN: usize = 16;

    /// The all-zero token, which never names a live export.
    pub const ZERO: Self = Self([0; Self::LEN]);

    /// Returns whether every byte of the token is zero.
    #[must_use]
    pub const fn is_zero(self) -> bool {
        u128::from_ne_bytes(self.0) == 0
    }
}

impl fmt::Debug for DisplayToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_zero() {
            f.write_str("DisplayToken(ZERO)")
        } else {
            f.write_str("DisplayToken(<redacted>)")
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum Op {
    RedeemDmabuf = 1,
    RedeemSyncobj = 2,
}

fn encode_request(op: Op, token: DisplayToken) -> [u8; REQUEST_LEN] {
    let mut frame = [0u8; REQUEST_LEN];
    frame[0] = PROTOCOL_VERSION;
    frame[1] = op as u8;
    frame[2] = 0;
    frame[3] = 0;
    frame[4..REQUEST_LEN].copy_from_slice(&token.0);
    frame
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Reply {
    status: u32,
    flags: u32,
    size: u64,
}

fn decode_reply(bytes: &[u8; REPLY_LEN]) -> Reply {
    let status = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let flags = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    let size = u64::from_le_bytes([
        bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
    ]);
    Reply {
        status,
        flags,
        size,
    }
}

/// Errors returned by [`RedeemClient`].
#[derive(Debug)]
pub enum RedeemError {
    /// The Unix socket path was invalid.
    InvalidPath(io::Error),
    /// Creating or connecting the `SOCK_SEQPACKET` socket failed.
    Connect(io::Error),
    /// Caller attempted to redeem the all-zero token.
    ZeroToken,
    /// Sending the redeem request failed.
    Send(io::Error),
    /// The `SOCK_SEQPACKET` send wrote fewer bytes than the request length.
    ShortWrite {
        /// Bytes actually sent.
        sent: usize,
        /// Expected byte count.
        expected: usize,
    },
    /// Receiving the redeem reply failed.
    Receive(io::Error),
    /// The redeem server closed the connection without replying.
    Disconnected,
    /// The reply payload or ancillary control data was truncated.
    TruncatedReply,
    /// The reply packet length did not equal [`REPLY_LEN`].
    WrongReplyLength {
        /// Bytes received.
        got: usize,
        /// Expected byte count.
        expected: usize,
    },
    /// The reply carried non-zero reserved flags.
    NonZeroFlags(u32),
    /// An error reply unexpectedly carried file descriptors.
    ErrorReplyWithFd,
    /// The redeem server rejected the request with a positive errno.
    Remote(NonZeroU32),
    /// A success reply did not carry a file descriptor.
    MissingFd,
    /// A success reply carried more than one file descriptor.
    ExtraFd {
        /// Total number of file descriptors received.
        count: usize,
    },
    /// A syncobj reply carried a non-zero byte size.
    NonZeroSyncobjSize(u64),
}

impl fmt::Display for RedeemError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPath(_) => f.write_str("invalid display redeem Unix socket path"),
            Self::Connect(_) => f.write_str("cannot connect to display redeem socket"),
            Self::ZeroToken => f.write_str("cannot redeem all-zero display token"),
            Self::Send(_) => f.write_str("cannot send display redeem request"),
            Self::ShortWrite { sent, expected } => {
                write!(
                    f,
                    "short write on display redeem seqpacket socket ({sent}/{expected} bytes)"
                )
            }
            Self::Receive(_) => f.write_str("cannot receive display redeem reply"),
            Self::Disconnected => f.write_str("display redeem server closed the connection"),
            Self::TruncatedReply => f.write_str("display redeem reply was truncated"),
            Self::WrongReplyLength { got, expected } => {
                write!(
                    f,
                    "display redeem reply had wrong length ({got} bytes, expected {expected})"
                )
            }
            Self::NonZeroFlags(flags) => {
                write!(f, "display redeem reply carried non-zero flags ({flags:#x})")
            }
            Self::ErrorReplyWithFd => {
                f.write_str("display redeem error reply unexpectedly carried file descriptors")
            }
            Self::Remote(errno) => {
                write!(f, "display redeem rejected with errno {}", errno.get())
            }
            Self::MissingFd => f.write_str("display redeem success reply missing file descriptor"),
            Self::ExtraFd { count } => {
                write!(
                    f,
                    "display redeem success reply carried {count} file descriptors (expected 1)"
                )
            }
            Self::NonZeroSyncobjSize(size) => {
                write!(
                    f,
                    "display redeem syncobj reply carried non-zero size ({size})"
                )
            }
        }
    }
}

impl Error for RedeemError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidPath(err)
            | Self::Connect(err)
            | Self::Send(err)
            | Self::Receive(err) => Some(err),
            Self::ZeroToken
            | Self::ShortWrite { .. }
            | Self::Disconnected
            | Self::TruncatedReply
            | Self::WrongReplyLength { .. }
            | Self::NonZeroFlags(_)
            | Self::ErrorReplyWithFd
            | Self::Remote(_)
            | Self::MissingFd
            | Self::ExtraFd { .. }
            | Self::NonZeroSyncobjSize(_) => None,
        }
    }
}

/// Client for redeeming `ftlproxy` display tokens over `AF_UNIX` `SOCK_SEQPACKET`.
pub struct RedeemClient {
    socket: OwnedFd,
}

impl RedeemClient {
    /// Connects to a display redeem `AF_UNIX` `SOCK_SEQPACKET` socket at `path`.
    ///
    /// # Errors
    ///
    /// Fails if `path` is not a valid Unix socket address or connecting fails.
    pub fn connect(path: &Path) -> Result<Self, RedeemError> {
        let addr = SocketAddrUnix::new(path).map_err(|err| RedeemError::InvalidPath(err.into()))?;
        let socket = socket_with(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC,
            None,
        )
        .map_err(|err| RedeemError::Connect(err.into()))?;
        connect(&socket, &addr).map_err(|err| RedeemError::Connect(err.into()))?;
        Ok(Self { socket })
    }

    /// Wraps an already-connected `AF_UNIX` `SOCK_SEQPACKET` socket.
    #[must_use]
    pub fn from_fd(socket: OwnedFd) -> Self {
        Self { socket }
    }

    /// Redeems an exported host `dma-buf` token for its file descriptor and byte size.
    ///
    /// # Errors
    ///
    /// Fails on zero token, transport, protocol, or remote errors.
    pub fn redeem_dmabuf(&mut self, token: DisplayToken) -> Result<(OwnedFd, u64), RedeemError> {
        self.exchange(Op::RedeemDmabuf, token)
    }

    /// Redeems an exported host `drm_syncobj` token for its file descriptor.
    ///
    /// # Errors
    ///
    /// Fails on zero token, transport, protocol, or remote errors.
    pub fn redeem_syncobj(&mut self, token: DisplayToken) -> Result<OwnedFd, RedeemError> {
        let (fd, size) = self.exchange(Op::RedeemSyncobj, token)?;
        if size != 0 {
            return Err(RedeemError::NonZeroSyncobjSize(size));
        }
        Ok(fd)
    }

    fn exchange(&mut self, op: Op, token: DisplayToken) -> Result<(OwnedFd, u64), RedeemError> {
        if token.is_zero() {
            return Err(RedeemError::ZeroToken);
        }

        let request = encode_request(op, token);
        let iov = [IoSlice::new(&request)];
        let mut control = SendAncillaryBuffer::default();
        loop {
            match sendmsg(&self.socket, &iov, &mut control, SendFlags::NOSIGNAL) {
                Ok(sent) if sent == request.len() => break,
                Ok(sent) => {
                    return Err(RedeemError::ShortWrite {
                        sent,
                        expected: request.len(),
                    });
                }
                Err(rustix::io::Errno::INTR) => {}
                Err(err) => return Err(RedeemError::Send(err.into())),
            }
        }

        let mut buf = [0u8; REPLY_LEN];
        let mut recv_iov = [IoSliceMut::new(&mut buf)];
        // Space for 2 fds so an unexpected second fd is explicitly detected as ExtraFd
        // while 3+ fds trigger ReturnFlags::CTRUNC.
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(2))];
        let mut recv_control = RecvAncillaryBuffer::new(&mut space);
        let received = loop {
            match recvmsg(
                &self.socket,
                &mut recv_iov,
                &mut recv_control,
                RecvFlags::CMSG_CLOEXEC,
            ) {
                Ok(received) => break received,
                Err(rustix::io::Errno::INTR) => {}
                Err(err) => return Err(RedeemError::Receive(err.into())),
            }
        };

        // Drain ancillary messages unconditionally so received OwnedFds never leak on error paths.
        let mut fds = Vec::new();
        for msg in recv_control.drain() {
            if let RecvAncillaryMessage::ScmRights(rights) = msg {
                fds.extend(rights);
            }
        }

        if received.bytes == 0 {
            return Err(RedeemError::Disconnected);
        }
        if received.flags.contains(ReturnFlags::TRUNC)
            || received.flags.contains(ReturnFlags::CTRUNC)
        {
            return Err(RedeemError::TruncatedReply);
        }
        if received.bytes != REPLY_LEN {
            return Err(RedeemError::WrongReplyLength {
                got: received.bytes,
                expected: REPLY_LEN,
            });
        }

        let reply = decode_reply(&buf);
        if reply.flags != 0 {
            return Err(RedeemError::NonZeroFlags(reply.flags));
        }

        if let Some(errno) = NonZeroU32::new(reply.status) {
            if !fds.is_empty() {
                return Err(RedeemError::ErrorReplyWithFd);
            }
            return Err(RedeemError::Remote(errno));
        }

        let fd_count = fds.len();
        let mut fds = fds.into_iter();
        let fd = fds.next().ok_or(RedeemError::MissingFd)?;
        if fds.next().is_some() {
            return Err(RedeemError::ExtraFd { count: fd_count });
        }
        Ok((fd, reply.size))
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::io::{IoSlice, IoSliceMut};
    use std::mem::MaybeUninit;
    use std::num::NonZeroU32;
    use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
    use std::os::unix::net::UnixStream;
    use std::thread;

    use rustix::net::{
        accept_with, bind, listen, recvmsg, sendmsg, socket_with, socketpair, AddressFamily,
        RecvAncillaryBuffer, RecvFlags, SendAncillaryBuffer, SendAncillaryMessage, SendFlags,
        SocketAddrUnix, SocketFlags, SocketType,
    };

    use super::{DisplayToken, RedeemClient, RedeemError, PROTOCOL_VERSION, REPLY_LEN, REQUEST_LEN};

    fn seqpacket_pair() -> Result<(OwnedFd, OwnedFd), Box<dyn Error>> {
        let pair = socketpair(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC,
            None,
        )?;
        Ok(pair)
    }

    fn make_dummy_fd() -> Result<OwnedFd, Box<dyn Error>> {
        let (a, b) = UnixStream::pair()?;
        drop(b);
        Ok(OwnedFd::from(a))
    }

    fn recv_req(server: BorrowedFd<'_>) -> Result<[u8; REQUEST_LEN], Box<dyn Error>> {
        let mut buf = [0u8; REQUEST_LEN];
        let mut iov = [IoSliceMut::new(&mut buf)];
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut control = RecvAncillaryBuffer::new(&mut space);
        let received = recvmsg(server, &mut iov, &mut control, RecvFlags::CMSG_CLOEXEC)?;
        assert_eq!(received.bytes, REQUEST_LEN);
        Ok(buf)
    }

    fn send_raw_reply(
        server: BorrowedFd<'_>,
        bytes: &[u8],
        fds: &[BorrowedFd<'_>],
    ) -> Result<(), Box<dyn Error>> {
        let iov = [IoSlice::new(bytes)];
        if fds.is_empty() {
            let mut control = SendAncillaryBuffer::default();
            let sent = sendmsg(server, &iov, &mut control, SendFlags::NOSIGNAL)?;
            assert_eq!(sent, bytes.len());
        } else {
            let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(4))];
            let mut control = SendAncillaryBuffer::new(&mut space);
            let pushed = control.push(SendAncillaryMessage::ScmRights(fds));
            assert!(pushed);
            let sent = sendmsg(server, &iov, &mut control, SendFlags::NOSIGNAL)?;
            assert_eq!(sent, bytes.len());
        }
        Ok(())
    }

    fn encode_reply(status: u32, flags: u32, size: u64) -> [u8; REPLY_LEN] {
        let mut out = [0u8; REPLY_LEN];
        out[0..4].copy_from_slice(&status.to_le_bytes());
        out[4..8].copy_from_slice(&flags.to_le_bytes());
        out[8..16].copy_from_slice(&size.to_le_bytes());
        out
    }

    #[test]
    fn dmabuf_success() -> Result<(), Box<dyn Error>> {
        let (client_fd, server_fd) = seqpacket_pair()?;
        let token = DisplayToken([1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]);
        let expected_size = 4096 * 1024;

        let handle = thread::spawn(move || -> Result<(), String> {
            let req = recv_req(server_fd.as_fd()).map_err(|e| e.to_string())?;
            assert_eq!(req[0], PROTOCOL_VERSION);
            assert_eq!(req[1], 1);
            assert_eq!(&req[2..4], &[0, 0]);
            assert_eq!(&req[4..REQUEST_LEN], &token.0);
            let dummy = make_dummy_fd().map_err(|e| e.to_string())?;
            let reply = encode_reply(0, 0, expected_size);
            send_raw_reply(server_fd.as_fd(), &reply, &[dummy.as_fd()])
                .map_err(|e| e.to_string())?;
            Ok(())
        });

        let mut client = RedeemClient::from_fd(client_fd);
        let (fd, size) = client.redeem_dmabuf(token)?;
        drop(fd);
        assert_eq!(size, expected_size);
        match handle.join() {
            Ok(Ok(())) => Ok(()),
            Ok(Err(msg)) => Err(msg.into()),
            Err(_) => Err("server thread panicked".into()),
        }
    }

    #[test]
    fn syncobj_success() -> Result<(), Box<dyn Error>> {
        let (client_fd, server_fd) = seqpacket_pair()?;
        let token = DisplayToken([0xAB; 16]);

        let handle = thread::spawn(move || -> Result<(), String> {
            let req = recv_req(server_fd.as_fd()).map_err(|e| e.to_string())?;
            assert_eq!(req[0], PROTOCOL_VERSION);
            assert_eq!(req[1], 2);
            assert_eq!(&req[4..REQUEST_LEN], &token.0);
            let dummy = make_dummy_fd().map_err(|e| e.to_string())?;
            let reply = encode_reply(0, 0, 0);
            send_raw_reply(server_fd.as_fd(), &reply, &[dummy.as_fd()])
                .map_err(|e| e.to_string())?;
            Ok(())
        });

        let mut client = RedeemClient::from_fd(client_fd);
        let fd = client.redeem_syncobj(token)?;
        drop(fd);
        match handle.join() {
            Ok(Ok(())) => Ok(()),
            Ok(Err(msg)) => Err(msg.into()),
            Err(_) => Err("server thread panicked".into()),
        }
    }

    #[test]
    fn zero_token_rejected_locally() -> Result<(), Box<dyn Error>> {
        let (client_fd, server_fd) = seqpacket_pair()?;
        let mut client = RedeemClient::from_fd(client_fd);
        assert!(matches!(
            client.redeem_dmabuf(DisplayToken::ZERO),
            Err(RedeemError::ZeroToken)
        ));
        assert!(matches!(
            client.redeem_syncobj(DisplayToken::ZERO),
            Err(RedeemError::ZeroToken)
        ));
        drop(server_fd);
        assert_eq!(format!("{:?}", DisplayToken::ZERO), "DisplayToken(ZERO)");
        assert_eq!(
            format!("{:?}", DisplayToken([7; 16])),
            "DisplayToken(<redacted>)"
        );
        Ok(())
    }

    #[test]
    fn remote_errno_and_error_with_fd() -> Result<(), Box<dyn Error>> {
        let (client_fd, server_fd) = seqpacket_pair()?;
        let token = DisplayToken([9; 16]);

        let handle = thread::spawn(move || -> Result<(), String> {
            let req = recv_req(server_fd.as_fd()).map_err(|e| e.to_string())?;
            assert_eq!(req[0], PROTOCOL_VERSION);
            let reply = encode_reply(2, 0, 0);
            send_raw_reply(server_fd.as_fd(), &reply, &[]).map_err(|e| e.to_string())?;

            let req = recv_req(server_fd.as_fd()).map_err(|e| e.to_string())?;
            assert_eq!(req[0], PROTOCOL_VERSION);
            let dummy = make_dummy_fd().map_err(|e| e.to_string())?;
            send_raw_reply(server_fd.as_fd(), &reply, &[dummy.as_fd()])
                .map_err(|e| e.to_string())?;
            Ok(())
        });

        let mut client = RedeemClient::from_fd(client_fd);
        let res = client.redeem_dmabuf(token);
        assert!(matches!(
            res,
            Err(RedeemError::Remote(errno)) if errno == NonZeroU32::MIN.saturating_add(1)
        ));
        assert!(matches!(
            client.redeem_dmabuf(token),
            Err(RedeemError::ErrorReplyWithFd)
        ));

        match handle.join() {
            Ok(Ok(())) => Ok(()),
            Ok(Err(msg)) => Err(msg.into()),
            Err(_) => Err("server thread panicked".into()),
        }
    }

    #[test]
    fn malformed_replies_are_rejected() -> Result<(), Box<dyn Error>> {
        let (client_fd, server_fd) = seqpacket_pair()?;
        let token = DisplayToken([3; 16]);

        let handle = thread::spawn(move || -> Result<(), String> {
            // 1. Truncated reply (> REPLY_LEN triggers MSG_TRUNC).
            let req = recv_req(server_fd.as_fd()).map_err(|e| e.to_string())?;
            assert_eq!(req[0], PROTOCOL_VERSION);
            send_raw_reply(server_fd.as_fd(), &[0u8; REPLY_LEN + 4], &[])
                .map_err(|e| e.to_string())?;

            // 2. Wrong-sized reply (too short).
            let req = recv_req(server_fd.as_fd()).map_err(|e| e.to_string())?;
            assert_eq!(req[0], PROTOCOL_VERSION);
            send_raw_reply(server_fd.as_fd(), &[0u8; 8], &[]).map_err(|e| e.to_string())?;

            // 3. Non-zero flags.
            let req = recv_req(server_fd.as_fd()).map_err(|e| e.to_string())?;
            assert_eq!(req[0], PROTOCOL_VERSION);
            let dummy = make_dummy_fd().map_err(|e| e.to_string())?;
            let bad_flags = encode_reply(0, 1, 4096);
            send_raw_reply(server_fd.as_fd(), &bad_flags, &[dummy.as_fd()])
                .map_err(|e| e.to_string())?;

            // 4. Non-zero syncobj size.
            let req = recv_req(server_fd.as_fd()).map_err(|e| e.to_string())?;
            assert_eq!(req[0], PROTOCOL_VERSION);
            let dummy = make_dummy_fd().map_err(|e| e.to_string())?;
            let bad_syncobj = encode_reply(0, 0, 128);
            send_raw_reply(server_fd.as_fd(), &bad_syncobj, &[dummy.as_fd()])
                .map_err(|e| e.to_string())?;

            // 5. Missing fd on success.
            let req = recv_req(server_fd.as_fd()).map_err(|e| e.to_string())?;
            assert_eq!(req[0], PROTOCOL_VERSION);
            let ok_reply = encode_reply(0, 0, 4096);
            send_raw_reply(server_fd.as_fd(), &ok_reply, &[]).map_err(|e| e.to_string())?;

            // 6. Extra fd on success (2 fds).
            let req = recv_req(server_fd.as_fd()).map_err(|e| e.to_string())?;
            assert_eq!(req[0], PROTOCOL_VERSION);
            let d1 = make_dummy_fd().map_err(|e| e.to_string())?;
            let d2 = make_dummy_fd().map_err(|e| e.to_string())?;
            send_raw_reply(server_fd.as_fd(), &ok_reply, &[d1.as_fd(), d2.as_fd()])
                .map_err(|e| e.to_string())?;

            // 7. Disconnect without replying.
            let req = recv_req(server_fd.as_fd()).map_err(|e| e.to_string())?;
            assert_eq!(req[0], PROTOCOL_VERSION);
            drop(server_fd);
            Ok(())
        });

        let mut client = RedeemClient::from_fd(client_fd);
        assert!(matches!(
            client.redeem_dmabuf(token),
            Err(RedeemError::TruncatedReply)
        ));
        assert!(matches!(
            client.redeem_dmabuf(token),
            Err(RedeemError::WrongReplyLength {
                got: 8,
                expected: REPLY_LEN
            })
        ));
        assert!(matches!(
            client.redeem_dmabuf(token),
            Err(RedeemError::NonZeroFlags(1))
        ));
        assert!(matches!(
            client.redeem_syncobj(token),
            Err(RedeemError::NonZeroSyncobjSize(128))
        ));
        assert!(matches!(
            client.redeem_dmabuf(token),
            Err(RedeemError::MissingFd)
        ));
        assert!(matches!(
            client.redeem_dmabuf(token),
            Err(RedeemError::ExtraFd { count: 2 })
        ));
        assert!(matches!(
            client.redeem_dmabuf(token),
            Err(RedeemError::Disconnected)
        ));

        match handle.join() {
            Ok(Ok(())) => Ok(()),
            Ok(Err(msg)) => Err(msg.into()),
            Err(_) => Err("server thread panicked".into()),
        }
    }

    #[test]
    fn connect_over_seqpacket_listener_path() -> Result<(), Box<dyn Error>> {
        let sock_path = std::env::temp_dir().join(format!(
            "isolated-vm-display-redeem-test-{}.sock",
            std::process::id()
        ));
        if sock_path.exists() {
            std::fs::remove_file(&sock_path)?;
        }

        let listener = socket_with(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC,
            None,
        )?;
        let addr = SocketAddrUnix::new(&sock_path)?;
        bind(&listener, &addr)?;
        listen(&listener, 4)?;

        let token = DisplayToken([0x55; 16]);
        let handle = thread::spawn(move || -> Result<(), String> {
            let conn = accept_with(&listener, SocketFlags::CLOEXEC).map_err(|e| e.to_string())?;
            let req = recv_req(conn.as_fd()).map_err(|e| e.to_string())?;
            assert_eq!(req[0], PROTOCOL_VERSION);
            assert_eq!(req[1], 1);
            assert_eq!(&req[4..REQUEST_LEN], &token.0);
            let dummy = make_dummy_fd().map_err(|e| e.to_string())?;
            let reply = encode_reply(0, 0, 8192);
            send_raw_reply(conn.as_fd(), &reply, &[dummy.as_fd()]).map_err(|e| e.to_string())?;
            Ok(())
        });

        let mut client = RedeemClient::connect(&sock_path)?;
        let (fd, size) = client.redeem_dmabuf(token)?;
        drop(fd);
        assert_eq!(size, 8192);

        std::fs::remove_file(&sock_path)?;
        match handle.join() {
            Ok(Ok(())) => Ok(()),
            Ok(Err(msg)) => Err(msg.into()),
            Err(_) => Err("server thread panicked".into()),
        }
    }
}
