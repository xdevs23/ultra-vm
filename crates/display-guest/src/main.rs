// SPDX-License-Identifier: MIT

//! `isolated-vm-display-guest` daemon entrypoint.

#![forbid(unsafe_code)]

use std::env;
use std::error::Error;
use std::fmt;
use std::fs::{self, DirBuilder};
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::thread;

use isolated_vm_display_guest::bridge::Bridge;
use isolated_vm_display_guest::ioctl::{DisplayExporter, KernelDisplayExporter};
use isolated_vm_display_guest::xwayland::{run_xwayland_watcher, HostEndpoint};

const DEFAULT_WAYLAND_SOCKET: &str = "/run/user/0/wayland-0";
const DEFAULT_PORT_FILE: &str = "/run/isolated-vm-host/display-port";
const DISPLAY_PORT_ENV: &str = "ISOLATED_VM_DISPLAY_PORT";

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

fn run_daemon(config: CliConfig) -> Result<(), DaemonError> {
    let listener = bind_wayland_listener(&config.wayland_socket)?;
    vm_log::log!(
        "isolated-vm-display-guest listening on {}",
        config.wayland_socket.display()
    );

    let spawn_lock = Arc::new(Mutex::new(()));
    if let Some(xwayland_bin) = config.xwayland_bin {
        if is_executable_file(&xwayland_bin) {
            let watcher_endpoint = config.endpoint.clone();
            let watcher_lock = Arc::clone(&spawn_lock);
            let display_num = config.x11_display;
            let watcher_res = thread::Builder::new()
                .name(String::from("xwayland-watcher"))
                .spawn(move || {
                    if let Err(err) = run_xwayland_watcher(
                        &xwayland_bin,
                        display_num,
                        &watcher_endpoint,
                        &watcher_lock,
                    ) {
                        vm_log::log!("Xwayland watcher stopped: {err}");
                    }
                });
            if let Err(err) = watcher_res {
                vm_log::log!("failed to spawn Xwayland watcher thread: {err}");
            }
        } else {
            vm_log::log!(
                "skipping Xwayland watcher: {} is not an executable file",
                xwayland_bin.display()
            );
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
                            vm_log::log!("Wayland client bridge ended with error: {err}");
                        }
                    }
                    Err(err) => vm_log::log!("failed to initialize Wayland client bridge: {err}"),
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
