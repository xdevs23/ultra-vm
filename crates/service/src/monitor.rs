use crate::forecast::{Decision, Outlook};
use nix::errno::Errno;
use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::time::Duration;

const SYSTEM_PRESSURE: &str = "/proc/pressure/memory";

const CGROUP_ROOT: &str = "/sys/fs/cgroup";

// Linux takes a trigger as "<some|full> <stall us> <window us>" ended by a NUL, refuses windows
// under 500 ms, and from a writer without CAP_SYS_RESOURCE any window that is not a multiple of
// 2 s (Documentation/accounting/psi.rst).
const SYSTEM_TRIGGER: &[u8] = b"some 25000 500000\0";

const CGROUP_TRIGGER: &[u8] = b"some 25000 2000000\0";

const ALERT_BELOW_PCT: u64 = 20;

const EMERGENCY_PCT: u64 = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pace {
    Calm,
    Alert,
    Emergency,
}

impl Pace {
    pub fn of(outlook: &Outlook) -> Pace {
        let sample = &outlook.sample;
        if matches!(outlook.decision, Decision::Kill(_))
            || outlook.imminent
            || sample.available_at_most(EMERGENCY_PCT)
        {
            Pace::Emergency
        } else if sample.available_below(ALERT_BELOW_PCT) || outlook.falling || sample.pressure {
            Pace::Alert
        } else {
            Pace::Calm
        }
    }

    pub fn interval(self) -> Duration {
        match self {
            Pace::Calm => Duration::from_millis(1000),
            Pace::Alert => Duration::from_millis(200),
            Pace::Emergency => Duration::from_millis(150),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TriggerSource {
    System,
    Cgroup(PathBuf),
}

#[derive(Debug)]
pub struct Refusal {
    pub path: PathBuf,
    pub error: io::Error,
}

struct Trigger {
    file: File,
    source: TriggerSource,
}

pub struct Monitor {
    trigger: Option<Trigger>,
    refusals: Vec<Refusal>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Woke {
    pub pressure: bool,
    pub rung: bool,
}

fn arm(path: &Path, trigger: &[u8]) -> io::Result<File> {
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    file.write_all(trigger)?;
    Ok(file)
}

pub fn cgroup_of(proc_self_cgroup: &str) -> Option<PathBuf> {
    proc_self_cgroup
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .map(|path| PathBuf::from(path.trim_start_matches('/')))
}

pub fn pressure_files_from_the_top(root: &Path, cgroup: &Path) -> Vec<PathBuf> {
    let mut directory = root.to_path_buf();
    let mut files = vec![directory.join("memory.pressure")];
    for part in cgroup.components() {
        directory.push(part);
        files.push(directory.join("memory.pressure"));
    }
    files
}

impl Monitor {
    pub fn arm() -> Monitor {
        let mut refusals = Vec::new();
        match arm(Path::new(SYSTEM_PRESSURE), SYSTEM_TRIGGER) {
            Ok(file) => {
                return Monitor {
                    trigger: Some(Trigger {
                        file,
                        source: TriggerSource::System,
                    }),
                    refusals,
                }
            }
            Err(error) => refusals.push(Refusal {
                path: SYSTEM_PRESSURE.into(),
                error,
            }),
        }
        let cgroup = match fs::read_to_string("/proc/self/cgroup") {
            Ok(text) => cgroup_of(&text),
            Err(error) => {
                refusals.push(Refusal {
                    path: "/proc/self/cgroup".into(),
                    error,
                });
                None
            }
        };
        let files = cgroup
            .map(|cgroup| pressure_files_from_the_top(Path::new(CGROUP_ROOT), &cgroup))
            .unwrap_or_default();
        for path in files {
            match arm(&path, CGROUP_TRIGGER) {
                Ok(file) => {
                    return Monitor {
                        trigger: Some(Trigger {
                            file,
                            source: TriggerSource::Cgroup(path),
                        }),
                        refusals,
                    }
                }
                Err(error) => refusals.push(Refusal { path, error }),
            }
        }
        Monitor {
            trigger: None,
            refusals,
        }
    }

    pub fn source(&self) -> Option<&TriggerSource> {
        self.trigger.as_ref().map(|trigger| &trigger.source)
    }

    pub fn refusals(&self) -> &[Refusal] {
        &self.refusals
    }

    pub fn wait(&mut self, doorbell: &impl AsFd, timeout: Duration) -> Result<Woke, WaitError> {
        let timeout = PollTimeout::try_from(timeout)
            .map_err(|error| WaitError::Poll(io::Error::other(error)))?;
        let doorbell = PollFd::new(doorbell.as_fd(), PollFlags::POLLIN);
        let (pressure, failed, rung) = match &self.trigger {
            Some(trigger) => {
                let mut fds = [
                    doorbell,
                    PollFd::new(trigger.file.as_fd(), PollFlags::POLLPRI),
                ];
                if !wait_for(&mut fds, timeout).map_err(WaitError::Poll)? {
                    return Ok(Woke {
                        pressure: false,
                        rung: false,
                    });
                }
                let trigger = fds[1].revents().unwrap_or(PollFlags::empty());
                (
                    trigger.contains(PollFlags::POLLPRI),
                    trigger.intersects(PollFlags::POLLERR | PollFlags::POLLNVAL),
                    fds[0].any().unwrap_or(false),
                )
            }
            None => {
                let mut fds = [doorbell];
                let woke = wait_for(&mut fds, timeout).map_err(WaitError::Poll)?;
                (false, false, woke && fds[0].any().unwrap_or(false))
            }
        };
        if failed {
            self.trigger = None;
            return Err(WaitError::TriggerLost);
        }
        Ok(Woke { pressure, rung })
    }
}

fn wait_for(fds: &mut [PollFd<'_>], timeout: PollTimeout) -> io::Result<bool> {
    match poll(fds, timeout) {
        Ok(ready) => Ok(ready > 0),
        Err(Errno::EINTR) => Ok(false),
        Err(errno) => Err(errno.into()),
    }
}

#[derive(Debug)]
pub enum WaitError {
    TriggerLost,
    Poll(io::Error),
}

impl fmt::Display for WaitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WaitError::TriggerLost => write!(f, "the memory pressure trigger stopped working"),
            WaitError::Poll(error) => write!(f, "cannot wait for memory pressure: {error}"),
        }
    }
}

impl std::error::Error for WaitError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            WaitError::TriggerLost => None,
            WaitError::Poll(error) => Some(error),
        }
    }
}

impl fmt::Display for TriggerSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TriggerSource::System => write!(f, "{SYSTEM_PRESSURE}"),
            TriggerSource::Cgroup(path) => write!(f, "{}", path.display()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doorbell::Doorbell;
    use crate::forecast::{HostSample, KillReason, ReclaimReason};

    const GIB: u64 = 1 << 30;

    fn outlook(available_gib: u64, falling: bool, pressure: bool) -> Outlook {
        Outlook {
            decision: Decision::Calm,
            sample: HostSample {
                available: available_gib * GIB,
                total: 100 * GIB,
                pressure,
            },
            falling,
            imminent: false,
        }
    }

    #[test]
    fn a_calm_host_is_sampled_once_a_second() {
        assert_eq!(Pace::of(&outlook(20, false, false)), Pace::Calm);
        assert_eq!(Pace::Calm.interval(), Duration::from_millis(1000));
    }

    #[test]
    fn little_memory_a_fall_or_pressure_samples_five_times_a_second() {
        assert_eq!(Pace::of(&outlook(19, false, false)), Pace::Alert);
        assert_eq!(Pace::of(&outlook(50, true, false)), Pace::Alert);
        assert_eq!(Pace::of(&outlook(50, false, true)), Pace::Alert);
        let reclaiming = Outlook {
            decision: Decision::Reclaim(ReclaimReason::Low {
                available: 12 * GIB,
            }),
            ..outlook(12, false, false)
        };
        assert_eq!(Pace::of(&reclaiming), Pace::Alert);
        assert_eq!(Pace::Alert.interval(), Duration::from_millis(200));
    }

    #[test]
    fn the_last_memory_or_a_coming_crash_samples_every_150_ms() {
        assert_eq!(Pace::of(&outlook(6, false, false)), Pace::Emergency);
        let imminent = Outlook {
            imminent: true,
            ..outlook(50, true, false)
        };
        assert_eq!(Pace::of(&imminent), Pace::Emergency);
        let killing = Outlook {
            decision: Decision::Kill(KillReason::Floor { available: 3 * GIB }),
            ..outlook(3, false, false)
        };
        assert_eq!(Pace::of(&killing), Pace::Emergency);
        assert_eq!(Pace::Emergency.interval(), Duration::from_millis(150));
    }

    #[test]
    fn the_unified_cgroup_is_read_and_cgroup_v1_lines_are_ignored() {
        let text = "12:memory:/legacy\n0::/user.slice/user-1000.slice/session-2.scope\n";
        assert_eq!(
            cgroup_of(text),
            Some(PathBuf::from("user.slice/user-1000.slice/session-2.scope"))
        );
        assert_eq!(cgroup_of("12:memory:/legacy\n"), None);
        assert_eq!(cgroup_of("0::/\n"), Some(PathBuf::new()));
    }

    #[test]
    fn pressure_files_are_tried_from_the_root_cgroup_down() {
        let files = pressure_files_from_the_top(
            Path::new("/sys/fs/cgroup"),
            Path::new("user.slice/user-1000.slice"),
        );
        assert_eq!(
            files,
            vec![
                PathBuf::from("/sys/fs/cgroup/memory.pressure"),
                PathBuf::from("/sys/fs/cgroup/user.slice/memory.pressure"),
                PathBuf::from("/sys/fs/cgroup/user.slice/user-1000.slice/memory.pressure"),
            ]
        );
    }

    #[test]
    fn a_trigger_is_armed_or_every_refusal_is_named() {
        let mut monitor = Monitor::arm();
        assert!(monitor.source().is_some() || !monitor.refusals().is_empty());
        let doorbell = Doorbell::new().unwrap();
        doorbell.ring().unwrap();
        let woke = monitor.wait(&doorbell, Duration::ZERO).unwrap();
        assert!(woke.rung);
        doorbell.answer().unwrap();
    }

    #[test]
    fn a_cgroup_trigger_with_a_two_second_window_arms_wherever_it_may_be_written() {
        let cgroup = cgroup_of(&fs::read_to_string("/proc/self/cgroup").unwrap()).unwrap();
        let attempts: Vec<io::Result<File>> =
            pressure_files_from_the_top(Path::new(CGROUP_ROOT), &cgroup)
                .iter()
                .map(|path| arm(path, CGROUP_TRIGGER))
                .collect();
        assert!(attempts.iter().all(|attempt| match attempt {
            Ok(_) => true,
            Err(error) => error.kind() == io::ErrorKind::PermissionDenied,
        }));
        let armed = attempts.into_iter().find_map(Result::ok);
        if let Some(armed) = armed {
            let mut fds = [PollFd::new(armed.as_fd(), PollFlags::POLLPRI)];
            assert!(poll(&mut fds, PollTimeout::ZERO).is_ok());
        }
    }

    #[test]
    fn a_wait_without_a_ring_or_pressure_times_out_quietly() {
        let mut monitor = Monitor {
            trigger: None,
            refusals: Vec::new(),
        };
        let doorbell = Doorbell::new().unwrap();
        assert_eq!(
            monitor.wait(&doorbell, Duration::from_millis(1)).unwrap(),
            Woke {
                pressure: false,
                rung: false
            }
        );
    }
}
