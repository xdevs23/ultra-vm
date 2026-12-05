use crate::episodes::REPEAT;
use crate::proto::{Cleanup, StorageWarning, Urgency};
use crate::space::{HostDisks, Space, Volume};
use std::collections::HashMap;
use std::time::Instant;

const GIB: u128 = 1 << 30;

const FILES_IN_MEMORY_DOWN_TO_PCT: u128 = 15;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InMemory {
    pub used: u64,
    pub memory: u64,
}

pub struct Sample<'a> {
    pub vm: Option<&'a Volume>,
    pub host: &'a HostDisks,
    pub in_memory: Option<InMemory>,
}

impl Sample<'_> {
    fn volume(&self, space: Space) -> Option<&Volume> {
        match space {
            Space::Vm => self.vm,
            host => self
                .host
                .spaces()
                .into_iter()
                .find_map(|(found, volume)| (found == host).then_some(volume)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Target {
    Disk(Space),
    FilesInMemory,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Trigger {
    Warning(Target, Urgency),
    Cleanup(Target),
}

enum Limit {
    AvailableBelow(u128),
    UsedAbove(u128),
}

impl Limit {
    fn crossed(&self, reading: u128) -> bool {
        match *self {
            Limit::AvailableBelow(hundredths) => reading * 100 < hundredths,
            Limit::UsedAbove(hundredths) => reading * 100 > hundredths,
        }
    }
}

impl Trigger {
    fn all() -> impl Iterator<Item = Trigger> {
        [
            Target::Disk(Space::Vm),
            Target::Disk(Space::Image),
            Target::Disk(Space::Project),
            Target::Disk(Space::ImageAndProject),
            Target::FilesInMemory,
        ]
        .into_iter()
        .flat_map(|target| {
            [
                Trigger::Warning(target, Urgency::Warn),
                Trigger::Warning(target, Urgency::AskToClean),
                Trigger::Cleanup(target),
            ]
        })
    }

    fn disk_limit(self, space: Space, size: u128) -> Option<Limit> {
        let hundredths = match (self, space) {
            (Trigger::Warning(_, Urgency::Warn), _) => size * 5,
            (Trigger::Warning(_, Urgency::AskToClean), Space::Vm) => size,
            (Trigger::Warning(_, Urgency::AskToClean), Space::Image | Space::ImageAndProject) => {
                8 * GIB * 100
            }
            (Trigger::Warning(_, Urgency::AskToClean), Space::Project) => 2 * GIB * 100,
            (Trigger::Cleanup(_), Space::Vm | Space::Project) => return None,
            (Trigger::Cleanup(_), Space::Image | Space::ImageAndProject) => {
                size.max(16 * GIB * 100)
            }
        };
        Some(Limit::AvailableBelow(hundredths))
    }

    fn files_in_memory_limit(self, memory: u128) -> Limit {
        Limit::UsedAbove(match self {
            Trigger::Warning(_, Urgency::Warn) => GIB * 100,
            Trigger::Warning(_, Urgency::AskToClean) => memory * 20,
            Trigger::Cleanup(_) => memory * 25,
        })
    }

    fn target(self) -> Target {
        match self {
            Trigger::Warning(target, _) | Trigger::Cleanup(target) => target,
        }
    }

    fn holds(self, sample: &Sample) -> bool {
        match self.target() {
            Target::Disk(space) => sample.volume(space).is_some_and(|volume| {
                self.disk_limit(space, u128::from(volume.size))
                    .is_some_and(|limit| limit.crossed(u128::from(volume.available)))
            }),
            Target::FilesInMemory => sample.in_memory.is_some_and(|in_memory| {
                self.files_in_memory_limit(u128::from(in_memory.memory))
                    .crossed(u128::from(in_memory.used))
            }),
        }
    }

    pub fn warning(self, sample: &Sample) -> Option<StorageWarning> {
        let Trigger::Warning(target, urgency) = self else {
            return None;
        };
        match target {
            Target::Disk(space) => Some(StorageWarning::Disk {
                space,
                urgency,
                volume: sample.volume(space)?.clone(),
            }),
            Target::FilesInMemory => {
                let InMemory { used, memory } = sample.in_memory?;
                Some(StorageWarning::FilesInMemory {
                    urgency,
                    used,
                    memory,
                })
            }
        }
    }

    pub fn cleanup(self, sample: &Sample) -> Option<Cleanup> {
        let Trigger::Cleanup(target) = self else {
            return None;
        };
        match target {
            Target::Disk(space) => Some(Cleanup::CollectGarbage {
                space,
                volume: sample.volume(space)?.clone(),
                max: None,
            }),
            Target::FilesInMemory => {
                let InMemory { used, memory } = sample.in_memory?;
                let down_to = u128::from(memory) * FILES_IN_MEMORY_DOWN_TO_PCT / 100;
                Some(Cleanup::DeleteFilesInMemory {
                    used,
                    memory,
                    down_to: u64::try_from(down_to).ok()?,
                })
            }
        }
    }
}

#[derive(Default)]
pub struct StorageWatcher {
    reported: HashMap<Trigger, Instant>,
}

impl StorageWatcher {
    pub fn observe(&mut self, sample: &Sample, now: Instant) -> Vec<Trigger> {
        let superseded = |trigger: Trigger| match trigger {
            Trigger::Warning(target, Urgency::Warn) => {
                Trigger::Warning(target, Urgency::AskToClean).holds(sample)
            }
            Trigger::Warning(_, Urgency::AskToClean) | Trigger::Cleanup(_) => false,
        };
        let due: Vec<Trigger> = Trigger::all()
            .filter(|trigger| trigger.holds(sample) && !superseded(*trigger))
            .filter(|trigger| {
                self.reported
                    .get(trigger)
                    .is_none_or(|reported| now >= *reported + REPEAT)
            })
            .collect();
        self.reported
            .extend(due.iter().map(|trigger| (*trigger, now)));
        due
    }

    pub fn forget(&mut self, trigger: Trigger) {
        self.reported.retain(|reported, _| *reported != trigger);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const GIB: u64 = 1 << 30;
    const SECOND: Duration = Duration::from_secs(1);

    fn volume(size: u64, available: u64) -> Volume {
        Volume {
            path: "/disk".into(),
            size,
            available,
        }
    }

    fn vm_disk(available: u64) -> Volume {
        volume(100 * GIB, available)
    }

    fn observe(
        watcher: &mut StorageWatcher,
        vm: Option<&Volume>,
        host: &HostDisks,
        in_memory: Option<InMemory>,
        now: Instant,
    ) -> Vec<Trigger> {
        watcher.observe(
            &Sample {
                vm,
                host,
                in_memory,
            },
            now,
        )
    }

    fn files(used: u64) -> Option<InMemory> {
        Some(InMemory {
            used,
            memory: 100 * GIB,
        })
    }

    fn host(image: u64, project: u64, shared: bool) -> HostDisks {
        HostDisks {
            image: Some(volume(4000 * GIB, image)),
            project: Some(volume(4000 * GIB, project)),
            shared,
        }
    }

    const ROOMY: u64 = 1000 * GIB;

    #[test]
    fn a_vm_disk_at_95_percent_warns_without_collecting_the_store_it_no_longer_holds() {
        let mut watcher = StorageWatcher::default();
        let disk = vm_disk(4 * GIB);
        let host = host(ROOMY, ROOMY, false);
        let now = Instant::now();
        let due = observe(&mut watcher, Some(&disk), &host, None, now);
        assert_eq!(
            due,
            [Trigger::Warning(Target::Disk(Space::Vm), Urgency::Warn)]
        );
        assert!(observe(&mut watcher, Some(&disk), &host, None, now + SECOND).is_empty());
        assert_eq!(
            observe(&mut watcher, Some(&disk), &host, None, now + REPEAT).len(),
            1
        );
    }

    #[test]
    fn a_vm_disk_at_99_percent_asks_to_clean_up_without_collecting() {
        let mut watcher = StorageWatcher::default();
        let disk = vm_disk(GIB / 2);
        let due = observe(
            &mut watcher,
            Some(&disk),
            &host(ROOMY, ROOMY, false),
            None,
            Instant::now(),
        );
        assert_eq!(
            due,
            [Trigger::Warning(
                Target::Disk(Space::Vm),
                Urgency::AskToClean
            )]
        );
    }

    #[test]
    fn one_disk_with_the_image_and_the_project_warns_once() {
        let mut watcher = StorageWatcher::default();
        let due = observe(
            &mut watcher,
            None,
            &host(150 * GIB, 150 * GIB, true),
            None,
            Instant::now(),
        );
        assert_eq!(
            due,
            [Trigger::Warning(
                Target::Disk(Space::ImageAndProject),
                Urgency::Warn
            )]
        );
    }

    #[test]
    fn the_image_disk_asks_below_eight_gib_and_collects_all_garbage_below_sixteen() {
        let mut watcher = StorageWatcher::default();
        let host = host(7 * GIB, ROOMY, false);
        let due = observe(&mut watcher, None, &host, None, Instant::now());
        assert_eq!(
            due,
            [
                Trigger::Warning(Target::Disk(Space::Image), Urgency::AskToClean),
                Trigger::Cleanup(Target::Disk(Space::Image)),
            ]
        );
        let sample = Sample {
            vm: None,
            host: &host,
            in_memory: None,
        };
        assert_eq!(
            due[1].cleanup(&sample),
            Some(Cleanup::CollectGarbage {
                space: Space::Image,
                volume: volume(4000 * GIB, 7 * GIB),
                max: None,
            })
        );
    }

    #[test]
    fn one_full_disk_with_the_image_and_the_project_collects_all_garbage() {
        let mut watcher = StorageWatcher::default();
        let host = host(7 * GIB, 7 * GIB, true);
        let due = observe(&mut watcher, None, &host, None, Instant::now());
        assert!(due.contains(&Trigger::Cleanup(Target::Disk(Space::ImageAndProject))));
        let sample = Sample {
            vm: None,
            host: &host,
            in_memory: None,
        };
        assert!(matches!(
            Trigger::Cleanup(Target::Disk(Space::ImageAndProject)).cleanup(&sample),
            Some(Cleanup::CollectGarbage {
                space: Space::ImageAndProject,
                max: None,
                ..
            })
        ));
    }

    #[test]
    fn the_image_disk_collects_below_one_percent_when_that_is_more_than_sixteen_gib() {
        let mut watcher = StorageWatcher::default();
        let due = observe(
            &mut watcher,
            None,
            &host(39 * GIB, ROOMY, false),
            None,
            Instant::now(),
        );
        assert!(due.contains(&Trigger::Cleanup(Target::Disk(Space::Image))));
        let mut watcher = StorageWatcher::default();
        let due = observe(
            &mut watcher,
            None,
            &host(41 * GIB, ROOMY, false),
            None,
            Instant::now(),
        );
        assert!(!due.contains(&Trigger::Cleanup(Target::Disk(Space::Image))));
    }

    #[test]
    fn the_project_disk_asks_below_two_gib_and_is_never_cleaned() {
        let mut watcher = StorageWatcher::default();
        let due = observe(
            &mut watcher,
            None,
            &host(ROOMY, GIB, false),
            None,
            Instant::now(),
        );
        assert_eq!(
            due,
            [Trigger::Warning(
                Target::Disk(Space::Project),
                Urgency::AskToClean
            )]
        );
    }

    #[test]
    fn files_in_memory_warn_past_one_gib_ask_past_a_fifth_and_are_deleted_past_a_quarter() {
        let host = host(ROOMY, ROOMY, false);
        let now = Instant::now();
        let warned = observe(
            &mut StorageWatcher::default(),
            None,
            &host,
            files(2 * GIB),
            now,
        );
        assert_eq!(
            warned,
            [Trigger::Warning(Target::FilesInMemory, Urgency::Warn)]
        );
        let asked = observe(
            &mut StorageWatcher::default(),
            None,
            &host,
            files(21 * GIB),
            now,
        );
        assert_eq!(
            asked,
            [Trigger::Warning(Target::FilesInMemory, Urgency::AskToClean)]
        );
        let deleted = observe(
            &mut StorageWatcher::default(),
            None,
            &host,
            files(26 * GIB),
            now,
        );
        let sample = Sample {
            vm: None,
            host: &host,
            in_memory: files(26 * GIB),
        };
        assert_eq!(
            deleted[1].cleanup(&sample),
            Some(Cleanup::DeleteFilesInMemory {
                used: 26 * GIB,
                memory: 100 * GIB,
                down_to: 15 * GIB,
            })
        );
    }

    #[test]
    fn a_condition_that_comes_back_within_the_repeat_interval_is_not_reported_again() {
        let mut watcher = StorageWatcher::default();
        let host = host(ROOMY, ROOMY, false);
        let now = Instant::now();
        assert_eq!(
            observe(&mut watcher, None, &host, files(2 * GIB), now).len(),
            1
        );
        assert!(observe(&mut watcher, None, &host, files(GIB / 2), now + SECOND).is_empty());
        assert!(observe(&mut watcher, None, &host, files(2 * GIB), now + 2 * SECOND).is_empty());
        assert_eq!(
            observe(&mut watcher, None, &host, files(2 * GIB), now + REPEAT).len(),
            1
        );
    }
}
