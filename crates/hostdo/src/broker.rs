use crate::approval::{self, Decision, Inbox, Pending};
use crate::approval_socket::{self, Awaited, CommandVerdict, ExchangeError, Watch};
use crate::proto::{self, GuestFrame, HostFrame, Request};
use crate::tty;
use nix::errno::Errno;
use nix::fcntl::{fcntl, FcntlArg, OFlag};
use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
use nix::sys::prctl;
use nix::sys::signal::{killpg, SigSet, Signal};
use nix::sys::socket::{setsockopt, sockopt};
use nix::sys::time::TimeVal;
use nix::sys::wait::{waitpid, WaitPidFlag, WaitStatus};
use nix::unistd::Pid;
use serde_bytes::ByteBuf;
use std::collections::HashMap;
use std::error::Error;
use std::ffi::OsStr;
use std::fmt;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use vm_channel::frame::{self, ReadError};
use vm_log::log;

const TEARDOWN_GRACE: Duration = Duration::from_secs(2);

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

const INPUT_WINDOW: usize = 16 * 1024;

#[derive(Debug)]
struct InputOverrun {
    sent: usize,
    credit: usize,
}

impl fmt::Display for InputOverrun {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "the guest sent {} bytes of input with credit for {}",
            self.sent, self.credit
        )
    }
}

impl Error for InputOverrun {}

#[derive(Default)]
pub struct Live {
    groups: Mutex<HashMap<String, Pid>>,
}

impl Live {
    fn add(&self, id: &str, group: Pid) {
        if let Ok(mut groups) = self.groups.lock() {
            groups.insert(id.to_owned(), group);
        }
    }

    fn remove(&self, id: &str) {
        if let Ok(mut groups) = self.groups.lock() {
            groups.remove(id);
        }
    }

    pub fn take_down(&self) {
        let groups: Vec<Pid> = match self.groups.lock() {
            Ok(groups) => groups.values().copied().collect(),
            Err(_) => return,
        };
        for group in &groups {
            let _ = killpg(*group, Signal::SIGTERM);
        }
        std::thread::sleep(TEARDOWN_GRACE);
        for group in &groups {
            let _ = killpg(*group, Signal::SIGKILL);
        }
    }
}

pub struct Config {
    pub vm_dir: PathBuf,
    pub vm_id: String,
    pub project: String,
    pub cid: u32,
    pub port: u32,
    pub askpass: PathBuf,
    pub approval_socket: Option<PathBuf>,
}

pub fn serve<S: Read + Write + AsFd>(
    config: &Config,
    inbox: &Inbox,
    live: &Live,
    socket: &mut S,
    id: &str,
) -> io::Result<()> {
    set_receive_timeout(socket.as_fd(), HANDSHAKE_TIMEOUT)?;
    let request: Request = frame::read_frame(socket)?;
    set_receive_timeout(socket.as_fd(), Duration::ZERO)?;
    if request.version != proto::VERSION {
        return frame::write_frame(
            socket,
            &HostFrame::Failed("the host speaks a different version of this protocol".into()),
        );
    }
    let argv: Vec<Vec<u8>> = request.argv.iter().map(|arg| arg.to_vec()).collect();
    if argv.is_empty() {
        return frame::write_frame(socket, &HostFrame::Failed("no command was sent".into()));
    }
    if request.description.trim().is_empty() || request.reason.trim().is_empty() {
        return frame::write_frame(
            socket,
            &HostFrame::Failed("a request needs both a description and a reason".into()),
        );
    }

    let cwd = PathBuf::from(OsStr::from_bytes(&request.cwd).to_owned());
    let pending = Pending {
        id: id.to_owned(),
        vm_id: config.vm_id.clone(),
        project: config.project.clone(),
        cwd: approval::quote(&request.cwd),
        description: approval::plain(&request.description),
        reason: approval::plain(&request.reason),
        command: approval::render_command(&argv),
        detached: request.detach,
        prompt: None,
    };
    let decision = match &config.approval_socket {
        None => {
            inbox.publish(&pending)?;
            await_decision(inbox, id, socket)?
        }
        Some(server) => match ask_approval_server(server, &pending, socket) {
            Ok(decision) => decision,
            Err(error) => {
                log!("hostdo-broker: {id}: {error}");
                return frame::write_frame(
                    socket,
                    &HostFrame::Failed(format!(
                        "{error}; command did not run (check that the approval server is running)"
                    )),
                );
            }
        },
    };
    match decision {
        None => return Ok(()),
        Some(Decision::Denied { reason }) => {
            return frame::write_frame(socket, &HostFrame::Denied { reason })
        }
        Some(Decision::Approved) => {}
    }

    if !cwd.is_dir() {
        return frame::write_frame(
            socket,
            &HostFrame::Failed(format!(
                "{}: no such file or directory on the host",
                approval::quote(&request.cwd)
            )),
        );
    }

    let askpass = crate::askpass::Context::new(inbox, &pending)?;
    let mut session = match Session::spawn(&argv, &cwd, &request, &askpass, config) {
        Ok(session) => session,
        Err(error) => {
            return frame::write_frame(
                socket,
                &HostFrame::Failed(format!("{}: {error}", approval::quote(&argv[0]))),
            )
        }
    };
    frame::write_frame(socket, &HostFrame::Started)?;

    if request.detach {
        let child = Pid::from_raw(session.child.id() as i32);
        std::thread::spawn(move || {
            let _ = waitpid(child, None);
        });
        return frame::write_frame(socket, &HostFrame::Exit(0));
    }

    live.add(id, session.group);
    let result = session.pump(socket);
    live.remove(id);
    result
}

fn await_decision<S: AsFd>(inbox: &Inbox, id: &str, socket: &S) -> io::Result<Option<Decision>> {
    loop {
        if let Some(outcome) = inbox.decision(id) {
            return Ok(Some(outcome));
        }
        let mut fds = [PollFd::new(socket.as_fd(), guest_left())];
        poll(&mut fds, PollTimeout::from(100u16))?;
        if !fds[0].revents().unwrap_or(PollFlags::empty()).is_empty() {
            return Ok(None);
        }
    }
}

#[derive(Clone, Copy)]
struct GuestLeft;

fn ask_approval_server<S: AsFd>(
    server: &Path,
    pending: &Pending,
    socket: &S,
) -> Result<Option<Decision>, ExchangeError> {
    let mut exchange = approval_socket::Exchange::start(server, pending)?;
    let guest = Watch {
        fd: socket.as_fd(),
        events: guest_left(),
        cause: GuestLeft,
    };
    Ok(match exchange.await_reply::<CommandVerdict, _>(&[guest])? {
        Awaited::Replied(verdict) => Some(verdict.into()),
        Awaited::Interrupted(GuestLeft) => None,
    })
}

struct Session {
    child: Child,
    group: Pid,
    terminal: Option<OwnedFd>,
    stdin: Option<OwnedFd>,
    stdout: Option<OwnedFd>,
    stderr: Option<OwnedFd>,
    status: Option<i32>,
    unwritten: Vec<u8>,
    input_credit: usize,
    input_ended: bool,
}

impl Session {
    fn spawn(
        argv: &[Vec<u8>],
        cwd: &Path,
        request: &Request,
        askpass: &crate::askpass::Context,
        config: &Config,
    ) -> io::Result<Self> {
        let mut command = Command::new(OsStr::from_bytes(&argv[0]));
        for argument in &argv[1..] {
            command.arg(OsStr::from_bytes(argument));
        }
        command.current_dir(cwd);
        if !request.pty && !request.detach {
            askpass.configure(
                &mut command,
                &config.askpass,
                config.approval_socket.as_deref(),
            );
        }
        if let Some(term) = &request.term {
            command.env("TERM", OsStr::from_bytes(term));
        }

        if request.detach {
            command.stdin(Stdio::null());
            command.stdout(Stdio::null());
            command.stderr(Stdio::null());
            unsafe {
                command.pre_exec(|| {
                    take_every_signal()?;
                    nix::unistd::setsid()?;
                    Ok(())
                });
            }
            let child = command.spawn()?;
            let group = Pid::from_raw(child.id() as i32);
            return Ok(Self {
                child,
                group,
                terminal: None,
                stdin: None,
                stdout: None,
                stderr: None,
                status: None,
                unwritten: Vec::new(),
                input_credit: 0,
                input_ended: false,
            });
        }

        if request.pty {
            let pty = tty::open_pty(request.rows, request.cols)?;
            let slave = pty.slave;
            let (stdin, stdout, stderr) =
                (slave.try_clone()?, slave.try_clone()?, slave.try_clone()?);
            command.stdin(Stdio::from(stdin));
            command.stdout(Stdio::from(stdout));
            command.stderr(Stdio::from(stderr));
            unsafe {
                command.pre_exec(|| {
                    take_every_signal()?;
                    die_with_the_broker()?;
                    nix::unistd::setsid()?;
                    tty::claim_controlling_terminal(BorrowedFd::borrow_raw(0))?;
                    Ok(())
                });
            }
            let child = command.spawn()?;
            drop(slave);
            set_nonblocking(pty.master.as_fd())?;
            let group = Pid::from_raw(child.id() as i32);
            Ok(Self {
                child,
                group,
                terminal: Some(pty.master),
                stdin: None,
                stdout: None,
                stderr: None,
                status: None,
                unwritten: Vec::new(),
                input_credit: 0,
                input_ended: false,
            })
        } else {
            command.stdin(Stdio::piped());
            command.stdout(Stdio::piped());
            command.stderr(Stdio::piped());
            unsafe {
                command.pre_exec(|| {
                    take_every_signal()?;
                    die_with_the_broker()?;
                    nix::unistd::setsid()?;
                    Ok(())
                });
            }
            let mut child = command.spawn()?;
            let stdin = OwnedFd::from(child.stdin.take().expect("piped stdin"));
            let stdout = OwnedFd::from(child.stdout.take().expect("piped stdout"));
            let stderr = OwnedFd::from(child.stderr.take().expect("piped stderr"));
            set_nonblocking(stdin.as_fd())?;
            set_nonblocking(stdout.as_fd())?;
            set_nonblocking(stderr.as_fd())?;
            let group = Pid::from_raw(child.id() as i32);
            Ok(Self {
                child,
                group,
                terminal: None,
                stdin: Some(stdin),
                stdout: Some(stdout),
                stderr: Some(stderr),
                status: None,
                unwritten: Vec::new(),
                input_credit: 0,
                input_ended: false,
            })
        }
    }

    fn pump<S: Read + Write + AsFd>(&mut self, socket: &mut S) -> io::Result<()> {
        let ended = self.relay(socket);
        if ended.is_err() {
            self.tear_down();
        }
        ended
    }

    fn relay<S: Read + Write + AsFd>(&mut self, socket: &mut S) -> io::Result<()> {
        let mut buffer = [0u8; 16 * 1024];
        self.grant_input(socket, INPUT_WINDOW)?;
        loop {
            let input_pending = !self.unwritten.is_empty();
            let ready: Vec<(Source, PollFlags)> = {
                let mut watched = vec![(Source::Socket, socket.as_fd(), PollFlags::POLLIN)];
                if let Some(target) = self.input_target().filter(|_| input_pending) {
                    watched.push((Source::Input, target, PollFlags::POLLOUT));
                }
                let outputs = [
                    (Source::Terminal, &self.terminal),
                    (Source::Stdout, &self.stdout),
                    (Source::Stderr, &self.stderr),
                ];
                for (source, output) in outputs {
                    if let Some(output) = output {
                        watched.push((source, output.as_fd(), PollFlags::POLLIN));
                    }
                }
                let mut fds: Vec<PollFd> = watched
                    .iter()
                    .map(|(_, fd, wanted)| PollFd::new(*fd, *wanted))
                    .collect();
                poll(&mut fds, PollTimeout::from(100u16))?;
                watched
                    .iter()
                    .zip(&fds)
                    .map(|((source, ..), fd)| (*source, fd.revents().unwrap_or(PollFlags::empty())))
                    .collect()
            };

            for (source, events) in ready {
                if events.is_empty() {
                    continue;
                }
                match source {
                    Source::Socket => {
                        if events.contains(PollFlags::POLLIN) {
                            if !self.take_guest_frame(socket)? {
                                self.tear_down();
                                return Ok(());
                            }
                        } else {
                            self.tear_down();
                            return Ok(());
                        }
                    }
                    Source::Input => self.write_input(socket)?,
                    Source::Terminal => {
                        let read =
                            read_some(self.terminal.as_ref().expect("terminal"), &mut buffer);
                        match read {
                            Some(0) => self.terminal = None,
                            Some(count) => frame::write_frame(
                                socket,
                                &HostFrame::Stdout(ByteBuf::from(buffer[..count].to_vec())),
                            )?,
                            None => {}
                        }
                    }
                    Source::Stdout => {
                        let read = read_some(self.stdout.as_ref().expect("stdout"), &mut buffer);
                        match read {
                            Some(0) => self.stdout = None,
                            Some(count) => frame::write_frame(
                                socket,
                                &HostFrame::Stdout(ByteBuf::from(buffer[..count].to_vec())),
                            )?,
                            None => {}
                        }
                    }
                    Source::Stderr => {
                        let read = read_some(self.stderr.as_ref().expect("stderr"), &mut buffer);
                        match read {
                            Some(0) => self.stderr = None,
                            Some(count) => frame::write_frame(
                                socket,
                                &HostFrame::Stderr(ByteBuf::from(buffer[..count].to_vec())),
                            )?,
                            None => {}
                        }
                    }
                }
            }

            self.reap();
            let drained = self.terminal.is_none() && self.stdout.is_none() && self.stderr.is_none();
            if let Some(status) = self.status {
                if drained {
                    return frame::write_frame(socket, &HostFrame::Exit(status));
                }
            }
        }
    }

    fn take_guest_frame<S: Read + Write + AsFd>(&mut self, socket: &mut S) -> io::Result<bool> {
        let frame: GuestFrame = match frame::read_frame(socket) {
            Ok(frame) => frame,
            Err(ReadError::Closed | ReadError::Io(_)) => return Ok(false),
            Err(not_a_frame) => return Err(not_a_frame.into()),
        };
        match frame {
            GuestFrame::Stdin(data) => {
                self.input_credit = self.input_credit.checked_sub(data.len()).ok_or_else(|| {
                    let overrun = InputOverrun {
                        sent: data.len(),
                        credit: self.input_credit,
                    };
                    io::Error::new(io::ErrorKind::InvalidData, overrun)
                })?;
                if self.input_target().is_some() {
                    self.unwritten.extend_from_slice(&data);
                    self.write_input(socket)?;
                }
            }
            GuestFrame::StdinEof => {
                self.input_ended = true;
                if self.unwritten.is_empty() {
                    self.stdin = None;
                }
            }
            GuestFrame::Signal(number) => {
                if let Ok(signal) = Signal::try_from(number) {
                    let _ = killpg(self.group, signal);
                }
            }
            GuestFrame::Winsize { rows, cols } => {
                if let Some(terminal) = &self.terminal {
                    let _ = tty::set_window_size(terminal.as_fd(), rows, cols);
                }
            }
        }
        Ok(true)
    }

    fn input_target(&self) -> Option<BorrowedFd<'_>> {
        self.terminal
            .as_ref()
            .or(self.stdin.as_ref())
            .map(|target| target.as_fd())
    }

    fn grant_input<S: Write>(&mut self, socket: &mut S, bytes: usize) -> io::Result<()> {
        self.input_credit += bytes;
        frame::write_frame(socket, &HostFrame::InputCredit(bytes))
    }

    fn write_input<S: Write>(&mut self, socket: &mut S) -> io::Result<()> {
        let Some(target) = self.input_target() else {
            return Ok(());
        };
        match nix::unistd::write(target, &self.unwritten) {
            Ok(written) => {
                self.unwritten.drain(..written);
                self.grant_input(socket, written)?;
            }
            Err(Errno::EAGAIN | Errno::EINTR) => {}
            Err(Errno::EPIPE) => {
                self.unwritten.clear();
                self.stdin = None;
            }
            Err(error) => return Err(error.into()),
        }
        if self.unwritten.is_empty() && self.input_ended {
            self.stdin = None;
        }
        Ok(())
    }

    fn reap(&mut self) {
        if self.status.is_some() {
            return;
        }
        match waitpid(
            Pid::from_raw(self.child.id() as i32),
            Some(WaitPidFlag::WNOHANG),
        ) {
            Ok(WaitStatus::Exited(_, code)) => self.status = Some(code),
            Ok(WaitStatus::Signaled(_, signal, _)) => self.status = Some(128 + signal as i32),
            _ => {}
        }
    }

    fn tear_down(&mut self) {
        self.reap();
        if self.status.is_some() {
            return;
        }
        let _ = killpg(self.group, Signal::SIGTERM);
        let deadline = Instant::now() + TEARDOWN_GRACE;
        while Instant::now() < deadline {
            self.reap();
            if self.status.is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = killpg(self.group, Signal::SIGKILL);
        let _ = waitpid(Pid::from_raw(self.child.id() as i32), None);
    }
}

unsafe fn die_with_the_broker() -> io::Result<()> {
    prctl::set_pdeathsig(Some(Signal::SIGTERM))?;
    Ok(())
}

unsafe fn take_every_signal() -> io::Result<()> {
    SigSet::empty().thread_set_mask()?;
    Ok(())
}

#[derive(Clone, Copy)]
enum Source {
    Socket,
    Input,
    Terminal,
    Stdout,
    Stderr,
}

fn guest_left() -> PollFlags {
    PollFlags::from_bits_retain(nix::libc::POLLRDHUP)
}

fn set_receive_timeout(fd: BorrowedFd<'_>, timeout: Duration) -> io::Result<()> {
    let value = TimeVal::new(
        timeout.as_secs() as i64,
        timeout.subsec_micros() as nix::sys::time::suseconds_t,
    );
    setsockopt(&fd, sockopt::ReceiveTimeout, &value)?;
    Ok(())
}

fn set_nonblocking(fd: BorrowedFd<'_>) -> io::Result<()> {
    let flags = OFlag::from_bits_truncate(fcntl(fd, FcntlArg::F_GETFL)?);
    fcntl(fd, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK))?;
    Ok(())
}

fn read_some(fd: &OwnedFd, buffer: &mut [u8]) -> Option<usize> {
    match nix::unistd::read(fd.as_fd(), buffer) {
        Ok(read) => Some(read),
        Err(Errno::EAGAIN) => None,
        Err(Errno::EINTR) => None,
        Err(_) => Some(0),
    }
}
