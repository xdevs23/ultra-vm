use crate::broker::reach::UserFiles;
use crate::broker::shares::Shares;
use crate::broker::Broker;
use crate::open_files;
use crate::service_manager::Manager;
use std::fs;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use vm_channel::accept;
use vm_log::log;

const UNIT: &str = "isolated-vm-auxiliary-broker";
const START_WITHIN: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Start {
    IfAbsent,
    Never,
}

fn directory() -> Result<PathBuf, String> {
    std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|value| !value.is_empty())
        .map(|runtime| PathBuf::from(runtime).join("isolated-vm-auxiliary"))
        .ok_or_else(|| "XDG_RUNTIME_DIR is not set, so this user has no share broker".to_owned())
}

fn socket() -> Result<PathBuf, String> {
    Ok(directory()?.join("broker.sock"))
}

pub fn connect(start: Start) -> Result<Option<UnixStream>, String> {
    let socket = socket()?;
    let absent = |error: &io::Error| {
        matches!(
            error.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
        )
    };
    let failed = |error: io::Error| format!("{}: {error}", socket.display());
    match UnixStream::connect(&socket) {
        Ok(broker) => return Ok(Some(broker)),
        Err(error) if absent(&error) && start == Start::Never => return Ok(None),
        Err(error) if !absent(&error) => return Err(failed(error)),
        Err(_) => {}
    }
    let launched = launch();
    let started = Instant::now();
    loop {
        match UnixStream::connect(&socket) {
            Ok(broker) => return Ok(Some(broker)),
            Err(error) if started.elapsed() > START_WITHIN => {
                return Err(match launched {
                    Err(reason) => format!("the share broker of this user did not start: {reason}"),
                    Ok(()) => format!(
                        "the share broker of this user did not start: {}. `journalctl --user \
                         -u {UNIT}` says why",
                        failed(error)
                    ),
                })
            }
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
}

fn launch() -> Result<(), String> {
    let program = std::env::current_exe().map_err(|error| error.to_string())?;
    let output = Manager::User
        .systemd_run()
        .arg(format!("--unit={UNIT}"))
        .arg("--collect")
        .arg("--description=isolated-vm-auxiliary share broker")
        .arg(format!(
            "--setenv=PATH={}",
            std::env::var("PATH").unwrap_or_default()
        ))
        .arg(format!(
            "--setenv=XDG_RUNTIME_DIR={}",
            std::env::var("XDG_RUNTIME_DIR").unwrap_or_default()
        ))
        .arg(program)
        .arg("serve")
        .output()
        .map_err(|error| format!("systemd-run: {error}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
    }
}

pub fn serve() -> Result<(), String> {
    if let Err(error) = open_files::raise_to_hard_limit() {
        log!("isolated-vm-auxiliary: the limit on open files stays: {error}");
    }
    let directory = directory()?;
    let failed = |error: io::Error| format!("{}: {error}", directory.display());
    fs::create_dir_all(&directory).map_err(failed)?;
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).map_err(failed)?;
    let socket = socket()?;
    match fs::remove_file(&socket) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(failed(error)),
        _ => {}
    }
    let listener = UnixListener::bind(&socket).map_err(failed)?;
    let mut broker = Broker {
        reach: UserFiles,
        lan_directory: directory.join("lan-share"),
        lan_listen: SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 0),
        lan: None,
        shares: Shares::default(),
        record: None,
    };
    let outage = |outage: accept::Outage<'_>| log!("isolated-vm-auxiliary: {outage}");
    for mut caller in accept::connections(&listener, outage) {
        let _ = caller.set_read_timeout(Some(REQUEST_TIMEOUT));
        let _ = caller.set_write_timeout(Some(REQUEST_TIMEOUT));
        if let Err(error) = broker.answer(&mut caller) {
            log!("isolated-vm-auxiliary: the request went unanswered: {error}");
        }
    }
    Ok(())
}
