// SPDX-License-Identifier: MIT

//! `isolated-vm-display-guest` daemon entrypoint.

#![forbid(unsafe_code)]

use std::env;
use std::error::Error;
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, DirBuilder};
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::thread;

use isolated_vm_display_guest::bridge::Bridge;
use isolated_vm_display_guest::ioctl::{DisplayExporter, KernelDisplayExporter};
use isolated_vm_display_guest::xwayland::{
    bind_x11_listener, run_xwayland_watcher, HostEndpoint, X11_SOCKET_DIR,
};
use rustix::net::{
    sendto, socket_with, AddressFamily, SendFlags, SocketAddrUnix, SocketFlags, SocketType,
};

const DEFAULT_WAYLAND_SOCKET: &str = "/run/user/0/wayland-0";
const DEFAULT_PORT_FILE: &str = "/run/isolated-vm-host/display-port";
const DISPLAY_PORT_ENV: &str = "ISOLATED_VM_DISPLAY_PORT";
const NOTIFY_SOCKET_ENV: &str = "NOTIFY_SOCKET";
const SYSTEMD_READY_PAYLOAD: &[u8] = b"READY=1\n";

#[derive(Debug)]
struct CliConfig {
    wayland_socket: PathBuf,
    endpoint: HostEndpoint,
    xwayland_bin: Option<PathBuf>,
    x11_display: u32,
}

#[derive(Debug)]
enum DaemonError {
    Usage(String),
    MissingPort(io::Error),
    InvalidPort {
        source_name: &'static str,
        parse_err: std::num::ParseIntError,
    },
    SocketDir(io::Error),
    BindWayland(io::Error),
    Accept(io::Error),
}

impl fmt::Display for DaemonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(msg) => f.write_str(msg),
            Self::MissingPort(_) => write!(
                f,
                "cannot determine display vsock port (pass --vsock-port, --host-unix, set {DISPLAY_PORT_ENV}, or provide {DEFAULT_PORT_FILE})"
            ),
            Self::InvalidPort { source_name, .. } => {
                write!(f, "invalid display port number from {source_name}")
            }
            Self::SocketDir(_) => f.write_str("cannot prepare Wayland socket parent directory"),
            Self::BindWayland(_) => f.write_str("cannot bind guest Wayland listening socket"),
            Self::Accept(_) => f.write_str("failed accepting guest Wayland client connection"),
        }
    }
}

impl Error for DaemonError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::MissingPort(err)
            | Self::SocketDir(err)
            | Self::BindWayland(err)
            | Self::Accept(err) => Some(err),
            Self::InvalidPort { parse_err, .. } => Some(parse_err),
            Self::Usage(_) => None,
        }
    }
}

fn parse_args() -> Result<CliConfig, DaemonError> {
    let mut wayland_socket = PathBuf::from(DEFAULT_WAYLAND_SOCKET);
    let mut vsock_port: Option<u32> = None;
    let mut host_unix: Option<PathBuf> = None;
    let mut xwayland_bin: Option<PathBuf> = None;
    let mut x11_display: u32 = 0;

    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--wayland-socket" => {
                let val = args.next().ok_or_else(|| {
                    DaemonError::Usage(String::from("--wayland-socket requires a path"))
                })?;
                wayland_socket = PathBuf::from(val);
            }
            "--vsock-port" => {
                let val = args.next().ok_or_else(|| {
                    DaemonError::Usage(String::from("--vsock-port requires a u32"))
                })?;
                let port = val.parse::<u32>().map_err(|parse_err| {
                    DaemonError::InvalidPort {
                        source_name: "--vsock-port",
                        parse_err,
                    }
                })?;
                vsock_port = Some(port);
            }
            "--host-unix" => {
                let val = args.next().ok_or_else(|| {
                    DaemonError::Usage(String::from("--host-unix requires a path"))
                })?;
                host_unix = Some(PathBuf::from(val));
            }
            "--xwayland-bin" => {
                let val = args.next().ok_or_else(|| {
                    DaemonError::Usage(String::from("--xwayland-bin requires a path"))
                })?;
                xwayland_bin = Some(PathBuf::from(val));
            }
            "--x11-display" => {
                let val = args.next().ok_or_else(|| {
                    DaemonError::Usage(String::from("--x11-display requires a u32"))
                })?;
                x11_display = val.parse::<u32>().map_err(|parse_err| {
                    DaemonError::InvalidPort {
                        source_name: "--x11-display",
                        parse_err,
                    }
                })?;
            }
            "-h" | "--help" => {
                return Err(DaemonError::Usage(String::from(
                    "usage: isolated-vm-display-guest [--wayland-socket PATH] [--vsock-port PORT | --host-unix PATH] [--xwayland-bin PATH] [--x11-display N]",
                )));
            }
            other => {
                return Err(DaemonError::Usage(format!("unrecognized argument: {other}")));
            }
        }
    }

    let endpoint = if let Some(path) = host_unix {
        HostEndpoint::Unix { path }
    } else if let Some(port) = vsock_port {
        HostEndpoint::Vsock { port }
    } else {
        HostEndpoint::Vsock {
            port: resolve_vsock_port()?,
        }
    };

    Ok(CliConfig {
        wayland_socket,
        endpoint,
        xwayland_bin,
        x11_display,
    })
}

fn resolve_vsock_port() -> Result<u32, DaemonError> {
    if let Ok(raw) = env::var(DISPLAY_PORT_ENV) {
        return raw
            .trim()
            .parse::<u32>()
            .map_err(|parse_err| DaemonError::InvalidPort {
                source_name: DISPLAY_PORT_ENV,
                parse_err,
            });
    }
    let raw = fs::read_to_string(DEFAULT_PORT_FILE).map_err(DaemonError::MissingPort)?;
    raw.trim()
        .parse::<u32>()
        .map_err(|parse_err| DaemonError::InvalidPort {
            source_name: DEFAULT_PORT_FILE,
            parse_err,
        })
}

fn bind_wayland_listener(socket_path: &Path) -> Result<UnixListener, DaemonError> {
    if let Some(parent) = socket_path.parent() {
        if !parent.as_os_str().is_empty() {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)
                .map_err(DaemonError::SocketDir)?;
            fs::set_permissions(parent, fs::Permissions::from_mode(0o700))
                .map_err(DaemonError::SocketDir)?;
        }
    }

    match fs::remove_file(socket_path) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(DaemonError::BindWayland(err)),
    }

    let listener = UnixListener::bind(socket_path).map_err(DaemonError::BindWayland)?;
    fs::set_permissions(socket_path, fs::Permissions::from_mode(0o600))
        .map_err(DaemonError::BindWayland)?;
    Ok(listener)
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    meta.is_file() && (meta.permissions().mode() & 0o111 != 0)
}

fn notify_ready_to_socket(notify_socket: &OsStr) -> io::Result<()> {
    let bytes = notify_socket.as_bytes();
    let addr = if let Some(abstract_name) = bytes.strip_prefix(b"@") {
        SocketAddrUnix::new_abstract_name(abstract_name).map_err(io::Error::from)?
    } else {
        SocketAddrUnix::new(bytes).map_err(io::Error::from)?
    };
    let sock = socket_with(
        AddressFamily::UNIX,
        SocketType::DGRAM,
        SocketFlags::CLOEXEC,
        None,
    )
    .map_err(io::Error::from)?;
    let sent = sendto(&sock, SYSTEMD_READY_PAYLOAD, SendFlags::NOSIGNAL, &addr)
        .map_err(io::Error::from)?;
    if sent != SYSTEMD_READY_PAYLOAD.len() {
        return Err(io::Error::new(
            io::ErrorKind::WriteZero,
            "incomplete write to systemd notify socket",
        ));
    }
    Ok(())
}

fn notify_systemd_ready() {
    let Some(notify_socket) = env::var_os(NOTIFY_SOCKET_ENV) else {
        return;
    };
    if notify_socket.is_empty() {
        return;
    }
    if let Err(err) = notify_ready_to_socket(&notify_socket) {
        vm_log::log!("WARNING: failed to notify systemd readiness: {err}");
    }
}

fn log_error_chain(prefix: &str, err: &dyn Error) {
    vm_log::log!("{prefix}: {err}");
    let mut source = err.source();
    while let Some(cause) = source {
        vm_log::log!("  caused by: {cause}");
        source = cause.source();
    }
}

fn run_daemon(config: CliConfig) -> Result<(), DaemonError> {
    let listener = bind_wayland_listener(&config.wayland_socket)?;

    let x11_listener = match config.xwayland_bin {
        Some(xwayland_bin) if is_executable_file(&xwayland_bin) => {
            match bind_x11_listener(Path::new(X11_SOCKET_DIR), config.x11_display) {
                Ok((listen_fd, sock_path)) => Some((xwayland_bin, listen_fd, sock_path)),
                Err(err) => {
                    log_error_chain("failed to bind Xwayland X11 listening socket", &err);
                    None
                }
            }
        }
        Some(xwayland_bin) => {
            vm_log::log!(
                "skipping Xwayland watcher: {} is not an executable file",
                xwayland_bin.display()
            );
            None
        }
        None => None,
    };

    notify_systemd_ready();
    vm_log::log!(
        "isolated-vm-display-guest listening on {}",
        config.wayland_socket.display()
    );

    let spawn_lock = Arc::new(Mutex::new(()));
    if let Some((xwayland_bin, listen_fd, sock_path)) = x11_listener {
        let watcher_endpoint = config.endpoint.clone();
        let watcher_lock = Arc::clone(&spawn_lock);
        let display_num = config.x11_display;
        let watcher_res = thread::Builder::new()
            .name(String::from("xwayland-watcher"))
            .spawn(move || {
                if let Err(err) = run_xwayland_watcher(
                    &xwayland_bin,
                    display_num,
                    &listen_fd,
                    &sock_path,
                    &watcher_endpoint,
                    &watcher_lock,
                ) {
                    vm_log::log!("Xwayland watcher stopped: {err}");
                }
            });
        if let Err(err) = watcher_res {
            vm_log::log!("failed to spawn Xwayland watcher thread: {err}");
        }
    }

    loop {
        let client_stream = listener.accept().map_err(DaemonError::Accept)?.0;
        let endpoint = config.endpoint.clone();
        let spawn_result = thread::Builder::new()
            .name(String::from("wl-client-bridge"))
            .spawn(move || {
                let host_fd = match endpoint.connect() {
                    Ok(fd) => fd,
                    Err(err) => {
                        vm_log::log!("cannot dial host display proxy: {err}");
                        drop(client_stream);
                        return;
                    }
                };
                let exporter: Option<Box<dyn DisplayExporter>> =
                    match KernelDisplayExporter::open_session() {
                        Ok(Some(exp)) => Some(Box::new(exp)),
                        Ok(None) => None,
                        Err(err) => {
                            vm_log::log!("cannot open /dev/ftlproxy-display session: {err}");
                            drop(client_stream);
                            return;
                        }
                    };
                match Bridge::new(OwnedFd::from(client_stream), host_fd, exporter, None) {
                    Ok(mut bridge) => {
                        if let Err(err) = bridge.run() {
                            log_error_chain("Wayland client bridge ended with error", &err);
                        }
                    }
                    Err(err) => log_error_chain("failed to initialize Wayland client bridge", &err),
                }
            });
        if let Err(err) = spawn_result {
            vm_log::log!("failed to spawn Wayland client thread: {err}");
        }
    }
}

fn main() -> ExitCode {
    let config = match parse_args() {
        Ok(cfg) => cfg,
        Err(err) => {
            vm_log::log!("{err}");
            return ExitCode::FAILURE;
        }
    };

    if let Err(err) = run_daemon(config) {
        vm_log::log!("isolated-vm-display-guest failed: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::ffi::OsString;
    use std::fs;
    use std::os::unix::net::UnixDatagram;
    use std::time::{SystemTime, UNIX_EPOCH};

    use rustix::net::{bind, socket_with, AddressFamily, SocketAddrUnix, SocketFlags, SocketType};

    use super::{notify_ready_to_socket, SYSTEMD_READY_PAYLOAD};

    #[test]
    fn notify_ready_to_socket_delivers_ready_payload() -> Result<(), Box<dyn Error>> {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let pid = std::process::id();
        let sock_path = std::env::temp_dir().join(format!("ivm-notify-test-{pid}-{nanos}.sock"));
        let receiver = UnixDatagram::bind(&sock_path)?;

        let send_result = notify_ready_to_socket(sock_path.as_os_str());
        let mut buf = [0_u8; 64];
        let recv_result = receiver.recv(&mut buf);
        fs::remove_file(&sock_path)?;

        send_result?;
        let n = recv_result?;
        assert_eq!(&buf[..n], SYSTEMD_READY_PAYLOAD);
        Ok(())
    }

    #[test]
    fn notify_ready_to_socket_delivers_to_abstract_socket() -> Result<(), Box<dyn Error>> {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let pid = std::process::id();
        let abstract_name = format!("ivm-notify-abstract-{pid}-{nanos}");
        let addr = SocketAddrUnix::new_abstract_name(abstract_name.as_bytes())?;
        let receiver_fd = socket_with(
            AddressFamily::UNIX,
            SocketType::DGRAM,
            SocketFlags::CLOEXEC,
            None,
        )?;
        bind(&receiver_fd, &addr)?;
        let receiver = UnixDatagram::from(receiver_fd);

        let env_value = OsString::from(format!("@{abstract_name}"));
        notify_ready_to_socket(&env_value)?;

        let mut buf = [0_u8; 64];
        let n = receiver.recv(&mut buf)?;
        assert_eq!(&buf[..n], SYSTEMD_READY_PAYLOAD);
        Ok(())
    }
}
