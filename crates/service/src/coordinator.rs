use crate::cluster::{Answer, Asked, CallFailure, Cluster, Inspection, PeerOp, PeerResult};
use crate::forecast::{Decision, Forecast, HostSample, KillReason, Outlook, ReclaimReason};
use crate::log;
use crate::rescue::{Rescues, Target};
use std::time::{Duration, Instant};

const INSPECT_WITHIN: Duration = Duration::from_millis(500);

const RECLAIM_WITHIN: Duration = Duration::from_millis(200);

pub const STOP_WITHIN: Duration = Duration::from_secs(3);

const RECLAIM_COOLDOWN: Duration = Duration::from_secs(10);

const RECLAIM_AGAIN_AFTER_A_FALL_PCT: u64 = 2;

const MIB: u64 = 1 << 20;

pub trait OwnVm {
    fn perform(&mut self, op: PeerOp, within: Duration) -> Result<PeerResult, CallFailure>;
}

#[derive(Clone, Copy)]
pub enum Reach<'a> {
    ThisVm { vm_id: &'a str },
    Cluster(&'a Cluster),
}

impl Reach<'_> {
    fn vm_id(&self) -> &str {
        match self {
            Reach::ThisVm { vm_id } => vm_id,
            Reach::Cluster(cluster) => cluster.vm_id(),
        }
    }

    fn ask_the_others(&self, op: PeerOp, within: Duration) -> Option<Asked> {
        match self {
            Reach::ThisVm { .. } => None,
            Reach::Cluster(cluster) => Some(cluster.ask_all(op, within)),
        }
    }

    fn stop_job_of_another(&self, vm_id: &str) -> Answer {
        match self {
            Reach::Cluster(cluster) => cluster.stop_job(vm_id, STOP_WITHIN),
            Reach::ThisVm { .. } => Answer {
                vm_id: vm_id.to_owned(),
                outcome: Err(CallFailure::Gone),
            },
        }
    }
}

fn answers_of(asked: Option<Asked>) -> Vec<Answer> {
    asked.map_or_else(Vec::new, Asked::collect)
}

struct LastReclaim {
    at: Instant,
    available: u64,
}

#[derive(Default)]
pub struct Coordinator {
    forecast: Forecast,
    rescues: Rescues,
    last_reclaim: Option<LastReclaim>,
    found_nothing: bool,
}

impl Coordinator {
    pub fn observe(&mut self, sample: HostSample, now: Instant, sample_every: Duration) -> Outlook {
        self.rescues.observe(sample.available, now);
        self.forecast
            .observe(sample, now, self.rescues.lead(), sample_every)
    }

    pub fn act(&mut self, outlook: &Outlook, now: Instant, reach: Reach<'_>, own: &mut impl OwnVm) {
        let sample = outlook.sample;
        match outlook.decision {
            Decision::Kill(reason) => self.stop_heaviest_job(reason, sample, now, reach, own),
            Decision::Reclaim(reason) => {
                self.finish_rescue(sample, now);
                self.reclaim(reason, sample, now, reach, own);
            }
            Decision::Calm => {
                self.finish_rescue(sample, now);
                if sample.is_clear_of_reclaim() {
                    self.last_reclaim = None;
                }
            }
        }
    }

    fn finish_rescue(&mut self, sample: HostSample, now: Instant) {
        self.found_nothing = false;
        if let Some(returned) = self.rescues.finished(sample.available, now) {
            log!(
                "the rescue is over: host memory available went from {} MiB to {} MiB, rising for {:.1} s of {:.1} s",
                returned.before / MIB,
                returned.after / MIB,
                returned.took.as_secs_f64(),
                returned.lasted.as_secs_f64()
            );
        }
    }

    fn inspect_every_vm(reach: Reach<'_>, own: &mut impl OwnVm) -> Vec<Inspection> {
        let asked = reach.ask_the_others(PeerOp::Inspect, INSPECT_WITHIN);
        let mine = Inspection::from(Answer {
            vm_id: reach.vm_id().to_owned(),
            outcome: own.perform(PeerOp::Inspect, INSPECT_WITHIN),
        });
        let mut inspections: Vec<Inspection> = answers_of(asked)
            .into_iter()
            .map(Inspection::from)
            .collect();
        inspections.push(mine);
        inspections
    }

    fn stop_heaviest_job(
        &mut self,
        reason: KillReason,
        sample: HostSample,
        now: Instant,
        reach: Reach<'_>,
        own: &mut impl OwnVm,
    ) {
        if !self.rescues.may_check(now) {
            return;
        }
        self.rescues.checked(now);
        let inspections = Self::inspect_every_vm(reach, own);
        for inspection in &inspections {
            if let Err(failure) = &inspection.outcome {
                log!(
                    "{reason}; {} cannot say what it may stop: {failure}",
                    inspection.vm_id
                );
            }
        }
        let Some(Target { vm_id, job }) = self.rescues.choose(&inspections, now) else {
            if !self.found_nothing {
                self.found_nothing = true;
                log!("{reason}; no VM has a job it may stop");
            }
            return;
        };
        self.found_nothing = false;
        let outcome = if vm_id == reach.vm_id() {
            own.perform(PeerOp::StopJob, STOP_WITHIN)
        } else {
            reach.stop_job_of_another(&vm_id).outcome
        };
        match outcome {
            Ok(PeerResult::Stopped {
                stopped,
                total_resident,
            }) if !stopped.is_empty() => {
                log!(
                    "{reason}; {vm_id} stopped {} processes holding {} MiB, the largest {} (its heaviest job held {} MiB when inspected)",
                    stopped.len(),
                    total_resident / MIB,
                    job.largest,
                    job.total_resident / MIB
                );
                self.rescues.began(sample.available, now);
                self.forecast.reset_slope();
            }
            Ok(PeerResult::Stopped { .. }) => {
                log!("{reason}; {vm_id} had no job left to stop");
                self.rescues.rest(&vm_id, now);
            }
            Ok(other) => {
                log!("{reason}; {vm_id} answered the stop with {other:?}");
                self.rescues.rest(&vm_id, now);
            }
            Err(CallFailure::TimedOut) => {
                log!("{reason}; {vm_id} did not answer the stop in time, so it may have stopped a job and the fall so far is no slope to act on");
                self.rescues.rest(&vm_id, now);
                self.forecast.reset_slope();
            }
            Err(failure) => {
                log!("{reason}; {vm_id} did not stop its heaviest job: {failure}");
                self.rescues.rest(&vm_id, now);
            }
        }
    }

    fn reclaim_is_due(&self, sample: HostSample, now: Instant) -> bool {
        self.last_reclaim.as_ref().is_none_or(|last| {
            let fell = last.available.saturating_sub(sample.available);
            now >= last.at + RECLAIM_COOLDOWN
                || u128::from(fell) * 100
                    >= u128::from(sample.total) * u128::from(RECLAIM_AGAIN_AFTER_A_FALL_PCT)
        })
    }

    fn reclaim(
        &mut self,
        reason: ReclaimReason,
        sample: HostSample,
        now: Instant,
        reach: Reach<'_>,
        own: &mut impl OwnVm,
    ) {
        if !self.reclaim_is_due(sample, now) {
            return;
        }
        self.last_reclaim = Some(LastReclaim {
            at: now,
            available: sample.available,
        });
        let asked = reach.ask_the_others(PeerOp::Reclaim, RECLAIM_WITHIN);
        let mine = Answer {
            vm_id: reach.vm_id().to_owned(),
            outcome: own.perform(PeerOp::Reclaim, RECLAIM_WITHIN),
        };
        let mut answers = answers_of(asked);
        answers.push(mine);
        let started = answers
            .iter()
            .filter(|answer| answer.outcome == Ok(PeerResult::Reclaimed { started: true }))
            .count();
        log!(
            "{reason}; asked {} VMs to reclaim memory, {started} started",
            answers.len()
        );
        for answer in answers {
            match answer.outcome {
                Ok(PeerResult::Reclaimed { .. }) => {}
                Ok(other) => log!("{} answered the reclaim with {other:?}", answer.vm_id),
                Err(failure) => log!("{} did not reclaim: {failure}", answer.vm_id),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forecast::Decision;
    use crate::processes::{JobSummary, Resident};

    const GIB: u64 = 1 << 30;

    fn job() -> JobSummary {
        JobSummary {
            total_resident: 3 * GIB,
            process_count: 1,
            largest: Resident {
                pid: 7,
                binary: None,
                name: Some("cc".into()),
                resident: 3 * GIB,
            },
        }
    }

    #[derive(Default)]
    struct ThisVm {
        performed: Vec<(PeerOp, Duration)>,
        stops_unanswered: bool,
    }

    impl OwnVm for ThisVm {
        fn perform(&mut self, op: PeerOp, within: Duration) -> Result<PeerResult, CallFailure> {
            self.performed.push((op, within));
            if op == PeerOp::StopJob && self.stops_unanswered {
                return Err(CallFailure::TimedOut);
            }
            Ok(match op {
                PeerOp::Inspect => PeerResult::Inspected {
                    largest_job: Some(job()),
                    vm_resident: 0,
                },
                PeerOp::Reclaim => PeerResult::Reclaimed { started: true },
                PeerOp::StopJob => PeerResult::Stopped {
                    stopped: vec![job().largest],
                    total_resident: job().total_resident,
                },
            })
        }
    }

    struct Alone {
        coordinator: Coordinator,
        own: ThisVm,
        started: Instant,
        total: u64,
    }

    impl Alone {
        fn new(total: u64) -> Self {
            Alone {
                coordinator: Coordinator::default(),
                own: ThisVm::default(),
                started: Instant::now(),
                total,
            }
        }

        fn sample(&mut self, millis: u64, available: u64, every: Duration) -> Decision {
            self.sample_under(millis, available, false, every)
        }

        fn sample_under(
            &mut self,
            millis: u64,
            available: u64,
            pressure: bool,
            every: Duration,
        ) -> Decision {
            let now = self.started + Duration::from_millis(millis);
            let sample = HostSample {
                available,
                total: self.total,
                pressure,
            };
            let outlook = self.coordinator.observe(sample, now, every);
            self.coordinator
                .act(&outlook, now, Reach::ThisVm { vm_id: "a" }, &mut self.own);
            outlook.decision
        }

        fn count(&self, op: PeerOp) -> usize {
            self.own
                .performed
                .iter()
                .filter(|&&(done, _)| done == op)
                .count()
        }
    }

    const EVERY_200_MS: Duration = Duration::from_millis(200);

    #[test]
    fn memory_hovering_around_the_reclaim_line_is_reclaimed_once_per_cooldown() {
        let mut alone = Alone::new(1000 * GIB);
        for step in 0..50 {
            let available = if step % 2 == 0 { 149 * GIB } else { 151 * GIB };
            alone.sample(step * 200, available, EVERY_200_MS);
        }
        assert_eq!(alone.count(PeerOp::Reclaim), 1);
        alone.sample(10_000, 149 * GIB, EVERY_200_MS);
        assert_eq!(alone.count(PeerOp::Reclaim), 2);
    }

    #[test]
    fn memory_that_came_back_well_above_the_reclaim_line_is_reclaimed_at_once_when_it_falls_again()
    {
        let mut alone = Alone::new(1000 * GIB);
        alone.sample(0, 149 * GIB, EVERY_200_MS);
        alone.sample(1000, 281 * GIB, EVERY_200_MS);
        alone.sample(2000, 149 * GIB, EVERY_200_MS);
        assert_eq!(alone.count(PeerOp::Reclaim), 2);
    }

    #[test]
    fn pressure_that_comes_and_goes_between_the_reclaim_lines_is_reclaimed_once_per_cooldown() {
        let mut alone = Alone::new(1000 * GIB);
        let every = Duration::from_millis(500);
        let decisions: Vec<Decision> = (0..20)
            .map(|step| alone.sample_under(step * 500, 200 * GIB, step % 2 == 0, every))
            .collect();
        assert!(decisions.contains(&Decision::Calm), "{decisions:?}");
        assert_eq!(alone.count(PeerOp::Reclaim), 1);
        alone.sample_under(10_000, 200 * GIB, true, every);
        assert_eq!(alone.count(PeerOp::Reclaim), 2);
    }

    #[test]
    fn a_crash_that_one_kill_stopped_kills_no_second_job() {
        let mut alone = Alone::new(64 * GIB);
        let every = Duration::from_millis(150);
        for step in 0..4 {
            let millis = step * 150;
            alone.sample(millis, 13 * GIB - 4 * GIB * millis / 1000, every);
        }
        assert_eq!(alone.count(PeerOp::StopJob), 1);
        for step in 4..30 {
            alone.sample(step * 150, 19 * GIB / 2, every);
        }
        assert_eq!(alone.count(PeerOp::StopJob), 1);
    }

    #[test]
    fn a_stop_that_was_not_answered_in_time_kills_nothing_more_once_memory_holds_still() {
        let mut alone = Alone::new(64 * GIB);
        alone.own.stops_unanswered = true;
        let every = Duration::from_millis(150);
        for step in 0..4 {
            let millis = step * 150;
            alone.sample(millis, 13 * GIB - 4 * GIB * millis / 1000, every);
        }
        assert_eq!(alone.count(PeerOp::StopJob), 1);
        let plateau = 19 * GIB / 2;
        assert!(plateau * 100 > 64 * GIB * 4);
        let decisions: Vec<Decision> = (4..30)
            .map(|step| alone.sample(step * 150, plateau, every))
            .collect();
        assert!(
            decisions
                .iter()
                .all(|decision| !matches!(decision, Decision::Kill(_))),
            "{decisions:?}"
        );
        assert_eq!(alone.count(PeerOp::Inspect), 1);
    }
}
