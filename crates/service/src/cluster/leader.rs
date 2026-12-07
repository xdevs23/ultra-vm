use std::cmp::{Ordering, Reverse};
use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rank {
    pub service_version: u32,
    pub vm_id: String,
}

impl Ord for Rank {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.service_version, Reverse(&self.vm_id))
            .cmp(&(other.service_version, Reverse(&other.vm_id)))
    }
}

impl PartialOrd for Rank {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

enum Hold {
    Released,
    Contending(File),
    Held(File),
}

pub struct LeaderLock {
    path: PathBuf,
    hold: Hold,
}

impl LeaderLock {
    pub fn new(path: PathBuf) -> Self {
        LeaderLock {
            path,
            hold: Hold::Released,
        }
    }

    pub fn is_held(&self) -> bool {
        matches!(self.hold, Hold::Held(_))
    }

    pub fn try_acquire(&mut self) -> io::Result<bool> {
        self.contend()?;
        Ok(self.is_held())
    }

    pub fn contend(&mut self) -> io::Result<()> {
        let file = match std::mem::replace(&mut self.hold, Hold::Released) {
            Hold::Held(file) => {
                self.hold = Hold::Held(file);
                return Ok(());
            }
            Hold::Contending(file) => file,
            Hold::Released => OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(&self.path)?,
        };
        match file.try_lock() {
            Ok(()) => self.hold = Hold::Held(file),
            Err(TryLockError::WouldBlock) => self.hold = Hold::Contending(file),
            Err(TryLockError::Error(error)) => return Err(error),
        }
        Ok(())
    }

    pub fn release(&mut self) -> io::Result<()> {
        match std::mem::replace(&mut self.hold, Hold::Released) {
            // inotify reports the close before the kernel drops the flock of the closed file.
            Hold::Held(file) => file.unlock(),
            Hold::Contending(_) | Hold::Released => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rank(service_version: u32, vm_id: &str) -> Rank {
        Rank {
            service_version,
            vm_id: vm_id.into(),
        }
    }

    #[test]
    fn a_newer_service_outranks_any_older_one_and_the_lower_id_breaks_ties() {
        let mut ranks = vec![rank(1, "a"), rank(2, "z"), rank(1, "b"), rank(2, "y")];
        ranks.sort();
        assert_eq!(
            ranks,
            vec![rank(1, "b"), rank(1, "a"), rank(2, "z"), rank(2, "y")]
        );
    }

    fn lock_path() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "leader-lock-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("memory-leader.lock")
    }

    #[test]
    fn one_holder_at_a_time_and_a_release_hands_it_over() {
        let path = lock_path();
        let mut first = LeaderLock::new(path.clone());
        let mut second = LeaderLock::new(path.clone());
        first.contend().unwrap();
        second.contend().unwrap();
        assert!(first.is_held());
        assert!(!second.is_held());
        first.release().unwrap();
        second.contend().unwrap();
        assert!(second.is_held());
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
}
