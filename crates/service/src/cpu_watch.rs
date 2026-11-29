use crate::episodes::Episodes;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

pub const WINDOW: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CpuCondition {
    AllCores,
    HalfTheCores,
}

impl CpuCondition {
    fn above(self, cores: f64) -> f64 {
        match self {
            CpuCondition::AllCores => 0.8 * cores,
            CpuCondition::HalfTheCores => 0.9 * cores / 2.0,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct CpuSample {
    pub taken: Instant,
    pub ticks: u64,
}

pub struct CpuWatcher {
    ticks_per_second: f64,
    samples: VecDeque<CpuSample>,
    episodes: Episodes<CpuCondition>,
}

impl CpuWatcher {
    pub fn new(ticks_per_second: u64) -> Self {
        CpuWatcher {
            ticks_per_second: ticks_per_second as f64,
            samples: VecDeque::new(),
            episodes: Episodes::new([CpuCondition::AllCores, CpuCondition::HalfTheCores]),
        }
    }

    pub fn cores_used(&self) -> Option<f64> {
        let (first, last) = (self.samples.front()?, self.samples.back()?);
        let spanned = last.taken.duration_since(first.taken);
        (spanned >= WINDOW).then(|| {
            last.ticks.saturating_sub(first.ticks) as f64
                / self.ticks_per_second
                / spanned.as_secs_f64()
        })
    }

    pub fn observe(&mut self, sample: CpuSample, cores: u32) -> Vec<CpuCondition> {
        self.samples.push_back(sample);
        if let Some(start) = sample.taken.checked_sub(WINDOW) {
            while self.samples.get(1).is_some_and(|next| next.taken <= start) {
                self.samples.pop_front();
            }
        }
        let used = self.cores_used();
        let cores = f64::from(cores);
        let mut due = self.episodes.observe(sample.taken, |condition, _| {
            used.is_some_and(|used| used > condition.above(cores))
        });
        if self.episodes.holds(CpuCondition::AllCores) {
            due.retain(|condition| *condition != CpuCondition::HalfTheCores);
        }
        due
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::episodes::REPEAT;

    const TICKS_PER_SECOND: u64 = 100;
    const CORES: u32 = 8;

    fn run(
        watcher: &mut CpuWatcher,
        start: Instant,
        ticks: &mut u64,
        from_second: u64,
        seconds: u64,
        cores: u64,
    ) -> Vec<CpuCondition> {
        (from_second..from_second + seconds)
            .flat_map(|second| {
                *ticks += cores * TICKS_PER_SECOND;
                let taken = start + Duration::from_secs(second);
                watcher.observe(
                    CpuSample {
                        taken,
                        ticks: *ticks,
                    },
                    CORES,
                )
            })
            .collect()
    }

    #[test]
    fn half_the_cores_busy_for_the_whole_window_is_reported_once() {
        let mut watcher = CpuWatcher::new(TICKS_PER_SECOND);
        let (start, mut ticks) = (Instant::now(), 0);
        let window = WINDOW.as_secs();
        assert!(run(&mut watcher, start, &mut ticks, 0, window, 4).is_empty());
        assert_eq!(
            run(&mut watcher, start, &mut ticks, window, 60, 4),
            vec![CpuCondition::HalfTheCores]
        );
    }

    #[test]
    fn a_short_burst_is_not_reported() {
        let mut watcher = CpuWatcher::new(TICKS_PER_SECOND);
        let (start, mut ticks) = (Instant::now(), 0);
        let quiet = run(&mut watcher, start, &mut ticks, 0, WINDOW.as_secs(), 0);
        let burst = run(&mut watcher, start, &mut ticks, WINDOW.as_secs(), 60, 8);
        assert!(quiet.into_iter().chain(burst).next().is_none());
    }

    #[test]
    fn taking_all_the_cores_is_reported_instead_of_half_of_them() {
        let mut watcher = CpuWatcher::new(TICKS_PER_SECOND);
        let (start, mut ticks) = (Instant::now(), 0);
        let window = WINDOW.as_secs();
        assert_eq!(
            run(&mut watcher, start, &mut ticks, 0, window + 1, 7),
            vec![CpuCondition::AllCores]
        );
    }

    #[test]
    fn a_lasting_load_is_reported_again_after_the_repeat() {
        let mut watcher = CpuWatcher::new(TICKS_PER_SECOND);
        let (start, mut ticks) = (Instant::now(), 0);
        let reported = run(
            &mut watcher,
            start,
            &mut ticks,
            0,
            WINDOW.as_secs() + REPEAT.as_secs() + 1,
            4,
        );
        assert_eq!(
            reported,
            vec![CpuCondition::HalfTheCores, CpuCondition::HalfTheCores]
        );
    }

    #[test]
    fn a_load_below_both_thresholds_is_never_reported() {
        let mut watcher = CpuWatcher::new(TICKS_PER_SECOND);
        let (start, mut ticks) = (Instant::now(), 0);
        assert!(run(&mut watcher, start, &mut ticks, 0, 2 * WINDOW.as_secs(), 3).is_empty());
    }
}
