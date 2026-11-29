use crate::name::Name;
use crate::proto::{
    MountRequest, Mounted, Relay, Reply, Served, ShareReply, ShareRequest, Unmount, Unshare,
};
use crate::{host, mount, remote, RELAY_SOCKET};
use std::io;
use std::os::unix::net::UnixStream;
use vm_channel::frame;

pub fn answer_mount() -> io::Result<()> {
    remote::answer(|request: MountRequest| {
        match mount::mount(&request.source, &request.path, request.mode, &request.peer) {
            Ok(()) => Reply::Mounted,
            Err(error) => Reply::Failed(error),
        }
    })
}

pub fn answer_unmount() -> io::Result<()> {
    remote::answer(|request: Unmount| mount::unmount(&request.path, &request.peer))
}

pub fn answer_mounts() -> io::Result<()> {
    remote::answer(|peer: String| -> Result<Vec<Mounted>, String> { mount::mounts(&peer) })
}

pub fn answer_export() -> io::Result<()> {
    remote::answer(|request: ShareRequest| {
        host::share(request).map_or_else(ShareReply::Refused, ShareReply::Exported)
    })
}

pub fn answer_unexport() -> io::Result<()> {
    remote::answer(|request: Unshare| host::unshare(&request.name, &request.path))
}

pub fn answer_exports() -> io::Result<()> {
    remote::answer(|name: Name| -> Result<Vec<Served>, String> { host::served(&name) })
}

pub fn answer_relay() -> io::Result<()> {
    remote::answer(|()| -> Result<Relay, String> {
        let mut manager =
            UnixStream::connect(RELAY_SOCKET).map_err(|error| format!("the manager: {error}"))?;
        frame::read_frame(&mut manager).map_err(|error| format!("the manager: {error}"))?
    })
}
