use super::discovery::{self, Watch};
use super::leader::{LeaderLock, Rank};
use super::wire::{Hello, Lines, Message, PeerResult};
use super::{
    JoinError, Leadership, Live, RequestHandler, Responder, Shared, Writer, PEER_PROTOCOL_VERSION,
    SOCKET_NAME,
};
use crate::doorbell::Doorbell;
use crate::log;
use nix::errno::Errno;
use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
use nix::sys::socket::{getsockopt, sockopt::PeerCredentials};
use rustix::io::Errno as RustixErrno;
use rustix::net::{
    connect, socket_with, sockopt::socket_error, AddressFamily, SocketAddrUnix, SocketFlags,
    SocketType,
};
use rustix::process::{pidfd_open, Pid, PidfdFlags};
use std::collections::HashMap;
use std::fs;
use std::io::{self, Read};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const GREET_WITHIN: Duration = Duration::from_secs(2);

const CONNECT_WITHIN: Duration = GREET_WITHIN;

const DIAL_A_FULL_BACKLOG_AGAIN_AFTER: Duration = Duration::from_millis(100);

const PAUSE_ACCEPTING_AFTER_A_FAILURE: Duration = Duration::from_millis(200);

const REDIAL_AFTER: [Duration; 3] = [
    Duration::from_millis(200),
    Duration::from_secs(1),
    Duration::from_secs(2),
];

pub struct Setup {
    pub hello: Hello,
    pub registry: PathBuf,
    pub socket: PathBuf,
    pub lock: PathBuf,
    pub shared: Arc<Shared>,
    pub handler: Box<dyn RequestHandler>,
    pub doorbell: Arc<Doorbell>,
    pub acted: Arc<Doorbell>,
    pub stop: UnixStream,
}

enum Stage {
    Greeting {
        by: Instant,
    },
    Greeted {
        hello: Hello,
        process: Option<OwnedFd>,
    },
}

struct Connection {
    stream: UnixStream,
    writer: Arc<Writer>,
    lines: Lines,
    dialed: Option<String>,
    stage: Stage,
}

impl Connection {
    fn peer_id(&self) -> Option<&str> {
        match &self.stage {
            Stage::Greeted { hello, .. } => Some(&hello.vm_id),
            Stage::Greeting { .. } => self.dialed.as_deref(),
        }
    }

    fn greet_by(&self) -> Option<Instant> {
        match self.stage {
            Stage::Greeting { by } => Some(by),
            Stage::Greeted { .. } => None,
        }
    }
}

enum Progress {
    Completing,
    AgainAt(Instant),
}

struct Dialing {
    socket: OwnedFd,
    address: SocketAddrUnix,
    by: Instant,
    progress: Progress,
}

impl Dialing {
    fn next_timer(&self) -> Instant {
        match self.progress {
            Progress::Completing => self.by,
            Progress::AgainAt(at) => at.min(self.by),
        }
    }
}

enum Attempt {
    Connected,
    Completing,
    Busy,
    Absent,
    Failed(io::Error),
}

fn attempt(socket: &OwnedFd, address: &SocketAddrUnix) -> Attempt {
    match connect(socket, address) {
        Ok(()) | Err(RustixErrno::ISCONN) => Attempt::Connected,
        Err(RustixErrno::INPROGRESS | RustixErrno::ALREADY) => Attempt::Completing,
        Err(RustixErrno::AGAIN | RustixErrno::INTR) => Attempt::Busy,
        Err(RustixErrno::CONNREFUSED | RustixErrno::NOENT) => Attempt::Absent,
        Err(errno) => Attempt::Failed(errno.into()),
    }
}

fn completed(socket: &OwnedFd) -> Attempt {
    match socket_error(socket) {
        Ok(Ok(())) => Attempt::Connected,
        Ok(Err(RustixErrno::CONNREFUSED | RustixErrno::NOENT)) => Attempt::Absent,
        Ok(Err(errno)) | Err(errno) => Attempt::Failed(errno.into()),
    }
}

#[derive(Default)]
struct Ready {
    stop: bool,
    acted: bool,
    listener: bool,
    watch: bool,
    exited: Vec<usize>,
    connections: Vec<u64>,
    dialed: Vec<String>,
}

#[derive(Default)]
struct Redial {
    at: Option<Instant>,
    failed_in_a_row: usize,
}

impl Redial {
    fn schedule(&mut self, now: Instant) {
        if self.at.is_some() {
            return;
        }
        let wait = REDIAL_AFTER[self.failed_in_a_row.min(REDIAL_AFTER.len() - 1)];
        self.at = Some(now + wait);
        self.failed_in_a_row = self.failed_in_a_row.saturating_add(1);
    }

    fn succeeded(&mut self) {
        self.failed_in_a_row = 0;
    }

    fn cancel(&mut self) {
        self.at = None;
    }

    fn take_if_due(&mut self, now: Instant) -> bool {
        let due = self.at.is_some_and(|at| now >= at);
        if due {
            self.at = None;
        }
        due
    }
}

struct Served {
    listener: UnixListener,
    socket: PathBuf,
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        removed => removed,
    }
}

impl Served {
    fn bind(socket: &Path) -> io::Result<Self> {
        let binding = socket.with_extension(format!("binding-{}", std::process::id()));
        remove_if_present(&binding)?;
        let listener = UnixListener::bind(&binding)?;
        let placed = fs::set_permissions(&binding, fs::Permissions::from_mode(0o600))
            .and_then(|()| listener.set_nonblocking(true))
            .and_then(|()| fs::rename(&binding, socket));
        if let Err(error) = placed {
            if let Err(removal) = remove_if_present(&binding) {
                log!("cannot remove {}: {removal}", binding.display());
            }
            return Err(error);
        }
        Ok(Served {
            listener,
            socket: socket.into(),
        })
    }
}

impl Drop for Served {
    fn drop(&mut self) {
        if let Err(error) = remove_if_present(&self.socket) {
            log!("cannot remove {}: {error}", self.socket.display());
        }
    }
}

pub struct Node {
    hello: Hello,
    rank: Rank,
    registry: PathBuf,
    served: Served,
    watch: Watch,
    lock: LeaderLock,
    shared: Arc<Shared>,
    handler: Box<dyn RequestHandler>,
    doorbell: Arc<Doorbell>,
    acted: Arc<Doorbell>,
    stop: UnixStream,
    leadership: Leadership,
    connections: HashMap<u64, Connection>,
    next_connection: u64,
    dialing: HashMap<String, Dialing>,
    departed: Vec<OwnedFd>,
    accepting_again_at: Option<Instant>,
    redial: Redial,
}

fn open_the_process_of(stream: &UnixStream) -> io::Result<OwnedFd> {
    let credentials = getsockopt(stream, PeerCredentials)?;
    let pid = Pid::from_raw(credentials.pid()).ok_or_else(|| {
        io::Error::new(io::ErrorKind::NotFound, "the peer has no process id here")
    })?;
    Ok(pidfd_open(pid, PidfdFlags::empty())?)
}

fn poll_timeout(wait: Duration) -> PollTimeout {
    let rounded_up = wait.saturating_add(Duration::from_nanos(999_999));
    PollTimeout::try_from(rounded_up).unwrap_or(PollTimeout::MAX)
}

impl Node {
    pub fn start(setup: Setup) -> Result<Node, JoinError> {
        let served = Served::bind(&setup.socket)
            .map_err(|error| JoinError::Bind(setup.socket.clone(), error))?;
        let watch = Watch::new(&setup.registry, &setup.lock).map_err(JoinError::Watch)?;
        Ok(Node {
            rank: Rank {
                service_version: setup.hello.service_version,
                vm_id: setup.hello.vm_id.clone(),
            },
            hello: setup.hello,
            registry: setup.registry,
            served,
            watch,
            lock: LeaderLock::new(setup.lock),
            shared: setup.shared,
            handler: setup.handler,
            doorbell: setup.doorbell,
            acted: setup.acted,
            stop: setup.stop,
            leadership: Leadership::Following,
            connections: HashMap::new(),
            next_connection: 0,
            dialing: HashMap::new(),
            departed: Vec::new(),
            accepting_again_at: None,
            redial: Redial::default(),
        })
    }

    pub fn run(mut self) -> io::Result<()> {
        self.dial_siblings(Instant::now());
        self.reconsider();
        loop {
            let ready = self.wait()?;
            if ready.stop {
                return Ok(());
            }
            if ready.acted {
                self.acted.answer()?;
            }
            let now = Instant::now();
            ready.exited.iter().rev().for_each(|&index| {
                drop(self.departed.swap_remove(index));
            });
            if ready.listener {
                self.accept(now);
            }
            if ready.watch {
                match self.watch.read() {
                    Ok(noticed) if noticed.siblings_changed => self.dial_siblings(now),
                    Ok(_) => {}
                    Err(error) => log!("cannot read what changed in the registry: {error}"),
                }
            }
            for connection in ready.connections {
                self.read_from(connection);
            }
            for vm_id in ready.dialed {
                self.dial_completed(vm_id, now);
            }
            self.on_timers(now);
            self.reconsider();
        }
    }

    fn next_timer(&self) -> Option<Instant> {
        self.connections
            .values()
            .filter_map(Connection::greet_by)
            .chain(self.dialing.values().map(Dialing::next_timer))
            .chain(self.accepting_again_at)
            .chain(self.redial.at)
            .min()
    }

    fn wait(&self) -> io::Result<Ready> {
        let now = Instant::now();
        let accepting = self.accepting_again_at.is_none_or(|at| now >= at);
        let ids: Vec<u64> = self.connections.keys().copied().collect();
        let completing: Vec<&String> = self
            .dialing
            .iter()
            .filter(|(_, dialing)| matches!(dialing.progress, Progress::Completing))
            .map(|(vm_id, _)| vm_id)
            .collect();
        let mut fds = vec![
            PollFd::new(self.stop.as_fd(), PollFlags::POLLIN),
            PollFd::new(self.acted.as_fd(), PollFlags::POLLIN),
            PollFd::new(
                self.served.listener.as_fd(),
                if accepting {
                    PollFlags::POLLIN
                } else {
                    PollFlags::empty()
                },
            ),
            PollFd::new(self.watch.as_fd(), PollFlags::POLLIN),
        ];
        fds.extend(
            self.departed
                .iter()
                .map(|process| PollFd::new(process.as_fd(), PollFlags::POLLIN)),
        );
        fds.extend(ids.iter().filter_map(|id| {
            let connection = self.connections.get(id)?;
            Some(PollFd::new(connection.stream.as_fd(), PollFlags::POLLIN))
        }));
        fds.extend(completing.iter().filter_map(|vm_id| {
            let dialing = self.dialing.get(*vm_id)?;
            Some(PollFd::new(dialing.socket.as_fd(), PollFlags::POLLOUT))
        }));
        let timeout = self.next_timer().map_or(PollTimeout::NONE, |at| {
            poll_timeout(at.saturating_duration_since(now))
        });
        match poll(&mut fds, timeout) {
            Ok(_) => {}
            Err(Errno::EINTR) => return Ok(Ready::default()),
            Err(errno) => return Err(errno.into()),
        }
        let fired: Vec<bool> = fds
            .iter()
            .map(|fd| fd.revents().is_some_and(|events| !events.is_empty()))
            .collect();
        let (fixed, rest) = fired.split_at(4);
        let (exited, rest) = rest.split_at(self.departed.len());
        let (connections, dialed) = rest.split_at(ids.len());
        Ok(Ready {
            stop: fixed[0],
            acted: fixed[1],
            listener: fixed[2] && accepting,
            watch: fixed[3],
            exited: exited
                .iter()
                .enumerate()
                .filter_map(|(index, &fired)| fired.then_some(index))
                .collect(),
            connections: ids
                .into_iter()
                .zip(connections.iter().copied())
                .filter_map(|(id, fired)| fired.then_some(id))
                .collect(),
            dialed: completing
                .into_iter()
                .zip(dialed.iter().copied())
                .filter(|&(_, fired)| fired)
                .map(|(vm_id, _)| vm_id.clone())
                .collect(),
        })
    }

    fn on_timers(&mut self, now: Instant) {
        if self.accepting_again_at.is_some_and(|at| now >= at) {
            self.accepting_again_at = None;
        }
        self.dial_again_or_give_up(now);
        if self.redial.take_if_due(now) {
            self.dial_siblings(now);
        }
        let silent: Vec<u64> = self
            .connections
            .iter()
            .filter(|(_, connection)| connection.greet_by().is_some_and(|by| now >= by))
            .map(|(&id, _)| id)
            .collect();
        for id in silent {
            log!(
                "a peer connection sent no greeting within {} s; it is closed",
                GREET_WITHIN.as_secs()
            );
            self.close(id);
        }
    }

    fn accept(&mut self, now: Instant) {
        loop {
            match self.served.listener.accept() {
                Ok((stream, _)) => self.add(stream, None, now),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return,
                Err(error) => {
                    log!(
                        "cannot accept a peer, so peers wait {} ms to be accepted: {error}",
                        PAUSE_ACCEPTING_AFTER_A_FAILURE.as_millis()
                    );
                    self.accepting_again_at = Some(now + PAUSE_ACCEPTING_AFTER_A_FAILURE);
                    return;
                }
            }
        }
    }

    fn dial_siblings(&mut self, now: Instant) {
        let siblings = match discovery::siblings_to_dial(&self.registry, &self.hello.vm_id) {
            Ok(siblings) => siblings,
            Err(error) => {
                log!("cannot read the registry for peers: {error}");
                self.redial.schedule(now);
                return;
            }
        };
        let mut missing = false;
        for sibling in siblings {
            let known = self
                .shared
                .with_table(|table| table.peers.contains_key(&sibling.vm_id))
                || self.dialing.contains_key(&sibling.vm_id)
                || self
                    .connections
                    .values()
                    .any(|connection| connection.dialed.as_ref() == Some(&sibling.vm_id));
            if known {
                continue;
            }
            missing = true;
            match self.watch.watch_vm_dir(&sibling.vm_dir) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => {
                    log!(
                        "cannot watch {} for its peer socket: {error}",
                        sibling.vm_dir.display()
                    );
                    continue;
                }
            }
            self.dial(sibling.vm_id, &sibling.vm_dir.join(SOCKET_NAME), now);
        }
        if missing {
            self.redial.schedule(now);
        } else {
            self.redial.cancel();
        }
    }

    fn dial(&mut self, vm_id: String, socket: &Path, now: Instant) {
        let dialing = SocketAddrUnix::new(socket).and_then(|address| {
            let socket = socket_with(
                AddressFamily::UNIX,
                SocketType::STREAM,
                SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
                None,
            )?;
            Ok(Dialing {
                socket,
                address,
                by: now + CONNECT_WITHIN,
                progress: Progress::Completing,
            })
        });
        match dialing {
            Ok(dialing) => {
                let attempted = attempt(&dialing.socket, &dialing.address);
                self.dial_attempted(vm_id, dialing, attempted, now);
            }
            Err(errno) => log!("cannot dial the peer {vm_id}: {errno}"),
        }
    }

    fn dial_attempted(
        &mut self,
        vm_id: String,
        mut dialing: Dialing,
        attempted: Attempt,
        now: Instant,
    ) {
        match attempted {
            Attempt::Connected => self.add(UnixStream::from(dialing.socket), Some(vm_id), now),
            Attempt::Completing => {
                dialing.progress = Progress::Completing;
                self.dialing.insert(vm_id, dialing);
            }
            Attempt::Busy => {
                dialing.progress = Progress::AgainAt(now + DIAL_A_FULL_BACKLOG_AGAIN_AFTER);
                self.dialing.insert(vm_id, dialing);
            }
            Attempt::Absent => self.redial.schedule(now),
            Attempt::Failed(error) => {
                log!("cannot reach the peer {vm_id}: {error}");
                self.redial.schedule(now);
            }
        }
    }

    fn dial_completed(&mut self, vm_id: String, now: Instant) {
        if let Some(dialing) = self.dialing.remove(&vm_id) {
            let completed = completed(&dialing.socket);
            self.dial_attempted(vm_id, dialing, completed, now);
        }
    }

    fn dial_again_or_give_up(&mut self, now: Instant) {
        let due: Vec<String> = self
            .dialing
            .iter()
            .filter(|(_, dialing)| now >= dialing.next_timer())
            .map(|(vm_id, _)| vm_id.clone())
            .collect();
        for vm_id in due {
            let Some(dialing) = self.dialing.remove(&vm_id) else {
                continue;
            };
            if now >= dialing.by {
                log!(
                    "the peer {vm_id} took no connection within {} s; it is dialled again later",
                    CONNECT_WITHIN.as_secs()
                );
                self.redial.schedule(now);
                continue;
            }
            let attempted = attempt(&dialing.socket, &dialing.address);
            self.dial_attempted(vm_id, dialing, attempted, now);
        }
    }

    fn add(&mut self, stream: UnixStream, dialed: Option<String>, now: Instant) {
        let writer = stream
            .set_nonblocking(true)
            .and_then(|()| stream.try_clone())
            .map(|clone| {
                Arc::new(Writer {
                    stream: Mutex::new(clone),
                })
            });
        let writer = match writer {
            Ok(writer) => writer,
            Err(error) => {
                log!("cannot set up a peer connection: {error}");
                return;
            }
        };
        if let Err(error) = writer.send(&Message::Hello(self.hello.clone())) {
            log!("cannot greet a peer: {error}");
            return;
        }
        let id = self.next_connection;
        self.next_connection += 1;
        self.connections.insert(
            id,
            Connection {
                stream,
                writer,
                lines: Lines::default(),
                dialed,
                stage: Stage::Greeting {
                    by: now + GREET_WITHIN,
                },
            },
        );
    }

    fn read_from(&mut self, id: u64) {
        let mut received = [0; 1 << 16];
        let Some(connection) = self.connections.get_mut(&id) else {
            return;
        };
        let messages = match (&connection.stream).read(&mut received) {
            Ok(0) => return self.close(id),
            Ok(read) => connection.lines.take(&received[..read]),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return,
            Err(error) if error.kind() == io::ErrorKind::ConnectionReset => return self.close(id),
            Err(error) => {
                log!("cannot read from a peer: {error}");
                return self.close(id);
            }
        };
        match messages {
            Ok(messages) => messages
                .into_iter()
                .for_each(|message| self.take(id, message)),
            Err(error) => {
                log!("a peer broke the protocol: {error}");
                self.close(id);
            }
        }
    }

    fn take(&mut self, id: u64, message: Message) {
        let Some(connection) = self.connections.get(&id) else {
            return;
        };
        let greeted = matches!(connection.stage, Stage::Greeted { .. });
        match (message, greeted) {
            (Message::Hello(hello), false) => self.greeted(id, hello),
            (
                Message::Request {
                    id: request,
                    op,
                    within,
                },
                true,
            ) => match Instant::now().checked_add(within) {
                Some(answer_by) => self.handler.take(
                    op,
                    Responder {
                        id: request,
                        writer: Arc::clone(&connection.writer),
                        answer_by,
                    },
                ),
                None => {
                    log!("a peer asked to {op:?} within {within:?}, longer than any clock runs");
                    self.close(id);
                }
            },
            (
                Message::Response {
                    id: request,
                    result,
                },
                true,
            ) => self.answered(id, request, result),
            (message, _) => {
                log!("a peer sent {message:?} out of turn");
                self.close(id);
            }
        }
    }

    fn answered(&self, connection: u64, request: u64, result: PeerResult) {
        let waiter = self
            .shared
            .with_table(|table| match table.waiters.get(&request) {
                Some(waiter) if waiter.connection == connection => table.waiters.remove(&request),
                Some(_) | None => None,
            });
        if let Some(waiter) = waiter {
            waiter.answer(super::outcome_of(result));
        }
    }

    fn greeted(&mut self, id: u64, hello: Hello) {
        if hello.protocol_version != PEER_PROTOCOL_VERSION {
            log!(
                "the peer {} speaks peer protocol {}, this service {PEER_PROTOCOL_VERSION}; it is left out",
                hello.vm_id,
                hello.protocol_version
            );
            return self.leave_out(id);
        }
        if hello.vm_id == self.hello.vm_id {
            return self.leave_out(id);
        }
        let Some(connection) = self.connections.get_mut(&id) else {
            return;
        };
        if let Some(dialed) = connection
            .dialed
            .as_ref()
            .filter(|&dialed| *dialed != hello.vm_id)
        {
            log!(
                "the socket of the peer {dialed} answered as {}; the connection is closed",
                hello.vm_id
            );
            return self.close(id);
        }
        let process = match open_the_process_of(&connection.stream) {
            Ok(process) => Some(process),
            Err(error) => {
                log!(
                    "cannot watch the process of the peer {}, so a crash of it as leader hands over only at the next lock event: {error}",
                    hello.vm_id
                );
                None
            }
        };
        if connection.dialed.is_some() {
            self.redial.succeeded();
        }
        connection.stage = Stage::Greeted {
            hello: hello.clone(),
            process,
        };
        let live = Live {
            connection: id,
            rank: Rank {
                service_version: hello.service_version,
                vm_id: hello.vm_id.clone(),
            },
            writer: Arc::clone(&connection.writer),
        };
        let replaced = self
            .shared
            .with_table(|table| table.peers.insert(hello.vm_id.clone(), live));
        match replaced {
            Some(replaced) => self.close(replaced.connection),
            None => log!(
                "the peer {} joined with service version {}",
                hello.vm_id,
                hello.service_version
            ),
        }
        self.ring();
    }

    fn close(&mut self, id: u64) {
        let dialer_of_the_peer = self
            .connections
            .get(&id)
            .and_then(Connection::peer_id)
            .is_some_and(|peer| peer > self.hello.vm_id.as_str());
        self.leave_out(id);
        if dialer_of_the_peer {
            self.redial.schedule(Instant::now());
        }
    }

    fn leave_out(&mut self, id: u64) {
        let Some(connection) = self.connections.remove(&id) else {
            return;
        };
        if let Err(error) = connection.writer.close() {
            log!("cannot close a peer connection: {error}");
        }
        let Stage::Greeted { hello, process } = connection.stage else {
            return;
        };
        let left = self.shared.with_table(|table| {
            table.fail_waiters_of(id);
            let live = table
                .peers
                .get(&hello.vm_id)
                .is_some_and(|live| live.connection == id);
            if live {
                table.peers.remove(&hello.vm_id);
            }
            live
        });
        if left {
            log!("the peer {} left", hello.vm_id);
            // The kernel reports the close of a crashed holder's lock file to inotify before it
            // drops the flock, while a pidfd wakes only after the process has released its files.
            self.departed.extend(process);
            self.ring();
        }
    }

    fn reconsider(&mut self) {
        let outranks_every_peer = self
            .shared
            .with_table(|table| table.peers.values().all(|live| live.rank < self.rank));
        if outranks_every_peer {
            if let Err(error) = self.lock.contend() {
                log!("cannot take the memory leader lock: {error}");
            }
        }
        let leadership = if outranks_every_peer && self.lock.is_held() {
            Leadership::Leading
        } else {
            Leadership::Following
        };
        let acting = self.shared.with_table(|table| {
            table.leadership = leadership;
            table.acts_in_flight > 0
        });
        if !outranks_every_peer && !acting {
            self.release_the_lock();
        }
        if leadership == Leadership::Leading || !outranks_every_peer {
            self.departed.clear();
        }
        if leadership == self.leadership {
            return;
        }
        self.leadership = leadership;
        match leadership {
            Leadership::Leading => log!("this VM now leads the memory rescue of the host"),
            Leadership::Following => log!("this VM no longer leads the memory rescue of the host"),
        }
        self.ring();
    }

    fn release_the_lock(&mut self) {
        if let Err(error) = self.lock.release() {
            log!("cannot unlock the memory leader lock, so it is freed only as it closes: {error}");
        }
    }

    fn ring(&self) {
        if let Err(error) = self.doorbell.ring() {
            log!("cannot wake the host service: {error}");
        }
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        self.shared
            .with_table(|table| table.leadership = Leadership::Following);
        if self.leadership == Leadership::Leading {
            log!("this VM no longer leads the memory rescue of the host, as its peer thread stops");
        }
        let ids: Vec<u64> = self.connections.keys().copied().collect();
        for id in ids {
            self.leave_out(id);
        }
        self.shared.wait_for_every_act_to_end();
        self.release_the_lock();
        self.ring();
    }
}
