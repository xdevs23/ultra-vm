// SPDX-License-Identifier: MIT

//! Sandboxed per-client Wayland translating proxy binary (`isolated-vm-display-host`).

use std::collections::HashSet;
use std::error::Error;
use std::fmt;
use std::io;
use std::os::fd::{FromRawFd, OwnedFd};
use std::process::ExitCode;
use std::str::FromStr;

use isolated_vm_display_host::proxy::{Proxy, ProxyConfig, ProxyError};
use isolated_vm_display_wire::policy::{DisplayPolicy, ParseDisplayPolicyError};
use isolated_vm_display_wire::redeem::RedeemClient;
use rustix::io::{fcntl_getfd, fcntl_setfd, FdFlags};
use vm_log::log;

struct Args {
    vsock_fd: i32,
    wayland_fd: i32,
    control_fd: i32,
    redeem_fd: Option<i32>,
    vm_label: String,
    policy: DisplayPolicy,
}

#[derive(Debug)]
enum CliError {
    MissingValue(&'static str),
    MissingRequired(&'static str),
    UnknownFlag(String),
    InvalidFd {
        flag: &'static str,
        source: std::num::ParseIntError,
    },
    InvalidPolicy(ParseDisplayPolicyError),
    AdoptFd(AdoptFdError),
    Proxy(ProxyError),
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingValue(flag) => write!(f, "missing value for {flag}"),
            Self::MissingRequired(flag) => write!(f, "missing required argument {flag}"),
            Self::UnknownFlag(arg) => write!(f, "unrecognized argument: {arg}"),
            Self::InvalidFd { flag, .. } => write!(f, "invalid file descriptor number for {flag}"),
            Self::InvalidPolicy(_) => f.write_str("invalid --policy value"),
            Self::AdoptFd(_) => f.write_str("failed to adopt inherited file descriptor"),
            Self::Proxy(_) => f.write_str("display proxy exited with error"),
        }
    }
}

impl Error for CliError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidFd { source, .. } => Some(source),
            Self::InvalidPolicy(err) => Some(err),
            Self::AdoptFd(err) => Some(err),
            Self::Proxy(err) => Some(err),
            Self::MissingValue(_) | Self::MissingRequired(_) | Self::UnknownFlag(_) => None,
        }
    }
}

#[derive(Debug)]
enum AdoptFdError {
    ReservedOrNegative(i32),
    Duplicate(i32),
    InvalidDescriptor { fd: i32, source: io::Error },
}

impl fmt::Display for AdoptFdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReservedOrNegative(fd) => {
                write!(f, "inherited descriptor {fd} must be >= 3 (not stdio)")
            }
            Self::Duplicate(fd) => write!(f, "inherited descriptor {fd} was passed more than once"),
            Self::InvalidDescriptor { fd, .. } => {
                write!(f, "inherited descriptor {fd} is not an open file descriptor")
            }
        }
    }
}

impl Error for AdoptFdError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidDescriptor { source, .. } => Some(source),
            Self::ReservedOrNegative(_) | Self::Duplicate(_) => None,
        }
    }
}

fn parse_args<I: IntoIterator<Item = String>>(iter: I) -> Result<Args, CliError> {
    let mut iter = iter.into_iter();
    let mut vsock_fd: Option<i32> = None;
    let mut wayland_fd: Option<i32> = None;
    let mut control_fd: Option<i32> = None;
    let mut redeem_fd: Option<i32> = None;
    let mut vm_label: Option<String> = None;
    let mut policy: Option<DisplayPolicy> = None;

    while let Some(flag) = iter.next() {
        match flag.as_str() {
            "--vsock-fd" => {
                let raw = iter.next().ok_or(CliError::MissingValue("--vsock-fd"))?;
                vsock_fd = Some(raw.parse::<i32>().map_err(|source| CliError::InvalidFd {
                    flag: "--vsock-fd",
                    source,
                })?);
            }
            "--wayland-fd" => {
                let raw = iter.next().ok_or(CliError::MissingValue("--wayland-fd"))?;
                wayland_fd = Some(raw.parse::<i32>().map_err(|source| CliError::InvalidFd {
                    flag: "--wayland-fd",
                    source,
                })?);
            }
            "--control-fd" => {
                let raw = iter.next().ok_or(CliError::MissingValue("--control-fd"))?;
                control_fd = Some(raw.parse::<i32>().map_err(|source| CliError::InvalidFd {
                    flag: "--control-fd",
                    source,
                })?);
            }
            "--redeem-fd" => {
                let raw = iter.next().ok_or(CliError::MissingValue("--redeem-fd"))?;
                redeem_fd = Some(raw.parse::<i32>().map_err(|source| CliError::InvalidFd {
                    flag: "--redeem-fd",
                    source,
                })?);
            }
            "--vm-label" => {
                vm_label = Some(iter.next().ok_or(CliError::MissingValue("--vm-label"))?);
            }
            "--policy" => {
                let raw = iter.next().ok_or(CliError::MissingValue("--policy"))?;
                policy = Some(DisplayPolicy::from_str(&raw).map_err(CliError::InvalidPolicy)?);
            }
            _ => return Err(CliError::UnknownFlag(flag)),
        }
    }

    Ok(Args {
        vsock_fd: vsock_fd.ok_or(CliError::MissingRequired("--vsock-fd"))?,
        wayland_fd: wayland_fd.ok_or(CliError::MissingRequired("--wayland-fd"))?,
        control_fd: control_fd.ok_or(CliError::MissingRequired("--control-fd"))?,
        redeem_fd,
        vm_label: vm_label.ok_or(CliError::MissingRequired("--vm-label"))?,
        policy: policy.ok_or(CliError::MissingRequired("--policy"))?,
    })
}

/// Adopts inherited file descriptors passed by the parent supervisor (or `bwrap`) at startup.
fn adopt_inherited_fds(raw_fds: &[i32]) -> Result<Vec<OwnedFd>, AdoptFdError> {
    let mut seen = HashSet::with_capacity(raw_fds.len());
    for &fd in raw_fds {
        if fd < 3 {
            return Err(AdoptFdError::ReservedOrNegative(fd));
        }
        if !seen.insert(fd) {
            return Err(AdoptFdError::Duplicate(fd));
        }
    }

    let mut owned = Vec::with_capacity(raw_fds.len());
    for &raw in raw_fds {
        // SAFETY: Adopting an inherited socket descriptor passed as a CLI integer from the parent
        // supervisor (possibly through `bwrap`) has no safe Rust alternative on Linux because
        // `File::open("/proc/self/fd/N")` fails with `ENXIO` on sockets. Soundness holds because:
        // 1. This function is called once at startup on the main thread before any other descriptor
        //    adoption or thread spawn.
        // 2. Every descriptor in `raw_fds` was checked to be `>= 3` (never stdio) and unique (so no
        //    descriptor is wrapped twice).
        // 3. We immediately validate openness with `fcntl_getfd`; if it fails (e.g. `EBADF`), we
        //    `mem::forget` the wrapper so `Drop` never closes a non-existent or invalid descriptor.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        if let Err(err) = fcntl_getfd(&fd) {
            std::mem::forget(fd);
            return Err(AdoptFdError::InvalidDescriptor {
                fd: raw,
                source: err.into(),
            });
        }
        fcntl_setfd(&fd, FdFlags::CLOEXEC).map_err(|err| AdoptFdError::InvalidDescriptor {
            fd: raw,
            source: err.into(),
        })?;
        owned.push(fd);
    }

    Ok(owned)
}

fn run() -> Result<(), CliError> {
    let args = parse_args(std::env::args().skip(1))?;

    let mut raw_fds = vec![args.vsock_fd, args.wayland_fd, args.control_fd];
    if let Some(rfd) = args.redeem_fd {
        raw_fds.push(rfd);
    }
    let mut adopted = adopt_inherited_fds(&raw_fds)
        .map_err(CliError::AdoptFd)?
        .into_iter();
    let vsock_fd = adopted
        .next()
        .ok_or(CliError::MissingRequired("--vsock-fd"))?;
    let wayland_fd = adopted
        .next()
        .ok_or(CliError::MissingRequired("--wayland-fd"))?;
    let control_fd = adopted
        .next()
        .ok_or(CliError::MissingRequired("--control-fd"))?;
    let redeem = adopted.next().map(RedeemClient::from_fd);

    let config = ProxyConfig {
        vm_label: args.vm_label,
        initial_policy: args.policy,
    };
    let mut proxy =
        Proxy::new(vsock_fd, wayland_fd, control_fd, redeem, config).map_err(CliError::Proxy)?;
    proxy.run().map_err(CliError::Proxy)
}

fn main() -> ExitCode {
    if let Err(err) = run() {
        log!("isolated-vm-display-host: {err}");
        let mut src = err.source();
        while let Some(cause) = src {
            log!("  caused by: {cause}");
            src = cause.source();
        }
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
