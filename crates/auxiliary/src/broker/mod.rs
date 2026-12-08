pub mod carry;
pub mod lan;
pub mod reach;
pub mod record;
pub mod route;
pub mod rules;
pub mod shares;
pub mod table;
pub mod voidport;

use crate::name::Name;
use crate::proto::{
    BrokerRequest, Destination, Mode, Served, ShareReply, ShareRequest, Source, Unshare,
};
use crate::token;
use carry::Carrier;
use lan::LanServer;
use reach::{NotServed, Reach};
use record::{Export, ExportRecord};
use shares::{Shared, Shares};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use vm_channel::frame;
use vm_log::log;
use voidport::ShareMode;

pub struct Broker<R> {
    pub reach: R,
    pub lan_directory: PathBuf,
    pub lan_listen: SocketAddr,
    pub lan: Option<LanServer>,
    pub shares: Shares,
    pub record: Option<ExportRecord>,
}

struct Planned {
    namespace: String,
    host_path: String,
    is_file: bool,
    rules: Vec<voidport::Rule>,
}

struct Target {
    host_path: String,
    is_file: bool,
    rules: Vec<voidport::Rule>,
}

impl<R: Reach> Broker<R> {
    pub fn answer<S: Read + Write>(&mut self, caller: &mut S) -> io::Result<()> {
        match frame::read_frame(caller)? {
            BrokerRequest::Share(request) => {
                let reply = self.share(&request);
                log!(
                    "isolated-vm-share-broker: {} {} for {}: {reply:?}",
                    request.mode,
                    request.path,
                    request.name
                );
                frame::write_frame(caller, &reply)
            }
            BrokerRequest::Unshare(request) => {
                let reply = self.unshare(&request);
                log!(
                    "isolated-vm-share-broker: unshare {} for {}: {reply:?}",
                    request.path,
                    request.name
                );
                frame::write_frame(caller, &reply)
            }
            BrokerRequest::List(name) => {
                frame::write_frame(caller, &Ok::<_, String>(self.served(&name)))
            }
        }
    }

    pub fn share(&mut self, request: &ShareRequest) -> ShareReply {
        match self.export(request) {
            Ok(source) => ShareReply::Exported(source),
            Err(reason) => ShareReply::Refused(reason),
        }
    }

    pub fn unshare(&mut self, request: &Unshare) -> Result<(), String> {
        let Unshare { name, path } = request;
        let host_path = self.shares.host_path(name, path);
        if host_path.is_none() && !self.recorded(name, path) {
            return Err(format!("{path} is not shared with {name}"));
        }
        if let Some(host_path) = host_path {
            let earlier = self.shares.remove(name, &host_path);
            self.apply(name, &host_path, earlier)?;
        }
        match &mut self.record {
            Some(record) => record.forget(name, path).map_err(|error| {
                format!("{path} is no longer served, but stays recorded: {error}")
            }),
            None => Ok(()),
        }
    }

    pub fn served(&self, name: &Name) -> Vec<Served> {
        let mut served = self.shares.served(name);
        let recorded = self.record.iter().flat_map(ExportRecord::exports);
        for (_, export) in recorded.filter(|(exported_for, _)| *exported_for == name) {
            if !served.iter().any(|known| known.path == export.path) {
                served.push(Served {
                    path: export.path.clone(),
                    mode: export.mode,
                });
            }
        }
        served.sort_by(|left, right| left.path.cmp(&right.path));
        served
    }

    pub fn restore(&mut self) {
        let Some(record) = &self.record else { return };
        let exports: Vec<(Name, Export)> = record
            .exports()
            .map(|(name, export)| (name.clone(), export.clone()))
            .collect();
        for (name, export) in exports {
            let Export { path, mode } = &export;
            let served = self.plan(&name, path, *mode).and_then(|planned| {
                self.publish(&name, path, *mode, planned, None)
                    .map_err(NotServed::Failed)
            });
            match served {
                Ok(()) => {
                    log!("isolated-vm-share-broker: serving {mode} {path} for {name} again")
                }
                Err(NotServed::Refused(reason)) => {
                    log!(
                        "isolated-vm-share-broker: no longer serving {mode} {path} for {name}: {reason}"
                    );
                    self.forget(&name, path);
                }
                Err(NotServed::Failed(reason)) => log!(
                    "isolated-vm-share-broker: {mode} {path} for {name} stays recorded but is not \
                     served: {reason}"
                ),
            }
        }
    }

    fn export(&mut self, request: &ShareRequest) -> Result<Source, String> {
        let ShareRequest {
            name, path, mode, ..
        } = request;
        let planned = self
            .plan(name, path, *mode)
            .map_err(NotServed::into_reason)?;
        let port = self.lan.as_ref().expect("started by plan").port();
        let (address, carrier) = match &request.to {
            Destination::Direct { towards } => (
                SocketAddr::new(route::source_address(*towards)?, port),
                None,
            ),
            Destination::Relay { auxiliary, relay } => {
                let file_server = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), port);
                let carrier =
                    Carrier::start(name.clone(), *auxiliary, relay.token.clone(), file_server);
                (
                    SocketAddr::new(Ipv4Addr::LOCALHOST.into(), relay.port),
                    Some(carrier),
                )
            }
        };
        let source = planned.source(address)?;
        self.publish(name, path, *mode, planned, carrier)?;
        if matches!(request.to, Destination::Direct { .. }) {
            self.remember(name, path, *mode);
        }
        Ok(source)
    }

    fn remember(&mut self, name: &Name, path: &str, mode: Mode) {
        let Some(record) = &mut self.record else {
            return;
        };
        let export = Export {
            path: path.to_owned(),
            mode,
        };
        if let Err(error) = record.remember(name, export) {
            log!("isolated-vm-share-broker: {path} is served but not recorded: {error}");
        }
    }

    fn forget(&mut self, name: &Name, path: &str) {
        let Some(record) = &mut self.record else {
            return;
        };
        if let Err(error) = record.forget(name, path) {
            log!("isolated-vm-share-broker: {path} stays recorded: {error}");
        }
    }

    fn recorded(&self, name: &Name, path: &str) -> bool {
        self.record.as_ref().is_some_and(|record| {
            record
                .exports()
                .any(|(exported_for, export)| exported_for == name && export.path == path)
        })
    }

    fn plan(&mut self, name: &Name, path: &str, mode: Mode) -> Result<Planned, NotServed> {
        let Target {
            host_path,
            is_file,
            rules,
        } = self.target(path, mode)?;
        if self.lan.is_none() {
            let lan = LanServer::start(&self.lan_directory, self.lan_listen)
                .map_err(NotServed::Failed)?;
            self.lan = Some(lan);
        }
        let lan = self.lan.as_mut().expect("started above");
        let record = &mut self.record;
        let draw = || token::random().map(|token| format!("{name}-{token}"));
        let namespace = lan
            .namespace(name, || match record {
                Some(record) => record.namespace(name, draw),
                None => draw(),
            })
            .map_err(NotServed::Failed)?;
        Ok(Planned {
            namespace,
            host_path,
            is_file,
            rules,
        })
    }

    fn target(&self, path: &str, mode: Mode) -> Result<Target, NotServed> {
        if !path.starts_with('/') {
            return Err(NotServed::Refused(format!(
                "{path} is not an absolute path"
            )));
        }
        let reached = self.reach.reach(path)?;
        if mode == Mode::Rw && reached.allowed != ShareMode::Rw {
            return Err(NotServed::Refused(format!(
                "{path} may only be shared read-only"
            )));
        }
        let host_path = reached.host_path;
        let kind = std::fs::metadata(&host_path).map_err(|error| {
            let reason = format!("{path} on the host: {error}");
            match error.kind() {
                std::io::ErrorKind::NotFound => NotServed::Refused(reason),
                _ => NotServed::Failed(reason),
            }
        })?;
        if !kind.is_dir() && !kind.is_file() {
            return Err(NotServed::Refused(format!(
                "{path} is neither a directory nor a file"
            )));
        }
        let rules = rules::for_share(
            &reached.rules,
            &reached.namespace_path,
            &host_path,
            mode,
            reached.allowed,
        );
        Ok(Target {
            host_path,
            is_file: kind.is_file(),
            rules,
        })
    }

    fn publish(
        &mut self,
        name: &Name,
        guest_path: &str,
        mode: Mode,
        planned: Planned,
        carrier: Option<Carrier>,
    ) -> Result<(), String> {
        let shared = Shared {
            guest_path: guest_path.to_owned(),
            mode,
            rules: planned.rules,
            carrier,
        };
        let earlier = self.shares.insert(name, &planned.host_path, shared);
        self.apply(name, &planned.host_path, earlier)
    }

    fn apply(
        &mut self,
        name: &Name,
        host_path: &str,
        earlier: Option<Shared>,
    ) -> Result<(), String> {
        let applied = self.reconcile(name);
        if applied.is_err() {
            self.shares.restore(name, host_path, earlier);
            let _ = self.reconcile(name);
        }
        applied
    }

    fn reconcile(&self, name: &Name) -> Result<(), String> {
        let lan = self
            .lan
            .as_ref()
            .ok_or("the LAN file server is not running")?;
        let namespace = lan
            .existing_namespace(name)
            .ok_or_else(|| format!("the LAN file server has no namespace for {name}"))?;
        let control = lan.control();
        let (removed, added) = rules::changes(&control.rules(namespace)?, &self.shares.rules(name));
        removed
            .iter()
            .try_for_each(|rule| control.remove_rule(namespace, rule))?;
        added
            .iter()
            .try_for_each(|rule| control.add_rule(namespace, rule))
    }
}

impl Planned {
    fn source(&self, address: SocketAddr) -> Result<Source, String> {
        let url = |path: &str| format!("voidport://{address}/@{}{path}", self.namespace);
        let host_path = &self.host_path;
        Ok(if self.is_file {
            let (parent, file) = host_path
                .rsplit_once('/')
                .ok_or_else(|| format!("{host_path} has no parent"))?;
            Source {
                url: url(if parent.is_empty() { "/" } else { parent }),
                server: address,
                file: Some(file.to_owned()),
            }
        } else {
            Source {
                url: url(host_path),
                server: address,
                file: None,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::reach::Reached;
    use super::*;
    use voidport::Rule;

    const LISTED_STORE_PATH: &str = "/nix/.ro-store/abc-listed";

    struct ListedStorePath {
        host_path: String,
    }

    impl Reach for ListedStorePath {
        fn reach(&self, _path: &str) -> Result<Reached, NotServed> {
            Ok(Reached {
                host_path: self.host_path.clone(),
                allowed: ShareMode::Immutable,
                namespace_path: LISTED_STORE_PATH.into(),
                rules: vec![Rule {
                    path: "/nix/.ro-store".into(),
                    mode: ShareMode::Immutable,
                    pattern: None,
                    target: Some("/nix/store".into()),
                    names_file: Some("/closure/store-paths".into()),
                }],
            })
        }
    }

    fn broker(label: &str) -> (Broker<ListedStorePath>, PathBuf) {
        let root =
            std::env::temp_dir().join(format!("auxiliary-broker-{label}-{}", std::process::id()));
        let host_path = root.join("store");
        std::fs::create_dir_all(&host_path).unwrap();
        let broker = Broker {
            reach: ListedStorePath {
                host_path: host_path.to_str().unwrap().to_owned(),
            },
            lan_directory: root.join("lan"),
            lan_listen: SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 0),
            lan: None,
            shares: Shares::default(),
            record: None,
        };
        (broker, root)
    }

    #[test]
    fn an_immutable_path_is_refused_read_write() {
        let (broker, root) = broker("immutable-rw");
        let target = broker.target(LISTED_STORE_PATH, Mode::Rw);
        std::fs::remove_dir_all(&root).unwrap();
        assert!(matches!(target, Err(NotServed::Refused(_))));
    }

    #[test]
    fn an_immutable_path_shared_read_only_stays_immutable() {
        let (broker, root) = broker("immutable-ro");
        let target = broker.target(LISTED_STORE_PATH, Mode::Ro);
        std::fs::remove_dir_all(&root).unwrap();
        let target = target.map_err(NotServed::into_reason).unwrap();
        let host_path = broker.reach.host_path;
        assert_eq!(target.host_path, host_path);
        assert_eq!(
            target.rules.first(),
            Some(&Rule {
                path: host_path.clone(),
                mode: ShareMode::Immutable,
                pattern: None,
                target: Some(host_path),
                names_file: None,
            })
        );
        assert!(target
            .rules
            .iter()
            .all(|rule| rule.mode == ShareMode::Immutable));
    }
}
