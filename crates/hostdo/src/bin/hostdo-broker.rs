use hostdo::approval::{self, Inbox};
use hostdo::approval_socket;
use hostdo::broker::{serve, Config, Live};
use nix::sys::signal::{SigSet, Signal};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use vm_channel::{accept, vsock};
use vm_log::log;

fn take_commands_down_on_a_stop(live: Arc<Live>) {
    let mut stopping = SigSet::empty();
    stopping.add(Signal::SIGTERM);
    stopping.add(Signal::SIGINT);
    stopping.add(Signal::SIGHUP);
    if let Err(error) = stopping.thread_block() {
        log!("hostdo-broker: a stop cannot be waited for ({error}), so commands may outlive it");
        return;
    }
    thread::spawn(move || loop {
        match stopping.wait() {
            Ok(_) => {
                live.take_down();
                std::process::exit(0);
            }
            Err(nix::errno::Errno::EINTR) => continue,
            Err(error) => {
                log!("hostdo-broker: waiting for a stop failed: {error}");
                return;
            }
        }
    });
}

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let [vm_dir, vm_id, project, cid, port] = arguments.as_slice() else {
        log!("usage: hostdo-broker <vm-dir> <vm-id> <project> <vsock-cid> <port>");
        std::process::exit(2);
    };
    let config = Config {
        vm_dir: PathBuf::from(vm_dir),
        vm_id: vm_id.clone(),
        project: project.clone(),
        cid: cid.parse().expect("vsock cid"),
        port: port.parse().expect("vsock port"),
        askpass: std::env::current_exe()
            .expect("broker executable")
            .with_file_name("hostdo-askpass"),
        approval_socket: approval_socket::configured_socket(),
    };

    let inbox = Inbox::open(&config.vm_dir).expect("open the request directory");
    let listener = match vsock::Listener::bind(config.port) {
        Ok(listener) => listener,
        Err(error) => {
            log!(
                "hostdo-broker: vsock port {} for context id {} is already in use ({error}): \
                 another VM holds it, so this one was given a context id that is not its own",
                config.port,
                config.cid
            );
            std::process::exit(2);
        }
    };
    inbox.withdraw_commands();
    inbox.mark_ready().expect("announce readiness");

    let config = Arc::new(config);
    let inbox = Arc::new(inbox);
    let live = Arc::new(Live::default());
    let counter = AtomicU64::new(0);
    take_commands_down_on_a_stop(Arc::clone(&live));

    let outage = |outage: accept::Outage<'_>| log!("hostdo-broker: {outage}");
    for (mut socket, cid) in accept::connections(&listener, outage) {
        if cid != config.cid {
            continue;
        }
        let id = approval::request_id(counter.fetch_add(1, Ordering::Relaxed) + 1);

        let config = Arc::clone(&config);
        let inbox = Arc::clone(&inbox);
        let live = Arc::clone(&live);
        if let Err(error) = thread::Builder::new()
            .name(format!("hostdo-{id}"))
            .spawn(move || {
                if let Err(error) = serve(&config, &inbox, &live, &mut socket, &id) {
                    log!("hostdo-broker: {id}: {error}");
                }
                inbox.withdraw(&id);
            })
        {
            log!("hostdo-broker: could not start a thread for the request: {error}");
        }
    }
}
