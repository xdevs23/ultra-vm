pub mod local;

use crate::name::Name;
use crate::place::Place;
use crate::proto::{BrokerRequest, Served, ShareReply, ShareRequest, Source, Unshare};
use crate::SHARE_PORT_FILE;
use serde::de::DeserializeOwned;
use std::fs;
use std::io::{Read, Write};
use vm_channel::{frame, vsock};

pub fn share(request: ShareRequest) -> Result<Source, String> {
    let path = request.path.clone();
    let reply = ask(&BrokerRequest::Share(request), local::Start::IfAbsent)?
        .ok_or("the share broker of this user did not start")?;
    match reply {
        ShareReply::Exported(source) => Ok(source),
        ShareReply::Refused(reason) => Err(format!("the broker refused to share {path}: {reason}")),
    }
}

pub fn unshare(name: &Name, path: &str) -> Result<(), String> {
    let request = BrokerRequest::Unshare(Unshare {
        name: name.clone(),
        path: path.to_owned(),
    });
    match ask::<Result<(), String>>(&request, local::Start::Never)? {
        Some(reply) => reply,
        None => Err(format!("{path} is not shared with {name}")),
    }
}

pub fn served(name: &Name) -> Result<Vec<Served>, String> {
    let request = BrokerRequest::List(name.clone());
    ask::<Result<Vec<Served>, String>>(&request, local::Start::Never)?
        .unwrap_or_else(|| Ok(Vec::new()))
}

fn ask<R: DeserializeOwned>(
    request: &BrokerRequest,
    start: local::Start,
) -> Result<Option<R>, String> {
    match Place::here() {
        Place::Vm => {
            const BROKER: &str = "the share broker on the host";
            let port: u32 = fs::read_to_string(SHARE_PORT_FILE)
                .ok()
                .and_then(|text| text.trim().parse().ok())
                .ok_or("this VM has no share broker on its host")?;
            let failed = |error: std::io::Error| format!("{BROKER}: {error}");
            let broker = vsock::Stream::connect(vsock::CID_HOST, port).map_err(failed)?;
            exchange(broker, request).map_err(failed).map(Some)
        }
        Place::Outside => match local::connect(start)? {
            Some(broker) => exchange(broker, request)
                .map(Some)
                .map_err(|error| format!("the share broker of this user: {error}")),
            None => Ok(None),
        },
    }
}

fn exchange<S: Read + Write, R: DeserializeOwned>(
    mut broker: S,
    request: &BrokerRequest,
) -> std::io::Result<R> {
    frame::write_frame(&mut broker, request)?;
    Ok(frame::read_frame(&mut broker)?)
}
