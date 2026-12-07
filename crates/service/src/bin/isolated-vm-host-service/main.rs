mod membership;
mod routine;
mod served;
mod upkeep;

use isolated_vm_service::balloon::{self, Balloon};
use isolated_vm_service::coordinator::Coordinator;
use isolated_vm_service::cpu;
use isolated_vm_service::cpu_watch::CpuWatcher;
use isolated_vm_service::doorbell::Doorbell;
use isolated_vm_service::forecast::HostSample;
use isolated_vm_service::host;
use isolated_vm_service::link::{Link, Vsock};
use isolated_vm_service::log;
use isolated_vm_service::memory::Memory;
use isolated_vm_service::monitor::{Monitor, Pace, WaitError};
use isolated_vm_service::peers::Peers;
use isolated_vm_service::reclaim::Reclaimer;
use isolated_vm_service::release::Releases;
use isolated_vm_service::storage_watch::StorageWatcher;
use isolated_vm_service::vm_requests::{self, VmRequests};
use isolated_vm_service::watch::Watcher;
use membership::{Joining, Membership};
use routine::{Routine, Vm, STATUS_EVERY};
use served::{FollowUp, GuestVm, GUEST_ANSWERS_WITHIN};
use std::path::Path;
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use upkeep::{Qemu, SharedUpkeep, Upkeep};

const MIB: i64 = 1 << 20;

const RECLAIM_WITHIN: Duration = Duration::from_secs(120);

fn env_i64(name: &str, default: i64) -> i64 {
    match std::env::var(name) {
        Ok(value) => value.parse().unwrap_or_else(|_| {
            log!("isolated-vm-host-service: {name} must be a whole number, got {value:?}");
            std::process::exit(2);
        }),
        Err(_) => default,
    }
}

fn host_sample(memory: Memory, pressure: bool) -> Option<HostSample> {
    Some(HostSample {
        available: u64::try_from(memory.available).ok()?,
        total: u64::try_from(memory.total).ok()?,
        pressure,
    })
}

fn exit_unless_started<T>(what: &str, started: std::io::Result<T>) -> T {
    started.unwrap_or_else(|error| {
        log!("isolated-vm-host-service: cannot start {what}: {error}");
        std::process::exit(1);
    })
}

fn join_worker(name: &str, worker: JoinHandle<()>) {
    if worker.join().is_err() {
        log!("isolated-vm-host-service: the {name} thread ended in a panic");
    }
}

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let [control, qemu_pid, ceiling_mib, cid, entry] = arguments.as_slice() else {
        log!(
            "usage: isolated-vm-host-service <control-socket> <qemu-pid> <ceiling-MiB> <vsock-cid> \
             <registry-entry>"
        );
        std::process::exit(2);
    };
    let parsed = |what: &str, value: &str| -> i64 {
        value.parse().unwrap_or_else(|_| {
            log!("isolated-vm-host-service: the {what} must be a whole number, got {value:?}");
            std::process::exit(2);
        })
    };
    let qemu_pid = u32::try_from(parsed("qemu pid", qemu_pid)).unwrap_or_else(|_| {
        log!("isolated-vm-host-service: the qemu pid {qemu_pid} is out of range");
        std::process::exit(2);
    });
    let ceiling_mib = parsed("ceiling in MiB", ceiling_mib);
    let cid = u32::try_from(parsed("vsock cid", cid)).unwrap_or_else(|_| {
        log!("isolated-vm-host-service: the vsock cid {cid} is out of range");
        std::process::exit(2);
    });
    let interval = Duration::from_secs(
        u64::try_from(env_i64("ISOLATED_VM_TRIM_INTERVAL", 15)).unwrap_or_else(|_| {
            log!("isolated-vm-host-service: ISOLATED_VM_TRIM_INTERVAL must not be negative");
            std::process::exit(2);
        }),
    );

    let balloon = (std::env::var("ISOLATED_VM_TRIM").as_deref() != Ok("off")).then(|| {
        Balloon::new(balloon::Config {
            qemu_pid,
            ceiling: ceiling_mib * MIB,
            headroom: env_i64("ISOLATED_VM_TRIM_HEADROOM_GB", 8) * 1024 * MIB,
            inflate_pct: env_i64("ISOLATED_VM_TRIM_INFLATE_PCT", 80),
        })
    });
    let reclaimer = exit_unless_started(
        "the reclaim thread",
        Reclaimer::start(Link::new(Vsock {
            cid,
            timeout: RECLAIM_WITHIN,
        })),
    );
    let doorbell = Arc::new(exit_unless_started("its wakeups", Doorbell::new()));

    if host::stalled_pct().is_none() {
        log!("no memory pressure reading in /proc/pressure/memory; the host reads as never under pressure");
    }
    let mut monitor = Monitor::arm();
    match monitor.source() {
        Some(source) => log!("memory pressure events come from {source}"),
        None => {
            let refusals: Vec<String> = monitor
                .refusals()
                .iter()
                .map(|refusal| format!("{}: {}", refusal.path.display(), refusal.error))
                .collect();
            log!(
                "no memory pressure event can be armed, so host memory is only sampled ({})",
                refusals.join("; ")
            );
        }
    }

    let qemu = || Qemu {
        control: control.clone(),
        pid: qemu_pid,
    };
    let upkeep = Arc::new(SharedUpkeep::new(Upkeep {
        balloon,
        releases: Releases::default(),
        reclaimer,
    }));

    let (follow_ups, to_follow_up) = mpsc::channel::<FollowUp>();
    let following_up = {
        let upkeep = Arc::clone(&upkeep);
        let qemu = qemu();
        exit_unless_started(
            "the thread following up requests to this VM",
            thread::Builder::new()
                .name("follow-ups".into())
                .spawn(move || {
                    for follow_up in to_follow_up {
                        follow_up.carry_out(&upkeep, &qemu);
                    }
                }),
        )
    };
    let (requests, received) = vm_requests::channel();
    let mut guest_vm = GuestVm {
        qemu: qemu(),
        guest: Link::new(Vsock {
            cid,
            timeout: GUEST_ANSWERS_WITHIN,
        }),
        reclaimer: exit_unless_started(
            "the thread reclaiming memory for the host",
            Reclaimer::start(Link::new(Vsock {
                cid,
                timeout: RECLAIM_WITHIN,
            })),
        ),
    };
    let serving = exit_unless_started(
        "the thread serving requests to this VM",
        thread::Builder::new()
            .name("vm-requests".into())
            .spawn(move || vm_requests::serve(received, &mut guest_vm, &follow_ups)),
    );

    let entry = Path::new(entry);
    let (stop_routine, routine_stops) = mpsc::channel();
    let routine = exit_unless_started(
        "the routine thread",
        Routine {
            vm: Vm {
                qemu: qemu(),
                memory: ceiling_mib * MIB,
                peers: Peers::new(entry.into()),
            },
            upkeep,
            watcher: Watcher::default(),
            cpu_watcher: CpuWatcher::new(host::ticks_per_second()),
            storage_watcher: StorageWatcher::default(),
            guest: Link::new(Vsock {
                cid,
                timeout: STATUS_EVERY,
            }),
            cpu_times: cpu::Times::read(),
            status_delivered: true,
            interval,
            next_status: Instant::now(),
            next_balloon: Instant::now() + interval,
        }
        .spawn(routine_stops),
    );

    let peers = Peers::new(entry.into());
    let mut own_vm: VmRequests = requests.clone();
    let joining = Joining {
        peers: &peers,
        entry,
        requests: &requests,
        doorbell: &doorbell,
    };
    let mut membership = Membership::AwaitingEntry.settle(&joining, Instant::now());
    let mut coordinator = Coordinator::default();
    let mut pace = Pace::Calm;
    let qemu_alive = format!("/proc/{qemu_pid}");
    while Path::new(&qemu_alive).exists() {
        if serving.is_finished() || following_up.is_finished() || routine.is_finished() {
            log!("isolated-vm-host-service: a worker thread stopped, so the service stops to be started again");
            std::process::exit(1);
        }
        let woke = match monitor.wait(&*doorbell, pace.interval()) {
            Ok(woke) => woke,
            Err(WaitError::TriggerLost) => {
                log!("the memory pressure trigger stopped working; host memory is only sampled from now on");
                continue;
            }
            Err(WaitError::Poll(error)) => {
                log!("isolated-vm-host-service: cannot wait for memory pressure: {error}");
                std::process::exit(1);
            }
        };
        if woke.rung {
            if let Err(error) = doorbell.answer() {
                log!("isolated-vm-host-service: its wakeups broke: {error}");
                std::process::exit(1);
            }
        }
        let now = Instant::now();
        membership = membership.settle(&joining, now);
        if let Some(sample) = Memory::read().and_then(|memory| host_sample(memory, woke.pressure)) {
            let outlook = coordinator.observe(sample, now, pace.interval());
            pace = Pace::of(&outlook);
            membership.lead(|reach| coordinator.act(&outlook, now, reach, &mut own_vm));
        }
    }
    drop(membership);
    drop(own_vm);
    drop(requests);
    drop(stop_routine);
    join_worker("vm-requests", serving);
    join_worker("follow-ups", following_up);
    join_worker("routine", routine);
}
