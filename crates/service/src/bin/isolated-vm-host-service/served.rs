use crate::upkeep::{Qemu, Reclaim, SharedUpkeep};
use isolated_vm_service::cluster::{PeerOp, PeerResult};
use isolated_vm_service::coordinator::STOP_WITHIN;
use isolated_vm_service::link::{Link, Vsock};
use isolated_vm_service::processes::Resident;
use isolated_vm_service::proto::{Command, Reply};
use isolated_vm_service::reclaim::{Reclaimed, Reclaimer};
use isolated_vm_service::vm_requests::ServedVm;
use std::io;
use std::time::Duration;

pub const GUEST_ANSWERS_WITHIN: Duration = Duration::from_secs(2);

const _: () = assert!(
    GUEST_ANSWERS_WITHIN.as_millis() < STOP_WITHIN.as_millis(),
    "a stop the guest answers late must still reach the leader before it gives up"
);

pub struct GuestVm {
    pub qemu: Qemu,
    pub guest: Link<Vsock>,
    pub reclaimer: Reclaimer<Reclaim>,
}

pub enum FollowUp {
    TrimToGuestUse,
    Rescued {
        stopped: Vec<Resident>,
        total_resident: u64,
    },
}

impl FollowUp {
    pub fn carry_out(self, upkeep: &SharedUpkeep, qemu: &Qemu) {
        match self {
            FollowUp::TrimToGuestUse => upkeep.with(|upkeep| upkeep.trim_to_guest_use(qemu)),
            FollowUp::Rescued {
                stopped,
                total_resident,
            } => upkeep.with(|upkeep| upkeep.rescued(qemu, &stopped, total_resident)),
        }
    }
}

fn unreachable_guest(error: &io::Error) -> PeerResult {
    PeerResult::Error(format!("the guest service is unreachable: {error}"))
}

impl GuestVm {
    fn log_finished_reclaims(&mut self) {
        while let Some(Reclaimed { purpose, outcome }) = self.reclaimer.finished() {
            purpose.log(&outcome);
        }
    }

    fn reclaim_for_the_host(&mut self) -> bool {
        let started = self.reclaimer.is_idle();
        if started {
            self.reclaimer.ask(Reclaim::HostShort);
        }
        started
    }

    fn inspect(&mut self) -> PeerResult {
        match self.guest.send(&Command::InspectStoppable) {
            Ok(Reply::Stoppable(largest_job)) => PeerResult::Inspected {
                largest_job,
                vm_resident: self.qemu.resident(),
            },
            Ok(Reply::Failed(error)) => PeerResult::Error(error),
            Ok(other) => {
                PeerResult::Error(format!("the guest answered the inspection with {other:?}"))
            }
            Err(error) => unreachable_guest(&error),
        }
    }

    fn stop_job(&mut self) -> PeerResult {
        match self.guest.send(&Command::StopLargestJob) {
            Ok(Reply::Stopped(stopped)) => PeerResult::Stopped {
                total_resident: stopped.iter().map(|process| process.resident).sum(),
                stopped,
            },
            Ok(Reply::NothingToStop) => PeerResult::Stopped {
                stopped: Vec::new(),
                total_resident: 0,
            },
            Ok(Reply::Failed(error)) => PeerResult::Error(error),
            Ok(other) => PeerResult::Error(format!("the guest answered the stop with {other:?}")),
            Err(error) => unreachable_guest(&error),
        }
    }
}

impl ServedVm for GuestVm {
    type FollowUp = FollowUp;

    fn perform(&mut self, op: PeerOp) -> PeerResult {
        self.log_finished_reclaims();
        match op {
            PeerOp::Inspect => self.inspect(),
            PeerOp::Reclaim => PeerResult::Reclaimed {
                started: self.reclaim_for_the_host(),
            },
            PeerOp::StopJob => self.stop_job(),
        }
    }

    fn follow_up(&self, op: PeerOp, result: &PeerResult) -> Option<FollowUp> {
        match (op, result) {
            (PeerOp::Reclaim, _) => Some(FollowUp::TrimToGuestUse),
            (
                PeerOp::StopJob,
                PeerResult::Stopped {
                    stopped,
                    total_resident,
                },
            ) if !stopped.is_empty() => Some(FollowUp::Rescued {
                stopped: stopped.clone(),
                total_resident: *total_resident,
            }),
            (PeerOp::Inspect | PeerOp::StopJob, _) => None,
        }
    }

    fn longest_stop(&self) -> Duration {
        GUEST_ANSWERS_WITHIN
    }
}
