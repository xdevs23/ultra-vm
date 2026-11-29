use isolated_vm_service::balloon::{self, Balloon, Release};
use isolated_vm_service::cpu::{self, Load, Usage};
use isolated_vm_service::cpu_watch::{self, CpuSample, CpuWatcher};
use isolated_vm_service::forecast::{Forecast, Shortfall};
use isolated_vm_service::host;
use isolated_vm_service::link::{Link, Vsock};
use isolated_vm_service::log;
use isolated_vm_service::memory::Memory;
use isolated_vm_service::peers::Peers;
use isolated_vm_service::pressure::{self, Resource, Stall};
use isolated_vm_service::processes::Resident;
use isolated_vm_service::proto::{
    Command, Condition, CpuReport, GuestUse, Pressure, Reply, Report, RescueReport, Status,
    StorageReport, VmShare,
};
use isolated_vm_service::reclaim::{Reclaimed, Reclaimer};
use isolated_vm_service::release::{Releases, Requester, Rescued, Settled, Stage};
use isolated_vm_service::rescue::Rescues;
use isolated_vm_service::space::HostDisks;
use isolated_vm_service::storage_watch::{InMemory, Sample as StorageSample, StorageWatcher};
use isolated_vm_service::watch::{Audience, Sample, Watcher};
use std::io;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MIB: i64 = 1 << 20;

const SAMPLE_EVERY: Duration = Duration::from_secs(1);

const STATUS_EVERY: Duration = Duration::from_secs(5);

const RECLAIM_EVERY: Duration = Duration::from_secs(120);

const RECLAIM_ABOVE_PCT: i64 = 85;

enum Reclaim {
    HostShort { used_pct: i64, pressure: bool },
    SessionRelease,
    RescueRelease,
}

impl Reclaim {
    fn log(&self, outcome: &io::Result<Reply>) {
        match (self, outcome) {
            (Reclaim::HostShort { .. }, Ok(Reply::Failed(error))) => log!("host short of memory; the guest could not reclaim: {error}"),
            (Reclaim::HostShort { .. }, Err(error)) => log!("host short of memory; the guest service is unreachable: {error}"),
            (Reclaim::HostShort { used_pct, pressure }, Ok(_)) => log!("host short of memory ({used_pct}% used, pressure {pressure}); the guest dropped its caches and compacted memory"),
            (Reclaim::SessionRelease, Ok(Reply::Failed(error))) => log!("the session asked to release memory; the guest could not reclaim: {error}"),
            (Reclaim::SessionRelease, Err(error)) => log!("the session asked to release memory; the guest service is unreachable: {error}"),
            (Reclaim::SessionRelease, Ok(_)) => log!("the session asked to release memory; the guest dropped its caches and compacted memory"),
            (Reclaim::RescueRelease, Ok(Reply::Failed(error))) => log!("a process was stopped for the host; the guest could not reclaim: {error}"),
            (Reclaim::RescueRelease, Err(error)) => log!("a process was stopped for the host; the guest service is unreachable: {error}"),
            (Reclaim::RescueRelease, Ok(_)) => log!("a process was stopped for the host; the guest dropped its caches and compacted memory"),
        }
    }
}

fn told(condition: Condition, peers: &Peers) -> bool {
    peers.runs_session()
        && match condition.audience() {
            Audience::Every => true,
            Audience::Largest => peers.is_largest(),
        }
}

struct Vm {
    control: String,
    qemu_pid: u32,
    memory: i64,
    peers: Peers,
}

impl Vm {
    fn measured_resident(&self) -> Option<i64> {
        host::resident_bytes(self.qemu_pid)
    }

    fn resident(&self) -> i64 {
        self.measured_resident().unwrap_or(0)
    }

    fn status(
        &self,
        memory: Memory,
        cpu: Option<Usage>,
        balloon: Option<&Balloon>,
        releases: &Releases,
        disks: &HostDisks,
    ) -> Status {
        Status {
            memory,
            cpu,
            cores: cpu::cores(),
            load: Load::read(),
            pressure: Pressure {
                cpu: Stall::read(Resource::Cpu),
                memory: Stall::read(Resource::Memory),
                io: Stall::read(Resource::Io),
            },
            vm: VmShare {
                resident: self.resident(),
                memory: self.memory,
                ballooned: balloon.and_then(Balloon::ballooned),
                rank: self.peers.rank(),
            },
            release: releases.state(),
            disks: disks.volumes(),
        }
    }

    fn advance(&self, balloon: Option<&mut Balloon>, releases: &mut Releases) -> Option<Settled> {
        let Some(balloon) = balloon else {
            return releases.finish(self.resident());
        };
        let Some(mut qmp) = balloon.monitor(&self.control) else {
            return releases.settle(None, self.resident(), Instant::now());
        };
        if let (Some(Stage::Measuring { after }), Some(requester)) =
            (releases.stage(), releases.requester())
        {
            match balloon.release(&mut qmp, after, requester) {
                Release::Stale => {}
                Release::Nothing => return releases.finish(self.resident()),
                Release::Target(target) => releases.inflate(target),
            }
        }
        let actual = balloon.actual(&mut qmp);
        releases.settle(actual, self.resident(), Instant::now())
    }
}

fn ask_to_stop(guest: &mut Link<Vsock>, shortfall: Shortfall) -> Option<Resident> {
    let situation = match shortfall {
        Shortfall::Falling {
            available,
            lost,
            over,
            runs_out_in,
        } => format!(
            "host memory runs out in {:.1} s ({} MiB left, {} MiB lost in the last {:.1} s)",
            runs_out_in.as_secs_f64(),
            available >> 20,
            lost >> 20,
            over.as_secs_f64()
        ),
        Shortfall::Stalling { available } => format!(
            "every task on the host waits on memory with {} MiB left",
            available >> 20
        ),
    };
    let reason = match guest.send(&Command::StopLargestProcess) {
        Ok(Reply::Stopped(stopped)) => {
            log!("{situation}; the guest stopped {stopped}");
            return Some(stopped);
        }
        Ok(Reply::NothingToStop) => "the guest has no process it may stop".to_string(),
        Ok(Reply::Failed(error)) => format!("the guest could not stop a process: {error}"),
        Ok(other) => format!("the guest answered the stop with {other:?}"),
        Err(error) => format!("the guest service is unreachable: {error}"),
    };
    log!("{situation}; {reason}");
    None
}

fn report_rescue(guest: &mut Link<Vsock>, rescued: Rescued, returned: i64, now: Instant) {
    let took = now.duration_since(rescued.started);
    let situation = format!(
        "the rescue ended with {} MiB back after {:.1} s",
        returned / MIB,
        took.as_secs_f64()
    );
    let report = RescueReport {
        stopped: rescued.stopped,
        returned,
        took_secs: took.as_secs_f64(),
    };
    match guest.send(&Command::RescueReport(report)) {
        Ok(Reply::Failed(error)) => {
            log!("{situation}; the guest could not take its report: {error}")
        }
        Err(error) => log!("{situation}; its report did not reach the guest service: {error}"),
        Ok(_) => log!("{situation}; reported it to the guest"),
    }
}

fn measure_guest(guest: &mut Link<Vsock>) -> Option<GuestUse> {
    match guest.send(&Command::Measure) {
        Ok(Reply::Measured(measured)) => Some(measured),
        Ok(Reply::Failed(error)) => {
            log!("the guest could not measure its storage: {error}");
            None
        }
        Ok(other) => {
            log!("the guest answered the measurement with {other:?}");
            None
        }
        Err(error) => {
            log!("the measurement did not reach the guest service: {error}");
            None
        }
    }
}

fn watch_storage(
    guest: &mut Link<Vsock>,
    watcher: &mut StorageWatcher,
    vm: &Vm,
    disks: &HostDisks,
    now: Instant,
) {
    let measured = measure_guest(guest);
    let stoppable = measured
        .as_ref()
        .and_then(|measured| measured.largest_stoppable);
    if let Err(error) = vm.peers.publish_largest_stoppable(stoppable) {
        log!("cannot publish the largest process the guest may stop: {error}");
    }
    let sample = StorageSample {
        vm: measured
            .as_ref()
            .and_then(|measured| measured.store.as_ref()),
        host: disks,
        in_memory: measured
            .as_ref()
            .and_then(|measured| measured.in_memory)
            .zip(u64::try_from(vm.memory).ok())
            .map(|(used, memory)| InMemory { used, memory }),
    };
    let due = watcher.observe(&sample, now);
    let warned: Vec<_> = due
        .iter()
        .filter_map(|trigger| Some((*trigger, trigger.warning(&sample)?)))
        .collect();
    if !warned.is_empty() {
        let report = StorageReport {
            warnings: warned.iter().map(|(_, warning)| warning.clone()).collect(),
        };
        let reason = match guest.send(&Command::StorageReport(report)) {
            Ok(Reply::Done) => None,
            Ok(Reply::Failed(error)) => Some(format!("the guest could not take it: {error}")),
            Ok(other) => Some(format!("the guest answered it with {other:?}")),
            Err(error) => Some(format!("it did not reach the guest service: {error}")),
        };
        let kinds: Vec<_> = warned.iter().map(|(trigger, _)| trigger).collect();
        match reason {
            None => log!("reported storage running short to the guest: {kinds:?}"),
            Some(reason) => {
                log!("storage runs short ({kinds:?}), but {reason}");
                warned
                    .iter()
                    .for_each(|(trigger, _)| watcher.forget(*trigger));
            }
        }
    }
    for (trigger, cleanup) in due
        .iter()
        .filter_map(|trigger| Some((*trigger, trigger.cleanup(&sample)?)))
    {
        let reason = match guest.send(&Command::Clean(cleanup.clone())) {
            Ok(Reply::Done) => None,
            Ok(Reply::Failed(error)) => Some(format!("the guest could not start it: {error}")),
            Ok(other) => Some(format!("the guest answered it with {other:?}")),
            Err(error) => Some(format!("it did not reach the guest service: {error}")),
        };
        match reason {
            None => log!("asked the guest to clean up: {cleanup:?}"),
            Some(reason) => {
                log!("storage needs a cleanup ({cleanup:?}), but {reason}");
                watcher.forget(trigger);
            }
        }
    }
}

fn env_i64(name: &str, default: i64) -> i64 {
    match std::env::var(name) {
        Ok(value) => value.parse().unwrap_or_else(|_| {
            log!("isolated-vm-host-service: {name} must be a whole number, got {value:?}");
            std::process::exit(2);
        }),
        Err(_) => default,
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
    let qemu_pid: u32 = qemu_pid.parse().expect("qemu pid");
    let ceiling_mib: i64 = ceiling_mib.parse().expect("ceiling in MiB");
    let interval = Duration::from_secs(env_i64("ISOLATED_VM_TRIM_INTERVAL", 15) as u64);

    let mut balloon = (std::env::var("ISOLATED_VM_TRIM").as_deref() != Ok("off")).then(|| {
        Balloon::new(balloon::Config {
            qemu_pid,
            ceiling: ceiling_mib * MIB,
            headroom: env_i64("ISOLATED_VM_TRIM_HEADROOM_GB", 8) * 1024 * MIB,
            inflate_pct: env_i64("ISOLATED_VM_TRIM_INFLATE_PCT", 80),
        })
    });
    let cid: u32 = cid.parse().expect("vsock cid");
    let mut guest = Link::new(Vsock {
        cid,
        timeout: STATUS_EVERY,
    });
    let reclaims = Link::new(Vsock {
        cid,
        timeout: RECLAIM_EVERY,
    });
    let mut reclaimer = match Reclaimer::start(reclaims) {
        Ok(reclaimer) => reclaimer,
        Err(error) => {
            log!("isolated-vm-host-service: cannot start the reclaim thread: {error}");
            std::process::exit(1);
        }
    };

    if host::stalled_pct().is_none() {
        log!("no memory pressure reading in /proc/pressure/memory; the host reads as never under pressure");
    }

    let vm = Vm {
        control: control.clone(),
        qemu_pid,
        memory: ceiling_mib * MIB,
        peers: Peers::new(entry.into()),
    };
    let mut watcher = Watcher::default();
    let mut cpu_watcher = CpuWatcher::new(host::ticks_per_second());
    let mut releases = Releases::default();
    let mut forecast = Forecast::new(SAMPLE_EVERY);
    let mut storage_watcher = StorageWatcher::default();
    let mut last_stalled = None;
    let mut rescues = Rescues::new(balloon::STATS_EVERY + SAMPLE_EVERY);
    if balloon.is_none() {
        log!("the host does not steer the balloon, so no process is ever stopped for the host");
    }
    let mut cpu_times = cpu::Times::read();
    let mut status_delivered = true;
    let qemu = format!("/proc/{qemu_pid}");
    let mut next_reclaim = Instant::now();
    let mut next_status = Instant::now();
    let mut next_balloon = Instant::now() + interval;
    loop {
        thread::sleep(SAMPLE_EVERY);
        if !Path::new(&qemu).exists() {
            return;
        }
        let now = Instant::now();
        let stalled_pct = host::stalled_pct().unwrap_or(0.0);
        let pressure = stalled_pct > 0.0;
        let memory = Memory::read();
        let used_pct = memory.as_ref().map_or(0, Memory::used_pct);

        for condition in watcher.observe(
            Sample {
                used_pct,
                stalled_pct,
            },
            now,
        ) {
            let Some(memory) = memory else { break };
            if !told(condition, &vm.peers) {
                continue;
            }
            let report = Report {
                condition,
                host_total: memory.total,
                host_used: memory.used(),
                host_available: memory.available,
                host_free: memory.free,
                stalled_pct,
                vm_resident: vm.measured_resident(),
                pressure_secs: watcher.pressure_for(now).as_secs(),
            };
            match guest.send(&Command::Report(report)) {
                Ok(Reply::Failed(error)) => {
                    log!("the guest could not take the {condition:?} report: {error}")
                }
                Err(error) => {
                    log!("the {condition:?} report did not reach the guest service: {error}")
                }
                Ok(_) => {
                    log!("reported {condition:?} to the guest at {used_pct}% host memory used")
                }
            }
        }

        let cores = cpu::cores();
        let vm_ticks = host::processor_ticks(qemu_pid);
        if let (Some(cores), Some(ticks)) = (cores, vm_ticks) {
            let sample = CpuSample { taken: now, ticks };
            for condition in cpu_watcher.observe(sample, cores) {
                let Some(vm_cores) = cpu_watcher.cores_used() else {
                    break;
                };
                if !vm.peers.runs_session() {
                    continue;
                }
                let report = CpuReport {
                    vm_cores,
                    window_secs: cpu_watch::WINDOW.as_secs(),
                };
                match guest.send(&Command::CpuReport(report)) {
                    Ok(Reply::Failed(error)) => {
                        log!("the guest could not take the {condition:?} report: {error}")
                    }
                    Err(error) => {
                        log!("the {condition:?} report did not reach the guest service: {error}")
                    }
                    Ok(_) => log!(
                        "reported {condition:?} to the guest at {vm_cores:.1} of {cores} cores"
                    ),
                }
            }
        }

        if !pressure && used_pct <= RECLAIM_ABOVE_PCT {
            next_reclaim = now;
        } else if now >= next_reclaim {
            next_reclaim = now + RECLAIM_EVERY;
            if reclaimer.is_idle() {
                reclaimer.ask(Reclaim::HostShort { used_pct, pressure });
            }
        }

        while let Some(Reclaimed { purpose, outcome }) = reclaimer.finished() {
            purpose.log(&outcome);
            match purpose {
                Reclaim::HostShort { .. } => {}
                Reclaim::SessionRelease | Reclaim::RescueRelease => {
                    let asked_for_this_release = matches!(
                        (&purpose, releases.requester()),
                        (Reclaim::SessionRelease, Some(Requester::Session(_)))
                            | (Reclaim::RescueRelease, Some(Requester::Rescue(_)))
                    );
                    if asked_for_this_release {
                        let dropped = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map_or(0, |since| since.as_secs());
                        releases.dropped(i64::try_from(dropped).unwrap_or(i64::MAX), now);
                    }
                }
            }
        }
        let settled = matches!(
            releases.stage(),
            Some(Stage::Returning { .. } | Stage::Measuring { .. } | Stage::Inflating { .. })
        )
        .then(|| vm.advance(balloon.as_mut(), &mut releases))
        .flatten();
        rescues.observe(vm.resident(), now);
        match settled {
            Some(Settled::Returned) => {
                if let Some(returned) = rescues.finished(vm.resident(), now) {
                    log!(
                        "the host got {} MiB back within {:.1} s of the stop, and the balloon reached its target after {:.1} s (qemu held {} MiB, now {} MiB); the guest drops its caches next",
                        (returned.before - returned.after) / MIB,
                        returned.took.as_secs_f64(),
                        returned.lasted.as_secs_f64(),
                        returned.before / MIB,
                        returned.after / MIB
                    );
                }
                reclaimer.ask(Reclaim::RescueRelease);
            }
            Some(Settled::Finished {
                requester: Requester::Rescue(rescued),
                before,
                after,
            }) => report_rescue(&mut guest, rescued, before - after, now),
            Some(Settled::Finished {
                requester: Requester::Session(_),
                ..
            })
            | None => {}
        }

        if let (Some(memory), Some(balloon)) = (memory, balloon.as_mut()) {
            let stalled = pressure::every_task_stalled_micros(Resource::Memory);
            let stalling = stalled
                .zip(last_stalled)
                .is_some_and(|(now, before)| now > before);
            last_stalled = stalled;
            let shortfall = forecast.observe(
                memory.available,
                memory.total,
                now,
                rescues.lead(),
                stalling,
            );
            let idle = rescues.is_idle(now);
            if let Some(shortfall) = shortfall.filter(|_| idle && vm.peers.stops_for_the_host()) {
                match ask_to_stop(&mut guest, shortfall) {
                    Some(stopped) => {
                        let before = vm.resident();
                        let target = i64::try_from(stopped.resident).ok().and_then(|amount| {
                            let mut qmp = balloon.monitor(control)?;
                            balloon.give_back(&mut qmp, amount, releases.target())
                        });
                        releases.rescue(stopped, before, target, now);
                        rescues.began(before, now);
                    }
                    None => rescues.refused(now),
                }
            }
        }

        if now >= next_status && vm.peers.runs_session() {
            next_status = now + STATUS_EVERY;
            let times = cpu::Times::read();
            let usage = cpu_times
                .zip(times)
                .and_then(|(earlier, later)| Usage::between(&earlier, &later));
            cpu_times = times;
            let disks = vm.peers.disks();
            watch_storage(&mut guest, &mut storage_watcher, &vm, &disks, now);
            if let Some(memory) = memory {
                let status = vm.status(memory, usage, balloon.as_ref(), &releases, &disks);
                let reply = guest.send(&Command::Status(Box::new(status)));
                let delivered = matches!(reply, Ok(Reply::Done | Reply::Release(_)));
                if delivered != status_delivered {
                    status_delivered = delivered;
                    match &reply {
                        Ok(Reply::Failed(error)) => {
                            log!("the guest could not take the status: {error}")
                        }
                        Err(error) => log!("the status does not reach the guest service: {error}"),
                        Ok(_) => log!("the guest service takes the status again"),
                    }
                }
                if let Ok(Reply::Release(id)) = reply {
                    if releases.state().is_new(id) && releases.take_up(id, vm.resident()) {
                        reclaimer.ask(Reclaim::SessionRelease);
                    }
                }
            }
        }

        if let Some(balloon) = balloon.as_mut() {
            balloon.note_pressure(pressure, now);
            if now < next_balloon {
                continue;
            }
            next_balloon = now + interval;
            let Some(mut qmp) = balloon.monitor(control) else {
                continue;
            };
            balloon.tick(&mut qmp, now);
        }
    }
}
