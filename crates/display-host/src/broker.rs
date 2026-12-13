// SPDX-License-Identifier: MIT

//! Host-side display policy, approval, security-context, and `bwrap` supervisor broker.

use std::collections::{HashMap, VecDeque};
use std::error::Error;
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use hostdo::approval::{self, Decision, Inbox, Pending};
use hostdo::approval_socket::{Awaited, CommandVerdict, Exchange, Watch};
use isolated_vm_display_wire::broker_control::{
    encode_line, BrokerControlError, BrokerToHost, HostToBroker, LineReader,
};
use isolated_vm_display_wire::policy::{ControlReply, ControlRequest, ControlStatus, DisplayPolicy};
use isolated_vm_display_wire::ReadStatus;
use nix::poll::{PollFd as NixPollFd, PollFlags as NixPollFlags, PollTimeout as NixPollTimeout};
use nix::sys::signal::{kill, Signal};
use nix::sys::socket::{
    bind as nix_bind, getpeername, listen as nix_listen, socket as nix_socket, AddressFamily as NixAf,
    Backlog, SockFlag, SockType, VsockAddr,
};
use nix::unistd::Pid;
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use rustix::fs::{fchmod, fcntl_getfl, fcntl_setfl, Mode, OFlags};
use rustix::io::{fcntl_setfd, read, write, Errno, FdFlags};
use rustix::net::{
    accept_with, bind, connect, listen, socket_with, socketpair, AddressFamily, SocketAddrUnix,
    SocketFlags, SocketType,
};
use rustix::pipe::{pipe_with, PipeFlags};
use vm_channel::vsock::CID_ANY;
use vm_log::log;

use crate::secctx::{self, SecurityContext};
use crate::seqpacket::{remove_stale_socket, SeqpacketError};

const TEARDOWN_GRACE: Duration = Duration::from_secs(1);
const REAP_POLL_MS: i64 = 200;
const INBOX_POLL_MS: u16 = 100;

/// Serializes child process spawns so clearing `FD_CLOEXEC` on inherited client descriptors
/// can never leak a descriptor into a sibling spawn.
static SPAWN_LOCK: Mutex<()> = Mutex::new(());

/// Configuration for [`Broker`].
#[derive(Clone, Debug)]
pub struct BrokerConfig {
    /// Per-VM runtime directory (hosts `display-control.sock` and `wayland-secctx.sock`).
    pub vm_dir: PathBuf,
    /// Stable VM identifier (used for window prefixes, security context, and approval requests).
    pub vm_id: String,
    /// Project path associated with this VM (shown in approval prompts).
    pub project: String,
    /// Expected guest vsock CID.
    pub cid: u32,
    /// Host vsock port to listen on when display policy is enabled.
    pub port: u32,
    /// Initial display policy.
    pub initial_policy: DisplayPolicy,
    /// Path to the `isolated-vm-display-host` executable.
    pub display_host_bin: PathBuf,
    /// Optional path to `bwrap`; when set, each `display-host` runs inside a bubblewrap sandbox.
    pub bwrap_bin: Option<PathBuf>,
    /// Explicit host Wayland socket path; falls back to `$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY`.
    pub wayland_socket: Option<PathBuf>,
    /// Optional `ftlproxy-display-redeem` `SOCK_SEQPACKET` socket path for GPU zero-copy.
    pub redeem_socket: Option<PathBuf>,
    /// Optional Unix stream socket path used instead of `AF_VSOCK` (for local integration tests).
    pub vsock_unix_socket: Option<PathBuf>,
    /// Optional `ULTRA_VM_APPROVAL_SOCKET` path; falls back to the file inbox under `vm_dir`.
    pub approval_socket: Option<PathBuf>,
}

/// Errors produced while starting or running [`Broker`].
#[derive(Debug)]
pub enum BrokerError {
    /// Creating `vm_dir` or binding/removing a control or listener socket failed.
    Io(io::Error),
    /// Existing path for a broker socket was not a socket or could not be removed.
    StaleSocket(SeqpacketError),
    /// Encoding a control reply failed.
    ControlProtocol(BrokerControlError),
    /// Binding the `AF_VSOCK` guest listener failed.
    VsockListen(io::Error),
    /// Locking the spawn mutex failed because another thread panicked while holding it.
    SpawnLockPoisoned,
}

impl fmt::Display for BrokerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(_) => f.write_str("display broker I/O error"),
            Self::StaleSocket(_) => f.write_str("failed to clear stale broker socket path"),
            Self::ControlProtocol(_) => f.write_str("display broker control protocol error"),
            Self::VsockListen(_) => f.write_str("failed to bind display broker vsock listener"),
            Self::SpawnLockPoisoned => f.write_str("display broker spawn lock poisoned"),
        }
    }
}

impl Error for BrokerError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) | Self::VsockListen(err) => Some(err),
            Self::StaleSocket(err) => Some(err),
            Self::ControlProtocol(err) => Some(err),
            Self::SpawnLockPoisoned => None,
        }
    }
}

/// Handle used to wake and cleanly stop a running [`Broker`].
pub struct ShutdownHandle {
    tx: OwnedFd,
}

impl ShutdownHandle {
    /// Signals the broker event loop to shut down cleanly.
    pub fn trigger(&self) {
        if let Err(err) = write(&self.tx, &[1u8]) {
            if err != Errno::AGAIN && err != Errno::PIPE {
                log!("display-broker: failed to signal shutdown pipe: {err}");
            }
        }
    }
}

enum GuestListener {
    Vsock(OwnedFd),
    Unix { fd: OwnedFd, path: PathBuf },
}

impl AsFd for GuestListener {
    fn as_fd(&self) -> BorrowedFd<'_> {
        match self {
            Self::Vsock(fd) | Self::Unix { fd, .. } => fd.as_fd(),
        }
    }
}

impl Drop for GuestListener {
    fn drop(&mut self) {
        if let Self::Unix { path, .. } = self {
            let res = fs::remove_file(path);
            drop(res);
        }
    }
}

struct ControlConn {
    fd: OwnedFd,
    reader: LineReader,
    write_queue: VecDeque<(Vec<u8>, usize)>,
    close_after_write: bool,
}

struct ClientEntry {
    child: Child,
    control_fd: OwnedFd,
    reader: LineReader,
    write_queue: VecDeque<(Vec<u8>, usize)>,
    approved: bool,
    approval_cancel: Option<OwnedFd>,
}

impl ClientEntry {
    fn enqueue_control(&mut self, msg: BrokerToHost) {
        match encode_line(&msg) {
            Ok(bytes) => self.write_queue.push_back((bytes, 0)),
            Err(err) => log!("display-broker: failed to encode broker->host message: {err}"),
        }
    }
}

struct ApprovalOutcome {
    client_id: u64,
    approved: bool,
}

struct ReadyEvents {
    wakeup: bool,
    control_accept: bool,
    guest_accept: bool,
    ready_controls: Vec<(u64, PollFlags)>,
    ready_clients: Vec<(u64, PollFlags)>,
}

enum PollOutcome {
    Shutdown,
    Ready(ReadyEvents),
}

/// Host-side display policy and client supervisor broker.
pub struct Broker {
    config: BrokerConfig,
    policy: DisplayPolicy,
    control_path: PathBuf,
    control_listener: OwnedFd,
    guest_listener: Option<GuestListener>,
    secctx: Option<SecurityContext>,
    shutdown_rx: OwnedFd,
    wakeup_rx: OwnedFd,
    wakeup_tx: OwnedFd,
    approval_tx: Sender<ApprovalOutcome>,
    approval_rx: Receiver<ApprovalOutcome>,
    control_conns: HashMap<u64, ControlConn>,
    clients: HashMap<u64, ClientEntry>,
    next_id: u64,
    approval_counter: u64,
}

impl Broker {
    /// Creates a new broker, binds `<vm_dir>/display-control.sock` with mode `0600`,
    /// and initializes guest listening / security context if `initial_policy != Off`.
    ///
    /// # Errors
    ///
    /// Fails if creating `vm_dir`, binding the control socket, or binding the initial guest
    /// listener fails.
    pub fn new(config: BrokerConfig) -> Result<(Self, ShutdownHandle), BrokerError> {
        fs::create_dir_all(&config.vm_dir).map_err(BrokerError::Io)?;
        let control_path = config.vm_dir.join("display-control.sock");
        let control_listener = bind_unix_stream_socket(&control_path, true)?;

        let (shutdown_rx, shutdown_tx) =
            pipe_with(PipeFlags::CLOEXEC | PipeFlags::NONBLOCK).map_err(|err| BrokerError::Io(err.into()))?;
        let (wakeup_rx, wakeup_tx) =
            pipe_with(PipeFlags::CLOEXEC | PipeFlags::NONBLOCK).map_err(|err| BrokerError::Io(err.into()))?;
        let (approval_tx, approval_rx) = mpsc::channel();

        let initial_policy = config.initial_policy;
        let mut broker = Self {
            config,
            policy: DisplayPolicy::Off,
            control_path,
            control_listener,
            guest_listener: None,
            secctx: None,
            shutdown_rx,
            wakeup_rx,
            wakeup_tx,
            approval_tx,
            approval_rx,
            control_conns: HashMap::new(),
            clients: HashMap::new(),
            next_id: 1,
            approval_counter: 0,
        };

        if initial_policy != DisplayPolicy::Off {
            broker.apply_policy(initial_policy)?;
        }

        Ok((broker, ShutdownHandle { tx: shutdown_tx }))
    }

    /// Path to the broker's local JSON-line control socket (`<vm_dir>/display-control.sock`).
    #[must_use]
    pub fn control_socket_path(&self) -> &Path {
        &self.control_path
    }

    /// Runs the broker event loop until signaled via [`ShutdownHandle`].
    ///
    /// # Errors
    ///
    /// Fails on unrecoverable poll errors.
    pub fn run(&mut self) -> Result<(), BrokerError> {
        loop {
            self.reap_exited_clients();
            self.drain_approval_outcomes();

            let events = match self.poll_once()? {
                PollOutcome::Shutdown => break,
                PollOutcome::Ready(events) => events,
            };

            if events.wakeup {
                drain_pipe(self.wakeup_rx.as_fd());
                self.drain_approval_outcomes();
            }
            if events.control_accept {
                self.accept_control_clients();
            }
            if events.guest_accept {
                self.accept_guest_clients();
            }
            for (conn_id, revents) in events.ready_controls {
                self.service_control_conn(conn_id, revents);
            }
            for (client_id, revents) in events.ready_clients {
                self.service_client_control(client_id, revents);
            }
        }

        self.shutdown_all();
        Ok(())
    }

    fn poll_once(&self) -> Result<PollOutcome, BrokerError> {
        let control_ids: Vec<u64> = self.control_conns.keys().copied().collect();
        let client_ids: Vec<u64> = self.clients.keys().copied().collect();
        let has_guest = self.guest_listener.is_some();

        let mut pollfds = Vec::with_capacity(
            3 + usize::from(has_guest) + control_ids.len() + client_ids.len(),
        );
        pollfds.push(PollFd::new(&self.shutdown_rx, PollFlags::IN));
        pollfds.push(PollFd::new(&self.wakeup_rx, PollFlags::IN));
        pollfds.push(PollFd::new(&self.control_listener, PollFlags::IN));
        if let Some(guest) = &self.guest_listener {
            pollfds.push(PollFd::new(guest, PollFlags::IN));
        }

        let control_start = pollfds.len();
        for &conn_id in &control_ids {
            if let Some(conn) = self.control_conns.get(&conn_id) {
                let mut flags = PollFlags::empty();
                if !conn.close_after_write && !conn.reader.is_eof() {
                    flags |= PollFlags::IN;
                }
                if !conn.write_queue.is_empty() {
                    flags |= PollFlags::OUT;
                }
                pollfds.push(PollFd::new(&conn.fd, flags));
            }
        }

        let client_start = pollfds.len();
        for &client_id in &client_ids {
            if let Some(client) = self.clients.get(&client_id) {
                let mut flags = PollFlags::empty();
                if !client.reader.is_eof() {
                    flags |= PollFlags::IN;
                }
                if !client.write_queue.is_empty() {
                    flags |= PollFlags::OUT;
                }
                pollfds.push(PollFd::new(&client.control_fd, flags));
            }
        }

        let timeout = (!self.clients.is_empty()).then_some(Timespec {
            tv_sec: 0,
            tv_nsec: REAP_POLL_MS * 1_000_000,
        });

        loop {
            match poll(&mut pollfds, timeout.as_ref()) {
                Ok(_) => break,
                Err(Errno::INTR) => {}
                Err(err) => return Err(BrokerError::Io(err.into())),
            }
        }

        let shutdown_hit = pollfds[0]
            .revents()
            .intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR);
        if shutdown_hit {
            return Ok(PollOutcome::Shutdown);
        }
        let wakeup = pollfds[1].revents().intersects(PollFlags::IN);
        let control_accept = pollfds[2].revents().intersects(PollFlags::IN);
        let guest_accept = has_guest && pollfds[3].revents().intersects(PollFlags::IN);

        let mut ready_controls = Vec::new();
        for (idx, &conn_id) in control_ids.iter().enumerate() {
            let revents = pollfds[control_start + idx].revents();
            if !revents.is_empty() {
                ready_controls.push((conn_id, revents));
            }
        }

        let mut ready_clients = Vec::new();
        for (idx, &client_id) in client_ids.iter().enumerate() {
            let revents = pollfds[client_start + idx].revents();
            if !revents.is_empty() {
                ready_clients.push((client_id, revents));
            }
        }

        Ok(PollOutcome::Ready(ReadyEvents {
            wakeup,
            control_accept,
            guest_accept,
            ready_controls,
            ready_clients,
        }))
    }

    fn accept_control_clients(&mut self) {
        loop {
            match accept_with(
                &self.control_listener,
                SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
            ) {
                Ok(fd) => {
                    let id = self.alloc_id();
                    let prev = self.control_conns.insert(
                        id,
                        ControlConn {
                            fd,
                            reader: LineReader::new(),
                            write_queue: VecDeque::new(),
                            close_after_write: false,
                        },
                    );
                    debug_assert!(prev.is_none());
                }
                Err(Errno::INTR) => {}
                Err(err) if err == Errno::AGAIN || err == Errno::WOULDBLOCK => break,
                Err(err) => {
                    log!("display-broker: control accept error: {err}");
                    break;
                }
            }
        }
    }

    fn service_control_conn(&mut self, conn_id: u64, revents: PollFlags) {
        let mut pending_request: Option<Result<ControlRequest, BrokerControlError>> = None;
        let mut drop_conn = false;

        if let Some(conn) = self.control_conns.get_mut(&conn_id) {
            if revents.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR)
                && !conn.close_after_write
            {
                match conn.reader.read_from(conn.fd.as_fd()) {
                    Ok(ReadStatus::Progress(_) | ReadStatus::WouldBlock) => {
                        match conn.reader.next_message::<ControlRequest>() {
                            Ok(Some(req)) => pending_request = Some(Ok(req)),
                            Ok(None) => {}
                            Err(err) => pending_request = Some(Err(err)),
                        }
                    }
                    Ok(ReadStatus::Eof) => match conn.reader.next_message::<ControlRequest>() {
                        Ok(Some(req)) => pending_request = Some(Ok(req)),
                        Ok(None) => drop_conn = true,
                        Err(err) => pending_request = Some(Err(err)),
                    },
                    Err(err) => pending_request = Some(Err(err)),
                }
            }
        }

        if let Some(req_result) = pending_request {
            let reply = match req_result {
                Ok(ControlRequest::Status) => {
                    self.reap_exited_clients();
                    ControlReply::Status(self.status_snapshot())
                }
                Ok(ControlRequest::Set { policy }) => match self.apply_policy(policy) {
                    Ok(()) => {
                        self.reap_exited_clients();
                        ControlReply::Status(self.status_snapshot())
                    }
                    Err(err) => ControlReply::Error {
                        message: format!("{err}"),
                    },
                },
                Err(err) => ControlReply::Error {
                    message: format!("invalid control request: {err}"),
                },
            };

            if let Some(conn) = self.control_conns.get_mut(&conn_id) {
                match encode_line(&reply) {
                    Ok(bytes) => {
                        conn.write_queue.push_back((bytes, 0));
                        conn.close_after_write = true;
                    }
                    Err(err) => {
                        log!("display-broker: failed to encode control reply: {err}");
                        drop_conn = true;
                    }
                }
            }
        }

        if !drop_conn {
            if let Some(conn) = self.control_conns.get_mut(&conn_id) {
                if !conn.write_queue.is_empty() {
                    if let Err(err) = flush_byte_queue(conn.fd.as_fd(), &mut conn.write_queue) {
                        log!("display-broker: control reply write error: {err}");
                        drop_conn = true;
                    }
                }
                if conn.close_after_write && conn.write_queue.is_empty() {
                    drop_conn = true;
                }
            }
        }

        if drop_conn {
            let removed = self.control_conns.remove(&conn_id);
            drop(removed);
        }
    }

    fn status_snapshot(&self) -> ControlStatus {
        ControlStatus {
            policy: self.policy,
            active_clients: self.clients.len(),
            has_gpu_redeem: self.config.redeem_socket.is_some(),
            security_context: self.secctx.is_some(),
        }
    }

    fn apply_policy(&mut self, new_policy: DisplayPolicy) -> Result<(), BrokerError> {
        let old_policy = self.policy;
        if old_policy == new_policy {
            return Ok(());
        }

        if new_policy == DisplayPolicy::Off {
            self.guest_listener = None;
            self.secctx = None;
            self.terminate_all_clients();
            self.policy = DisplayPolicy::Off;
            return Ok(());
        }

        if old_policy == DisplayPolicy::Off {
            let listener = self.bind_guest_listener()?;
            self.guest_listener = Some(listener);
            self.setup_security_context();
        }

        if new_policy == DisplayPolicy::On {
            for client in self.clients.values_mut() {
                let cancelled = client.approval_cancel.take();
                drop(cancelled);
                if !client.approved {
                    client.approved = true;
                    client.enqueue_control(BrokerToHost::ApprovalResult { approved: true });
                }
            }
        }

        if old_policy != DisplayPolicy::Hide && new_policy == DisplayPolicy::Hide {
            for client in self.clients.values_mut() {
                client.enqueue_control(BrokerToHost::SetVisibility { hidden: true });
            }
        } else if old_policy == DisplayPolicy::Hide && new_policy != DisplayPolicy::Hide {
            for client in self.clients.values_mut() {
                client.enqueue_control(BrokerToHost::SetVisibility { hidden: false });
            }
        }

        self.policy = new_policy;
        Ok(())
    }

    fn bind_guest_listener(&self) -> Result<GuestListener, BrokerError> {
        if let Some(unix_path) = &self.config.vsock_unix_socket {
            let fd = bind_unix_stream_socket(unix_path, true)?;
            return Ok(GuestListener::Unix {
                fd,
                path: unix_path.clone(),
            });
        }

        let fd = nix_socket(
            NixAf::Vsock,
            SockType::Stream,
            SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK,
            None,
        )
        .map_err(|err| BrokerError::VsockListen(err.into()))?;
        nix_bind(fd.as_raw_fd(), &VsockAddr::new(CID_ANY, self.config.port))
            .map_err(|err| BrokerError::VsockListen(err.into()))?;
        let backlog = Backlog::new(16).map_err(|err| BrokerError::VsockListen(err.into()))?;
        nix_listen(&fd, backlog).map_err(|err| BrokerError::VsockListen(err.into()))?;
        Ok(GuestListener::Vsock(fd))
    }

    fn setup_security_context(&mut self) {
        let Some(wayland_path) = self.resolve_host_wayland_socket() else {
            log!("display-broker: WAYLAND_DISPLAY is not set; security context unavailable");
            self.secctx = None;
            return;
        };
        let secctx_path = self.config.vm_dir.join("wayland-secctx.sock");
        match secctx::establish(&wayland_path, &secctx_path, &self.config.vm_id) {
            Ok(Some(ctx)) => {
                self.secctx = Some(ctx);
            }
            Ok(None) => {
                log!(
                    "display-broker: host compositor does not advertise wp_security_context_manager_v1; connecting directly"
                );
                self.secctx = None;
            }
            Err(err) => {
                log!("display-broker: security-context setup failed ({err}); connecting directly");
                self.secctx = None;
            }
        }
    }

    fn resolve_host_wayland_socket(&self) -> Option<PathBuf> {
        if let Some(explicit) = &self.config.wayland_socket {
            return Some(explicit.clone());
        }
        let display = std::env::var_os("WAYLAND_DISPLAY")?;
        if display.is_empty() {
            return None;
        }
        let display_path = PathBuf::from(&display);
        if display_path.is_absolute() {
            return Some(display_path);
        }
        let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")?;
        if runtime_dir.is_empty() {
            return None;
        }
        Some(PathBuf::from(runtime_dir).join(display_path))
    }

    fn accept_guest_clients(&mut self) {
        let mut accepted = Vec::new();
        if let Some(listener) = &self.guest_listener {
            loop {
                match accept_with(listener.as_fd(), SocketFlags::CLOEXEC) {
                    Ok(fd) => {
                        let cid_ok = match listener {
                            GuestListener::Unix { .. } => true,
                            GuestListener::Vsock(_) => match getpeername::<VsockAddr>(fd.as_raw_fd()) {
                                Ok(peer) if peer.cid() == self.config.cid => true,
                                Ok(peer) => {
                                    log!(
                                        "display-broker: rejected vsock connection from unexpected CID {} (expected {})",
                                        peer.cid(),
                                        self.config.cid
                                    );
                                    false
                                }
                                Err(err) => {
                                    log!("display-broker: getpeername failed on vsock client: {err}");
                                    false
                                }
                            },
                        };
                        if cid_ok {
                            accepted.push(fd);
                        }
                    }
                    Err(Errno::INTR) => {}
                    Err(err) if err == Errno::AGAIN || err == Errno::WOULDBLOCK => break,
                    Err(err) => {
                        log!("display-broker: guest accept error: {err}");
                        break;
                    }
                }
            }
        }

        for vsock_fd in accepted {
            if let Err(err) = self.spawn_client(vsock_fd) {
                log!("display-broker: failed to spawn display-host client: {err}");
            }
        }
    }

    fn spawn_client(&mut self, vsock_fd: OwnedFd) -> Result<(), BrokerError> {
        let target_wayland = if let Some(ctx) = &self.secctx {
            ctx.socket_path().to_path_buf()
        } else {
            self.resolve_host_wayland_socket().ok_or_else(|| {
                BrokerError::Io(io::Error::new(
                    io::ErrorKind::NotFound,
                    "host Wayland socket path is not configured",
                ))
            })?
        };

        let wayland_fd = OwnedFd::from(UnixStream::connect(&target_wayland).map_err(BrokerError::Io)?);
        let redeem_fd = match &self.config.redeem_socket {
            Some(path) => Some(connect_seqpacket(path)?),
            None => None,
        };
        let (control_parent, control_child) = socketpair(
            AddressFamily::UNIX,
            SocketType::STREAM,
            SocketFlags::CLOEXEC,
            None,
        )
        .map_err(|err| BrokerError::Io(err.into()))?;
        set_nonblocking(control_parent.as_fd())?;

        let child = spawn_proxy_process(
            &self.config,
            self.policy,
            vsock_fd,
            wayland_fd,
            control_child,
            redeem_fd,
        )?;

        let id = self.alloc_id();
        let prev = self.clients.insert(
            id,
            ClientEntry {
                child,
                control_fd: control_parent,
                reader: LineReader::new(),
                write_queue: VecDeque::new(),
                approved: self.policy != DisplayPolicy::Ask,
                approval_cancel: None,
            },
        );
        debug_assert!(prev.is_none());
        Ok(())
    }

    fn service_client_control(&mut self, client_id: u64, revents: PollFlags) {
        let mut approval_req: Option<(String, String)> = None;
        let mut remove_client = false;

        if let Some(client) = self.clients.get_mut(&client_id) {
            if revents.contains(PollFlags::OUT) && !client.write_queue.is_empty() {
                if let Err(err) = flush_byte_queue(client.control_fd.as_fd(), &mut client.write_queue)
                {
                    log!("display-broker: client {client_id} control write error: {err}");
                    remove_client = true;
                }
            }

            if !remove_client && revents.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR) {
                match client.reader.read_from(client.control_fd.as_fd()) {
                    Ok(status) => {
                        loop {
                            match client.reader.next_message::<HostToBroker>() {
                                Ok(Some(HostToBroker::RequestApproval { app_id, title })) => {
                                    approval_req = Some((app_id, title));
                                }
                                Ok(None) => break,
                                Err(err) => {
                                    log!(
                                        "display-broker: invalid message from client {client_id}: {err}"
                                    );
                                    remove_client = true;
                                    break;
                                }
                            }
                        }
                        if matches!(status, ReadStatus::Eof) || client.reader.is_eof() {
                            remove_client = true;
                        }
                    }
                    Err(err) => {
                        log!("display-broker: client {client_id} control read error: {err}");
                        remove_client = true;
                    }
                }
            }
        }

        if let Some((app_id, title)) = approval_req {
            self.start_client_approval(client_id, &app_id, &title);
        }

        if remove_client {
            if let Some(mut client) = self.clients.remove(&client_id) {
                let cancelled = client.approval_cancel.take();
                drop(cancelled);
                reap_or_kill_single(&mut client.child);
            }
        }
    }

    fn start_client_approval(&mut self, client_id: u64, app_id: &str, title: &str) {
        let already_approved = self
            .clients
            .get(&client_id)
            .is_some_and(|client| client.approved);
        if already_approved {
            if let Some(client) = self.clients.get_mut(&client_id) {
                client.enqueue_control(BrokerToHost::ApprovalResult { approved: true });
            }
            return;
        }

        let already_waiting = self
            .clients
            .get(&client_id)
            .is_some_and(|client| client.approval_cancel.is_some());
        if already_waiting {
            return;
        }

        let (cancel_rx, cancel_tx) = match pipe_with(PipeFlags::CLOEXEC) {
            Ok(pair) => pair,
            Err(err) => {
                log!("display-broker: cannot create approval cancel pipe: {err}");
                if let Some(client) = self.clients.get_mut(&client_id) {
                    client.enqueue_control(BrokerToHost::ApprovalResult { approved: false });
                }
                return;
            }
        };

        let wakeup_tx = match self.wakeup_tx.try_clone() {
            Ok(fd) => fd,
            Err(err) => {
                log!("display-broker: cannot clone wakeup pipe for approval thread: {err}");
                if let Some(client) = self.clients.get_mut(&client_id) {
                    client.enqueue_control(BrokerToHost::ApprovalResult { approved: false });
                }
                return;
            }
        };

        self.approval_counter = self.approval_counter.saturating_add(1);
        let pending = build_approval_pending(
            self.approval_counter,
            &self.config.vm_id,
            &self.config.project,
            app_id,
            title,
        );

        if let Some(client) = self.clients.get_mut(&client_id) {
            client.approval_cancel = Some(cancel_tx);
        }

        let approval_socket = self.config.approval_socket.clone();
        let vm_dir = self.config.vm_dir.clone();
        let approval_tx = self.approval_tx.clone();

        if let Err(err) = thread::Builder::new()
            .name(format!("display-approve-{client_id}"))
            .spawn(move || {
                let decision = run_approval_wait(
                    approval_socket.as_deref(),
                    &vm_dir,
                    &pending,
                    cancel_rx.as_fd(),
                );
                if let Some(approved) = decision {
                    let send_res = approval_tx.send(ApprovalOutcome {
                        client_id,
                        approved,
                    });
                    drop(send_res);
                    if let Err(err) = write(&wakeup_tx, &[1u8]) {
                        if err != Errno::AGAIN && err != Errno::PIPE {
                            log!("display-broker: failed to wake broker after approval: {err}");
                        }
                    }
                }
            })
        {
            log!("display-broker: failed to spawn approval thread: {err}");
            if let Some(client) = self.clients.get_mut(&client_id) {
                let cancelled = client.approval_cancel.take();
                drop(cancelled);
                client.enqueue_control(BrokerToHost::ApprovalResult { approved: false });
            }
        }
    }

    fn drain_approval_outcomes(&mut self) {
        while let Ok(outcome) = self.approval_rx.try_recv() {
            if let Some(client) = self.clients.get_mut(&outcome.client_id) {
                let cancelled = client.approval_cancel.take();
                drop(cancelled);
                if !client.approved {
                    client.approved = outcome.approved;
                    client.enqueue_control(BrokerToHost::ApprovalResult {
                        approved: outcome.approved,
                    });
                }
            }
        }
    }

    fn reap_exited_clients(&mut self) {
        let mut exited = Vec::new();
        for (&client_id, client) in &mut self.clients {
            match client.child.try_wait() {
                Ok(Some(_)) => exited.push(client_id),
                Ok(None) => {}
                Err(err) => {
                    log!("display-broker: try_wait failed for client {client_id}: {err}");
                    exited.push(client_id);
                }
            }
        }
        for client_id in exited {
            let removed = self.clients.remove(&client_id);
            drop(removed);
        }
    }

    fn terminate_all_clients(&mut self) {
        let mut entries: Vec<ClientEntry> = self.clients.drain().map(|(_, entry)| entry).collect();
        if entries.is_empty() {
            return;
        }

        for entry in &mut entries {
            let cancelled = entry.approval_cancel.take();
            drop(cancelled);
            entry.enqueue_control(BrokerToHost::Shutdown);
            let flush_res = flush_byte_queue(entry.control_fd.as_fd(), &mut entry.write_queue);
            drop(flush_res);
            if let Ok(pid_raw) = i32::try_from(entry.child.id()) {
                send_sigterm(pid_raw);
            }
        }

        let deadline = Instant::now() + TEARDOWN_GRACE;
        while Instant::now() < deadline {
            let mut any_alive = false;
            for entry in &mut entries {
                if matches!(entry.child.try_wait(), Ok(None)) {
                    any_alive = true;
                }
            }
            if !any_alive {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }

        for entry in &mut entries {
            if matches!(entry.child.try_wait(), Ok(None)) {
                let kill_res = entry.child.kill();
                drop(kill_res);
                let wait_res = entry.child.wait();
                drop(wait_res);
            }
        }
    }

    fn shutdown_all(&mut self) {
        self.guest_listener = None;
        self.secctx = None;
        self.control_conns.clear();
        self.terminate_all_clients();
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        id
    }
}

impl Drop for Broker {
    fn drop(&mut self) {
        self.shutdown_all();
        let remove_res = fs::remove_file(&self.control_path);
        drop(remove_res);
    }
}

fn build_approval_pending(
    seq: u64,
    vm_id: &str,
    project: &str,
    app_id: &str,
    title: &str,
) -> Pending {
    let clean_app = approval::plain(app_id);
    let clean_title = approval::plain(title);
    let description = if !clean_title.is_empty() && !clean_app.is_empty() {
        format!("Allow VM window '{clean_title}' ({clean_app}) on the host display")
    } else if !clean_title.is_empty() {
        format!("Allow VM window '{clean_title}' on the host display")
    } else if !clean_app.is_empty() {
        format!("Allow VM application '{clean_app}' on the host display")
    } else {
        String::from("Allow VM window on the host display")
    };

    let argv = vec![
        b"display-present".to_vec(),
        b"--vm".to_vec(),
        vm_id.as_bytes().to_vec(),
        b"--app".to_vec(),
        app_id.as_bytes().to_vec(),
        b"--title".to_vec(),
        title.as_bytes().to_vec(),
    ];

    Pending {
        id: approval::request_id(seq),
        vm_id: vm_id.to_owned(),
        project: project.to_owned(),
        cwd: project.to_owned(),
        description,
        reason: String::from("Guest Wayland client requested to present a window"),
        command: approval::render_command(&argv),
        detached: false,
        prompt: None,
    }
}

/// Returns `Some(true)` if approved, `Some(false)` if denied or failed closed, or `None` if
/// cancelled by the broker (e.g. policy switched to `Off` or `On`).
fn run_approval_wait(
    approval_socket: Option<&Path>,
    vm_dir: &Path,
    pending: &Pending,
    cancel_rx: BorrowedFd<'_>,
) -> Option<bool> {
    if let Some(socket_path) = approval_socket {
        let mut exchange = match Exchange::start(socket_path, pending) {
            Ok(exchange) => exchange,
            Err(err) => {
                log!("display-broker: approval socket connect failed: {err}");
                return Some(false);
            }
        };
        let watches = [Watch {
            fd: cancel_rx,
            events: NixPollFlags::POLLIN | NixPollFlags::POLLHUP,
            cause: (),
        }];
        loop {
            match exchange.await_reply::<CommandVerdict, ()>(&watches) {
                Ok(Awaited::Status(status)) => drop(status),
                Ok(Awaited::Replied(verdict)) => {
                    return Some(matches!(Decision::from(verdict), Decision::Approved));
                }
                Ok(Awaited::Interrupted(())) => return None,
                Err(err) => {
                    log!("display-broker: approval socket exchange failed: {err}");
                    return Some(false);
                }
            }
        }
    }

    let inbox = match Inbox::open(vm_dir) {
        Ok(inbox) => inbox,
        Err(err) => {
            log!("display-broker: cannot open hostdo approval inbox: {err}");
            return Some(false);
        }
    };
    if let Err(err) = inbox.publish(pending) {
        log!("display-broker: cannot publish display approval request: {err}");
        return Some(false);
    }

    let guard = WithdrawOnDrop {
        inbox: &inbox,
        id: &pending.id,
    };

    let outcome = loop {
        if let Some(decision) = inbox.decision(&pending.id) {
            break Some(matches!(decision, Decision::Approved));
        }
        let mut fds = [NixPollFd::new(
            cancel_rx,
            NixPollFlags::POLLIN | NixPollFlags::POLLHUP,
        )];
        match nix::poll::poll(&mut fds, NixPollTimeout::from(INBOX_POLL_MS)) {
            Ok(0) | Err(nix::errno::Errno::EINTR) => {}
            Ok(_) => break None,
            Err(err) => {
                log!("display-broker: poll failed waiting on inbox approval: {err}");
                break Some(false);
            }
        }
    };
    drop(guard);
    outcome
}

fn bind_unix_stream_socket(path: &Path, nonblocking: bool) -> Result<OwnedFd, BrokerError> {
    remove_stale_socket(path).map_err(BrokerError::StaleSocket)?;
    let addr = SocketAddrUnix::new(path).map_err(|err| BrokerError::Io(err.into()))?;
    let mut flags = SocketFlags::CLOEXEC;
    if nonblocking {
        flags |= SocketFlags::NONBLOCK;
    }
    let sock = socket_with(AddressFamily::UNIX, SocketType::STREAM, flags, None)
        .map_err(|err| BrokerError::Io(err.into()))?;
    fchmod(&sock, Mode::RUSR | Mode::WUSR).map_err(|err| BrokerError::Io(err.into()))?;
    bind(&sock, &addr).map_err(|err| BrokerError::Io(err.into()))?;
    listen(&sock, 64).map_err(|err| BrokerError::Io(err.into()))?;
    Ok(sock)
}

fn set_nonblocking(fd: BorrowedFd<'_>) -> Result<(), BrokerError> {
    let flags = fcntl_getfl(fd).map_err(|err| BrokerError::Io(err.into()))?;
    fcntl_setfl(fd, flags | OFlags::NONBLOCK).map_err(|err| BrokerError::Io(err.into()))?;
    Ok(())
}

fn clear_cloexec(fd: BorrowedFd<'_>) -> Result<(), BrokerError> {
    fcntl_setfd(fd, FdFlags::empty()).map_err(|err| BrokerError::Io(err.into()))
}

fn drain_pipe(fd: BorrowedFd<'_>) {
    let mut buf = [0u8; 64];
    loop {
        match read(fd, &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
}

fn flush_byte_queue(
    fd: BorrowedFd<'_>,
    queue: &mut VecDeque<(Vec<u8>, usize)>,
) -> Result<(), io::Error> {
    while let Some((bytes, offset)) = queue.front_mut() {
        match write(fd, &bytes[*offset..]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "write returned 0 bytes",
                ));
            }
            Ok(n) => {
                *offset += n;
                if *offset == bytes.len() {
                    let done = queue.pop_front();
                    debug_assert!(done.is_some());
                }
            }
            Err(Errno::INTR) => {}
            Err(err) if err == Errno::AGAIN || err == Errno::WOULDBLOCK => return Ok(()),
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

fn reap_or_kill_single(child: &mut Child) {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    if let Ok(pid_raw) = i32::try_from(child.id()) {
        send_sigterm(pid_raw);
    }
    let deadline = Instant::now() + Duration::from_millis(250);
    while Instant::now() < deadline {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let kill_res = child.kill();
    drop(kill_res);
    let wait_res = child.wait();
    drop(wait_res);
}

struct WithdrawOnDrop<'a> {
    inbox: &'a Inbox,
    id: &'a str,
}

impl Drop for WithdrawOnDrop<'_> {
    fn drop(&mut self) {
        self.inbox.withdraw(self.id);
    }
}

fn connect_seqpacket(path: &Path) -> Result<OwnedFd, BrokerError> {
    let addr = SocketAddrUnix::new(path).map_err(|err| BrokerError::Io(err.into()))?;
    let sock = socket_with(
        AddressFamily::UNIX,
        SocketType::SEQPACKET,
        SocketFlags::CLOEXEC,
        None,
    )
    .map_err(|err| BrokerError::Io(err.into()))?;
    connect(&sock, &addr).map_err(|err| BrokerError::Io(err.into()))?;
    Ok(sock)
}

fn spawn_proxy_process(
    config: &BrokerConfig,
    policy: DisplayPolicy,
    vsock_fd: OwnedFd,
    wayland_fd: OwnedFd,
    control_child: OwnedFd,
    redeem_fd: Option<OwnedFd>,
) -> Result<Child, BrokerError> {
    let guard = SPAWN_LOCK
        .lock()
        .map_err(|_| BrokerError::SpawnLockPoisoned)?;

    clear_cloexec(vsock_fd.as_fd())?;
    clear_cloexec(wayland_fd.as_fd())?;
    clear_cloexec(control_child.as_fd())?;
    if let Some(ref rfd) = redeem_fd {
        clear_cloexec(rfd.as_fd())?;
    }

    let mut proxy_args: Vec<OsString> = vec![
        OsString::from("--vsock-fd"),
        OsString::from(vsock_fd.as_raw_fd().to_string()),
        OsString::from("--wayland-fd"),
        OsString::from(wayland_fd.as_raw_fd().to_string()),
        OsString::from("--control-fd"),
        OsString::from(control_child.as_raw_fd().to_string()),
    ];
    if let Some(ref rfd) = redeem_fd {
        proxy_args.push(OsString::from("--redeem-fd"));
        proxy_args.push(OsString::from(rfd.as_raw_fd().to_string()));
    }
    proxy_args.push(OsString::from("--vm-label"));
    proxy_args.push(OsString::from(&config.vm_id));
    proxy_args.push(OsString::from("--policy"));
    proxy_args.push(OsString::from(policy.as_str()));

    let spawn_result = if let Some(bwrap) = &config.bwrap_bin {
        let mut cmd = Command::new(bwrap);
        cmd.args([
            "--unshare-all",
            "--die-with-parent",
            "--new-session",
            "--ro-bind",
            "/nix/store",
            "/nix/store",
            "--proc",
            "/proc",
            "--",
        ])
        .arg(&config.display_host_bin)
        .args(&proxy_args)
        .spawn()
    } else {
        let mut cmd = Command::new(&config.display_host_bin);
        cmd.args(&proxy_args).spawn()
    };

    // Close all inherited child descriptors in the parent before releasing SPAWN_LOCK.
    drop(vsock_fd);
    drop(wayland_fd);
    drop(control_child);
    drop(redeem_fd);
    drop(guard);

    spawn_result.map_err(BrokerError::Io)
}

fn send_sigterm(pid: i32) {
    if let Err(err) = kill(Pid::from_raw(pid), Signal::SIGTERM) {
        if err != nix::errno::Errno::ESRCH {
            log!("display-broker: failed to send SIGTERM to pid {pid}: {err}");
        }
    }
}
