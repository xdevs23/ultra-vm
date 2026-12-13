// SPDX-License-Identifier: MIT

//! On-demand rootless `Xwayland` socket activation and lifecycle manager.

#![forbid(unsafe_code)]

use std::error::Error;
use std::fmt;
use std::fs;
use std::io;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;

use rustix::event::{poll, PollFd, PollFlags};
use rustix::fs::{chmod, Mode};
use rustix::io::{fcntl_setfd, Errno, FdFlags};
use rustix::net::{
    accept_with, bind, listen, socket_with, socketpair, AddressFamily, SocketAddrUnix, SocketFlags,
    SocketType,
};
use vm_channel::vsock::{self, CID_HOST};

use crate::bridge::Bridge;
use crate::ioctl::{DisplayExporter, KernelDisplayExporter};
use crate::xwm::{xwm_channel_pair, Xwm};

const X11_SOCKET_DIR: &str = "/tmp/.X11-unix";

/// Host display proxy transport target dialed for every guest client session.
#[derive(Clone, Debug)]
pub enum HostEndpoint {
    /// Connect to the host display proxy over `AF_VSOCK` (`CID_HOST`, `port`).
    Vsock {
        /// Host vsock port number.
        port: u32,
    },
    /// Connect to a host display proxy listening on an `AF_UNIX` stream socket (used in tests).
    Unix {
        /// Path to the host Unix stream socket.
        path: PathBuf,
    },
}

impl HostEndpoint {
    /// Opens a fresh connection to the host display proxy.
    ///
    /// # Errors
    ///
    /// Fails if the host refuses the connection or the transport is unavailable.
    pub fn connect(&self) -> io::Result<OwnedFd> {
        match self {
            Self::Vsock { port } => {
                let stream = vsock::Stream::connect(CID_HOST, *port)?;
                let owned = stream.as_fd().try_clone_to_owned()?;
                drop(stream);
                Ok(owned)
            }
            Self::Unix { path } => Ok(OwnedFd::from(UnixStream::connect(path)?)),
        }
    }
}

/// Errors returned while setting up or polling the on-demand X11 listener.
#[derive(Debug)]
pub enum XwaylandError {
    /// Failed to create or set permissions on `/tmp/.X11-unix`.
    CreateDir(io::Error),
    /// Failed to bind or listen on `/tmp/.X11-unix/X<display>`.
    BindSocket(io::Error),
    /// Failed while polling the X11 listening socket.
    Poll(io::Error),
}

impl fmt::Display for XwaylandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CreateDir(_) => f.write_str("cannot prepare /tmp/.X11-unix directory"),
            Self::BindSocket(_) => f.write_str("cannot bind X11 Unix listening socket"),
            Self::Poll(_) => f.write_str("poll failed on X11 listening socket"),
        }
    }
}

impl Error for XwaylandError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::CreateDir(err) | Self::BindSocket(err) | Self::Poll(err) => Some(err),
        }
    }
}

/// Binds `/tmp/.X11-unix/X<display_num>` and waits for X11 client connections to launch
/// `Xwayland` on demand in rootless mode.
///
/// # Errors
///
/// Fails if the X11 listening socket cannot be created or polled.
pub fn run_xwayland_watcher(
    xwayland_bin: &Path,
    display_num: u32,
    endpoint: &HostEndpoint,
    spawn_lock: &Arc<Mutex<()>>,
) -> Result<(), XwaylandError> {
    let (listen_fd, socket_path) = bind_x11_listener(Path::new(X11_SOCKET_DIR), display_num)?;
    vm_log::log!(
        "Xwayland on-demand listener ready on :{} ({})",
        display_num,
        socket_path.display()
    );

    loop {
        wait_for_incoming_x11(&listen_fd)?;
        launch_once(xwayland_bin, display_num, &listen_fd, endpoint, spawn_lock);
    }
}

fn bind_x11_listener(dir: &Path, display_num: u32) -> Result<(OwnedFd, PathBuf), XwaylandError> {
    fs::create_dir_all(dir).map_err(XwaylandError::CreateDir)?;
    chmod(dir, Mode::from_raw_mode(0o1777))
        .map_err(|err| XwaylandError::CreateDir(err.into()))?;

    let socket_path = dir.join(format!("X{display_num}"));
    match fs::remove_file(&socket_path) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(XwaylandError::BindSocket(err)),
    }

    let listen_fd = socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC,
        None,
    )
    .map_err(|err| XwaylandError::BindSocket(err.into()))?;

    let addr =
        SocketAddrUnix::new(&socket_path).map_err(|err| XwaylandError::BindSocket(err.into()))?;
    bind(&listen_fd, &addr).map_err(|err| XwaylandError::BindSocket(err.into()))?;
    chmod(&socket_path, Mode::from_raw_mode(0o777))
        .map_err(|err| XwaylandError::BindSocket(err.into()))?;
    listen(&listen_fd, 16).map_err(|err| XwaylandError::BindSocket(err.into()))?;

    Ok((listen_fd, socket_path))
}

fn wait_for_incoming_x11(listen_fd: &OwnedFd) -> Result<(), XwaylandError> {
    loop {
        let mut fds = [PollFd::new(listen_fd, PollFlags::IN)];
        match poll(&mut fds, None) {
            Ok(_) => {
                if fds[0]
                    .revents()
                    .intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR)
                {
                    return Ok(());
                }
            }
            Err(Errno::INTR) => {}
            Err(err) => return Err(XwaylandError::Poll(err.into())),
        }
    }
}

fn drain_rejected_x11_client(listen_fd: &OwnedFd) {
    match accept_with(listen_fd, SocketFlags::CLOEXEC | SocketFlags::NONBLOCK) {
        Ok(client) => drop(client),
        Err(err) if err == Errno::AGAIN || err == Errno::WOULDBLOCK => {}
        Err(err) => vm_log::log!("failed to drain rejected X11 client: {err}"),
    }
}

fn launch_once(
    xwayland_bin: &Path,
    display_num: u32,
    listen_fd: &OwnedFd,
    endpoint: &HostEndpoint,
    spawn_lock: &Arc<Mutex<()>>,
) {
    let host_fd = match endpoint.connect() {
        Ok(fd) => fd,
        Err(err) => {
            vm_log::log!("cannot dial host display proxy for Xwayland: {err}");
            drain_rejected_x11_client(listen_fd);
            return;
        }
    };

    let exporter: Option<Box<dyn DisplayExporter>> = match KernelDisplayExporter::open_session() {
        Ok(Some(exp)) => Some(Box::new(exp)),
        Ok(None) => None,
        Err(err) => {
            vm_log::log!("failed to open /dev/ftlproxy-display session for Xwayland: {err}");
            drain_rejected_x11_client(listen_fd);
            return;
        }
    };

    let (wayland_bridge_fd, wayland_child_fd) = match socketpair(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC,
        None,
    ) {
        Ok(pair) => pair,
        Err(err) => {
            vm_log::log!("failed to create Xwayland Wayland socketpair: {err}");
            drain_rejected_x11_client(listen_fd);
            return;
        }
    };

    let (xwm_socket_fd, xwm_child_fd) = match socketpair(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC,
        None,
    ) {
        Ok(pair) => pair,
        Err(err) => {
            vm_log::log!("failed to create Xwayland WM socketpair: {err}");
            drain_rejected_x11_client(listen_fd);
            return;
        }
    };

    let (xwm_channel, xwm_handle) = match xwm_channel_pair() {
        Ok(pair) => pair,
        Err(err) => {
            vm_log::log!("failed to create XWM channel pair: {err}");
            drain_rejected_x11_client(listen_fd);
            return;
        }
    };

    let mut child = match spawn_xwayland_locked(
        xwayland_bin,
        display_num,
        listen_fd,
        &wayland_child_fd,
        &xwm_child_fd,
        spawn_lock,
    ) {
        Ok(child) => child,
        Err(err) => {
            vm_log::log!("failed to spawn {}: {err}", xwayland_bin.display());
            drain_rejected_x11_client(listen_fd);
            return;
        }
    };
    drop(wayland_child_fd);
    drop(xwm_child_fd);

    let bridge_thread = thread::spawn(move || {
        match Bridge::new(wayland_bridge_fd, host_fd, exporter, Some(xwm_channel)) {
            Ok(mut bridge) => {
                if let Err(err) = bridge.run() {
                    vm_log::log!("Xwayland Wayland bridge ended with error: {err}");
                }
            }
            Err(err) => vm_log::log!("failed to initialize Xwayland Wayland bridge: {err}"),
        }
    });

    let xwm_thread = thread::spawn(move || match Xwm::connect(xwm_socket_fd, xwm_handle) {
        Ok(mut xwm) => {
            if let Err(err) = xwm.run() {
                vm_log::log!("rootless XWM ended with error: {err}");
            }
        }
        Err(err) => vm_log::log!("rootless XWM failed to connect: {err}"),
    });

    match child.wait() {
        Ok(status) => vm_log::log!("Xwayland :{display_num} exited with status {status}"),
        Err(err) => vm_log::log!("failed waiting for Xwayland :{display_num}: {err}"),
    }

    if bridge_thread.join().is_err() {
        vm_log::log!("Xwayland bridge thread panicked");
    }
    if xwm_thread.join().is_err() {
        vm_log::log!("XWM thread panicked");
    }
}

fn spawn_xwayland_locked(
    xwayland_bin: &Path,
    display_num: u32,
    listen_fd: &OwnedFd,
    wayland_child_fd: &OwnedFd,
    xwm_child_fd: &OwnedFd,
    spawn_lock: &Arc<Mutex<()>>,
) -> io::Result<std::process::Child> {
    let guard = spawn_lock
        .lock()
        .map_err(|_| io::Error::other("Xwayland spawn lock poisoned"))?;

    clear_cloexec(listen_fd)?;
    let spawn_result = (|| -> io::Result<std::process::Child> {
        clear_cloexec(wayland_child_fd)?;
        clear_cloexec(xwm_child_fd)?;

        let display_arg = format!(":{display_num}");
        let listen_arg = listen_fd.as_raw_fd().to_string();
        let xwm_arg = xwm_child_fd.as_raw_fd().to_string();
        let wayland_arg = wayland_child_fd.as_raw_fd().to_string();

        Command::new(xwayland_bin)
            .args([
                display_arg.as_str(),
                "-rootless",
                "-listenfd",
                listen_arg.as_str(),
                "-wm",
                xwm_arg.as_str(),
                "-noreset",
            ])
            .env("WAYLAND_SOCKET", wayland_arg)
            .spawn()
    })();

    if let Err(err) = set_cloexec(listen_fd) {
        vm_log::log!("failed to restore CLOEXEC on X11 listening socket: {err}");
    }
    drop(guard);
    spawn_result
}

fn clear_cloexec(fd: &OwnedFd) -> io::Result<()> {
    fcntl_setfd(fd.as_fd(), FdFlags::empty()).map_err(io::Error::from)
}

fn set_cloexec(fd: &OwnedFd) -> io::Result<()> {
    fcntl_setfd(fd.as_fd(), FdFlags::CLOEXEC).map_err(io::Error::from)
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fs;
    use std::os::fd::AsFd;
    use std::time::{SystemTime, UNIX_EPOCH};

    use rustix::io::{fcntl_getfd, FdFlags};

    use super::{bind_x11_listener, clear_cloexec, set_cloexec};

    #[test]
    fn bind_x11_listener_creates_cloexec_socket_and_toggles_flag() -> Result<(), Box<dyn Error>> {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let dir = std::env::temp_dir().join(format!("ivm-x11-test-{nanos}"));
        let (fd, sock_path) = bind_x11_listener(&dir, 99)?;
        assert!(sock_path.exists());
        assert!(fcntl_getfd(fd.as_fd())?.contains(FdFlags::CLOEXEC));

        clear_cloexec(&fd)?;
        assert!(!fcntl_getfd(fd.as_fd())?.contains(FdFlags::CLOEXEC));
        set_cloexec(&fd)?;
        assert!(fcntl_getfd(fd.as_fd())?.contains(FdFlags::CLOEXEC));

        drop(fd);
        fs::remove_dir_all(&dir)?;
        Ok(())
    }
}
