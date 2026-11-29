use crate::processes::Resident;
use crate::proto::{ReleaseState, Released};
use std::time::{Duration, Instant};

const SETTLE_WITHIN: Duration = Duration::from_secs(30);

const MIB: i64 = 1 << 20;

const REACHED_WITHIN: i64 = 64 * MIB;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rescued {
    pub stopped: Vec<Resident>,
    pub started: Instant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Requester {
    Session(u64),
    Rescue(Rescued),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Settled {
    Returned,
    Finished {
        requester: Requester,
        before: i64,
        after: i64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Returning { target: Option<i64> },
    Dropping,
    Measuring { after: i64 },
    Inflating { target: i64 },
}

struct Pending {
    requester: Requester,
    before: i64,
    stage: Stage,
    deadline: Option<Instant>,
}

#[derive(Default)]
pub struct Releases {
    pending: Option<Pending>,
    last: Option<Released>,
}

impl Releases {
    pub fn state(&self) -> ReleaseState {
        ReleaseState {
            pending: self
                .pending
                .as_ref()
                .and_then(|pending| match pending.requester {
                    Requester::Session(id) => Some(id),
                    Requester::Rescue(_) => None,
                }),
            last: self.last,
        }
    }

    pub fn requester(&self) -> Option<&Requester> {
        self.pending.as_ref().map(|pending| &pending.requester)
    }

    pub fn target(&self) -> Option<i64> {
        match self.stage()? {
            Stage::Returning { target } => target,
            Stage::Inflating { target } => Some(target),
            Stage::Dropping | Stage::Measuring { .. } => None,
        }
    }

    pub fn stage(&self) -> Option<Stage> {
        self.pending.as_ref().map(|pending| pending.stage)
    }

    pub fn take_up(&mut self, id: u64, before: i64) -> bool {
        if self.pending.is_some() {
            return false;
        }
        self.pending = Some(Pending {
            requester: Requester::Session(id),
            before,
            stage: Stage::Dropping,
            deadline: None,
        });
        true
    }

    pub fn rescue(&mut self, stopped: Resident, before: i64, target: Option<i64>, now: Instant) {
        let (rescued, before) = match self.pending.take() {
            Some(Pending {
                requester: Requester::Rescue(mut rescued),
                before: first,
                ..
            }) => {
                rescued.stopped.push(stopped);
                (rescued, first)
            }
            Some(_) | None => (
                Rescued {
                    stopped: vec![stopped],
                    started: now,
                },
                before,
            ),
        };
        self.pending = Some(Pending {
            requester: Requester::Rescue(rescued),
            before,
            stage: Stage::Returning { target },
            deadline: Some(now + SETTLE_WITHIN),
        });
    }

    pub fn dropped(&mut self, after: i64, now: Instant) {
        if let Some(pending) = &mut self.pending {
            if pending.stage == Stage::Dropping {
                pending.stage = Stage::Measuring { after };
                pending.deadline = Some(now + SETTLE_WITHIN);
            }
        }
    }

    pub fn inflate(&mut self, target: i64) {
        if let Some(pending) = &mut self.pending {
            pending.stage = Stage::Inflating { target };
        }
    }

    pub fn finish(&mut self, resident: i64) -> Option<Settled> {
        let pending = self.pending.take()?;
        if let Requester::Session(id) = pending.requester {
            self.last = Some(Released {
                id,
                before: pending.before,
                after: resident,
            });
        }
        Some(Settled::Finished {
            requester: pending.requester,
            before: pending.before,
            after: resident,
        })
    }

    pub fn settle(&mut self, actual: Option<i64>, resident: i64, now: Instant) -> Option<Settled> {
        let pending = self.pending.as_mut()?;
        let reached = match (pending.stage, actual) {
            (
                Stage::Returning {
                    target: Some(target),
                }
                | Stage::Inflating { target },
                Some(actual),
            ) => actual <= target + REACHED_WITHIN,
            (Stage::Returning { target: None }, _) => true,
            _ => false,
        };
        if !reached && pending.deadline.is_none_or(|deadline| now < deadline) {
            return None;
        }
        if let Stage::Returning { .. } = pending.stage {
            pending.stage = Stage::Dropping;
            pending.deadline = None;
            return Some(Settled::Returned);
        }
        self.finish(resident)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: i64 = 1 << 30;

    fn finished(requester: Requester, before: i64, after: i64) -> Option<Settled> {
        Some(Settled::Finished {
            requester,
            before,
            after,
        })
    }

    fn stopped(pid: i32) -> Resident {
        Resident {
            pid,
            binary: None,
            name: Some("cc".into()),
            resident: 1 << 30,
        }
    }

    #[test]
    fn a_finished_release_records_what_qemu_held() {
        let now = Instant::now();
        let mut releases = Releases::default();
        assert!(releases.take_up(7, 10 * GIB));
        assert_eq!(releases.state().pending, Some(7));
        assert_eq!(releases.stage(), Some(Stage::Dropping));
        releases.dropped(100, now);
        assert_eq!(releases.stage(), Some(Stage::Measuring { after: 100 }));
        assert_eq!(
            releases.finish(9 * GIB),
            finished(Requester::Session(7), 10 * GIB, 9 * GIB)
        );
        let state = releases.state();
        assert_eq!(state.pending, None);
        assert_eq!(
            state.last.map(|last| (last.id, last.before, last.after)),
            Some((7, 10 * GIB, 9 * GIB))
        );
    }

    #[test]
    fn a_release_waits_for_the_balloon_to_reach_its_target() {
        let now = Instant::now();
        let mut releases = Releases::default();
        assert!(releases.take_up(7, 10 * GIB));
        releases.dropped(100, now);
        releases.inflate(20 * GIB);
        let early = releases.settle(Some(24 * GIB), 9 * GIB, now + Duration::from_secs(1));
        assert_eq!(early, None);
        let reached = releases.settle(Some(20 * GIB), 6 * GIB, now + Duration::from_secs(2));
        assert_eq!(reached, finished(Requester::Session(7), 10 * GIB, 6 * GIB));
    }

    #[test]
    fn a_release_still_measuring_ends_when_the_time_is_up() {
        let now = Instant::now();
        let mut releases = Releases::default();
        assert!(releases.take_up(7, 10 * GIB));
        releases.dropped(100, now);
        let before_the_deadline = releases.settle(
            Some(10 * GIB),
            10 * GIB,
            now + SETTLE_WITHIN - Duration::from_secs(1),
        );
        assert_eq!(before_the_deadline, None);
        let at_the_deadline = releases.settle(Some(10 * GIB), 10 * GIB, now + SETTLE_WITHIN);
        assert_eq!(
            at_the_deadline,
            finished(Requester::Session(7), 10 * GIB, 10 * GIB)
        );
    }

    #[test]
    fn a_balloon_that_stops_short_settles_when_the_time_is_up() {
        let now = Instant::now();
        let mut releases = Releases::default();
        assert!(releases.take_up(7, 10 * GIB));
        releases.dropped(100, now);
        releases.inflate(20 * GIB);
        let settled = releases.settle(Some(24 * GIB), 8 * GIB, now + SETTLE_WITHIN);
        assert_eq!(settled, finished(Requester::Session(7), 10 * GIB, 8 * GIB));
        assert_eq!(releases.state().last.map(|last| last.after), Some(8 * GIB));
    }

    #[test]
    fn a_release_stays_pending_while_the_guest_drops_its_caches() {
        let now = Instant::now();
        let mut releases = Releases::default();
        assert!(releases.take_up(7, 10 * GIB));
        let settled = releases.settle(None, 10 * GIB, now + SETTLE_WITHIN * 10);
        assert_eq!(settled, None);
        assert_eq!(releases.stage(), Some(Stage::Dropping));
        assert!(!releases.state().is_new(7));
    }

    #[test]
    fn a_rescue_returns_the_stopped_memory_before_it_drops_the_caches() {
        let now = Instant::now();
        let mut releases = Releases::default();
        releases.rescue(stopped(42), 20 * GIB, Some(30 * GIB), now);
        let inflating = releases.settle(Some(31 * GIB), 19 * GIB, now + Duration::from_secs(1));
        assert_eq!(inflating, None);
        let returned = releases.settle(Some(30 * GIB), 18 * GIB, now + Duration::from_secs(2));
        assert_eq!(returned, Some(Settled::Returned));
        assert_eq!(releases.stage(), Some(Stage::Dropping));
        releases.dropped(100, now + Duration::from_secs(3));
        releases.inflate(29 * GIB);
        let rescued = Rescued {
            stopped: vec![stopped(42)],
            started: now,
        };
        assert_eq!(
            releases.settle(Some(29 * GIB), 17 * GIB, now + Duration::from_secs(4)),
            finished(Requester::Rescue(rescued), 20 * GIB, 17 * GIB)
        );
    }

    #[test]
    fn a_rescue_without_an_inflation_goes_straight_to_the_cache_drop() {
        let now = Instant::now();
        let mut releases = Releases::default();
        releases.rescue(stopped(42), 20 * GIB, None, now);
        assert_eq!(
            releases.settle(None, 20 * GIB, now),
            Some(Settled::Returned)
        );
    }

    #[test]
    fn a_second_stop_starts_the_rescue_over_and_joins_its_report() {
        let now = Instant::now();
        let later = now + Duration::from_secs(5);
        let mut releases = Releases::default();
        releases.rescue(stopped(42), 20 * GIB, Some(30 * GIB), now);
        let _returned = releases.settle(Some(30 * GIB), 18 * GIB, now);
        releases.rescue(stopped(43), 19 * GIB, Some(29 * GIB), later);
        assert_eq!(
            releases.stage(),
            Some(Stage::Returning {
                target: Some(29 * GIB)
            })
        );
        let rescued = Rescued {
            stopped: vec![stopped(42), stopped(43)],
            started: now,
        };
        assert_eq!(
            releases.finish(16 * GIB),
            finished(Requester::Rescue(rescued), 20 * GIB, 16 * GIB)
        );
    }

    #[test]
    fn a_rescue_replaces_the_sessions_release_which_is_taken_up_again_after_it() {
        let now = Instant::now();
        let mut releases = Releases::default();
        assert!(releases.take_up(7, 10 * GIB));
        releases.rescue(stopped(42), 10 * GIB, Some(30 * GIB), now);
        let state = releases.state();
        assert_eq!(state.pending, None);
        assert!(state.is_new(7));
        assert!(!releases.take_up(7, 10 * GIB));
        let _finished = releases.finish(6 * GIB);
        assert!(releases.state().last.is_none());
        assert!(releases.take_up(7, 6 * GIB));
    }
}
