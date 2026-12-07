use crate::processes::{JobSummary, Resident};
use crate::session::SOCKET_VARIABLE as SESSION_SOCKET;
use procfs::process::{all_processes, FDInfo, FDTarget, Process};
use procfs::{ProcError, ProcResult};
use rustix::io::Errno;
use rustix::process::{getpid, pidfd_open, pidfd_send_signal, Pid, PidfdFlags, Signal};
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

const SESSION_PROGRAMS: &str = "ISOLATED_VM_SESSION_PROGRAMS";
const PROTECTED_PACKAGES: &str = "ISOLATED_VM_PROTECTED_PACKAGES";

const PROPORTIONAL_SET_SIZE: &str = "Pss";

const LONGEST_SWEEP_FOR_FORKS: usize = 4;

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

    fn protects_fork(&self, program: Option<&Path>) -> bool {
        program.is_none_or(|program| self.protects_program(program))
    }

    fn protected(&self, candidates: &[Candidate], own: Pid) -> HashSet<Pid> {
        let parents: HashMap<Pid, Pid> = candidates
            .iter()
            .filter_map(|candidate| Some((candidate.pid, candidate.parent?)))
            .collect();
        let session_masters: HashSet<Pid> = candidates
            .iter()
            .filter(|candidate| candidate.session_socket != SessionSocket::NotHeld)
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
        let unreadable: HashSet<Pid> = candidates
            .iter()
            .filter(|candidate| candidate.program.is_none())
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
        protected.extend(&unreadable);
        for &master in &session_masters {
            protected.insert(master);
            protected.extend(ancestors(master, &parents));
        }
        for &session in sessions.union(&unreadable) {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionSocket {
    Held,
    NotHeld,
    Unreadable,
}

struct Candidate {
    pid: Pid,
    parent: Option<Pid>,
    started: u64,
    program: Option<PathBuf>,
    name: String,
    resident_share: u64,
    session_socket: SessionSocket,
}

struct Stoppable {
    pid: Pid,
    started: u64,
    process: Resident,
}

fn proportional_set_size(process: &Process) -> Option<u64> {
    process
        .smaps_rollup()
        .ok()?
        .memory_map_rollup
        .iter()
        .find_map(|rollup| rollup.extension.map.get(PROPORTIONAL_SET_SIZE).copied())
}

fn resident_share(process: &Process, page: u64) -> u64 {
    proportional_set_size(process)
        .or_else(|| Some(process.statm().ok()?.resident * page))
        .unwrap_or(0)
}

impl Candidate {
    fn read(process: &Process, page: u64, session_sockets: &HashSet<u64>) -> Option<Self> {
        let stat = process.stat().ok()?;
        Some(Candidate {
            pid: Pid::from_raw(process.pid)?,
            parent: Pid::from_raw(stat.ppid),
            started: stat.starttime,
            program: process.exe().ok(),
            resident_share: resident_share(process, page),
            name: stat.comm,
            session_socket: session_socket(process.fd(), session_sockets),
        })
    }

    fn stoppable(&self) -> Stoppable {
        Stoppable {
            pid: self.pid,
            started: self.started,
            process: self.resident(),
        }
    }

    fn runs(&self, program: &Path) -> bool {
        self.program.as_deref() == Some(program)
    }

    fn resident(&self) -> Resident {
        Resident {
            pid: self.pid.as_raw_nonzero().get(),
            binary: self.program.clone(),
            name: Some(self.name.clone()),
            resident: self.resident_share,
        }
    }
}

fn session_socket(
    descriptors: ProcResult<impl Iterator<Item = ProcResult<FDInfo>>>,
    sockets: &HashSet<u64>,
) -> SessionSocket {
    let descriptors = match descriptors {
        Ok(descriptors) => descriptors,
        Err(ProcError::NotFound(_)) => return SessionSocket::NotHeld,
        Err(_) => return SessionSocket::Unreadable,
    };
    let mut held = SessionSocket::NotHeld;
    for descriptor in descriptors {
        match descriptor {
            Ok(FDInfo {
                target: FDTarget::Socket(inode),
                ..
            }) if sockets.contains(&inode) => return SessionSocket::Held,
            Ok(_) | Err(ProcError::NotFound(_)) => {}
            Err(_) => held = SessionSocket::Unreadable,
        }
    }
    held
}

fn sockets_bound_to(path: &Path) -> Result<HashSet<u64>, ProcError> {
    Ok(procfs::net::unix()?
        .into_iter()
        .filter(|socket| socket.path.as_deref() == Some(path))
        .map(|socket| socket.inode)
        .collect())
}

struct Job<'a> {
    members: Vec<&'a Candidate>,
    total_resident: u64,
}

impl Job<'_> {
    fn root_pid(&self) -> Option<Pid> {
        self.members.first().map(|root| root.pid)
    }

    fn summary(&self) -> Option<JobSummary> {
        let largest = self
            .members
            .iter()
            .max_by_key(|member| (member.resident_share, Reverse(member.pid.as_raw_nonzero())))?;
        Some(JobSummary {
            total_resident: self.total_resident,
            process_count: self.members.len(),
            largest: largest.resident(),
        })
    }
}

fn job_root<'a>(candidate: &'a Candidate, killable: &HashMap<Pid, &'a Candidate>) -> &'a Candidate {
    let mut root = candidate;
    for _ in 0..killable.len() {
        match root.parent.and_then(|parent| killable.get(&parent)) {
            Some(parent) if parent.pid != candidate.pid => root = parent,
            _ => break,
        }
    }
    root
}

fn top_down<'a>(root: &'a Candidate, members: &[&'a Candidate]) -> Vec<&'a Candidate> {
    let mut children: HashMap<Pid, Vec<&'a Candidate>> = HashMap::new();
    for &member in members.iter().filter(|member| member.pid != root.pid) {
        if let Some(parent) = member.parent {
            children.entry(parent).or_default().push(member);
        }
    }
    let mut ordered = vec![root];
    let mut next = 0;
    while let Some(&parent) = ordered.get(next) {
        if let Some(mut siblings) = children.remove(&parent.pid) {
            siblings.sort_by_key(|child| child.pid.as_raw_nonzero());
            ordered.extend(siblings);
        }
        next += 1;
    }
    ordered
}

fn jobs<'a>(candidates: &'a [Candidate], protected: &HashSet<Pid>) -> Vec<Job<'a>> {
    let killable: HashMap<Pid, &Candidate> = candidates
        .iter()
        .filter(|candidate| !protected.contains(&candidate.pid))
        .map(|candidate| (candidate.pid, candidate))
        .collect();
    let mut grouped: HashMap<Pid, (&Candidate, Vec<&Candidate>)> = HashMap::new();
    for &candidate in killable.values() {
        let root = job_root(candidate, &killable);
        grouped
            .entry(root.pid)
            .or_insert_with(|| (root, Vec::new()))
            .1
            .push(candidate);
    }
    grouped
        .into_values()
        .map(|(root, members)| Job {
            total_resident: members.iter().map(|member| member.resident_share).sum(),
            members: top_down(root, &members),
        })
        .collect()
}

fn heaviest_job<'a>(candidates: &'a [Candidate], protected: &HashSet<Pid>) -> Option<Job<'a>> {
    jobs(candidates, protected)
        .into_iter()
        .filter(|job| job.total_resident > 0)
        .max_by_key(|job| {
            (
                job.total_resident,
                Reverse(job.root_pid().map(Pid::as_raw_nonzero)),
            )
        })
}

#[derive(Debug)]
pub enum KillFailure {
    Gone,
    Replaced,
    Open(io::Error),
    Confirm(ProcError),
    Signal(io::Error),
    LeftFrozen(io::Error),
}

impl KillFailure {
    pub fn left_it_running(&self) -> bool {
        !matches!(self, KillFailure::Gone | KillFailure::Replaced)
    }
}

impl fmt::Display for KillFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            KillFailure::Gone => write!(f, "it ended before it was stopped"),
            KillFailure::Replaced => write!(f, "another process took its pid"),
            KillFailure::Open(error) => write!(f, "cannot open it: {error}"),
            KillFailure::Confirm(error) => write!(f, "cannot confirm it: {error}"),
            KillFailure::Signal(error) => write!(f, "cannot stop it: {error}"),
            KillFailure::LeftFrozen(error) => {
                write!(
                    f,
                    "it was paused but neither killed nor let run on: {error}"
                )
            }
        }
    }
}

impl std::error::Error for KillFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            KillFailure::Confirm(error) => Some(error),
            KillFailure::Open(error)
            | KillFailure::Signal(error)
            | KillFailure::LeftFrozen(error) => Some(error),
            KillFailure::Gone | KillFailure::Replaced => None,
        }
    }
}

#[derive(Debug)]
pub struct Missed {
    pub process: Resident,
    pub failure: KillFailure,
}

#[derive(Debug)]
pub struct StoppedJob {
    pub stopped: Vec<Resident>,
    pub missed: Vec<Missed>,
    pub unswept: Option<ProcError>,
}

struct Frozen {
    pidfd: OwnedFd,
    process: Resident,
}

fn freeze(member: &Stoppable) -> Result<OwnedFd, KillFailure> {
    let pidfd = pidfd_open(member.pid, PidfdFlags::empty()).map_err(|errno| match errno {
        Errno::SRCH => KillFailure::Gone,
        errno => KillFailure::Open(errno.into()),
    })?;
    let started = Process::new(member.pid.as_raw_nonzero().get())
        .and_then(|process| process.stat())
        .map_err(|error| match error {
            ProcError::NotFound(_) => KillFailure::Gone,
            error => KillFailure::Confirm(error),
        })?
        .starttime;
    if started != member.started {
        return Err(KillFailure::Replaced);
    }
    signal(&pidfd, Signal::STOP)?;
    Ok(pidfd)
}

fn signal(pidfd: &OwnedFd, signal: Signal) -> Result<(), KillFailure> {
    pidfd_send_signal(pidfd, signal).map_err(|errno| match errno {
        Errno::SRCH => KillFailure::Gone,
        errno => KillFailure::Signal(errno.into()),
    })
}

struct Freezer {
    frozen: Vec<Frozen>,
    missed: Vec<Missed>,
    frozen_pids: HashSet<Pid>,
}

impl Freezer {
    fn freeze_top_down(&mut self, members: impl IntoIterator<Item = Stoppable>) {
        for member in members {
            match freeze(&member) {
                Ok(pidfd) => {
                    self.frozen_pids.insert(member.pid);
                    self.frozen.push(Frozen {
                        pidfd,
                        process: member.process,
                    });
                }
                Err(failure) => self.missed.push(Missed {
                    process: member.process,
                    failure,
                }),
            }
        }
    }

    fn kill(self) -> (Vec<Resident>, Vec<Missed>) {
        let mut stopped = Vec::new();
        let mut missed = self.missed;
        for Frozen { pidfd, process } in self.frozen {
            match signal(&pidfd, Signal::KILL) {
                Ok(()) => stopped.push(process),
                Err(KillFailure::Gone) => missed.push(Missed {
                    process,
                    failure: KillFailure::Gone,
                }),
                Err(failure) => {
                    let failure = match signal(&pidfd, Signal::CONT) {
                        Err(KillFailure::Signal(error)) => KillFailure::LeftFrozen(error),
                        Ok(()) | Err(_) => failure,
                    };
                    missed.push(Missed { process, failure });
                }
            }
        }
        stopped.sort_by_key(|process| (Reverse(process.resident), process.pid));
        (stopped, missed)
    }
}

fn forks_of(frozen: &HashSet<Pid>) -> Result<Vec<Stoppable>, ProcError> {
    let page = procfs::page_size();
    Ok(all_processes()?
        .flatten()
        .filter_map(|process| {
            let stat = process.stat().ok()?;
            let pid = Pid::from_raw(process.pid)?;
            let forked = Pid::from_raw(stat.ppid).is_some_and(|parent| frozen.contains(&parent))
                && !frozen.contains(&pid);
            forked.then(|| Stoppable {
                pid,
                started: stat.starttime,
                process: Resident {
                    pid: pid.as_raw_nonzero().get(),
                    binary: process.exe().ok(),
                    name: Some(stat.comm),
                    resident: stat.rss * page,
                },
            })
        })
        .collect())
}

fn stop_job_and_what_it_forks(
    members: &[&Candidate],
    forks_of: impl Fn(&HashSet<Pid>) -> Result<Vec<Stoppable>, ProcError>,
    protection: &Protection,
    protected: &HashSet<Pid>,
) -> StoppedJob {
    let mut freezer = Freezer {
        frozen: Vec::new(),
        missed: Vec::new(),
        frozen_pids: HashSet::new(),
    };
    freezer.freeze_top_down(members.iter().map(|member| member.stoppable()));
    let mut unswept = None;
    for _ in 0..LONGEST_SWEEP_FOR_FORKS {
        let forked: Vec<Stoppable> = match forks_of(&freezer.frozen_pids) {
            Ok(forked) => forked
                .into_iter()
                .filter(|fork| {
                    !protected.contains(&fork.pid)
                        && !protection.protects_fork(fork.process.binary.as_deref())
                })
                .collect(),
            Err(error) => {
                unswept = Some(error);
                break;
            }
        };
        if forked.is_empty() {
            break;
        }
        freezer.freeze_top_down(forked);
    }
    let (stopped, missed) = freezer.kill();
    StoppedJob {
        stopped,
        missed,
        unswept,
    }
}

fn candidates(protection: &Protection) -> Result<Vec<Candidate>, ProcError> {
    let page = procfs::page_size();
    let session_sockets = sockets_bound_to(&protection.session_socket)?;
    Ok(all_processes()?
        .flatten()
        .filter_map(|process| Candidate::read(&process, page, &session_sockets))
        .collect())
}

pub fn heaviest_stoppable_job(protection: &Protection) -> Result<Option<JobSummary>, ProcError> {
    let candidates = candidates(protection)?;
    let protected = protection.protected(&candidates, getpid());
    Ok(heaviest_job(&candidates, &protected).and_then(|job| job.summary()))
}

pub fn stop_heaviest_job(protection: &Protection) -> Result<Option<StoppedJob>, ProcError> {
    let listed = candidates(protection)?;
    let protected = protection.protected(&listed, getpid());
    Ok(heaviest_job(&listed, &protected)
        .map(|job| stop_job_and_what_it_forks(&job.members, forks_of, protection, &protected)))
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
            resident_share: resident_mib * MIB,
            session_socket: SessionSocket::NotHeld,
        }
    }

    fn session_master(raw: i32, parent: i32) -> Candidate {
        Candidate {
            session_socket: SessionSocket::Held,
            ..process(raw, parent, "/nix/store/dtach/bin/dtach", 1)
        }
    }

    fn chosen(candidates: &[Candidate]) -> Option<Vec<i32>> {
        let protected = protection().protected(candidates, pid(2));
        heaviest_job(candidates, &protected).map(|job| {
            job.members
                .iter()
                .map(|member| member.pid.as_raw_nonzero().get())
                .collect()
        })
    }

    #[test]
    fn the_session_and_the_processes_it_runs_under_are_spared() {
        let session = [
            process(1, 0, "/nix/store/systemd/lib/systemd/systemd", 9000),
            Candidate {
                resident_share: 8000 * MIB,
                ..session_master(10, 1)
            },
            process(11, 10, "/nix/store/bash/bin/bash", 7000),
            process(12, 11, SESSION, 6000),
            process(13, 12, "/nix/store/bash/bin/bash", 5),
            process(14, 13, "/nix/store/node/bin/node", 3000),
        ];
        assert_eq!(chosen(&session), Some(vec![13, 14]));
    }

    #[test]
    fn a_session_program_that_the_session_started_can_be_stopped() {
        let nested = [
            session_master(10, 1),
            process(12, 10, SESSION, 100),
            process(13, 12, "/nix/store/bash/bin/bash", 5),
            process(14, 13, SESSION, 3000),
        ];
        assert_eq!(chosen(&nested), Some(vec![13, 14]));
    }

    #[test]
    fn any_session_program_can_be_the_session() {
        let session = [
            session_master(10, 1),
            process(12, 10, OTHER_SESSION, 6000),
            process(13, 12, "/nix/store/bash/bin/bash", 5),
            process(14, 13, "/nix/store/node/bin/node", 3000),
        ];
        assert_eq!(chosen(&session), Some(vec![13, 14]));
    }

    #[test]
    fn a_session_program_that_another_one_started_can_be_stopped() {
        let nested = [
            session_master(10, 1),
            process(12, 10, SESSION, 100),
            process(13, 12, OTHER_SESSION, 3000),
        ];
        assert_eq!(chosen(&nested), Some(vec![13]));
    }

    #[test]
    fn a_session_program_outside_the_session_can_be_stopped() {
        let detached = [
            session_master(10, 1),
            process(12, 10, SESSION, 100),
            process(13, 1, OTHER_SESSION, 3000),
        ];
        assert_eq!(chosen(&detached), Some(vec![13]));
    }

    #[test]
    fn without_a_session_master_no_session_program_is_spared() {
        let unattached = [process(12, 1, SESSION, 100)];
        assert_eq!(chosen(&unattached), Some(vec![12]));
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
        assert_eq!(chosen(&processes), Some(vec![30]));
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
        assert_eq!(chosen(&processes), Some(vec![40]));
    }

    #[test]
    fn many_workers_of_one_job_outweigh_a_larger_single_process() {
        let mut processes = vec![
            process(50, 1, "/nix/store/make/bin/make", 10),
            process(60, 1, "/nix/store/jdk/bin/java", 3000),
        ];
        processes.extend((100..132).map(|worker| process(worker, 50, "/nix/store/cc/bin/cc", 100)));
        let job = chosen(&processes).unwrap();
        assert_eq!(job.len(), 33);
        assert_eq!(job[0], 50);
    }

    #[test]
    fn a_job_is_stopped_from_its_root_down_whatever_the_pids() {
        let processes = [
            process(90, 1, "/nix/store/bash/bin/bash", 5),
            process(70, 90, "/nix/store/cargo/bin/cargo", 50),
            process(80, 90, "/nix/store/make/bin/make", 5),
            process(20, 70, "/nix/store/rustc/bin/rustc", 900),
            process(10, 80, "/nix/store/cc/bin/cc", 300),
            process(5, 20, "/nix/store/ld/bin/ld", 400),
        ];
        assert_eq!(chosen(&processes), Some(vec![90, 70, 80, 20, 10, 5]));
    }

    #[test]
    fn a_protected_process_inside_a_job_is_spared_and_splits_it() {
        let processes = [
            process(20, 1, "/nix/store/bash/bin/bash", 5),
            process(21, 20, "/nix/store/voidport/bin/voidport", 9000),
            process(22, 21, "/nix/store/cc/bin/cc", 300),
            process(23, 20, "/nix/store/cc/bin/cc", 200),
        ];
        assert_eq!(chosen(&processes), Some(vec![22]));
        let protected = protection().protected(&processes, pid(2));
        let pids: Vec<Vec<i32>> = jobs(&processes, &protected)
            .iter()
            .map(|job| {
                job.members
                    .iter()
                    .map(|member| member.pid.as_raw_nonzero().get())
                    .collect()
            })
            .collect();
        assert!(pids.iter().all(|members| !members.contains(&21)));
        assert!(pids.contains(&vec![20, 23]));
    }

    #[test]
    fn a_job_summary_counts_every_member_and_names_the_largest() {
        let processes = [
            process(20, 1, "/nix/store/bash/bin/bash", 5),
            process(21, 20, "/nix/store/cc/bin/cc", 300),
            process(22, 20, "/nix/store/cc/bin/cc", 200),
        ];
        let protected = protection().protected(&processes, pid(2));
        let summary = heaviest_job(&processes, &protected)
            .and_then(|job| job.summary())
            .unwrap();
        assert_eq!(summary.total_resident, 505 * MIB);
        assert_eq!(summary.process_count, 3);
        assert_eq!(summary.largest.pid, 21);
        assert_eq!(summary.largest.resident, 300 * MIB);
    }

    #[test]
    fn a_session_whose_program_cannot_be_read_still_spares_its_master_and_what_it_runs_under() {
        let session = [
            process(1, 0, "/nix/store/systemd/lib/systemd/systemd", 90),
            process(5, 1, "/nix/store/launcher/bin/launcher", 7000),
            Candidate {
                resident_share: 8000 * MIB,
                ..session_master(10, 5)
            },
            Candidate {
                program: None,
                ..process(12, 10, SESSION, 6000)
            },
            process(13, 12, "/nix/store/bash/bin/bash", 5),
            process(14, 13, "/nix/store/node/bin/node", 3000),
        ];
        assert_eq!(chosen(&session), Some(vec![13, 14]));
        let protected = protection().protected(&session, pid(2));
        assert!([1, 5, 10, 12]
            .into_iter()
            .all(|spared| protected.contains(&pid(spared))));
    }

    #[test]
    fn a_process_whose_program_cannot_be_read_is_spared_with_what_it_runs_under_in_a_session() {
        let session = [
            session_master(10, 1),
            process(11, 10, "/nix/store/bash/bin/bash", 7000),
            Candidate {
                program: None,
                ..process(12, 11, SESSION, 6000)
            },
            process(30, 1, "/nix/store/cc/bin/cc", 20),
        ];
        assert_eq!(chosen(&session), Some(vec![30]));
        let protected = protection().protected(&session, pid(2));
        assert!([10, 11, 12]
            .into_iter()
            .all(|spared| protected.contains(&pid(spared))));
    }

    #[test]
    fn a_process_whose_program_cannot_be_read_is_spared_outside_a_session_too() {
        let kernel_thread = [
            Candidate {
                program: None,
                ..process(40, 2, "kworker", 9000)
            },
            process(30, 1, "/nix/store/cc/bin/cc", 20),
        ];
        assert_eq!(chosen(&kernel_thread), Some(vec![30]));
    }

    #[test]
    fn a_process_whose_descriptors_cannot_be_read_is_spared_as_a_possible_session_master() {
        let unreadable_descriptors: ProcResult<std::iter::Empty<ProcResult<FDInfo>>> =
            Err(ProcError::PermissionDenied(None));
        let unread = session_socket(unreadable_descriptors, &HashSet::from([7]));
        assert_eq!(unread, SessionSocket::Unreadable);
        let processes = [
            process(5, 1, "/nix/store/launcher/bin/launcher", 7000),
            Candidate {
                session_socket: unread,
                ..process(10, 5, "/nix/store/dtach/bin/dtach", 8000)
            },
            process(12, 10, SESSION, 6000),
            process(30, 1, "/nix/store/cc/bin/cc", 20),
        ];
        assert_eq!(chosen(&processes), Some(vec![30]));
    }

    #[test]
    fn a_descriptor_that_cannot_be_read_leaves_the_session_socket_unknown() {
        let session_inode = 7;
        let socket = |inode| {
            Ok(FDInfo {
                fd: 3,
                mode: 0o700,
                target: FDTarget::Socket(inode),
            })
        };
        let gone: ProcResult<std::vec::IntoIter<ProcResult<FDInfo>>> =
            Err(ProcError::NotFound(None));
        assert_eq!(
            session_socket(gone, &HashSet::from([session_inode])),
            SessionSocket::NotHeld
        );
        let closed_meanwhile = vec![socket(8), Err(ProcError::NotFound(None))];
        assert_eq!(
            session_socket(
                Ok(closed_meanwhile.into_iter()),
                &HashSet::from([session_inode])
            ),
            SessionSocket::NotHeld
        );
        let unreadable = vec![socket(8), Err(ProcError::PermissionDenied(None))];
        assert_eq!(
            session_socket(Ok(unreadable.into_iter()), &HashSet::from([session_inode])),
            SessionSocket::Unreadable
        );
        let held = vec![
            Err(ProcError::PermissionDenied(None)),
            socket(session_inode),
        ];
        assert_eq!(
            session_socket(Ok(held.into_iter()), &HashSet::from([session_inode])),
            SessionSocket::Held
        );
    }

    #[test]
    fn a_session_master_is_spared_even_without_a_session_under_it() {
        let lone_master = [
            process(5, 1, "/nix/store/launcher/bin/launcher", 7000),
            session_master(10, 5),
            process(30, 1, "/nix/store/cc/bin/cc", 20),
        ];
        assert_eq!(chosen(&lone_master), Some(vec![30]));
    }

    struct Tree {
        shell: std::process::Child,
        output: std::io::BufReader<std::process::ChildStdout>,
        members: Vec<Candidate>,
    }

    impl Tree {
        fn read_line(&mut self) -> String {
            use std::io::BufRead;
            let mut line = String::new();
            self.output.read_line(&mut line).unwrap();
            line
        }
    }

    fn children_of(parent: i32) -> Vec<Candidate> {
        let page = procfs::page_size();
        all_processes()
            .unwrap()
            .flatten()
            .filter(|process| process.stat().is_ok_and(|stat| stat.ppid == parent))
            .filter_map(|process| Candidate::read(&process, page, &HashSet::new()))
            .collect()
    }

    fn spawn_tree(script: &str) -> Tree {
        let mut shell = std::process::Command::new("sh")
            .args(["-c", script])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let output = std::io::BufReader::new(shell.stdout.take().unwrap());
        let mut tree = Tree {
            shell,
            output,
            members: Vec::new(),
        };
        assert_eq!(tree.read_line(), "forked\n");
        let shell_pid = i32::try_from(tree.shell.id()).unwrap();
        let page = procfs::page_size();
        let shell = Candidate::read(&Process::new(shell_pid).unwrap(), page, &HashSet::new());
        tree.members = shell.into_iter().chain(children_of(shell_pid)).collect();
        tree
    }

    const TWO_SLEEPERS: &str = "sleep 600 & sleep 600 & echo forked; read _";

    fn has_ended(process: Pid) -> bool {
        use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
        use std::os::fd::AsFd;
        let Ok(pidfd) = pidfd_open(process, PidfdFlags::empty()) else {
            return true;
        };
        let mut ready = [PollFd::new(pidfd.as_fd(), PollFlags::POLLIN)];
        poll(&mut ready, PollTimeout::NONE).unwrap() == 1
    }

    fn stop(members: &[Candidate]) -> StoppedJob {
        let members: Vec<&Candidate> = members.iter().collect();
        let protection = protection();
        let protected = protection.protected(&[], getpid());
        stop_job_and_what_it_forks(&members, forks_of, &protection, &protected)
    }

    #[test]
    fn every_member_of_a_real_job_is_killed() {
        let mut tree = spawn_tree(TWO_SLEEPERS);
        assert_eq!(tree.members.len(), 3);
        let stopped = stop(&tree.members);
        assert!(stopped.missed.is_empty(), "{:?}", stopped.missed);
        assert!(stopped.unswept.is_none());
        assert_eq!(stopped.stopped.len(), 3);
        assert!(tree.shell.wait().unwrap().code().is_none());
        assert!(tree.members.iter().all(|member| has_ended(member.pid)));
    }

    #[test]
    fn a_replaced_member_is_skipped_and_the_rest_of_the_job_is_still_killed() {
        let mut tree = spawn_tree(TWO_SLEEPERS);
        assert_eq!(tree.members.len(), 3);
        tree.members[0].started += 1;
        let stopped = stop(&tree.members);
        assert_eq!(stopped.missed.len(), 1);
        assert!(matches!(stopped.missed[0].failure, KillFailure::Replaced));
        assert!(!stopped.missed[0].failure.left_it_running());
        assert_eq!(stopped.stopped.len(), 2);
        assert!(tree.members[1..].iter().all(|member| has_ended(member.pid)));
        tree.shell.kill().unwrap();
        assert!(tree.shell.wait().unwrap().code().is_none());
    }

    #[test]
    fn a_child_forked_after_the_job_was_listed_is_killed_with_it() {
        let mut tree = spawn_tree(
            "sleep 600 & sleep 600 & echo forked; read _; sleep 600 & echo again; read _",
        );
        assert_eq!(tree.members.len(), 3);
        std::io::Write::write_all(tree.shell.stdin.as_mut().unwrap(), b"\n").unwrap();
        assert_eq!(tree.read_line(), "again\n");
        let listed: Vec<Pid> = tree.members.iter().map(|member| member.pid).collect();
        let shell_pid = i32::try_from(tree.shell.id()).unwrap();
        let forked: Vec<Pid> = children_of(shell_pid)
            .into_iter()
            .map(|child| child.pid)
            .filter(|child| !listed.contains(child))
            .collect();
        assert_eq!(forked.len(), 1);

        let stopped = stop(&tree.members);
        assert!(stopped.missed.is_empty(), "{:?}", stopped.missed);
        assert_eq!(stopped.stopped.len(), 4);
        assert!(tree.shell.wait().unwrap().code().is_none());
        assert!(listed.into_iter().chain(forked).all(has_ended));
    }

    #[test]
    fn processes_sharing_their_pages_are_charged_their_share_of_them() {
        let mut tree = spawn_tree(
            "for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16; do sleep 600 & done; echo forked; wait",
        );
        let sleepers: Vec<Process> = tree.members[1..]
            .iter()
            .map(|sleeper| Process::new(sleeper.pid.as_raw_nonzero().get()).unwrap())
            .collect();
        assert_eq!(sleepers.len(), 16);
        let page = procfs::page_size();
        let charged: u64 = sleepers
            .iter()
            .map(|sleeper| resident_share(sleeper, page))
            .sum();
        let resident: u64 = sleepers
            .iter()
            .map(|sleeper| sleeper.statm().unwrap().resident * page)
            .sum();
        assert!(
            charged * 2 < resident,
            "charged {charged} of {resident} bytes resident"
        );
        assert_eq!(stop(&tree.members).stopped.len(), 17);
        assert!(tree.shell.wait().unwrap().code().is_none());
    }
}
