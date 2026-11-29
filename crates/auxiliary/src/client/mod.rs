pub mod alias;
pub mod key;
mod list;
mod overview;
mod peer;
mod withdraw;

pub use list::list;
pub use withdraw::{disconnect, unshare};

use crate::name::Name;
use crate::place::Place;
use crate::proto::{
    Destination, Mode, MountRequest, Relay, Reply, Request, ShareReply, ShareRequest,
};
use crate::relay::relay;
use crate::{host, mount, remote};
use alias::Home;
use std::fs;
use std::io;
use std::net::{Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::os::fd::AsFd;
use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use vm_channel::frame;

const DIAL_TIMEOUT: Duration = Duration::from_secs(10);

fn say(message: impl std::fmt::Display) {
    eprintln!("isolated-vm-auxiliary: {message}");
}

pub fn connect(target: &str, name: &Name, public_key: Option<&Path>) -> Result<(), String> {
    let home = Home::from_env();
    let public_key = match public_key {
        Some(path) => path.to_owned(),
        None => {
            let own = key::own_key(Place::here(), &home)?;
            if own.created {
                say(format!(
                    "created the key in {}",
                    own.public.with_extension("").display()
                ));
            }
            own.public
        }
    };
    let public_key = public_key.as_path();
    let key = fs::read_to_string(public_key)
        .map_err(|error| format!("{}: {error}", public_key.display()))?;
    let address = resolve(target)?;
    let mut manager = dial(address)?;
    frame::write_frame(
        &mut manager,
        &Request::Connect {
            name: name.clone(),
            from: hostname().unwrap_or_default(),
            key: key.trim().to_owned(),
        },
    )
    .map_err(|error| format!("{address}: {error}"))?;

    say(format!("asking {name} ..."));
    let asked = Instant::now();
    match answer(&mut manager)? {
        Reply::Approved {
            host_key,
            remembered,
        } => {
            if remembered {
                say(format!("{name} remembers this key"));
            } else {
                say(format!("approved after {}s", asked.elapsed().as_secs()));
            }
            let private = public_key.with_extension("");
            let identity = (private != public_key && private.is_file()).then_some(&*private);
            let program = std::env::current_exe().map_err(|error| error.to_string())?;
            home.remember(name, address, &host_key, identity, &program)
                .map_err(|error| format!("writing the ssh alias: {error}"))?;
            say(format!("ssh {name} is ready"));
            Ok(())
        }
        Reply::Denied => Err(format!("{name} denied the connection")),
        other => Err(unexpected(other)),
    }
}

pub fn proxy(name: &Name) -> Result<(), String> {
    let address = Home::from_env().target(name)?;
    let mut manager = dial(address)?;
    frame::write_frame(&mut manager, &Request::Proxy { name: name.clone() })
        .map_err(|error| format!("{address}: {error}"))?;
    match answer(&mut manager)? {
        Reply::Proxying => {}
        other => return Err(unexpected(other)),
    }
    let raw = |fd: std::os::fd::BorrowedFd| fd.try_clone_to_owned().map(fs::File::from);
    let (mut input, mut output) = raw(io::stdin().as_fd())
        .and_then(|input| Ok((input, raw(io::stdout().as_fd())?)))
        .map_err(|error| error.to_string())?;
    let mut upstream = manager.try_clone().map_err(|error| error.to_string())?;
    let (ended, either_ended) = mpsc::channel();
    let downstream_ended = ended.clone();
    std::thread::spawn(move || {
        let result = relay(&mut input, &mut upstream);
        let _ = upstream.shutdown(Shutdown::Both);
        let _ = ended.send(result);
    });
    std::thread::spawn(move || {
        let _ = downstream_ended.send(relay(&mut manager, &mut output));
    });
    either_ended
        .recv()
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())
}

pub fn share(name: &Name, path: &Path, mode: Mode) -> Result<(), String> {
    let address = Home::from_env().target(name)?;
    let path = fs::canonicalize(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let path = utf8(&path)?;
    let peer = hostname()?;

    let relay: Result<Relay, String> = remote::call(name, "relay", &())?;
    let source = host::share(ShareRequest {
        name: name.clone(),
        path: path.clone(),
        mode,
        to: Destination::Relay {
            auxiliary: address,
            relay: relay.map_err(|error| format!("{name} opened no relay: {error}"))?,
        },
    })?;
    say(format!("shared {mode} as {}", source.url));

    let request = MountRequest {
        source,
        path: path.clone(),
        mode,
        peer,
    };
    match remote::call(name, "mount", &request)? {
        Reply::Mounted => {
            say(format!("mounted on {name} at {path}"));
            Ok(())
        }
        other => Err(unexpected(other)),
    }
}

pub fn mount_from(name: &Name, path: &str, mode: Mode) -> Result<(), String> {
    let address = Home::from_env().target(name)?;
    let request = ShareRequest {
        name: name.clone(),
        path: path.to_owned(),
        mode,
        to: Destination::Direct {
            towards: address.ip(),
        },
    };
    let source = match remote::call(name, "export", &request)? {
        ShareReply::Exported(source) => source,
        ShareReply::Refused(reason) => return Err(format!("on {name}, {reason}")),
    };
    say(format!("{name} shared {mode} as {}", source.url));
    mount::mount(&source, path, mode, name.as_str())?;
    say(format!("mounted {path} from {name}"));
    Ok(())
}

fn hostname() -> Result<String, String> {
    const HOSTNAME: &str = "/proc/sys/kernel/hostname";
    fs::read_to_string(HOSTNAME)
        .map(|text| text.trim().to_owned())
        .map_err(|error| format!("{HOSTNAME}: {error}"))
}

fn guest_path(path: &Path) -> Result<String, String> {
    let absolute = fs::canonicalize(path)
        .or_else(|_| std::path::absolute(path))
        .map_err(|error| format!("{}: {error}", path.display()))?;
    utf8(&absolute.components().collect::<std::path::PathBuf>())
}

fn utf8(path: &Path) -> Result<String, String> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("{} is not valid UTF-8", path.display()))
}

fn resolve(target: &str) -> Result<SocketAddr, String> {
    target
        .to_socket_addrs()
        .map_err(|error| format!("{target}: {error} (expected HOST:PORT)"))?
        .next()
        .ok_or_else(|| format!("{target} has no address"))
}

fn dial(address: SocketAddr) -> Result<TcpStream, String> {
    TcpStream::connect_timeout(&address, DIAL_TIMEOUT)
        .map_err(|error| format!("cannot reach the auxiliary at {address}: {error}"))
}

fn answer(manager: &mut TcpStream) -> Result<Reply, String> {
    frame::read_frame(manager).map_err(|error| format!("the auxiliary did not answer: {error}"))
}

fn unexpected(reply: Reply) -> String {
    match reply {
        Reply::Failed(reason) => reason,
        other => format!("the auxiliary answered {other:?}"),
    }
}
