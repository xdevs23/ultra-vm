use isolated_vm_service::cluster::{self, Cluster, LeaderLock, SERVICE_VERSION};
use isolated_vm_service::coordinator::Reach;
use isolated_vm_service::doorbell::Doorbell;
use isolated_vm_service::log;
use isolated_vm_service::peers::{Peers, Role};
use isolated_vm_service::vm_requests::VmRequests;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

const JOIN_AGAIN_AFTER: Duration = Duration::from_secs(5);

pub struct Joining<'a> {
    pub peers: &'a Peers,
    pub entry: &'a Path,
    pub requests: &'a VmRequests,
    pub doorbell: &'a Arc<Doorbell>,
}

impl Joining<'_> {
    fn join(&self, now: Instant, failed_before: bool) -> Membership {
        let Some(vm_id) = self.peers.vm_id() else {
            return Membership::AwaitingEntry;
        };
        match Cluster::join(
            self.entry,
            SERVICE_VERSION,
            self.requests.clone(),
            Arc::clone(self.doorbell),
        ) {
            Ok(cluster) => {
                if failed_before {
                    log!("this VM joined its peers again in rescuing the host from running out of memory");
                }
                Membership::Joined(cluster)
            }
            Err(error) => {
                if !failed_before {
                    log!(
                        "this VM cannot join its peers, so it rescues the host from running out of memory on its own while no other VM leads, and tries to join every {} s: {error}",
                        JOIN_AGAIN_AFTER.as_secs()
                    );
                }
                let lock = cluster::leader_lock_of(self.entry)
                    .inspect_err(|error| {
                        if !failed_before {
                            log!("this VM cannot tell whether another VM leads, so it does not rescue the host on its own: {error}");
                        }
                    })
                    .ok();
                Membership::Alone(Alone::new(vm_id, now + JOIN_AGAIN_AFTER, lock))
            }
        }
    }
}

pub struct Alone {
    vm_id: String,
    join_again_at: Instant,
    lock: Option<LeaderLock>,
    lock_failed: bool,
}

impl Alone {
    fn new(vm_id: String, join_again_at: Instant, lock: Option<LeaderLock>) -> Self {
        Alone {
            vm_id,
            join_again_at,
            lock,
            lock_failed: false,
        }
    }

    fn lead(&mut self, act: impl FnOnce(Reach<'_>)) {
        let Some(lock) = self.lock.as_mut() else {
            return;
        };
        match lock.try_acquire() {
            Ok(true) => {
                self.lock_failed = false;
                act(Reach::ThisVm { vm_id: &self.vm_id });
                if let Err(error) = lock.release() {
                    log!("cannot unlock the memory leader lock, so it is freed only as it closes: {error}");
                }
            }
            Ok(false) => self.lock_failed = false,
            Err(error) => {
                if !self.lock_failed {
                    self.lock_failed = true;
                    log!("cannot take the memory leader lock, so this VM does not rescue the host on its own until it can: {error}");
                }
            }
        }
    }
}

pub enum Membership {
    AwaitingEntry,
    Auxiliary,
    Joined(Cluster),
    Alone(Alone),
}

impl Membership {
    pub fn settle(self, joining: &Joining<'_>, now: Instant) -> Self {
        match self {
            Membership::AwaitingEntry => match joining.peers.role() {
                None => Membership::AwaitingEntry,
                Some(Role::Auxiliary) => Membership::Auxiliary,
                Some(Role::Session) => joining.join(now, false),
            },
            Membership::Joined(cluster) if !cluster.is_running() => {
                drop(cluster);
                joining.join(now, false)
            }
            Membership::Alone(alone) if now >= alone.join_again_at => joining.join(now, true),
            settled @ (Membership::Auxiliary | Membership::Joined(_) | Membership::Alone(_)) => {
                settled
            }
        }
    }

    pub fn lead(&mut self, act: impl FnOnce(Reach<'_>)) {
        match self {
            Membership::Joined(cluster) => cluster
                .lead(|cluster| act(Reach::Cluster(cluster)))
                .unwrap_or_default(),
            Membership::Alone(alone) => alone.lead(act),
            Membership::AwaitingEntry | Membership::Auxiliary => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn lock_path() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("membership-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir.join("memory-leader.lock")
    }

    #[test]
    fn a_vm_alone_acts_only_while_it_holds_the_lock_no_elected_leader_holds() {
        let path = lock_path();
        let mut elected = LeaderLock::new(path.clone());
        let mut alone = Membership::Alone(Alone::new(
            "a".into(),
            Instant::now(),
            Some(LeaderLock::new(path.clone())),
        ));
        assert!(elected.try_acquire().unwrap());
        let mut acted = 0;
        alone.lead(|_| acted += 1);
        assert_eq!(acted, 0);

        elected.release().unwrap();
        alone.lead(|reach| {
            assert!(matches!(reach, Reach::ThisVm { vm_id: "a" }));
            assert!(!LeaderLock::new(path.clone()).try_acquire().unwrap());
            acted += 1;
        });
        assert_eq!(acted, 1);
        assert!(elected.try_acquire().unwrap());
        elected.release().unwrap();
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
}
