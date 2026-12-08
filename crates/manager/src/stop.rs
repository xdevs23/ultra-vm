use crate::{sweep_file_server, RegistryEntry};
use isolated_vm_service::link::{Dial, Link, Vsock, GUEST_ANSWERS_WITHIN};
use isolated_vm_service::proto::{Command, Reply};
use isolated_vm_service::qmp::Qmp;
use rustix::fd::OwnedFd;
use rustix::io::Errno;
use rustix::process::{pidfd_open, pidfd_send_signal, Pid, PidfdFlags, Signal};
use serde::Deserialize;
use std::error::Error;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug, PartialEq, Eq)]
pub enum StopOutcome {
    ShutdownRequested,
    ForceKilled(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmProcess {
    Qemu,
    Supervisor,
}

impl fmt::Display for VmProcess {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            VmProcess::Qemu => "QEMU",
            VmProcess::Supervisor => "supervisor",
        })
    }
}

#[derive(Debug)]
pub enum StopFailure {
    NothingToKill {
        reason: String,
    },
    Kill {
        reason: String,
        process: VmProcess,
        pid: Pid,
        source: Errno,
    },
    Forget {
        reason: String,
        source: io::Error,
    },
}

impl fmt::Display for StopFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StopFailure::NothingToKill { reason } => write!(
                f,
                "{reason}, and neither its QEMU nor its supervisor process can be identified to force-kill"
            ),
            StopFailure::Kill {
                reason,
                process,
                pid,
                source,
            } => write!(
                f,
                "{reason}, and force-killing its {process} (pid {pid}) failed: {source}"
            ),
            StopFailure::Forget { reason, source } => write!(
                f,
                "{reason}; its supervisor was killed, but its registry entry or VM directory could not be removed: {source}"
            ),
        }
    }
}

impl Error for StopFailure {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            StopFailure::NothingToKill { .. } => None,
            StopFailure::Kill { source, .. } => Some(source),
            StopFailure::Forget { source, .. } => Some(source),
        }
    }
}

pub fn stop_vm(vm: &RegistryEntry) -> Result<StopOutcome, StopFailure> {
    let processes = VmProcesses {
        vm,
        registry_dir: vm_registry::directory(),
    };
    let guest = (vm.vsock_cid != 0).then(|| {
        Link::new(Vsock {
            cid: vm.vsock_cid,
            timeout: GUEST_ANSWERS_WITHIN,
        })
    });
    stop(&processes, || Qmp::connect(&vm.control), guest)
}

struct Verified<H> {
    pid: Pid,
    handle: H,
}

enum Qemu<H> {
    Unknown,
    Running(Verified<H>),
    Exited,
}

trait Processes {
    type Handle;

    fn qemu(&self) -> Qemu<Self::Handle>;
    fn supervisor(&self) -> Option<Verified<Self::Handle>>;
    fn kill(&self, process: &Verified<Self::Handle>) -> rustix::io::Result<()>;
    fn forget(&self) -> io::Result<()>;
}

#[derive(Debug, Deserialize)]
struct RunState {
    running: bool,
    status: String,
}

trait Machine {
    fn run_state(&mut self) -> io::Result<RunState>;
    fn quit(&mut self) -> io::Result<()>;
    fn power_down(&mut self) -> io::Result<()>;
}

trait Guest {
    fn ask(&mut self, command: &Command) -> io::Result<Reply>;
}

fn stop<M: Machine>(
    processes: &impl Processes,
    connect: impl FnOnce() -> io::Result<M>,
    guest: Option<impl Guest>,
) -> Result<StopOutcome, StopFailure> {
    if matches!(processes.qemu(), Qemu::Exited) {
        kill_supervisor(processes, "QEMU had already exited")?;
        return Ok(StopOutcome::ForceKilled(
            "QEMU had already exited; cleaned up remaining supervisor".into(),
        ));
    }
    let mut machine = match connect() {
        Ok(machine) => machine,
        Err(error) => {
            return kill_qemu_or_supervisor(processes, format!("QMP unreachable: {error}"))
        }
    };
    let reason = match machine.run_state() {
        Ok(state) if state.running => return request_shutdown(processes, &mut machine, guest),
        Ok(state) => format!("QEMU reports the VM as {}", state.status),
        Err(error) => format!("QMP query-status failed: {error}"),
    };
    force_kill(processes, &mut machine, reason)
}

fn request_shutdown(
    processes: &impl Processes,
    machine: &mut impl Machine,
    guest: Option<impl Guest>,
) -> Result<StopOutcome, StopFailure> {
    let Some(mut guest) = guest else {
        return power_down(processes, machine);
    };
    let reason =
        match guest.ask(&Command::Shutdown) {
            Ok(Reply::Done) => return Ok(StopOutcome::ShutdownRequested),
            Ok(Reply::Failed(refusal)) => format!("the guest refused to shut down: {refusal}"),
            Ok(other) => format!("the guest answered the shutdown request with {other:?}"),
            Err(error) if closed_on_an_unknown_command(&error) => {
                match guest.ask(&Command::Measure) {
                Ok(Reply::Measured(_)) => return power_down(processes, machine),
                Ok(other) => format!(
                    "the guest did not take the shutdown request: {error}; it answered a measurement with {other:?}"
                ),
                Err(unanswered) => format!(
                    "the guest did not take the shutdown request: {error}; nor did it answer a measurement: {unanswered}"
                ),
            }
            }
            Err(error) => format!("the guest did not take the shutdown request: {error}"),
        };
    force_kill(processes, machine, reason)
}

fn closed_on_an_unknown_command(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset
    )
}

fn power_down(
    processes: &impl Processes,
    machine: &mut impl Machine,
) -> Result<StopOutcome, StopFailure> {
    match machine.power_down() {
        Ok(()) => Ok(StopOutcome::ShutdownRequested),
        Err(error) => force_kill(
            processes,
            machine,
            format!("system_powerdown failed: {error}"),
        ),
    }
}

fn force_kill(
    processes: &impl Processes,
    machine: &mut impl Machine,
    reason: String,
) -> Result<StopOutcome, StopFailure> {
    match machine.quit() {
        Ok(()) => Ok(StopOutcome::ForceKilled(reason)),
        Err(error) => {
            kill_qemu_or_supervisor(processes, format!("{reason}; QMP quit failed: {error}"))
        }
    }
}

fn kill_qemu_or_supervisor(
    processes: &impl Processes,
    reason: String,
) -> Result<StopOutcome, StopFailure> {
    match processes.qemu() {
        Qemu::Running(qemu) => match kill_unless_gone(processes, &qemu) {
            Ok(()) => Ok(StopOutcome::ForceKilled(reason)),
            Err(source) => Err(StopFailure::Kill {
                reason,
                process: VmProcess::Qemu,
                pid: qemu.pid,
                source,
            }),
        },
        Qemu::Unknown | Qemu::Exited => {
            kill_supervisor(processes, &reason)?;
            Ok(StopOutcome::ForceKilled(reason))
        }
    }
}

fn kill_supervisor(processes: &impl Processes, reason: &str) -> Result<(), StopFailure> {
    let Some(supervisor) = processes.supervisor() else {
        return Err(StopFailure::NothingToKill {
            reason: reason.to_owned(),
        });
    };
    kill_unless_gone(processes, &supervisor).map_err(|source| StopFailure::Kill {
        reason: reason.to_owned(),
        process: VmProcess::Supervisor,
        pid: supervisor.pid,
        source,
    })?;
    processes.forget().map_err(|source| StopFailure::Forget {
        reason: reason.to_owned(),
        source,
    })
}

fn kill_unless_gone<P: Processes>(
    processes: &P,
    process: &Verified<P::Handle>,
) -> rustix::io::Result<()> {
    match processes.kill(process) {
        Err(Errno::SRCH) => Ok(()),
        killed => killed,
    }
}

struct VmProcesses<'a> {
    vm: &'a RegistryEntry,
    registry_dir: PathBuf,
}

impl VmProcesses<'_> {
    fn recorded_pid(&self, file: &str) -> Option<Pid> {
        fs::read_to_string(Path::new(&self.vm.vm_dir).join(file))
            .ok()
            .as_deref()
            .and_then(parse_pid)
    }

    fn runs_this_vms_qemu(&self, pid: Pid) -> bool {
        let process = proc_dir(pid);
        fs::read_to_string(process.join("comm")).is_ok_and(|comm| is_qemu_command(&comm))
            && (self.works_in_vm_dir(&process)
                || fs::read(process.join("cmdline"))
                    .is_ok_and(|cmdline| mentions_vm(&cmdline, &self.vm.vm_dir, &self.vm.control)))
    }

    fn works_in_vm_dir(&self, process: &Path) -> bool {
        match (
            fs::read_link(process.join("cwd")),
            fs::canonicalize(&self.vm.vm_dir),
        ) {
            (Ok(cwd), Ok(vm_dir)) => cwd == vm_dir,
            _ => false,
        }
    }
}

impl Processes for VmProcesses<'_> {
    type Handle = OwnedFd;

    fn qemu(&self) -> Qemu<OwnedFd> {
        let Some(pid) = self.recorded_pid("qemu.pid") else {
            return Qemu::Unknown;
        };
        match pidfd_open(pid, PidfdFlags::empty()) {
            Ok(handle) if self.runs_this_vms_qemu(pid) => Qemu::Running(Verified { pid, handle }),
            Ok(_) | Err(Errno::SRCH) => Qemu::Exited,
            Err(_) => Qemu::Unknown,
        }
    }

    fn supervisor(&self) -> Option<Verified<OwnedFd>> {
        let pid = positive_pid(self.vm.pid)?;
        let handle = pidfd_open(pid, PidfdFlags::empty()).ok()?;
        let verified = self.recorded_pid("supervisor.pid") == Some(pid)
            && fs::read(proc_dir(pid).join("cmdline"))
                .is_ok_and(|cmdline| has_argument(&cmdline, &self.vm.vm_dir));
        verified.then_some(Verified { pid, handle })
    }

    fn kill(&self, process: &Verified<OwnedFd>) -> rustix::io::Result<()> {
        pidfd_send_signal(&process.handle, Signal::KILL)
    }

    fn forget(&self) -> io::Result<()> {
        unless_missing(fs::remove_file(&self.vm.file))?;
        if let Some(vm_dir) = self.vm.owned_vm_dir(&self.registry_dir) {
            unless_missing(fs::remove_dir_all(vm_dir))?;
        }
        sweep_file_server();
        Ok(())
    }
}

fn unless_missing(removed: io::Result<()>) -> io::Result<()> {
    match removed {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        removed => removed,
    }
}

fn proc_dir(pid: Pid) -> PathBuf {
    Path::new("/proc").join(pid.to_string())
}

fn positive_pid(raw: i32) -> Option<Pid> {
    if raw > 0 {
        Pid::from_raw(raw)
    } else {
        None
    }
}

fn parse_pid(text: &str) -> Option<Pid> {
    text.trim().parse().ok().and_then(positive_pid)
}

fn is_qemu_command(comm: &str) -> bool {
    let comm = comm.trim_end();
    comm.strip_prefix('.').unwrap_or(comm).starts_with("qemu")
}

fn arguments(cmdline: &[u8]) -> impl Iterator<Item = &[u8]> {
    cmdline
        .split(|&byte| byte == 0)
        .filter(|argument| !argument.is_empty())
}

fn has_argument(cmdline: &[u8], argument: &str) -> bool {
    arguments(cmdline).any(|candidate| candidate == argument.as_bytes())
}

fn mentions_vm(cmdline: &[u8], vm_dir: &str, control: &str) -> bool {
    let within_vm_dir = format!("{vm_dir}/");
    arguments(cmdline).any(|argument| {
        contains(argument, control.as_bytes())
            || (!vm_dir.is_empty()
                && (argument == vm_dir.as_bytes() || contains(argument, within_vm_dir.as_bytes())))
    })
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

impl Machine for Qmp {
    fn run_state(&mut self) -> io::Result<RunState> {
        let status = self.execute("query-status", serde_json::json!({}))?;
        serde_json::from_value(status)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    }

    fn quit(&mut self) -> io::Result<()> {
        Qmp::quit(self)
    }

    fn power_down(&mut self) -> io::Result<()> {
        self.execute("system_powerdown", serde_json::json!({}))
            .map(drop)
    }
}

impl<D: Dial> Guest for Link<D> {
    fn ask(&mut self, command: &Command) -> io::Result<Reply> {
        self.send(command)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use isolated_vm_service::proto::GuestUse;
    use std::cell::RefCell;

    fn pid(raw: i32) -> Pid {
        Pid::from_raw(raw).unwrap()
    }

    fn qemu_pid() -> Pid {
        pid(4100)
    }

    fn supervisor_pid() -> Pid {
        pid(4000)
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Recorded {
        Unknown,
        Running,
        Exited,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Event {
        Connected,
        QueriedStatus,
        Quit,
        PoweredDown,
        AskedToShutDown,
        AskedToMeasure,
        Killed(Pid),
        Forgot,
    }

    struct Vm {
        qemu: Recorded,
        supervisor: bool,
        kill_fails_with: Option<Errno>,
        forget_fails: bool,
        events: RefCell<Vec<Event>>,
    }

    impl Vm {
        fn with_qemu(qemu: Recorded) -> Vm {
            Vm {
                qemu,
                supervisor: true,
                kill_fails_with: None,
                forget_fails: false,
                events: RefCell::new(Vec::new()),
            }
        }

        fn record(&self, event: Event) {
            self.events.borrow_mut().push(event);
        }

        fn events(&self) -> Vec<Event> {
            self.events.borrow().clone()
        }
    }

    impl Processes for Vm {
        type Handle = ();

        fn qemu(&self) -> Qemu<()> {
            match self.qemu {
                Recorded::Unknown => Qemu::Unknown,
                Recorded::Running => Qemu::Running(Verified {
                    pid: qemu_pid(),
                    handle: (),
                }),
                Recorded::Exited => Qemu::Exited,
            }
        }

        fn supervisor(&self) -> Option<Verified<()>> {
            self.supervisor.then(|| Verified {
                pid: supervisor_pid(),
                handle: (),
            })
        }

        fn kill(&self, process: &Verified<()>) -> rustix::io::Result<()> {
            self.record(Event::Killed(process.pid));
            self.kill_fails_with.map_or(Ok(()), Err)
        }

        fn forget(&self) -> io::Result<()> {
            self.record(Event::Forgot);
            if self.forget_fails {
                return Err(io::Error::from(io::ErrorKind::PermissionDenied));
            }
            Ok(())
        }
    }

    struct Monitor<'a> {
        vm: &'a Vm,
        status: Option<&'static str>,
        quits: bool,
        powers_down: bool,
    }

    impl<'a> Monitor<'a> {
        fn reporting(vm: &'a Vm, status: &'static str) -> Monitor<'a> {
            Monitor {
                vm,
                status: Some(status),
                quits: true,
                powers_down: true,
            }
        }
    }

    impl Machine for Monitor<'_> {
        fn run_state(&mut self) -> io::Result<RunState> {
            self.vm.record(Event::QueriedStatus);
            self.status
                .map(|status| RunState {
                    running: status == "running",
                    status: status.into(),
                })
                .ok_or_else(|| io::Error::from(io::ErrorKind::BrokenPipe))
        }

        fn quit(&mut self) -> io::Result<()> {
            self.vm.record(Event::Quit);
            if self.quits {
                return Ok(());
            }
            Err(io::Error::from(io::ErrorKind::BrokenPipe))
        }

        fn power_down(&mut self) -> io::Result<()> {
            self.vm.record(Event::PoweredDown);
            if self.powers_down {
                return Ok(());
            }
            Err(io::Error::from(io::ErrorKind::BrokenPipe))
        }
    }

    struct ScriptedGuest<'a> {
        vm: &'a Vm,
        shutdown: Result<Reply, io::ErrorKind>,
        measurement: Result<Reply, io::ErrorKind>,
    }

    impl Guest for ScriptedGuest<'_> {
        fn ask(&mut self, command: &Command) -> io::Result<Reply> {
            let (event, answer) = match command {
                Command::Shutdown => (Event::AskedToShutDown, &mut self.shutdown),
                Command::Measure => (Event::AskedToMeasure, &mut self.measurement),
                other => panic!("the guest was asked {other:?}"),
            };
            self.vm.record(event);
            std::mem::replace(answer, Err(io::ErrorKind::NotConnected)).map_err(io::Error::from)
        }
    }

    fn measured() -> Reply {
        Reply::Measured(GuestUse {
            store: None,
            in_memory: None,
        })
    }

    fn answering(vm: &Vm, shutdown: Result<Reply, io::ErrorKind>) -> Option<ScriptedGuest<'_>> {
        Some(ScriptedGuest {
            vm,
            shutdown,
            measurement: Ok(measured()),
        })
    }

    fn unreachable_guest(vm: &Vm) -> Option<ScriptedGuest<'_>> {
        Some(ScriptedGuest {
            vm,
            shutdown: Err(io::ErrorKind::ConnectionRefused),
            measurement: Err(io::ErrorKind::ConnectionRefused),
        })
    }

    fn stop_with<'a>(
        vm: &'a Vm,
        monitor: Option<Monitor<'a>>,
        guest: Option<ScriptedGuest<'a>>,
    ) -> Result<StopOutcome, StopFailure> {
        stop(
            vm,
            || {
                vm.record(Event::Connected);
                monitor.ok_or_else(|| io::Error::from(io::ErrorKind::ConnectionRefused))
            },
            guest,
        )
    }

    fn force_killed(outcome: Result<StopOutcome, StopFailure>) -> String {
        match outcome {
            Ok(StopOutcome::ForceKilled(reason)) => reason,
            other => panic!("the VM was not force-killed: {other:?}"),
        }
    }

    #[test]
    fn a_supervisor_left_after_qemu_exited_is_killed_and_its_vm_forgotten_without_asking_qemu() {
        let vm = Vm::with_qemu(Recorded::Exited);
        let reason = force_killed(stop_with(&vm, None, unreachable_guest(&vm)));
        assert_eq!(
            reason,
            "QEMU had already exited; cleaned up remaining supervisor"
        );
        assert_eq!(
            vm.events(),
            [Event::Killed(supervisor_pid()), Event::Forgot]
        );
    }

    #[test]
    fn a_vm_whose_qemu_exited_is_left_alone_when_its_supervisor_cannot_be_verified() {
        let vm = Vm {
            supervisor: false,
            ..Vm::with_qemu(Recorded::Exited)
        };
        let failure = stop_with(&vm, None, unreachable_guest(&vm)).unwrap_err();
        assert!(matches!(failure, StopFailure::NothingToKill { .. }));
        assert_eq!(
            failure.to_string(),
            "QEMU had already exited, and neither its QEMU nor its supervisor process can be identified to force-kill"
        );
        assert!(vm.events().is_empty());
    }

    #[test]
    fn an_unreachable_monitor_gets_the_running_qemu_killed() {
        let vm = Vm::with_qemu(Recorded::Running);
        let reason = force_killed(stop_with(&vm, None, unreachable_guest(&vm)));
        assert_eq!(reason, "QMP unreachable: connection refused");
        assert_eq!(vm.events(), [Event::Connected, Event::Killed(qemu_pid())]);
    }

    #[test]
    fn an_unreachable_monitor_without_an_identified_qemu_gets_the_supervisor_killed_and_the_vm_forgotten(
    ) {
        let vm = Vm::with_qemu(Recorded::Unknown);
        let reason = force_killed(stop_with(&vm, None, unreachable_guest(&vm)));
        assert_eq!(reason, "QMP unreachable: connection refused");
        assert_eq!(
            vm.events(),
            [
                Event::Connected,
                Event::Killed(supervisor_pid()),
                Event::Forgot
            ]
        );
    }

    #[test]
    fn a_process_that_is_already_gone_counts_as_killed() {
        let vm = Vm {
            kill_fails_with: Some(Errno::SRCH),
            ..Vm::with_qemu(Recorded::Running)
        };
        force_killed(stop_with(&vm, None, unreachable_guest(&vm)));
    }

    #[test]
    fn a_kill_the_system_refuses_fails_the_stop_with_the_process_and_the_cause() {
        let vm = Vm {
            kill_fails_with: Some(Errno::PERM),
            ..Vm::with_qemu(Recorded::Running)
        };
        let failure = stop_with(&vm, None, unreachable_guest(&vm)).unwrap_err();
        let StopFailure::Kill {
            process,
            pid,
            source,
            ..
        } = &failure
        else {
            panic!("the stop did not fail on the kill: {failure:?}");
        };
        assert_eq!(
            (*process, *pid, *source),
            (VmProcess::Qemu, qemu_pid(), Errno::PERM)
        );
        assert!(failure.to_string().starts_with(
            "QMP unreachable: connection refused, and force-killing its QEMU (pid 4100) failed: "
        ));
    }

    #[test]
    fn a_registry_entry_that_cannot_be_removed_fails_the_stop_after_the_supervisor_is_killed() {
        let vm = Vm {
            forget_fails: true,
            ..Vm::with_qemu(Recorded::Exited)
        };
        let failure = stop_with(&vm, None, unreachable_guest(&vm)).unwrap_err();
        assert!(matches!(failure, StopFailure::Forget { .. }));
        assert_eq!(
            vm.events(),
            [Event::Killed(supervisor_pid()), Event::Forgot]
        );
    }

    #[test]
    fn a_vm_that_is_not_running_is_quit_without_asking_the_guest() {
        for status in [
            "guest-panicked",
            "internal-error",
            "io-error",
            "paused",
            "shutdown",
        ] {
            let vm = Vm::with_qemu(Recorded::Running);
            let monitor = Monitor::reporting(&vm, status);
            let reason = force_killed(stop_with(&vm, Some(monitor), unreachable_guest(&vm)));
            assert_eq!(reason, format!("QEMU reports the VM as {status}"));
            assert_eq!(
                vm.events(),
                [Event::Connected, Event::QueriedStatus, Event::Quit]
            );
        }
    }

    #[test]
    fn a_vm_whose_status_cannot_be_read_is_quit() {
        let vm = Vm::with_qemu(Recorded::Running);
        let monitor = Monitor {
            status: None,
            ..Monitor::reporting(&vm, "running")
        };
        let reason = force_killed(stop_with(&vm, Some(monitor), unreachable_guest(&vm)));
        assert_eq!(reason, "QMP query-status failed: broken pipe");
        assert_eq!(
            vm.events(),
            [Event::Connected, Event::QueriedStatus, Event::Quit]
        );
    }

    #[test]
    fn a_qemu_that_does_not_quit_is_killed() {
        let vm = Vm::with_qemu(Recorded::Running);
        let monitor = Monitor {
            quits: false,
            ..Monitor::reporting(&vm, "guest-panicked")
        };
        let reason = force_killed(stop_with(&vm, Some(monitor), unreachable_guest(&vm)));
        assert_eq!(
            reason,
            "QEMU reports the VM as guest-panicked; QMP quit failed: broken pipe"
        );
        assert_eq!(
            vm.events(),
            [
                Event::Connected,
                Event::QueriedStatus,
                Event::Quit,
                Event::Killed(qemu_pid())
            ]
        );
    }

    #[test]
    fn a_guest_that_takes_the_shutdown_request_is_left_to_shut_down() {
        let vm = Vm::with_qemu(Recorded::Running);
        let monitor = Monitor::reporting(&vm, "running");
        let outcome = stop_with(&vm, Some(monitor), answering(&vm, Ok(Reply::Done)));
        assert_eq!(outcome.unwrap(), StopOutcome::ShutdownRequested);
        assert_eq!(
            vm.events(),
            [
                Event::Connected,
                Event::QueriedStatus,
                Event::AskedToShutDown
            ]
        );
    }

    #[test]
    fn a_guest_that_refuses_the_shutdown_request_is_quit() {
        let vm = Vm::with_qemu(Recorded::Running);
        let monitor = Monitor::reporting(&vm, "running");
        let refusal = Reply::Failed("shutdown was already requested".into());
        let reason = force_killed(stop_with(&vm, Some(monitor), answering(&vm, Ok(refusal))));
        assert_eq!(
            reason,
            "the guest refused to shut down: shutdown was already requested"
        );
        assert_eq!(
            vm.events(),
            [
                Event::Connected,
                Event::QueriedStatus,
                Event::AskedToShutDown,
                Event::Quit
            ]
        );
    }

    #[test]
    fn a_guest_answering_the_shutdown_request_with_another_reply_is_quit() {
        let vm = Vm::with_qemu(Recorded::Running);
        let monitor = Monitor::reporting(&vm, "running");
        let reason = force_killed(stop_with(
            &vm,
            Some(monitor),
            answering(&vm, Ok(Reply::NothingToStop)),
        ));
        assert_eq!(
            reason,
            "the guest answered the shutdown request with NothingToStop"
        );
        assert_eq!(vm.events().last(), Some(&Event::Quit));
    }

    #[test]
    fn a_guest_that_cannot_be_reached_or_does_not_answer_is_quit_without_a_measurement() {
        for failure in [io::ErrorKind::ConnectionRefused, io::ErrorKind::TimedOut] {
            let vm = Vm::with_qemu(Recorded::Running);
            let monitor = Monitor::reporting(&vm, "running");
            let reason = force_killed(stop_with(&vm, Some(monitor), answering(&vm, Err(failure))));
            assert_eq!(
                reason,
                format!(
                    "the guest did not take the shutdown request: {}",
                    io::Error::from(failure)
                )
            );
            assert_eq!(
                vm.events(),
                [
                    Event::Connected,
                    Event::QueriedStatus,
                    Event::AskedToShutDown,
                    Event::Quit
                ]
            );
        }
    }

    #[test]
    fn a_guest_predating_shutdown_requests_that_still_measures_is_powered_down_through_qemu() {
        for closed in [io::ErrorKind::UnexpectedEof, io::ErrorKind::ConnectionReset] {
            let vm = Vm::with_qemu(Recorded::Running);
            let monitor = Monitor::reporting(&vm, "running");
            let outcome = stop_with(&vm, Some(monitor), answering(&vm, Err(closed)));
            assert_eq!(outcome.unwrap(), StopOutcome::ShutdownRequested);
            assert_eq!(
                vm.events(),
                [
                    Event::Connected,
                    Event::QueriedStatus,
                    Event::AskedToShutDown,
                    Event::AskedToMeasure,
                    Event::PoweredDown
                ]
            );
        }
    }

    #[test]
    fn a_guest_that_hangs_up_on_shutdown_and_does_not_measure_is_quit() {
        for unanswered in [
            io::ErrorKind::UnexpectedEof,
            io::ErrorKind::TimedOut,
            io::ErrorKind::ConnectionRefused,
        ] {
            let vm = Vm::with_qemu(Recorded::Running);
            let monitor = Monitor::reporting(&vm, "running");
            let guest = Some(ScriptedGuest {
                vm: &vm,
                shutdown: Err(io::ErrorKind::UnexpectedEof),
                measurement: Err(unanswered),
            });
            let reason = force_killed(stop_with(&vm, Some(monitor), guest));
            assert_eq!(
                reason,
                format!(
                    "the guest did not take the shutdown request: unexpected end of file; nor did it answer a measurement: {}",
                    io::Error::from(unanswered)
                )
            );
            assert_eq!(
                vm.events(),
                [
                    Event::Connected,
                    Event::QueriedStatus,
                    Event::AskedToShutDown,
                    Event::AskedToMeasure,
                    Event::Quit
                ]
            );
        }
    }

    #[test]
    fn a_guest_that_hangs_up_on_shutdown_and_answers_a_measurement_with_another_reply_is_quit() {
        let vm = Vm::with_qemu(Recorded::Running);
        let monitor = Monitor::reporting(&vm, "running");
        let guest = Some(ScriptedGuest {
            vm: &vm,
            shutdown: Err(io::ErrorKind::UnexpectedEof),
            measurement: Ok(Reply::Failed("busy".into())),
        });
        let reason = force_killed(stop_with(&vm, Some(monitor), guest));
        assert_eq!(
            reason,
            r#"the guest did not take the shutdown request: unexpected end of file; it answered a measurement with Failed("busy")"#
        );
        assert_eq!(vm.events().last(), Some(&Event::Quit));
    }

    #[test]
    fn a_vm_without_a_guest_channel_is_powered_down_through_qemu() {
        let vm = Vm::with_qemu(Recorded::Running);
        let monitor = Monitor::reporting(&vm, "running");
        let outcome = stop_with(&vm, Some(monitor), None);
        assert_eq!(outcome.unwrap(), StopOutcome::ShutdownRequested);
        assert_eq!(
            vm.events(),
            [Event::Connected, Event::QueriedStatus, Event::PoweredDown]
        );
    }

    #[test]
    fn a_vm_without_a_guest_channel_that_refuses_to_power_down_is_quit() {
        let vm = Vm::with_qemu(Recorded::Running);
        let monitor = Monitor {
            powers_down: false,
            ..Monitor::reporting(&vm, "running")
        };
        let reason = force_killed(stop_with(&vm, Some(monitor), None));
        assert_eq!(reason, "system_powerdown failed: broken pipe");
        assert_eq!(
            vm.events(),
            [
                Event::Connected,
                Event::QueriedStatus,
                Event::PoweredDown,
                Event::Quit
            ]
        );
    }

    #[test]
    fn a_recorded_pid_is_a_positive_process_id() {
        assert_eq!(parse_pid("4100\n"), Some(qemu_pid()));
        assert_eq!(parse_pid("0"), None);
        assert_eq!(parse_pid("-1"), None);
        assert_eq!(parse_pid(""), None);
        assert_eq!(parse_pid("qemu"), None);
    }

    #[test]
    fn a_qemu_process_is_recognized_by_its_command_name() {
        assert!(is_qemu_command("qemu-system-x86\n"));
        assert!(is_qemu_command(".qemu-system-x8\n"));
        assert!(!is_qemu_command("bash\n"));
        assert!(!is_qemu_command("..qemu\n"));
    }

    #[test]
    fn a_supervisor_is_recognized_by_its_vm_directory_among_its_arguments() {
        let cmdline = b"bash\0/nix/store/supervise\0/vms/0a1b2c3d\0/vms/0a1b2c3d/data\0";
        assert!(has_argument(cmdline, "/vms/0a1b2c3d"));
        assert!(!has_argument(cmdline, "/vms/0a1b"));
        assert!(!has_argument(cmdline, "/vms/ffffffff"));
        assert!(!has_argument(cmdline, ""));
    }

    #[test]
    fn a_qemu_is_tied_to_its_vm_by_its_directory_or_control_socket_among_its_arguments() {
        let vm_dir = "/vms/0a1b2c3d";
        let control = "/vms/0a1b2c3d/control.socket";
        let by_socket = b"qemu-system-x86_64\0-qmp\0unix:/vms/0a1b2c3d/control.socket,server\0";
        let by_file = b"qemu-system-x86_64\0-drive\0file=/vms/0a1b2c3d/disk.img\0";
        let other_vm = b"qemu-system-x86_64\0-qmp\0unix:/vms/0a1b2c3d9/control.socket\0";
        assert!(mentions_vm(by_socket, vm_dir, control));
        assert!(mentions_vm(by_file, vm_dir, control));
        assert!(!mentions_vm(other_vm, vm_dir, control));
        assert!(!mentions_vm(by_socket, "", ""));
    }
}
