use crate::episodes::Episodes;
use crate::proto::Condition;
use std::time::{Duration, Instant};

const PRESSURE_FOR: Duration = Duration::from_secs(5 * 60);
const PRESSURE_ABOVE_PCT: f64 = 10.0;
const HYSTERESIS: i64 = 5;

#[derive(Debug, PartialEq, Eq)]
pub enum Audience {
    Every,
    Largest,
}

impl Condition {
    pub fn audience(self) -> Audience {
        match self {
            Condition::High => Audience::Largest,
            Condition::Pressure | Condition::Full => Audience::Every,
        }
    }

    fn used_above(self) -> Option<i64> {
        match self {
            Condition::High => Some(85),
            Condition::Full => Some(90),
            Condition::Pressure => None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Sample {
    pub used_pct: i64,
    pub stalled_pct: f64,
}

pub struct Watcher {
    pressure_since: Option<Instant>,
    episodes: Episodes<Condition>,
}

impl Default for Watcher {
    fn default() -> Self {
        Watcher {
            pressure_since: None,
            episodes: Episodes::new([Condition::Pressure, Condition::High, Condition::Full]),
        }
    }
}

impl Watcher {
    pub fn pressure_for(&self, now: Instant) -> Duration {
        self.pressure_since
            .map_or(Duration::ZERO, |since| now.duration_since(since))
    }

    pub fn observe(&mut self, sample: Sample, now: Instant) -> Vec<Condition> {
        let pressure = sample.stalled_pct >= PRESSURE_ABOVE_PCT;
        self.pressure_since = pressure.then(|| self.pressure_since.unwrap_or(now));
        let pressure_for = self.pressure_for(now);
        let mut due = self
            .episodes
            .observe(now, |condition, held| match condition.used_above() {
                Some(start) if held => sample.used_pct > start - HYSTERESIS,
                Some(start) => sample.used_pct > start,
                None => pressure_for > PRESSURE_FOR,
            });
        if self.episodes.holds(Condition::Full) {
            due.retain(|condition| *condition != Condition::High);
        }
        due
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::episodes::REPEAT;

    const SECOND: Duration = Duration::from_secs(1);

    fn sample(used_pct: i64, pressure: bool) -> Sample {
        let stalled_pct = if pressure { PRESSURE_ABOVE_PCT } else { 0.0 };
        Sample {
            used_pct,
            stalled_pct,
        }
    }

    #[test]
    fn pressure_is_reported_after_five_minutes_without_a_break() {
        let mut watcher = Watcher::default();
        let start = Instant::now();
        assert!(watcher.observe(sample(50, true), start).is_empty());
        assert!(watcher
            .observe(sample(50, true), start + PRESSURE_FOR)
            .is_empty());
        assert_eq!(
            watcher.observe(sample(50, true), start + PRESSURE_FOR + SECOND),
            vec![Condition::Pressure]
        );
    }

    #[test]
    fn light_pressure_is_never_reported() {
        let mut watcher = Watcher::default();
        let start = Instant::now();
        let light = Sample {
            used_pct: 50,
            stalled_pct: PRESSURE_ABOVE_PCT - 0.01,
        };
        watcher.observe(light, start);
        assert!(watcher.observe(light, start + 2 * PRESSURE_FOR).is_empty());
    }

    #[test]
    fn a_break_in_the_pressure_starts_the_five_minutes_over() {
        let mut watcher = Watcher::default();
        let start = Instant::now();
        watcher.observe(sample(50, true), start);
        watcher.observe(sample(50, false), start + 4 * 60 * SECOND);
        watcher.observe(sample(50, true), start + 4 * 60 * SECOND + SECOND);
        assert!(watcher
            .observe(sample(50, true), start + PRESSURE_FOR + 2 * SECOND)
            .is_empty());
    }

    #[test]
    fn a_lasting_condition_repeats_every_fifteen_minutes() {
        let mut watcher = Watcher::default();
        let start = Instant::now();
        assert_eq!(
            watcher.observe(sample(86, false), start),
            vec![Condition::High]
        );
        assert!(watcher
            .observe(sample(86, false), start + REPEAT - SECOND)
            .is_empty());
        assert_eq!(
            watcher.observe(sample(86, false), start + REPEAT),
            vec![Condition::High]
        );
    }

    #[test]
    fn hovering_at_a_threshold_reports_once_until_it_clears() {
        let mut watcher = Watcher::default();
        let start = Instant::now();
        assert_eq!(
            watcher.observe(sample(86, false), start),
            vec![Condition::High]
        );
        assert!(watcher
            .observe(sample(84, false), start + SECOND)
            .is_empty());
        assert!(watcher
            .observe(sample(86, false), start + 2 * SECOND)
            .is_empty());
        assert!(watcher
            .observe(sample(79, false), start + 3 * SECOND)
            .is_empty());
        assert_eq!(
            watcher.observe(sample(86, false), start + 4 * SECOND),
            vec![Condition::High]
        );
    }

    #[test]
    fn nearly_full_memory_is_reported_instead_of_high_memory() {
        let mut watcher = Watcher::default();
        let start = Instant::now();
        assert_eq!(
            watcher.observe(sample(92, false), start),
            vec![Condition::Full]
        );
        assert!(watcher
            .observe(sample(92, false), start + REPEAT - SECOND)
            .is_empty());
        assert_eq!(
            watcher.observe(sample(92, false), start + REPEAT),
            vec![Condition::Full]
        );
    }

    #[test]
    fn falling_from_full_does_not_report_high_memory_at_once() {
        let mut watcher = Watcher::default();
        let start = Instant::now();
        watcher.observe(sample(92, false), start);
        assert!(watcher
            .observe(sample(84, false), start + SECOND)
            .is_empty());
    }
}
