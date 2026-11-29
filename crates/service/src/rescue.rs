use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Returned {
    pub before: i64,
    pub after: i64,
    pub took: Duration,
    pub lasted: Duration,
}

struct InFlight {
    started: Instant,
    before: i64,
    lowest: i64,
    last_fall: Option<Instant>,
}

pub struct Rescues {
    assumed: Duration,
    timed: Option<Duration>,
    in_flight: Option<InFlight>,
    resume_at: Option<Instant>,
}

impl Rescues {
    pub fn new(assumed: Duration) -> Self {
        Rescues {
            assumed,
            timed: None,
            in_flight: None,
            resume_at: None,
        }
    }

    pub fn lead(&self) -> Duration {
        self.timed.unwrap_or(self.assumed)
    }

    pub fn is_idle(&self, now: Instant) -> bool {
        self.resume_at.is_none_or(|at| now >= at)
    }

    pub fn began(&mut self, before: i64, now: Instant) {
        self.in_flight = Some(InFlight {
            started: now,
            before,
            lowest: before,
            last_fall: None,
        });
        self.resume_at = Some(now + self.lead());
    }

    pub fn refused(&mut self, now: Instant) {
        self.resume_at = Some(now + self.lead());
    }

    pub fn observe(&mut self, resident: i64, now: Instant) {
        if let Some(in_flight) = self
            .in_flight
            .as_mut()
            .filter(|in_flight| resident < in_flight.lowest)
        {
            in_flight.lowest = resident;
            in_flight.last_fall = Some(now);
        }
    }

    pub fn finished(&mut self, after: i64, now: Instant) -> Option<Returned> {
        let InFlight {
            started,
            before,
            last_fall,
            ..
        } = self.in_flight.take()?;
        let took = last_fall.unwrap_or(now).duration_since(started);
        if last_fall.is_some() && after < before {
            self.timed = Some(took);
        }
        Some(Returned {
            before,
            after,
            took,
            lasted: now.duration_since(started),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: Duration = Duration::from_secs(1);
    const GIB: i64 = 1 << 30;

    #[test]
    fn the_next_stop_waits_one_lead_while_the_last_rescue_returns_its_memory() {
        let start = Instant::now();
        let mut rescues = Rescues::new(6 * SECOND);
        rescues.began(20 * GIB, start);
        assert!(!rescues.is_idle(start + 5 * SECOND));
        assert!(rescues.is_idle(start + 6 * SECOND));
    }

    #[test]
    fn a_rescue_that_brought_nothing_back_leaves_the_lead_as_it_was() {
        let start = Instant::now();
        let mut rescues = Rescues::new(6 * SECOND);
        rescues.began(20 * GIB, start);
        let _returned = rescues.finished(21 * GIB, start + 136 * SECOND);
        assert_eq!(rescues.lead(), 6 * SECOND);
    }

    #[test]
    fn a_rescue_is_timed_from_the_stop_to_the_last_fall_before_its_release_ends() {
        let start = Instant::now();
        let mut rescues = Rescues::new(6 * SECOND);
        rescues.began(20 * GIB, start);
        rescues.observe(18 * GIB, start + 2 * SECOND);
        rescues.observe(17 * GIB, start + 5 * SECOND);
        rescues.observe(17 * GIB, start + 7 * SECOND);
        rescues.observe(18 * GIB, start + 8 * SECOND);
        assert_eq!(
            rescues.finished(17 * GIB, start + 9 * SECOND),
            Some(Returned {
                before: 20 * GIB,
                after: 17 * GIB,
                took: 5 * SECOND,
                lasted: 9 * SECOND,
            })
        );
        assert!(rescues.is_idle(start + 9 * SECOND));
        assert_eq!(rescues.lead(), 5 * SECOND);
    }

    #[test]
    fn a_rescue_whose_resident_memory_never_fell_reports_its_whole_release_and_times_nothing() {
        let start = Instant::now();
        let mut rescues = Rescues::new(6 * SECOND);
        rescues.began(20 * GIB, start);
        rescues.observe(20 * GIB, start + 4 * SECOND);
        let returned = rescues.finished(17 * GIB, start + 9 * SECOND);
        assert_eq!(returned.map(|returned| returned.took), Some(9 * SECOND));
        assert_eq!(rescues.lead(), 6 * SECOND);
    }

    #[test]
    fn memory_that_falls_with_no_rescue_in_flight_times_nothing() {
        let start = Instant::now();
        let mut rescues = Rescues::new(6 * SECOND);
        rescues.observe(17 * GIB, start);
        assert_eq!(rescues.lead(), 6 * SECOND);
    }

    #[test]
    fn the_assumed_lead_holds_only_until_a_rescue_is_timed() {
        let start = Instant::now();
        let mut rescues = Rescues::new(6 * SECOND);
        assert_eq!(rescues.lead(), 6 * SECOND);
        rescues.began(20 * GIB, start);
        rescues.observe(17 * GIB, start + 4 * SECOND);
        let _returned = rescues.finished(17 * GIB, start + 5 * SECOND);
        assert_eq!(rescues.lead(), 4 * SECOND);
    }

    #[test]
    fn a_refused_stop_is_asked_again_after_one_lead() {
        let start = Instant::now();
        let mut rescues = Rescues::new(6 * SECOND);
        rescues.refused(start);
        assert!(!rescues.is_idle(start + 5 * SECOND));
        assert!(rescues.is_idle(start + 6 * SECOND));
    }

    #[test]
    fn a_release_that_no_rescue_started_returns_nothing() {
        let mut rescues = Rescues::new(6 * SECOND);
        assert_eq!(rescues.finished(17 * GIB, Instant::now()), None);
    }
}
