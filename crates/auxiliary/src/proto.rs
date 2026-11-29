use crate::name::Name;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::net::{IpAddr, SocketAddr};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Ro,
    Rw,
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Ro => "ro",
            Self::Rw => "rw",
        })
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Request {
    Connect {
        name: Name,
        from: String,
        key: String,
    },
    Proxy {
        name: Name,
    },
    Attach {
        name: Name,
        token: String,
    },
    Carry {
        name: Name,
        token: String,
        id: u64,
    },
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RelayFrame {
    Dial { id: u64 },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Relay {
    pub port: u16,
    pub token: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct MountRequest {
    pub source: Source,
    pub path: String,
    pub mode: Mode,
    pub peer: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Unmount {
    pub path: String,
    pub peer: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mounted {
    pub path: String,
    pub mounted: bool,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reply {
    Approved { host_key: String, remembered: bool },
    Denied,
    Proxying,
    Attached,
    Carrying,
    Mounted,
    Failed(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    pub url: String,
    pub server: SocketAddr,
    pub file: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum BrokerRequest {
    Share(ShareRequest),
    Unshare(Unshare),
    List(Name),
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ShareRequest {
    pub name: Name,
    pub path: String,
    pub mode: Mode,
    pub to: Destination,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Destination {
    Relay { auxiliary: SocketAddr, relay: Relay },
    Direct { towards: IpAddr },
}

#[derive(Debug, Serialize, Deserialize)]
pub enum ShareReply {
    Exported(Source),
    Refused(String),
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Unshare {
    pub name: Name,
    pub path: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Served {
    pub path: String,
    pub mode: Mode,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum ScreenFrame {
    Hello { token: String },
    Decide(Decision),
    Forget { key: String },
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ManagerFrame {
    Waiting(Vec<ConnectionRequest>),
    Mounted(Vec<String>),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionRequest {
    pub id: u64,
    pub from: String,
    pub key: String,
    pub fingerprint: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Decision {
    pub id: u64,
    pub approve: bool,
}
