use std::collections::VecDeque;
use std::time::{Duration, Instant};

const BAND_PCT: u64 = 4;

fn nanos(duration: Duration) -> Option<u64> {
    u64::try_from(duration.as_nanos()).ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shortfall {
    Falling {
        available: u64,
        lost: u64,
        over: Duration,
        runs_out_in: Duration,
    },
    Stalling {
        available: u64,
    },
}

struct Fall {
    lost: u64,
    over: u64,
}

impl Fall {
    fn since(earlier: u64, taken: Instant, available: u64, now: Instant) -> Option<Fall> {
        let lost = earlier.checked_sub(available).filter(|&lost| lost > 0)?;
        let over = nanos(now.checked_duration_since(taken)?).filter(|&over| over > 0)?;
        Some(Fall { lost, over })
    }

    fn is_steeper_than(&self, other: &Fall) -> bool {
        u128::from(self.lost) * u128::from(other.over)
            > u128::from(other.lost) * u128::from(self.over)
    }

    fn exhausts_within(&self, available: u64, horizon: u64) -> bool {
        u128::from(available) * u128::from(self.over) <= u128::from(self.lost) * u128::from(horizon)
    }

    fn exhausts_in(&self, available: u64) -> Option<Duration> {
        let left = u128::from(available) * u128::from(self.over) / u128::from(self.lost);
        u64::try_from(left).ok().map(Duration::from_nanos)
    }
}

pub struct Forecast {
    sample_every: Duration,
    samples: VecDeque<(Instant, u64)>,
}

impl Forecast {
    pub fn new(sample_every: Duration) -> Self {
        Forecast {
            sample_every,
            samples: VecDeque::new(),
        }
    }

    pub fn observe(
        &mut self,
        available: i64,
        total: i64,
        now: Instant,
        lead: Duration,
        stalling: bool,
    ) -> Option<Shortfall> {
        let available = u64::try_from(available).ok()?;
        let total = u64::try_from(total).ok()?;
        let horizon = lead.checked_add(self.sample_every)?;
        self.samples
            .retain(|&(taken, _)| now.duration_since(taken) <= horizon);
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
        let in_band = u128::from(available) * 100 <= u128::from(total) * u128::from(BAND_PCT);
        if !in_band {
            return None;
        }
        let horizon = nanos(horizon)?;
        match steepest.filter(|fall| fall.exhausts_within(available, horizon)) {
            Some(fall) => Some(Shortfall::Falling {
                available,
                lost: fall.lost,
                over: Duration::from_nanos(fall.over),
                runs_out_in: fall.exhausts_in(available)?,
            }),
            None => stalling.then_some(Shortfall::Stalling { available }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: Duration = Duration::from_secs(1);
    const LEAD: Duration = Duration::from_secs(3);
    const GIB: i64 = 1 << 30;
    const TOTAL: i64 = 64 * GIB;

    fn at(start: Instant, seconds: u64) -> Instant {
        start + Duration::from_secs(seconds)
    }

    fn bytes(amount: i64) -> u64 {
        u64::try_from(amount).unwrap()
    }

    fn feed(forecast: &mut Forecast, start: Instant, samples: &[(u64, i64)]) -> Option<Shortfall> {
        samples
            .iter()
            .map(|&(seconds, available)| {
                forecast.observe(available, TOTAL, at(start, seconds), LEAD, false)
            })
            .last()
            .flatten()
    }

    #[test]
    fn a_fast_fall_above_the_last_four_percent_is_left_alone() {
        let mut forecast = Forecast::new(SECOND);
        let fall = [(0, 20 * GIB), (1, 12 * GIB), (2, 4 * GIB)];
        assert_eq!(feed(&mut forecast, Instant::now(), &fall), None);
    }

    #[test]
    fn a_fall_that_runs_out_within_the_lead_in_the_band_is_a_shortfall() {
        let mut forecast = Forecast::new(SECOND);
        let fall = [(0, 2 * GIB), (1, GIB + GIB / 2)];
        assert_eq!(
            feed(&mut forecast, Instant::now(), &fall),
            Some(Shortfall::Falling {
                available: bytes(GIB + GIB / 2),
                lost: bytes(GIB / 2),
                over: SECOND,
                runs_out_in: 3 * SECOND,
            })
        );
    }

    #[test]
    fn a_fall_that_outlasts_a_short_lead_is_left_alone() {
        let start = Instant::now();
        let mut forecast = Forecast::new(SECOND);
        let fall = [(0, 2 * GIB), (1, GIB + GIB / 2)];
        let shortfalls = fall.map(|(seconds, available)| {
            forecast.observe(available, TOTAL, at(start, seconds), SECOND, false)
        });
        assert_eq!(shortfalls, [None, None]);
    }

    fn climb_then_hold(forecast: &mut Forecast, stalling: bool) -> Vec<Shortfall> {
        let start = Instant::now();
        (0..60)
            .filter_map(|seconds| {
                let climbed = i64::try_from(seconds.min(16)).unwrap() * (GIB / 8);
                let available = 3 * GIB - climbed;
                let stalls = stalling && seconds >= 30;
                forecast.observe(available, TOTAL, at(start, seconds), LEAD, stalls)
            })
            .collect()
    }

    #[test]
    fn a_plateau_in_the_band_that_the_host_takes_without_stalling_stops_nothing() {
        assert_eq!(climb_then_hold(&mut Forecast::new(SECOND), false), []);
    }

    #[test]
    fn a_plateau_in_the_band_where_the_host_stalls_on_memory_is_a_shortfall() {
        let shortfalls = climb_then_hold(&mut Forecast::new(SECOND), true);
        assert_eq!(shortfalls.len(), 30);
        assert_eq!(
            shortfalls[0],
            Shortfall::Stalling {
                available: bytes(GIB)
            }
        );
    }

    #[test]
    fn a_host_that_stalls_above_the_band_is_left_alone() {
        let mut forecast = Forecast::new(SECOND);
        assert_eq!(
            forecast.observe(20 * GIB, TOTAL, Instant::now(), LEAD, true),
            None
        );
    }

    #[test]
    fn a_slow_creep_in_the_band_waits_for_the_last_stretch() {
        const STEP: i64 = GIB / 8;
        let start = Instant::now();
        let mut forecast = Forecast::new(SECOND);
        let first = (0..16)
            .find_map(|seconds| {
                let available = 2 * GIB - i64::try_from(seconds).unwrap() * STEP;
                forecast.observe(available, TOTAL, at(start, seconds), LEAD, false)
            })
            .unwrap();
        let Shortfall::Falling {
            available,
            runs_out_in,
            ..
        } = first
        else {
            panic!("the creep was read as a stall");
        };
        assert_eq!(available, bytes(4 * STEP));
        assert_eq!(runs_out_in, LEAD + SECOND);
    }
}
