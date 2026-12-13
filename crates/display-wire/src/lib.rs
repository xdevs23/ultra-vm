// SPDX-License-Identifier: MIT

//! Wire protocols, Wayland message framing and schema allowlist, display
//! policy control types, and `ftlproxy-display-redeem` client for
//! `isolated-vm` display forwarding.

#![forbid(unsafe_code)]

pub mod broker_control;
pub mod policy;
pub mod redeem;
pub mod vsock_proto;
pub mod wayland;

/// Outcome of a single non-blocking read step on a file descriptor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadStatus {
    /// Read at least one byte from the peer.
    Progress(usize),
    /// The socket has no more bytes ready right now (`EAGAIN` / `EWOULDBLOCK`).
    WouldBlock,
    /// The peer closed the write half of the stream (EOF).
    Eof,
}

/// Outcome of a non-blocking flush step on a file descriptor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlushStatus {
    /// All queued bytes and file descriptors have been written to the kernel.
    Drained,
    /// The kernel send buffer is full (`EAGAIN` / `EWOULDBLOCK`); call again when writable.
    WouldBlock,
}
