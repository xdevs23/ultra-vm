// SPDX-License-Identifier: MIT

//! Host-side display policy/approval broker and `bind-seqpacket` helper binary.

#![forbid(unsafe_code)]

use std::error::Error;
use std::ffi::OsString;
use std::fmt;
use std::path::PathBuf;
use std::process::ExitCode;
use std::str::FromStr;
use std::thread;

use hostdo::approval_socket;
use isolated_vm_display_host::broker::{Broker, BrokerConfig, BrokerError, ShutdownHandle};
use isolated_vm_display_host::seqpacket::{exec_with_seqpacket, SeqpacketError};
use isolated_vm_display_wire::policy::{DisplayPolicy, ParseDisplayPolicyError};
use nix::sys::signal::{SigSet, Signal};
use vm_log::log;

enum Subcommand {
    BindSeqpacket {
        socket_path: PathBuf,
        command: Vec<OsString>,
    },
    Serve(BrokerConfig),
}

#[derive(Debug)]
enum CliError {
    MissingSubcommand,
    UnknownSubcommand(String),
    MissingValue(&'static str),
    MissingRequired(&'static str),
    MissingSeparator,
    UnknownFlag(String),
    InvalidU32 {
        flag: &'static str,
        source: std::num::ParseIntError,
    },
    InvalidPolicy(ParseDisplayPolicyError),
    Seqpacket(SeqpacketError),
    Broker(BrokerError),
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingSubcommand => {
                f.write_str("usage: isolated-vm-display-broker <serve|bind-seqpacket> ...")
            }
            Self::UnknownSubcommand(cmd) => write!(f, "unknown subcommand: {cmd}"),
            Self::MissingValue(flag) => write!(f, "missing value for {flag}"),
            Self::MissingRequired(flag) => write!(f, "missing required argument {flag}"),
            Self::MissingSeparator => {
                f.write_str("bind-seqpacket requires `<socket-path> -- <cmd...>`")
            }
            Self::UnknownFlag(flag) => write!(f, "unrecognized argument: {flag}"),
            Self::InvalidU32 { flag, .. } => write!(f, "invalid unsigned integer for {flag}"),
            Self::InvalidPolicy(_) => f.write_str("invalid --policy value"),
            Self::Seqpacket(_) => f.write_str("bind-seqpacket failed"),
            Self::Broker(_) => f.write_str("display broker failed"),
        }
    }
}

impl Error for CliError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidU32 { source, .. } => Some(source),
            Self::InvalidPolicy(err) => Some(err),
            Self::Seqpacket(err) => Some(err),
            Self::Broker(err) => Some(err),
            Self::MissingSubcommand
            | Self::UnknownSubcommand(_)
            | Self::MissingValue(_)
            | Self::MissingRequired(_)
            | Self::MissingSeparator
            | Self::UnknownFlag(_) => None,
        }
    }
}

fn parse_args() -> Result<Subcommand, CliError> {
    let mut args = std::env::args_os().skip(1);
    let sub = args.next().ok_or(CliError::MissingSubcommand)?;
    let sub_str = sub.to_string_lossy();
    match sub_str.as_ref() {
        "bind-seqpacket" => {
            let socket_path = PathBuf::from(
                args.next()
                    .ok_or(CliError::MissingRequired("<socket-path>"))?,
            );
            let sep = args.next().ok_or(CliError::MissingSeparator)?;
            if sep != "--" {
                return Err(CliError::MissingSeparator);
            }
            let command: Vec<OsString> = args.collect();
            if command.is_empty() {
                return Err(CliError::MissingRequired("<cmd...>"));
            }
            Ok(Subcommand::BindSeqpacket {
                socket_path,
                command,
            })
        }
        "serve" => parse_serve_args(args),
        other => Err(CliError::UnknownSubcommand(other.to_owned())),
    }
}

fn next_path(
    iter: &mut impl Iterator<Item = OsString>,
    flag: &'static str,
) -> Result<PathBuf, CliError> {
    iter.next()
        .map(PathBuf::from)
        .ok_or(CliError::MissingValue(flag))
}

fn next_string(
    iter: &mut impl Iterator<Item = OsString>,
    flag: &'static str,
) -> Result<String, CliError> {
    iter.next()
        .map(|val| val.to_string_lossy().into_owned())
        .ok_or(CliError::MissingValue(flag))
}

fn next_u32(
    iter: &mut impl Iterator<Item = OsString>,
    flag: &'static str,
) -> Result<u32, CliError> {
    let raw = next_string(iter, flag)?;
    raw.parse::<u32>()
        .map_err(|source| CliError::InvalidU32 { flag, source })
}

fn parse_serve_args<I: IntoIterator<Item = OsString>>(iter: I) -> Result<Subcommand, CliError> {
    let mut iter = iter.into_iter();
    let mut vm_dir: Option<PathBuf> = None;
    let mut vm_id: Option<String> = None;
    let mut project: Option<String> = None;
    let mut cid: Option<u32> = None;
    let mut port: Option<u32> = None;
    let mut policy: Option<DisplayPolicy> = None;
    let mut display_host: Option<PathBuf> = None;
    let mut bwrap: Option<PathBuf> = None;
    let mut wayland_socket: Option<PathBuf> = None;
    let mut redeem_socket: Option<PathBuf> = None;
    let mut vsock_unix_socket: Option<PathBuf> = None;

    while let Some(raw_flag) = iter.next() {
        let flag = raw_flag.to_string_lossy();
        match flag.as_ref() {
            "--vm-dir" => vm_dir = Some(next_path(&mut iter, "--vm-dir")?),
            "--vm-id" => vm_id = Some(next_string(&mut iter, "--vm-id")?),
            "--project" => project = Some(next_string(&mut iter, "--project")?),
            "--cid" => cid = Some(next_u32(&mut iter, "--cid")?),
            "--port" => port = Some(next_u32(&mut iter, "--port")?),
            "--policy" => {
                let raw = next_string(&mut iter, "--policy")?;
                policy = Some(DisplayPolicy::from_str(&raw).map_err(CliError::InvalidPolicy)?);
            }
            "--display-host" => display_host = Some(next_path(&mut iter, "--display-host")?),
            "--bwrap" => bwrap = Some(next_path(&mut iter, "--bwrap")?),
            "--wayland-socket" => wayland_socket = Some(next_path(&mut iter, "--wayland-socket")?),
            "--redeem-socket" => redeem_socket = Some(next_path(&mut iter, "--redeem-socket")?),
            "--vsock-unix-socket" => {
                vsock_unix_socket = Some(next_path(&mut iter, "--vsock-unix-socket")?);
            }
            other => return Err(CliError::UnknownFlag(other.to_owned())),
        }
    }

    Ok(Subcommand::Serve(BrokerConfig {
        vm_dir: vm_dir.ok_or(CliError::MissingRequired("--vm-dir"))?,
        vm_id: vm_id.ok_or(CliError::MissingRequired("--vm-id"))?,
        project: project.ok_or(CliError::MissingRequired("--project"))?,
        cid: cid.ok_or(CliError::MissingRequired("--cid"))?,
        port: port.ok_or(CliError::MissingRequired("--port"))?,
        initial_policy: policy.ok_or(CliError::MissingRequired("--policy"))?,
        display_host_bin: display_host.ok_or(CliError::MissingRequired("--display-host"))?,
        bwrap_bin: bwrap,
        wayland_socket,
        redeem_socket,
        vsock_unix_socket,
        approval_socket: approval_socket::configured_socket(),
    }))
}

fn install_signal_shutdown(shutdown: ShutdownHandle) {
    let mut signals = SigSet::empty();
    signals.add(Signal::SIGTERM);
    signals.add(Signal::SIGINT);
    signals.add(Signal::SIGHUP);
    if let Err(err) = signals.thread_block() {
        log!("isolated-vm-display-broker: cannot block shutdown signals: {err}");
        return;
    }
    if let Err(err) = thread::Builder::new()
        .name(String::from("display-broker-sig"))
        .spawn(move || loop {
            match signals.wait() {
                Ok(_) => {
                    shutdown.trigger();
                    return;
                }
                Err(nix::errno::Errno::EINTR) => {}
                Err(err) => {
                    log!("isolated-vm-display-broker: signal wait failed: {err}");
                    return;
                }
            }
        })
    {
        log!("isolated-vm-display-broker: cannot spawn signal watcher thread: {err}");
    }
}

fn run() -> Result<(), CliError> {
    match parse_args()? {
        Subcommand::BindSeqpacket {
            socket_path,
            command,
        } => exec_with_seqpacket(&socket_path, &command).map_err(CliError::Seqpacket),
        Subcommand::Serve(config) => {
            let (mut broker, shutdown) = Broker::new(config).map_err(CliError::Broker)?;
            install_signal_shutdown(shutdown);
            broker.run().map_err(CliError::Broker)
        }
    }
}

fn main() -> ExitCode {
    if let Err(err) = run() {
        log!("isolated-vm-display-broker: {err}");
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
