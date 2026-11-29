use crate::processes::Resident;
use crate::session::SOCKET_VARIABLE as SESSION_SOCKET;
use procfs::process::{all_processes, FDTarget, Process};
use procfs::ProcError;
use rustix::process::{getpid, pidfd_open, pidfd_send_signal, Pid, PidfdFlags, Signal};
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

const SESSION_PROGRAMS: &str = "ISOLATED_VM_SESSION_PROGRAMS";
const PROTECTED_PACKAGES: &str = "ISOLATED_VM_PROTECTED_PACKAGES";

pub struct Protection {
    session_programs: Vec<PathBuf>,
    packages: Vec<PathBuf>,
    session_socket: PathBuf,
}

#[derive(Debug)]
pub enum ProtectionError {
    Unset(&'static str),
    Unresolvable(PathBuf, io::Error),
}

impl fmt::Display for ProtectionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProtectionError::Unset(name) => write!(f, "no {name} is configured"),
            ProtectionError::Unresolvable(path, error) => {
                write!(f, "cannot resolve {}: {error}", path.display())
            }
        }
    }
}

impl std::error::Error for ProtectionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ProtectionError::Unset(_) => None,
            ProtectionError::Unresolvable(_, error) => Some(error),
        }
    }
}

fn resolve(path: PathBuf) -> Result<PathBuf, ProtectionError> {
    path.canonicalize()
        .map_err(|error| ProtectionError::Unresolvable(path, error))
}

impl Protection {
    pub fn from_env() -> Result<Self, ProtectionError> {
        let session_programs =
            std::env::var_os(SESSION_PROGRAMS).ok_or(ProtectionError::Unset(SESSION_PROGRAMS))?;
        let packages = std::env::var_os(PROTECTED_PACKAGES)
            .ok_or(ProtectionError::Unset(PROTECTED_PACKAGES))?;
        Ok(Protection {
            session_programs: std::env::split_paths(&session_programs)
                .map(resolve)
                .collect::<Result<_, _>>()?,
            packages: std::env::split_paths(&packages)
                .map(resolve)
                .collect::<Result<_, _>>()?,
            session_socket: std::env::var_os(SESSION_SOCKET)
                .ok_or(ProtectionError::Unset(SESSION_SOCKET))?
                .into(),
        })
    }

    fn protects_program(&self, program: &Path) -> bool {
        self.packages
            .iter()
            .any(|package| program.starts_with(package))
    }

    fn protected(&self, candidates: &[Candidate], own: Pid) -> HashSet<Pid> {
        let parents: HashMap<Pid, Pid> = candidates
            .iter()
            .filter_map(|candidate| Some((candidate.pid, candidate.parent?)))
            .collect();
        let session_masters: HashSet<Pid> = candidates
            .iter()
            .filter(|candidate| candidate.holds_session_socket)
            .map(|candidate| candidate.pid)
            .collect();
        let sessions: HashSet<Pid> = candidates
            .iter()
            .filter(|candidate| {
                self.session_programs
                    .iter()
                    .any(|program| candidate.runs(program))
            })
            .map(|candidate| candidate.pid)
            .collect();
        let packaged = candidates
            .iter()
            .filter(|candidate| {
                candidate
                    .program
                    .as_deref()
                    .is_some_and(|program| self.protects_program(program))
            })
            .map(|candidate| candidate.pid);
        let mut protected: HashSet<Pid> = HashSet::from([Pid::INIT, own]);
        protected.extend(packaged);
        for &session in &sessions {
            let ancestors = ancestors(session, &parents);
            if ancestors.iter().any(|ancestor| sessions.contains(ancestor))
                || !ancestors
                    .iter()
                    .any(|ancestor| session_masters.contains(ancestor))
            {
                continue;
            }
            protected.insert(session);
            protected.extend(ancestors);
        }
        protected
    }
}

fn ancestors(pid: Pid, parents: &HashMap<Pid, Pid>) -> Vec<Pid> {
    let mut chain = Vec::new();
    let mut current = pid;
    while let Some(&parent) = parents.get(&current) {
        if parent == pid || chain.contains(&parent) {
            break;
        }
        chain.push(parent);
        current = parent;
    }
    chain
}

struct Candidate {
    pid: Pid,
    parent: Option<Pid>,
    started: u64,
    program: Option<PathBuf>,
    name: String,
    resident: u64,
    holds_session_socket: bool,
}

impl Candidate {
    fn read(process: &Process, page: u64, session_sockets: &HashSet<u64>) -> Option<Self> {
        let stat = process.stat().ok()?;
        Some(Candidate {
            pid: Pid::from_raw(process.pid)?,
            parent: Pid::from_raw(stat.ppid),
            started: stat.starttime,
            program: process.exe().ok(),
            resident: process.statm().ok()?.resident * page,
            name: stat.comm,
            holds_session_socket: holds_any_socket(process, session_sockets),
        })
    }

    fn runs(&self, program: &Path) -> bool {
        self.program.as_deref() == Some(program)
    }
}

fn choose<'a>(
    candidates: &'a [Candidate],
    protection: &Protection,
    own: Pid,
) -> Option<&'a Candidate> {
    let protected = protection.protected(candidates, own);
    candidates
        .iter()
        .filter(|candidate| candidate.resident > 0 && !protected.contains(&candidate.pid))
        .max_by_key(|candidate| (candidate.resident, Reverse(candidate.pid.as_raw_nonzero())))
}

#[derive(Debug)]
pub enum StopError {
    List(ProcError),
    Open(io::Error),
    Confirm(ProcError),
    Replaced,
    Signal(io::Error),
}

impl fmt::Display for StopError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StopError::List(error) => write!(f, "cannot list the processes: {error}"),
            StopError::Open(error) => write!(f, "cannot open the chosen process: {error}"),
            StopError::Confirm(error) => write!(f, "cannot confirm the chosen process: {error}"),
            StopError::Replaced => write!(f, "the chosen process ended before it was stopped"),
            StopError::Signal(error) => write!(f, "cannot stop the chosen process: {error}"),
        }
    }
}

impl std::error::Error for StopError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            StopError::List(error) | StopError::Confirm(error) => Some(error),
            StopError::Open(error) | StopError::Signal(error) => Some(error),
            StopError::Replaced => None,
        }
    }
}

fn holds_any_socket(process: &Process, sockets: &HashSet<u64>) -> bool {
    process.fd().is_ok_and(|descriptors| {
        descriptors
            .flatten()
            .any(|descriptor| matches!(descriptor.target, FDTarget::Socket(inode) if sockets.contains(&inode)))
    })
}

fn sockets_bound_to(path: &Path) -> Result<HashSet<u64>, ProcError> {
    Ok(procfs::net::unix()?
        .into_iter()
        .filter(|socket| socket.path.as_deref() == Some(path))
        .map(|socket| socket.inode)
        .collect())
}

fn candidates(protection: &Protection) -> Result<Vec<Candidate>, ProcError> {
    let page = procfs::page_size();
    let session_sockets = sockets_bound_to(&protection.session_socket)?;
    Ok(all_processes()?
        .flatten()
        .filter_map(|process| Candidate::read(&process, page, &session_sockets))
        .collect())
}

pub fn largest_stoppable(protection: &Protection) -> Option<u64> {
    let candidates = candidates(protection).ok()?;
    choose(&candidates, protection, getpid()).map(|candidate| candidate.resident)
}

pub fn stop_largest(protection: &Protection) -> Result<Option<Resident>, StopError> {
    let candidates = candidates(protection).map_err(StopError::List)?;
    let Some(victim) = choose(&candidates, protection, getpid()) else {
        return Ok(None);
    };
    let pid = victim.pid.as_raw_nonzero().get();
    let pidfd = pidfd_open(victim.pid, PidfdFlags::empty())
        .map_err(|errno| StopError::Open(errno.into()))?;
    let started = Process::new(pid)
        .and_then(|process| process.stat())
        .map_err(StopError::Confirm)?
        .starttime;
    if started != victim.started {
        return Err(StopError::Replaced);
    }
    pidfd_send_signal(&pidfd, Signal::KILL).map_err(|errno| StopError::Signal(errno.into()))?;
    Ok(Some(Resident {
        pid,
        binary: victim.program.clone(),
        name: Some(victim.name.clone()),
        resident: victim.resident,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SESSION: &str = "/nix/store/session/bin/session";
    const OTHER_SESSION: &str = "/nix/store/other-session/bin/other-session";
    const VOIDPORT: &str = "/nix/store/voidport";
    const MIB: u64 = 1 << 20;

    fn pid(raw: i32) -> Pid {
        Pid::from_raw(raw).unwrap()
    }

    fn protection() -> Protection {
        Protection {
            session_programs: vec![SESSION.into(), OTHER_SESSION.into()],
            packages: vec![VOIDPORT.into()],
            session_socket: "/tmp/session.dtach".into(),
        }
    }

    fn process(raw: i32, parent: i32, program: &str, resident_mib: u64) -> Candidate {
        Candidate {
            pid: pid(raw),
            parent: Pid::from_raw(parent),
            started: 0,
            program: Some(program.into()),
            name: program.rsplit('/').next().unwrap().into(),
            resident: resident_mib * MIB,
            holds_session_socket: false,
        }
    }

    fn session_master(raw: i32, parent: i32) -> Candidate {
        Candidate {
            holds_session_socket: true,
            ..process(raw, parent, "/nix/store/dtach/bin/dtach", 1)
        }
    }

    fn chosen(candidates: &[Candidate]) -> Option<i32> {
        choose(candidates, &protection(), pid(2))
            .map(|candidate| candidate.pid.as_raw_nonzero().get())
    }

    #[test]
    fn the_session_and_the_processes_it_runs_under_are_spared() {
        let session = [
            process(1, 0, "/nix/store/systemd/lib/systemd/systemd", 9000),
            Candidate {
                resident: 8000 * MIB,
                ..session_master(10, 1)
            },
            process(11, 10, "/nix/store/bash/bin/bash", 7000),
            process(12, 11, SESSION, 6000),
            process(13, 12, "/nix/store/bash/bin/bash", 5),
            process(14, 13, "/nix/store/node/bin/node", 3000),
        ];
        assert_eq!(chosen(&session), Some(14));
    }

    #[test]
    fn a_session_program_that_the_session_started_can_be_stopped() {
        let nested = [
            session_master(10, 1),
            process(12, 10, SESSION, 100),
            process(13, 12, "/nix/store/bash/bin/bash", 5),
            process(14, 13, SESSION, 3000),
        ];
        assert_eq!(chosen(&nested), Some(14));
    }

    #[test]
    fn any_session_program_can_be_the_session() {
        let session = [
            session_master(10, 1),
            process(12, 10, OTHER_SESSION, 6000),
            process(13, 12, "/nix/store/bash/bin/bash", 5),
            process(14, 13, "/nix/store/node/bin/node", 3000),
        ];
        assert_eq!(chosen(&session), Some(14));
    }

    #[test]
    fn a_session_program_that_another_one_started_can_be_stopped() {
        let nested = [
            session_master(10, 1),
            process(12, 10, SESSION, 100),
            process(13, 12, OTHER_SESSION, 3000),
        ];
        assert_eq!(chosen(&nested), Some(13));
    }

    #[test]
    fn a_session_program_outside_the_session_can_be_stopped() {
        let detached = [
            session_master(10, 1),
            process(12, 10, SESSION, 100),
            process(13, 1, OTHER_SESSION, 3000),
        ];
        assert_eq!(chosen(&detached), Some(13));
    }

    #[test]
    fn without_a_session_master_no_session_program_is_spared() {
        let unattached = [process(12, 1, SESSION, 100)];
        assert_eq!(chosen(&unattached), Some(12));
    }

    #[test]
    fn share_clients_and_the_guest_service_are_spared() {
        let processes = [
            process(
                2,
                1,
                "/nix/store/guest-service/bin/isolated-vm-guest-service",
                9000,
            ),
            process(20, 1, "/nix/store/voidport/bin/voidport", 8000),
            process(30, 1, "/nix/store/docker/bin/dockerd", 200),
        ];
        assert_eq!(chosen(&processes), Some(30));
    }

    #[test]
    fn nothing_is_chosen_when_every_process_is_spared() {
        let processes = [
            process(1, 0, "/nix/store/systemd/lib/systemd/systemd", 90),
            session_master(10, 1),
            process(12, 10, SESSION, 6000),
        ];
        assert_eq!(chosen(&processes), None);
    }

    #[test]
    fn a_tie_goes_to_the_lower_pid() {
        let processes = [
            process(41, 1, "/nix/store/cc/bin/cc", 500),
            process(40, 1, "/nix/store/cc/bin/cc", 500),
        ];
        assert_eq!(chosen(&processes), Some(40));
    }
}
