use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;
use vm_auxiliary::broker::reach::VmNamespace;
use vm_auxiliary::broker::record::ExportRecord;
use vm_auxiliary::broker::shares::Shares;
use vm_auxiliary::broker::voidport::Control;
use vm_auxiliary::broker::Broker;
use vm_auxiliary::open_files;
use vm_channel::{accept, vsock};
use vm_log::log;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let ([vm_dir, namespace, control, cid, port, listen], record_file @ ([] | [_])) =
        arguments.split_at(arguments.len().min(6))
    else {
        log!(
            "usage: isolated-vm-share-broker <vm-dir> <namespace> <control-socket> <vsock-cid> \
             <port> <lan-listen-address> [<export-record>]"
        );
        std::process::exit(2);
    };
    let (Ok(cid), Ok(port), Ok(lan_listen)) = (
        cid.parse::<u32>(),
        port.parse::<u32>(),
        listen.parse::<SocketAddr>(),
    ) else {
        log!(
            "isolated-vm-share-broker: the context id and the port are numbers, and the listen \
             address is ADDRESS:PORT"
        );
        std::process::exit(2);
    };
    if let Err(error) = open_files::raise_to_hard_limit() {
        log!("isolated-vm-share-broker: the limit on open files stays: {error}");
    }
    let vm_dir = PathBuf::from(vm_dir);
    let listener = match vsock::Listener::bind(port) {
        Ok(listener) => listener,
        Err(error) => {
            log!(
                "isolated-vm-share-broker: vsock port {port} for context id {cid} is already in \
                 use ({error})"
            );
            std::process::exit(2);
        }
    };
    let mut broker = Broker {
        reach: VmNamespace {
            namespace: namespace.clone(),
            server: Control::new(control),
            mount_table: vm_dir.join("data/voidport-mounts"),
        },
        lan_directory: vm_dir.join("lan-share"),
        lan_listen,
        lan: None,
        shares: Shares::default(),
        record: record_file.first().and_then(|file| {
            ExportRecord::open(file.as_ref())
                .inspect_err(|error| {
                    log!("isolated-vm-share-broker: exports are not kept: {error}");
                })
                .ok()
        }),
    };
    broker.restore();
    let outage = |outage: accept::Outage<'_>| log!("isolated-vm-share-broker: {outage}");
    for (mut guest, caller) in accept::connections(&listener, outage) {
        if caller != cid {
            continue;
        }
        let _ = guest.set_timeout(REQUEST_TIMEOUT);
        let answered = broker.answer(&mut guest);
        if let Err(error) = answered {
            log!("isolated-vm-share-broker: the request went unanswered: {error}");
        }
    }
}
