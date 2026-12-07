use crate::cluster::Inspection;
use crate::processes::JobSummary;
use std::cmp::Reverse;
use std::collections::HashMap;
use std::time::{Duration, Instant};

const RECHECK_EVERY: Duration = Duration::from_millis(500);

const REST_AFTER_REFUSAL: Duration = Duration::from_secs(2);

const ASSUMED_LEAD: Duration = Duration::from_secs(3);

const SHORTEST_LEAD: Duration = Duration::from_secs(1);

const LONGEST_LEAD: Duration = Duration::from_secs(6);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub vm_id: String,
    pub job: JobSummary,
}

pub fn heaviest_job(inspections: &[Inspection]) -> Option<Target> {
    inspections
        .iter()
        .filter_map(|inspection| {
            let job = inspection.outcome.as_ref().ok()?.largest_job.as_ref()?;
            Some((inspection.vm_id.as_str(), job))
        })
        .max_by_key(|(vm_id, job)| (job.total_resident, Reverse(*vm_id)))
        .map(|(vm_id, job)| Target {
            vm_id: vm_id.to_owned(),
            job: job.clone(),
        })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Returned {
    pub before: u64,
    pub after: u64,
    pub took: Duration,
    pub lasted: Duration,
}

struct InFlight {
    started: Instant,
    before: u64,
    highest: u64,
    last_rise: Option<Instant>,
}

#[derive(Default)]
pub struct Rescues {
    timed: Option<Duration>,
    in_flight: Option<InFlight>,
    next_check: Option<Instant>,
    resting: HashMap<String, Instant>,
}

impl Rescues {
    pub fn lead(&self) -> Duration {
        self.timed
            .unwrap_or(ASSUMED_LEAD)
            .clamp(SHORTEST_LEAD, LONGEST_LEAD)
    }

    pub fn may_check(&self, now: Instant) -> bool {
        self.next_check.is_none_or(|at| now >= at)
    }

    pub fn checked(&mut self, now: Instant) {
        self.next_check = Some(now + RECHECK_EVERY);
    }

    pub fn rest(&mut self, vm_id: &str, now: Instant) {
        self.resting
            .insert(vm_id.to_owned(), now + REST_AFTER_REFUSAL);
    }

    pub fn choose(&mut self, inspections: &[Inspection], now: Instant) -> Option<Target> {
        self.resting.retain(|_, until| now < *until);
        let mut eligible = Vec::new();
        for inspection in inspections {
            if self.resting.contains_key(&inspection.vm_id) {
                continue;
            }
            let has_a_job = inspection
                .outcome
                .as_ref()
                .is_ok_and(|inspected| inspected.largest_job.is_some());
            if has_a_job {
                eligible.push(inspection.clone());
            } else {
                self.rest(&inspection.vm_id, now);
            }
        }
        heaviest_job(&eligible)
    }

    pub fn began(&mut self, available: u64, now: Instant) {
        if let Some(earlier) = self.in_flight.take() {
            self.time(&earlier, available);
        }
        self.in_flight = Some(InFlight {
            started: now,
            before: available,
            highest: available,
            last_rise: None,
        });
    }

    pub fn observe(&mut self, available: u64, now: Instant) {
        if let Some(in_flight) = self
            .in_flight
            .as_mut()
            .filter(|in_flight| available > in_flight.highest)
        {
            in_flight.highest = available;
            in_flight.last_rise = Some(now);
        }
    }

    pub fn finished(&mut self, available: u64, now: Instant) -> Option<Returned> {
        let in_flight = self.in_flight.take()?;
        self.time(&in_flight, available);
        Some(Returned {
            before: in_flight.before,
            after: available,
            took: in_flight
                .last_rise
                .unwrap_or(now)
                .duration_since(in_flight.started),
            lasted: now.duration_since(in_flight.started),
        })
    }

    fn time(&mut self, in_flight: &InFlight, available: u64) {
        if let Some(last_rise) = in_flight.last_rise.filter(|_| available > in_flight.before) {
            self.timed = Some(last_rise.duration_since(in_flight.started));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cluster::{CallFailure, Inspected};
    use crate::processes::Resident;

    const SECOND: Duration = Duration::from_secs(1);
    const GIB: u64 = 1 << 30;

    fn inspection(vm_id: &str, total_resident: Option<u64>) -> Inspection {
        Inspection {
            vm_id: vm_id.into(),
            outcome: Ok(Inspected {
                largest_job: total_resident.map(|total_resident| JobSummary {
                    total_resident,
                    process_count: 1,
                    largest: Resident {
                        pid: 7,
                        binary: None,
                        name: None,
                        resident: total_resident,
                    },
                }),
                vm_resident: 0,
            }),
        }
    }

    fn failed(vm_id: &str) -> Inspection {
        Inspection {
            vm_id: vm_id.into(),
            outcome: Err(CallFailure::TimedOut),
        }
    }

    fn chosen(target: Option<Target>) -> Option<String> {
        target.map(|target| target.vm_id)
    }

    #[test]
    fn the_vm_with_the_heaviest_job_is_chosen_and_a_tie_goes_to_the_lower_id() {
        let inspections = [
            inspection("c", Some(3 * GIB)),
            inspection("b", Some(3 * GIB)),
            inspection("a", Some(GIB)),
            failed("d"),
        ];
        assert_eq!(chosen(heaviest_job(&inspections)), Some("b".into()));
    }

    #[test]
    fn a_vm_that_failed_or_had_nothing_to_stop_rests_while_the_next_is_chosen() {
        let start = Instant::now();
        let mut rescues = Rescues::default();
        let first = [
            failed("a"),
            inspection("b", None),
            inspection("c", Some(GIB)),
        ];
        assert_eq!(chosen(rescues.choose(&first, start)), Some("c".into()));
        let healed = [
            inspection("a", Some(9 * GIB)),
            inspection("b", Some(8 * GIB)),
            inspection("c", Some(GIB)),
        ];
        assert_eq!(
            chosen(rescues.choose(&healed, start + SECOND)),
            Some("c".into())
        );
        assert_eq!(
            chosen(rescues.choose(&healed, start + 2 * SECOND)),
            Some("a".into())
        );
    }

    #[test]
    fn a_refused_stop_rests_its_vm() {
        let start = Instant::now();
        let mut rescues = Rescues::default();
        rescues.rest("a", start);
        let both = [inspection("a", Some(9 * GIB)), inspection("b", Some(GIB))];
        assert_eq!(chosen(rescues.choose(&both, start)), Some("b".into()));
    }

    #[test]
    fn the_next_check_comes_half_a_second_after_the_last() {
        let start = Instant::now();
        let mut rescues = Rescues::default();
        assert!(rescues.may_check(start));
        rescues.checked(start);
        assert!(!rescues.may_check(start + Duration::from_millis(499)));
        assert!(rescues.may_check(start + Duration::from_millis(500)));
    }

    #[test]
    fn a_rescue_is_timed_from_the_stop_to_the_last_rise_of_available_memory() {
        let start = Instant::now();
        let mut rescues = Rescues::default();
        rescues.began(2 * GIB, start);
        rescues.observe(5 * GIB, start + SECOND);
        rescues.observe(6 * GIB, start + 2 * SECOND);
        rescues.observe(5 * GIB, start + 3 * SECOND);
        assert_eq!(
            rescues.finished(5 * GIB, start + 4 * SECOND),
            Some(Returned {
                before: 2 * GIB,
                after: 5 * GIB,
                took: 2 * SECOND,
                lasted: 4 * SECOND,
            })
        );
        assert_eq!(rescues.lead(), 2 * SECOND);
    }

    #[test]
    fn the_lead_starts_at_three_seconds_and_stays_within_one_to_six() {
        let start = Instant::now();
        let mut rescues = Rescues::default();
        assert_eq!(rescues.lead(), 3 * SECOND);
        rescues.began(GIB, start);
        rescues.observe(2 * GIB, start + Duration::from_millis(100));
        assert!(rescues.finished(2 * GIB, start + SECOND).is_some());
        assert_eq!(rescues.lead(), SECOND);
        rescues.began(GIB, start);
        rescues.observe(2 * GIB, start + 9 * SECOND);
        assert!(rescues.finished(2 * GIB, start + 10 * SECOND).is_some());
        assert_eq!(rescues.lead(), 6 * SECOND);
    }

    #[test]
    fn a_rescue_after_which_memory_never_came_back_times_nothing() {
        let start = Instant::now();
        let mut rescues = Rescues::default();
        rescues.began(2 * GIB, start);
        rescues.observe(GIB, start + SECOND);
        let returned = rescues.finished(GIB, start + 2 * SECOND);
        assert_eq!(returned.map(|returned| returned.took), Some(2 * SECOND));
        assert_eq!(rescues.lead(), 3 * SECOND);
    }

    #[test]
    fn a_second_stop_times_the_first_by_what_came_back_until_then() {
        let start = Instant::now();
        let mut rescues = Rescues::default();
        rescues.began(GIB, start);
        rescues.observe(2 * GIB, start + 2 * SECOND);
        rescues.began(2 * GIB, start + 3 * SECOND);
        assert_eq!(rescues.lead(), 2 * SECOND);
    }

    #[test]
    fn nothing_is_returned_without_a_rescue() {
        let mut rescues = Rescues::default();
        assert_eq!(rescues.finished(GIB, Instant::now()), None);
    }
}
