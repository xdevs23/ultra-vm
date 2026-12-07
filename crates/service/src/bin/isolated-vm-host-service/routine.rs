use crate::upkeep::{Qemu, SharedUpkeep};
use isolated_vm_service::cpu::{self, Load, Usage};
use isolated_vm_service::cpu_watch::{self, CpuSample, CpuWatcher};
use isolated_vm_service::host;
use isolated_vm_service::link::{Link, Vsock};
use isolated_vm_service::log;
use isolated_vm_service::memory::Memory;
use isolated_vm_service::peers::Peers;
use isolated_vm_service::pressure::{Resource, Stall};
use isolated_vm_service::proto::{
    Command, Condition, CpuReport, GuestUse, Pressure, ReleaseState, Reply, Report, RescueReport,
    Status, StorageReport, VmShare,
};
use isolated_vm_service::release::{Finished, Requester, Rescued};
use isolated_vm_service::space::HostDisks;
use isolated_vm_service::storage_watch::{InMemory, Sample as StorageSample, StorageWatcher};
use isolated_vm_service::watch::{Audience, Sample, Watcher};
use std::io;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const MIB: i64 = 1 << 20;

pub const SAMPLE_EVERY: Duration = Duration::from_secs(1);

pub const STATUS_EVERY: Duration = Duration::from_secs(5);

fn told(condition: Condition, peers: &Peers) -> bool {
    peers.runs_session()
        && match condition.audience() {
            Audience::Every => true,
            Audience::Largest => peers.is_largest(),
        }
}

pub struct Vm {
    pub qemu: Qemu,
    pub memory: i64,
    pub peers: Peers,
}

impl Vm {
    fn status(
        &self,
        memory: Memory,
        cpu: Option<Usage>,
        (ballooned, release): (Option<i64>, ReleaseState),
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
                resident: self.qemu.resident(),
                memory: self.memory,
                ballooned,
                rank: self.peers.rank(),
            },
            release,
            disks: disks.volumes(),
        }
    }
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

pub struct Routine {
    pub vm: Vm,
    pub upkeep: Arc<SharedUpkeep>,
    pub watcher: Watcher,
    pub cpu_watcher: CpuWatcher,
    pub storage_watcher: StorageWatcher,
    pub guest: Link<Vsock>,
    pub cpu_times: Option<cpu::Times>,
    pub status_delivered: bool,
    pub interval: Duration,
    pub next_status: Instant,
    pub next_balloon: Instant,
}

impl Routine {
    pub fn spawn(mut self, stop: Receiver<()>) -> io::Result<JoinHandle<()>> {
        thread::Builder::new()
            .name("routine".into())
            .spawn(move || loop {
                match stop.recv_timeout(SAMPLE_EVERY) {
                    Err(RecvTimeoutError::Timeout) => self.run(Instant::now()),
                    Ok(()) | Err(RecvTimeoutError::Disconnected) => return,
                }
            })
    }

    fn report_conditions(&mut self, memory: Option<Memory>, stalled_pct: f64, now: Instant) {
        let used_pct = memory.as_ref().map_or(0, Memory::used_pct);
        for condition in self.watcher.observe(
            Sample {
                used_pct,
                stalled_pct,
            },
            now,
        ) {
            let Some(memory) = memory else { break };
            if !told(condition, &self.vm.peers) {
                continue;
            }
            let report = Report {
                condition,
                host_total: memory.total,
                host_used: memory.used(),
                host_available: memory.available,
                host_free: memory.free,
                stalled_pct,
                vm_resident: self.vm.qemu.measured_resident(),
                pressure_secs: self.watcher.pressure_for(now).as_secs(),
            };
            match self.guest.send(&Command::Report(report)) {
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
    }

    fn report_cpu(&mut self, now: Instant) {
        let cores = cpu::cores();
        let vm_ticks = host::processor_ticks(self.vm.qemu.pid);
        let (Some(cores), Some(ticks)) = (cores, vm_ticks) else {
            return;
        };
        let sample = CpuSample { taken: now, ticks };
        for condition in self.cpu_watcher.observe(sample, cores) {
            let Some(vm_cores) = self.cpu_watcher.cores_used() else {
                break;
            };
            if !self.vm.peers.runs_session() {
                continue;
            }
            let report = CpuReport {
                vm_cores,
                window_secs: cpu_watch::WINDOW.as_secs(),
            };
            match self.guest.send(&Command::CpuReport(report)) {
                Ok(Reply::Failed(error)) => {
                    log!("the guest could not take the {condition:?} report: {error}")
                }
                Err(error) => {
                    log!("the {condition:?} report did not reach the guest service: {error}")
                }
                Ok(_) => {
                    log!("reported {condition:?} to the guest at {vm_cores:.1} of {cores} cores")
                }
            }
        }
    }

    fn deliver_status(&mut self, memory: Option<Memory>, now: Instant) {
        self.next_status = now + STATUS_EVERY;
        let times = cpu::Times::read();
        let usage = self
            .cpu_times
            .zip(times)
            .and_then(|(earlier, later)| Usage::between(&earlier, &later));
        self.cpu_times = times;
        let disks = self.vm.peers.disks();
        watch_storage(
            &mut self.guest,
            &mut self.storage_watcher,
            &self.vm,
            &disks,
            now,
        );
        let Some(memory) = memory else {
            return;
        };
        let release_state = self.upkeep.with(|upkeep| upkeep.release_state());
        let status = self.vm.status(memory, usage, release_state, &disks);
        let reply = self.guest.send(&Command::Status(Box::new(status)));
        let delivered = matches!(reply, Ok(Reply::Done | Reply::Release(_)));
        if delivered != self.status_delivered {
            self.status_delivered = delivered;
            match &reply {
                Ok(Reply::Failed(error)) => log!("the guest could not take the status: {error}"),
                Err(error) => log!("the status does not reach the guest service: {error}"),
                Ok(_) => log!("the guest service takes the status again"),
            }
        }
        if let Ok(Reply::Release(id)) = reply {
            let resident = self.vm.qemu.resident();
            self.upkeep
                .with(|upkeep| upkeep.take_up_session_release(id, resident));
        }
    }

    fn run(&mut self, now: Instant) {
        let stalled_pct = host::stalled_pct().unwrap_or(0.0);
        let memory = Memory::read();
        self.report_conditions(memory, stalled_pct, now);
        self.report_cpu(now);

        let qemu = &self.vm.qemu;
        let finished = self
            .upkeep
            .with(|upkeep| upkeep.advance_releases(qemu, now));
        if let Some(Finished {
            requester: Requester::Rescue(rescued),
            before,
            after,
        }) = finished
        {
            report_rescue(&mut self.guest, rescued, before - after, now);
        }

        if now >= self.next_status && self.vm.peers.runs_session() {
            self.deliver_status(memory, now);
        }

        let pressure = stalled_pct > 0.0;
        self.upkeep
            .with(|upkeep| upkeep.note_pressure(pressure, now));
        if now >= self.next_balloon {
            self.next_balloon = now + self.interval;
            let qemu = &self.vm.qemu;
            self.upkeep.with(|upkeep| upkeep.trim_balloon(qemu, now));
        }
    }
}
