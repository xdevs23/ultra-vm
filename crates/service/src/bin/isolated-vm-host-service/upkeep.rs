use isolated_vm_service::balloon::{Balloon, Release};
use isolated_vm_service::host;
use isolated_vm_service::log;
use isolated_vm_service::processes::Resident;
use isolated_vm_service::proto::{ReleaseState, Reply};
use isolated_vm_service::reclaim::{Reclaimed, Reclaimer};
use isolated_vm_service::release::{Finished, Releases, Requester, Stage};
use std::io;
use std::sync::{Mutex, PoisonError};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

pub enum Reclaim {
    HostShort,
    SessionRelease,
    RescueRelease,
}

impl Reclaim {
    pub fn log(&self, outcome: &io::Result<Reply>) {
        match (self, outcome) {
            (Reclaim::HostShort, Ok(Reply::Failed(error))) => log!("host short of memory; the guest could not reclaim: {error}"),
            (Reclaim::HostShort, Err(error)) => log!("host short of memory; the guest service is unreachable: {error}"),
            (Reclaim::HostShort, Ok(_)) => log!("host short of memory; the guest dropped its caches and compacted memory"),
            (Reclaim::SessionRelease, Ok(Reply::Failed(error))) => log!("the session asked to release memory; the guest could not reclaim: {error}"),
            (Reclaim::SessionRelease, Err(error)) => log!("the session asked to release memory; the guest service is unreachable: {error}"),
            (Reclaim::SessionRelease, Ok(_)) => log!("the session asked to release memory; the guest dropped its caches and compacted memory"),
            (Reclaim::RescueRelease, Ok(Reply::Failed(error))) => log!("a job was stopped for the host; the guest could not reclaim: {error}"),
            (Reclaim::RescueRelease, Err(error)) => log!("a job was stopped for the host; the guest service is unreachable: {error}"),
            (Reclaim::RescueRelease, Ok(_)) => log!("a job was stopped for the host; the guest dropped its caches and compacted memory"),
        }
    }
}

pub struct Qemu {
    pub control: String,
    pub pid: u32,
}

impl Qemu {
    pub fn measured_resident(&self) -> Option<i64> {
        host::resident_bytes(self.pid)
    }

    pub fn resident(&self) -> i64 {
        self.measured_resident().unwrap_or(0)
    }
}

pub struct Upkeep {
    pub balloon: Option<Balloon>,
    pub releases: Releases,
    pub reclaimer: Reclaimer<Reclaim>,
}

impl Upkeep {
    pub fn trim_to_guest_use(&mut self, qemu: &Qemu) {
        if let Some(balloon) = self.balloon.as_mut() {
            if let Some(mut qmp) = balloon.monitor(&qemu.control) {
                balloon.trim_to_guest_use(&mut qmp);
            }
        }
    }

    pub fn rescued(&mut self, qemu: &Qemu, stopped: &[Resident], total_resident: u64) {
        let before = qemu.resident();
        let target = i64::try_from(total_resident).ok().and_then(|amount| {
            let balloon = self.balloon.as_mut()?;
            let mut qmp = balloon.monitor(&qemu.control)?;
            balloon.give_back(&mut qmp, amount, self.releases.target())
        });
        self.releases
            .rescue(stopped.to_vec(), before, target, Instant::now());
        self.reclaimer.ask(Reclaim::RescueRelease);
    }

    pub fn take_up_session_release(&mut self, id: u64, resident: i64) {
        if self.releases.state().is_new(id) && self.releases.take_up(id, resident) {
            self.reclaimer.ask(Reclaim::SessionRelease);
        }
    }

    pub fn release_state(&self) -> (Option<i64>, ReleaseState) {
        (
            self.balloon.as_ref().and_then(Balloon::ballooned),
            self.releases.state(),
        )
    }

    pub fn advance_releases(&mut self, qemu: &Qemu, now: Instant) -> Option<Finished> {
        while let Some(Reclaimed { purpose, outcome }) = self.reclaimer.finished() {
            purpose.log(&outcome);
            let asked_for_this_release = matches!(
                (&purpose, self.releases.requester()),
                (Reclaim::SessionRelease, Some(Requester::Session(_)))
                    | (Reclaim::RescueRelease, Some(Requester::Rescue(_)))
            );
            if asked_for_this_release {
                let dropped = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |since| since.as_secs());
                self.releases
                    .dropped(i64::try_from(dropped).unwrap_or(i64::MAX), now);
            }
        }
        let measuring_or_inflating = matches!(
            self.releases.stage(),
            Some(Stage::Measuring { .. } | Stage::Inflating { .. })
        );
        if !measuring_or_inflating {
            return None;
        }
        let Some(balloon) = self.balloon.as_mut() else {
            return self.releases.finish(qemu.resident());
        };
        let Some(mut qmp) = balloon.monitor(&qemu.control) else {
            return self.releases.settle(None, qemu.resident(), now);
        };
        if let (Some(Stage::Measuring { after }), Some(requester)) =
            (self.releases.stage(), self.releases.requester())
        {
            match balloon.release(&mut qmp, after, requester) {
                Release::Stale => {}
                Release::Nothing => return self.releases.finish(qemu.resident()),
                Release::Target(target) => self.releases.inflate(target),
            }
        }
        let actual = balloon.actual(&mut qmp);
        self.releases.settle(actual, qemu.resident(), now)
    }

    pub fn note_pressure(&mut self, pressure: bool, now: Instant) {
        if let Some(balloon) = self.balloon.as_mut() {
            balloon.note_pressure(pressure, now);
        }
    }

    pub fn trim_balloon(&mut self, qemu: &Qemu, now: Instant) {
        let Some(balloon) = self.balloon.as_mut() else {
            return;
        };
        if let Some(mut qmp) = balloon.monitor(&qemu.control) {
            balloon.tick(&mut qmp, now);
        }
    }
}

pub struct SharedUpkeep {
    upkeep: Mutex<Upkeep>,
}

impl SharedUpkeep {
    pub fn new(upkeep: Upkeep) -> Self {
        SharedUpkeep {
            upkeep: Mutex::new(upkeep),
        }
    }

    pub fn with<R>(&self, work: impl FnOnce(&mut Upkeep) -> R) -> R {
        work(&mut self.upkeep.lock().unwrap_or_else(PoisonError::into_inner))
    }
}
