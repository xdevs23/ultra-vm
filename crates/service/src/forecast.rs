use std::collections::VecDeque;
use std::fmt;
use std::time::{Duration, Instant};

const FLOOR_PCT: u64 = 4;

const RECLAIM_PCT: u64 = 15;

const RECLAIM_UNDER_PRESSURE_PCT: u64 = 25;

const RECLAIM_REARMED_ABOVE_PCT: u64 = RECLAIM_UNDER_PRESSURE_PCT + 3;

const WINDOW: Duration = Duration::from_secs(4);

const MIN_SLOPE_SPAN: Duration = Duration::from_millis(200);

const FALLING_WITHIN: Duration = Duration::from_secs(30);

fn nanos(duration: Duration) -> Option<u64> {
    u64::try_from(duration.as_nanos()).ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostSample {
    pub available: u64,
    pub total: u64,
    pub pressure: bool,
}

impl HostSample {
    pub fn available_at_most(&self, pct: u64) -> bool {
        u128::from(self.available) * 100 <= u128::from(self.total) * u128::from(pct)
    }

    pub fn available_below(&self, pct: u64) -> bool {
        u128::from(self.available) * 100 < u128::from(self.total) * u128::from(pct)
    }

    pub fn is_clear_of_reclaim(&self) -> bool {
        !self.available_at_most(RECLAIM_REARMED_ABOVE_PCT)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KillReason {
    Imminent {
        available: u64,
        lost: u64,
        over: Duration,
        runs_out_in: Duration,
    },
    Floor {
        available: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReclaimReason {
    Low { available: u64 },
    Pressure { available: u64 },
}

impl fmt::Display for KillReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            KillReason::Imminent {
                available,
                lost,
                over,
                runs_out_in,
            } => write!(
                f,
                "host memory runs out in {:.1} s ({} MiB left, {} MiB lost in the last {:.1} s)",
                runs_out_in.as_secs_f64(),
                available >> 20,
                lost >> 20,
                over.as_secs_f64()
            ),
            KillReason::Floor { available } => write!(
                f,
                "host memory is down to {} MiB, at most {FLOOR_PCT}% of it",
                available >> 20
            ),
        }
    }
}

impl fmt::Display for ReclaimReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReclaimReason::Low { available } => write!(
                f,
                "host memory is down to {} MiB, at most {RECLAIM_PCT}% of it",
                available >> 20
            ),
            ReclaimReason::Pressure { available } => write!(
                f,
                "the host stalls on memory with {} MiB available",
                available >> 20
            ),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Calm,
    Reclaim(ReclaimReason),
    Kill(KillReason),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Outlook {
    pub decision: Decision,
    pub sample: HostSample,
    pub falling: bool,
    pub imminent: bool,
}

#[derive(Debug, Clone, Copy)]
struct Fall {
    lost: u64,
    over: u64,
}

impl Fall {
    fn since(earlier: u64, taken: Instant, available: u64, now: Instant) -> Option<Fall> {
        let lost = earlier.checked_sub(available).filter(|&lost| lost > 0)?;
        let over = now.checked_duration_since(taken)?;
        if over < MIN_SLOPE_SPAN {
            return None;
        }
        Some(Fall {
            lost,
            over: nanos(over)?,
        })
    }

    fn is_steeper_than(&self, other: &Fall) -> bool {
        u128::from(self.lost) * u128::from(other.over)
            > u128::from(other.lost) * u128::from(self.over)
    }

    fn exhausts_within(&self, available: u64, horizon: Duration) -> bool {
        nanos(horizon).is_some_and(|horizon| {
            u128::from(available) * u128::from(self.over)
                <= u128::from(self.lost) * u128::from(horizon)
        })
    }

    fn exhausts_in(&self, available: u64) -> Option<Duration> {
        let left = u128::from(available) * u128::from(self.over) / u128::from(self.lost);
        u64::try_from(left).ok().map(Duration::from_nanos)
    }
}

#[derive(Default)]
pub struct Forecast {
    samples: VecDeque<(Instant, u64)>,
    was_imminent: bool,
}

impl Forecast {
    pub fn reset_slope(&mut self) {
        self.samples.clear();
        self.was_imminent = false;
    }

    pub fn observe(
        &mut self,
        sample: HostSample,
        now: Instant,
        lead: Duration,
        sample_every: Duration,
    ) -> Outlook {
        let available = sample.available;
        self.samples
            .retain(|&(taken, _)| now.duration_since(taken) <= WINDOW);
        let steepest = self
            .samples
            .iter()
            .filter_map(|&(taken, earlier)| Fall::since(earlier, taken, available, now))
            .reduce(|steepest, fall| {
                if fall.is_steeper_than(&steepest) {
                    fall
                } else {
                    steepest
                }
            });
        self.samples.push_back((now, available));
        let horizon = lead.saturating_add(sample_every);
        let imminent = steepest.filter(|fall| fall.exhausts_within(available, horizon));
        let confirmed = self.was_imminent && imminent.is_some();
        self.was_imminent = imminent.is_some();
        let decision = if sample.available_at_most(FLOOR_PCT) {
            Decision::Kill(KillReason::Floor { available })
        } else if let Some(fall) = imminent.filter(|_| confirmed) {
            Decision::Kill(KillReason::Imminent {
                available,
                lost: fall.lost,
                over: Duration::from_nanos(fall.over),
                runs_out_in: fall.exhausts_in(available).unwrap_or(Duration::ZERO),
            })
        } else if sample.available_at_most(RECLAIM_PCT) {
            Decision::Reclaim(ReclaimReason::Low { available })
        } else if sample.pressure && sample.available_at_most(RECLAIM_UNDER_PRESSURE_PCT) {
            Decision::Reclaim(ReclaimReason::Pressure { available })
        } else {
            Decision::Calm
        };
        Outlook {
            decision,
            sample,
            falling: steepest.is_some_and(|fall| fall.exhausts_within(available, FALLING_WITHIN)),
            imminent: imminent.is_some(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEAD: Duration = Duration::from_secs(3);
    const EVERY: Duration = Duration::from_millis(150);
    const GIB: u64 = 1 << 30;
    const TOTAL: u64 = 64 * GIB;

    fn sample(available: u64) -> HostSample {
        HostSample {
            available,
            total: TOTAL,
            pressure: false,
        }
    }

    fn feed(samples: &[(u64, HostSample)]) -> Vec<Decision> {
        let start = Instant::now();
        let mut forecast = Forecast::default();
        samples
            .iter()
            .map(|&(millis, sample)| {
                forecast
                    .observe(sample, start + Duration::from_millis(millis), LEAD, EVERY)
                    .decision
            })
            .collect()
    }

    fn crash_from(start_gib: u64, gib_per_second: u64, samples: u64) -> Vec<(u64, HostSample)> {
        (0..samples)
            .map(|step| {
                let millis = step * 150;
                let lost = gib_per_second * GIB * millis / 1000;
                (millis, sample(start_gib * GIB - lost))
            })
            .collect()
    }

    #[test]
    fn a_fast_crash_far_above_the_floor_is_killed_before_it_lands() {
        let decisions = feed(&crash_from(13, 4, 4));
        let Decision::Kill(KillReason::Imminent {
            available,
            runs_out_in,
            ..
        }) = decisions[3]
        else {
            panic!("a 4 GiB/s fall at 18% available was not stopped: {decisions:?}");
        };
        assert!(available * 100 > TOTAL * 15);
        assert!(runs_out_in <= LEAD + EVERY);
    }

    #[test]
    fn a_trajectory_kill_needs_two_samples_in_a_row_that_agree() {
        let start = Instant::now();
        let mut forecast = Forecast::default();
        let outlooks: Vec<Outlook> = crash_from(13, 4, 4)
            .into_iter()
            .map(|(millis, sample)| {
                forecast.observe(sample, start + Duration::from_millis(millis), LEAD, EVERY)
            })
            .collect();
        assert!(!outlooks[1].imminent);
        assert!(outlooks[2].imminent);
        assert_eq!(outlooks[2].decision, Decision::Calm);
        assert!(matches!(
            outlooks[3].decision,
            Decision::Kill(KillReason::Imminent { .. })
        ));
    }

    #[test]
    fn a_single_sample_that_dips_and_recovers_kills_nothing() {
        let decisions = feed(&[
            (0, sample(12 * GIB)),
            (300, sample(12 * GIB)),
            (600, sample(4 * GIB)),
            (900, sample(12 * GIB)),
            (1200, sample(12 * GIB)),
        ]);
        assert!(
            decisions
                .iter()
                .all(|decision| !matches!(decision, Decision::Kill(_))),
            "{decisions:?}"
        );
    }

    #[test]
    fn a_fall_over_less_than_the_shortest_span_is_no_slope() {
        let decisions = feed(&[
            (0, sample(12 * GIB)),
            (100, sample(8 * GIB)),
            (199, sample(4 * GIB)),
        ]);
        assert!(decisions
            .iter()
            .all(|decision| !matches!(decision, Decision::Kill(_))));
    }

    #[test]
    fn a_gentle_decline_is_reclaimed_long_before_anything_is_killed() {
        let samples: Vec<(u64, HostSample)> = (0..120)
            .map(|second| {
                (
                    second * 1000,
                    sample(10 * GIB + GIB / 2 - second * GIB / 64),
                )
            })
            .collect();
        let decisions = feed(&samples);
        let first_reclaim = decisions
            .iter()
            .position(|decision| matches!(decision, Decision::Reclaim(ReclaimReason::Low { .. })))
            .unwrap();
        assert!(decisions[..first_reclaim]
            .iter()
            .all(|decision| *decision == Decision::Calm));
        assert!(decisions
            .iter()
            .all(|decision| !matches!(decision, Decision::Kill(_))));
    }

    #[test]
    fn pressure_reclaims_up_to_a_quarter_of_memory_available() {
        let start = Instant::now();
        let mut forecast = Forecast::default();
        let under_pressure = |available| HostSample {
            available,
            total: TOTAL,
            pressure: true,
        };
        let at_a_quarter = forecast.observe(under_pressure(16 * GIB), start, LEAD, EVERY);
        assert_eq!(
            at_a_quarter.decision,
            Decision::Reclaim(ReclaimReason::Pressure {
                available: 16 * GIB
            })
        );
        let above = forecast.observe(under_pressure(17 * GIB), start + 2 * LEAD, LEAD, EVERY);
        assert_eq!(above.decision, Decision::Calm);
    }

    #[test]
    fn the_floor_kills_on_a_quiet_plateau() {
        let floor = TOTAL * 4 / 100;
        let decisions = feed(&[
            (0, sample(floor)),
            (1000, sample(floor)),
            (2000, sample(floor)),
        ]);
        assert!(decisions
            .iter()
            .all(|decision| *decision == Decision::Kill(KillReason::Floor { available: floor })));
    }

    #[test]
    fn the_floor_kills_while_memory_comes_back() {
        let floor = TOTAL * 4 / 100;
        let decisions = feed(&[(0, sample(floor - GIB)), (1000, sample(floor))]);
        assert_eq!(
            decisions[1],
            Decision::Kill(KillReason::Floor { available: floor })
        );
    }

    fn observe_from(
        forecast: &mut Forecast,
        start: Instant,
        samples: &[(u64, HostSample)],
    ) -> Vec<Decision> {
        samples
            .iter()
            .map(|&(millis, sample)| {
                forecast
                    .observe(sample, start + Duration::from_millis(millis), LEAD, EVERY)
                    .decision
            })
            .collect()
    }

    fn killed_by_the_crash_of_four_gib_a_second(forecast: &mut Forecast, start: Instant) {
        let decisions = observe_from(forecast, start, &crash_from(13, 4, 4));
        assert!(matches!(
            decisions[3],
            Decision::Kill(KillReason::Imminent { .. })
        ));
        forecast.reset_slope();
    }

    #[test]
    fn a_fall_that_a_kill_stopped_kills_nothing_more_once_memory_holds_still() {
        let start = Instant::now();
        let mut forecast = Forecast::default();
        killed_by_the_crash_of_four_gib_a_second(&mut forecast, start);
        let plateau: Vec<(u64, HostSample)> =
            (4..30).map(|step| (step * 150, sample(10 * GIB))).collect();
        let decisions = observe_from(&mut forecast, start, &plateau);
        assert!(
            decisions.iter().all(|decision| *decision == Decision::Calm),
            "{decisions:?}"
        );
    }

    #[test]
    fn a_fall_that_goes_on_after_a_kill_kills_again() {
        let start = Instant::now();
        let mut forecast = Forecast::default();
        killed_by_the_crash_of_four_gib_a_second(&mut forecast, start);
        let falling_on: Vec<(u64, HostSample)> = crash_from(13, 4, 8)[4..].to_vec();
        let decisions = observe_from(&mut forecast, start, &falling_on);
        assert!(
            matches!(
                decisions.last(),
                Some(Decision::Kill(KillReason::Imminent { .. }))
            ),
            "{decisions:?}"
        );
    }

    #[test]
    fn the_floor_kills_right_after_a_kill() {
        let start = Instant::now();
        let mut forecast = Forecast::default();
        killed_by_the_crash_of_four_gib_a_second(&mut forecast, start);
        let floor = TOTAL * 4 / 100;
        assert_eq!(
            observe_from(&mut forecast, start, &[(600, sample(floor))]),
            [Decision::Kill(KillReason::Floor { available: floor })]
        );
    }

    #[test]
    fn a_falling_trend_is_seen_before_any_decision_needs_it() {
        let start = Instant::now();
        let mut forecast = Forecast::default();
        forecast.observe(sample(40 * GIB), start, LEAD, EVERY);
        let outlook = forecast.observe(
            sample(38 * GIB),
            start + Duration::from_millis(1000),
            LEAD,
            EVERY,
        );
        assert!(outlook.falling);
        assert!(!outlook.imminent);
        assert_eq!(outlook.decision, Decision::Calm);
    }
}
