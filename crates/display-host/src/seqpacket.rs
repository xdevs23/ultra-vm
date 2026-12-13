// SPDX-License-Identifier: MIT

//! Safe `AF_UNIX` `SOCK_SEQPACKET` pre-binding and `exec` wrapper (`bind-seqpacket`).

use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::FileTypeExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;

use rustix::fs::{fchmod, Mode};
use rustix::io::{fcntl_setfd, FdFlags};
use rustix::net::{bind, listen, socket_with, AddressFamily, SocketAddrUnix, SocketFlags, SocketType};

/// Errors produced by [`bind_seqpacket_socket`] and [`exec_with_seqpacket`].
#[derive(Debug)]
pub enum SeqpacketError {
    /// No command was provided after `--`.
    MissingCommand,
    /// The socket path already exists and is not a Unix domain socket.
    PathNotSocket,
    /// Invalid Unix socket address path.
    InvalidPath(io::Error),
    /// Inspecting or removing a stale socket file failed.
    RemoveStale(io::Error),
    /// Creating, setting mode on, binding, or listening on the socket failed.
    Socket(io::Error),
    /// Clearing `FD_CLOEXEC` on the listening socket failed.
    ClearCloexec(io::Error),
    /// Replacing the current process with the target command failed.
    Exec(io::Error),
}

impl fmt::Display for SeqpacketError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingCommand => f.write_str("missing command after `--`"),
            Self::PathNotSocket => {
                f.write_str("refusing to replace existing non-socket path for seqpacket listener")
            }
            Self::InvalidPath(_) => f.write_str("invalid Unix socket path"),
            Self::RemoveStale(_) => f.write_str("failed to remove stale seqpacket socket"),
            Self::Socket(_) => f.write_str("failed to bind seqpacket listening socket"),
            Self::ClearCloexec(_) => {
                f.write_str("failed to clear FD_CLOEXEC on seqpacket listening socket")
            }
            Self::Exec(_) => f.write_str("failed to exec target command"),
        }
    }
}

impl Error for SeqpacketError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidPath(err)
            | Self::RemoveStale(err)
            | Self::Socket(err)
            | Self::ClearCloexec(err)
            | Self::Exec(err) => Some(err),
            Self::MissingCommand | Self::PathNotSocket => None,
        }
    }
}

/// Removes `path` if it exists and is a Unix socket; refuses to remove non-socket files.
///
/// # Errors
///
/// Fails if `symlink_metadata` fails (other than `NotFound`), the existing file is not a
/// socket, or removing the socket fails.
pub fn remove_stale_socket(path: &Path) -> Result<(), SeqpacketError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if !meta.file_type().is_socket() {
                return Err(SeqpacketError::PathNotSocket);
            }
            fs::remove_file(path).map_err(SeqpacketError::RemoveStale)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(SeqpacketError::RemoveStale(err)),
    }
}

/// Creates a mode-`0600` listening `AF_UNIX` `SOCK_SEQPACKET` socket at `path`.
///
/// `fchmod(0o600)` is applied before `bind()` so the socket never appears on the filesystem
/// with permissive permissions.
///
/// # Errors
///
/// Fails if an existing non-socket occupies `path` or any socket syscall fails.
pub fn bind_seqpacket_socket(path: &Path) -> Result<OwnedFd, SeqpacketError> {
    remove_stale_socket(path)?;
    let addr = SocketAddrUnix::new(path).map_err(|err| SeqpacketError::InvalidPath(err.into()))?;
    let sock = socket_with(
        AddressFamily::UNIX,
        SocketType::SEQPACKET,
        SocketFlags::CLOEXEC,
        None,
    )
    .map_err(|err| SeqpacketError::Socket(err.into()))?;
    fchmod(&sock, Mode::RUSR | Mode::WUSR).map_err(|err| SeqpacketError::Socket(err.into()))?;
    bind(&sock, &addr).map_err(|err| SeqpacketError::Socket(err.into()))?;
    listen(&sock, -1).map_err(|err| SeqpacketError::Socket(err.into()))?;
    Ok(sock)
}

/// Binds a mode-`0600` `AF_UNIX` `SOCK_SEQPACKET` socket at `path`, clears `FD_CLOEXEC` only
/// on that socket, substitutes every literal `{FD}` argument in `command` with the socket's
/// decimal fd number, and `exec`s `command`.
///
/// # Errors
///
/// Only returns on failure (empty command, socket setup failure, or `exec` error).
pub fn exec_with_seqpacket(path: &Path, command: &[OsString]) -> Result<(), SeqpacketError> {
    let (program, rest) = command.split_first().ok_or(SeqpacketError::MissingCommand)?;
    let sock = bind_seqpacket_socket(path)?;
    fcntl_setfd(&sock, FdFlags::empty()).map_err(|err| SeqpacketError::ClearCloexec(err.into()))?;
    let fd_text = OsString::from(sock.as_raw_fd().to_string());
    let placeholder = OsStr::new("{FD}");

    let args: Vec<OsString> = rest
        .iter()
        .map(|arg| {
            if arg.as_os_str() == placeholder {
                fd_text.clone()
            } else {
                arg.clone()
            }
        })
        .collect();
    let mut cmd = Command::new(program);
    let err = cmd.args(&args).exec();
    drop(sock);
    Err(SeqpacketError::Exec(err))
}
