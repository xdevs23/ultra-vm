// SPDX-License-Identifier: MIT

//! Per-client sandboxed Wayland translating proxy (`isolated-vm-display-host`).

use std::collections::{HashMap, HashSet, VecDeque};
use std::error::Error;
use std::fmt;
use std::hash::Hash;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::Arc;
use std::time::{Duration, Instant};

use isolated_vm_display_wire::broker_control::{
    encode_line, BrokerControlError, BrokerToHost, HostToBroker, LineReader,
};
use isolated_vm_display_wire::policy::DisplayPolicy;
use isolated_vm_display_wire::redeem::{RedeemClient, RedeemError};
use isolated_vm_display_wire::vsock_proto::{
    FrameReader, FrameWriter, GuestToHost, HostToGuest, VsockProtoError, PROTOCOL_VERSION,
};
use isolated_vm_display_wire::wayland::schema::{
    self, allowed_global, Direction, InspectedMessage, Interface, SchemaError,
};
use isolated_vm_display_wire::wayland::wire::{
    ArgReader, ArgWriter, WireError, WireMessage, WireReader, WireWriter, SERVER_ID_START,
    WL_MAP_MAX_OBJECTS,
};
use isolated_vm_display_wire::{FlushStatus, ReadStatus};
use rustix::event::{poll, PollFd, PollFlags};
use rustix::fs::{fcntl_getfl, fcntl_setfl, ftruncate, memfd_create, MemfdFlags, OFlags};
use rustix::io::{pread, pwrite, read, write, Errno};
use vm_log::log;

use crate::sanitize::{format_default_title, format_window_title, sanitize_wayland_text};
use crate::{duration_to_timespec, shutdown_unix_stream_cleanly};

const FINAL_VSOCK_DRAIN_DEADLINE: Duration = Duration::from_millis(250);

const MAX_KEYMAP_BYTES: usize = 16 * 1024 * 1024;
const MAX_FORMAT_TABLE_BYTES: usize = 16 * 1024 * 1024;

const WL_DISPLAY_ID: u32 = 1;
const WL_DISPLAY_EVT_ERROR: u16 = 0;
const WL_DISPLAY_EVT_DELETE_ID: u16 = 1;

const WL_REGISTRY_REQ_BIND: u16 = 0;
const WL_REGISTRY_EVT_GLOBAL: u16 = 0;
const WL_REGISTRY_EVT_GLOBAL_REMOVE: u16 = 1;

const WL_CALLBACK_EVT_DONE: u16 = 0;

const WL_SHM_REQ_CREATE_POOL: u16 = 0;
const WL_SHM_POOL_REQ_CREATE_BUFFER: u16 = 0;
const WL_SHM_POOL_REQ_RESIZE: u16 = 2;

const WL_SURFACE_REQ_ATTACH: u16 = 1;
const WL_SURFACE_REQ_DAMAGE: u16 = 2;
const WL_SURFACE_REQ_FRAME: u16 = 3;
const WL_SURFACE_REQ_COMMIT: u16 = 6;
const WL_SURFACE_REQ_DAMAGE_BUFFER: u16 = 9;

const WL_KEYBOARD_EVT_KEYMAP: u16 = 0;

const XDG_WM_BASE_REQ_GET_XDG_SURFACE: u16 = 2;
const XDG_SURFACE_REQ_GET_TOPLEVEL: u16 = 1;
const XDG_TOPLEVEL_REQ_SET_TITLE: u16 = 2;
const XDG_TOPLEVEL_REQ_SET_APP_ID: u16 = 3;

const ZWP_DMABUF_PARAMS_REQ_ADD: u16 = 1;
const ZWP_DMABUF_PARAMS_REQ_CREATE: u16 = 2;
const ZWP_DMABUF_PARAMS_REQ_CREATE_IMMED: u16 = 3;
const ZWP_DMABUF_FEEDBACK_EVT_FORMAT_TABLE: u16 = 1;

const WP_SYNCOBJ_MANAGER_REQ_IMPORT_TIMELINE: u16 = 2;

/// Configuration for a single guest display proxy session.
#[derive(Clone, Debug)]
pub struct ProxyConfig {
    /// Human-visible VM identifier used to prefix every window title (`[vm:<label>]`).
    pub vm_label: String,
    /// Display policy active when this client connected.
    pub initial_policy: DisplayPolicy,
}

/// Errors produced by [`Proxy`].
#[derive(Debug)]
pub enum ProxyError {
    /// Proxy was started with [`DisplayPolicy::Off`].
    PolicyOff,
    /// Configuring non-blocking mode or polling descriptors failed.
    Io(io::Error),
    /// Binary vsock framing/decoding failed.
    Vsock(VsockProtoError),
    /// Wayland wire framing/encoding failed.
    Wire(WireError),
    /// Wayland schema allowlist validation failed.
    Schema(SchemaError),
    /// GPU token redemption failed.
    Redeem(RedeemError),
    /// Broker control JSON-line protocol failed.
    BrokerControl(BrokerControlError),
    /// Guest advertised an unsupported vsock display protocol version.
    UnsupportedProtocolVersion {
        /// Version sent by the guest.
        got: u32,
        /// Version supported by the host proxy.
        expected: u32,
    },
    /// First guest frame was not [`GuestToHost::Hello`].
    ExpectedHello,
    /// Guest sent a second [`GuestToHost::Hello`] after completing handshake.
    UnexpectedHello,
    /// Message targeted or referenced an unknown or already-destroyed Wayland object ID.
    UnknownObject {
        /// Offending object ID.
        id: u32,
    },
    /// Attempted to allocate an object ID that is zero, out of range, or already in use.
    InvalidNewObjectId {
        /// Offending object ID.
        id: u32,
    },
    /// Object ID exists but has a different interface than required.
    InterfaceMismatch {
        /// Object ID checked.
        id: u32,
        /// Required interface.
        expected: Interface,
        /// Actual interface recorded in the object table.
        actual: Interface,
    },
    /// Guest sent an fd-bearing Wayland request as a raw `WlMessage` instead of a typed frame.
    UnexpectedFdRequest {
        /// Target interface.
        interface: Interface,
        /// Target opcode.
        opcode: u16,
    },
    /// Guest attempted to bind a global name that was not advertised through the allowlist.
    DisallowedGlobalBind {
        /// Global numeric name.
        name: u32,
    },
    /// Guest requested a higher global version than the clamped advertised version.
    GlobalVersionExceeded {
        /// Global numeric name.
        name: u32,
        /// Version requested by the guest.
        requested: u32,
        /// Maximum version advertised to the guest.
        advertised: u32,
    },
    /// Guest requested a non-positive `wl_shm_pool` size.
    InvalidShmPoolSize(i32),
    /// Guest attempted to shrink or keep unchanged a `wl_shm_pool` size via `resize`.
    InvalidShmResize {
        /// Current pool size in bytes.
        current: i32,
        /// Requested new size in bytes.
        requested: i32,
    },
    /// `wl_shm_pool.create_buffer` parameters were non-positive or overflowed the pool bounds.
    InvalidShmBufferBounds,
    /// `ShmBufferWrite` offset + length exceeded the backing `wl_buffer` bounds.
    ShmWriteOutOfBounds,
    /// Guest used `dmabuf` or `syncobj` frames without an active GPU redeem bridge.
    GpuRedeemUnavailable,
    /// `dmabuf` plane offset/stride failed bounds validation against the host buffer size.
    InvalidDmabufPlaneBounds,
    /// `zwp_linux_buffer_params_v1.create` / `create_immed` had non-positive dimensions.
    InvalidDmabufDimensions,
    /// Host keymap or format-table size exceeded the proxy's upper bound.
    FdPayloadTooLarge {
        /// Kind of payload (`keymap` or `format_table`).
        kind: &'static str,
        /// Declared byte size.
        size: u32,
        /// Maximum permitted byte size.
        max: usize,
    },
    /// Reading the declared byte count from a host memfd returned EOF early.
    ShortFdRead {
        /// Kind of payload (`keymap` or `format_table`).
        kind: &'static str,
        /// Expected bytes.
        expected: usize,
        /// Bytes actually read.
        got: usize,
    },
    /// Host Wayland event required an unexpected file descriptor on an unhandled opcode.
    UnhandledHostFdEvent {
        /// Interface sending the event.
        interface: Interface,
        /// Event opcode.
        opcode: u16,
    },
    /// Host Wayland compositor reported a fatal `wl_display.error`.
    CompositorError {
        /// Offending Wayland object ID.
        object_id: u32,
        /// Tracked interface for `object_id`, if known.
        interface: Option<Interface>,
        /// Interface-specific Wayland error code.
        code: u32,
        /// Diagnostic message sent by the host compositor.
        message: String,
    },
}

impl fmt::Display for ProxyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PolicyOff => f.write_str("display proxy cannot run with policy=off"),
            Self::Io(_) => f.write_str("display proxy I/O error"),
            Self::Vsock(_) => f.write_str("vsock display protocol error"),
            Self::Wire(_) => f.write_str("Wayland wire protocol error"),
            Self::Schema(_) => f.write_str("Wayland protocol firewall rejected message"),
            Self::Redeem(_) => f.write_str("GPU display token redemption failed"),
            Self::BrokerControl(_) => f.write_str("broker control channel error"),
            Self::UnsupportedProtocolVersion { got, expected } => write!(
                f,
                "unsupported display vsock protocol version {got} (expected {expected})"
            ),
            Self::ExpectedHello => f.write_str("expected Hello frame before other guest frames"),
            Self::UnexpectedHello => f.write_str("received duplicate Hello frame after handshake"),
            Self::UnknownObject { id } => write!(f, "unknown or destroyed Wayland object id {id}"),
            Self::InvalidNewObjectId { id } => {
                write!(f, "invalid or duplicate Wayland new_id {id}")
            }
            Self::InterfaceMismatch {
                id,
                expected,
                actual,
            } => write!(
                f,
                "Wayland object {id} has interface {actual}, expected {expected}"
            ),
            Self::UnexpectedFdRequest { interface, opcode } => write!(
                f,
                "fd-bearing request {interface} opcode {opcode} must use typed vsock frame"
            ),
            Self::DisallowedGlobalBind { name } => {
                write!(f, "guest attempted to bind unadvertised global {name}")
            }
            Self::GlobalVersionExceeded {
                name,
                requested,
                advertised,
            } => write!(
                f,
                "guest requested version {requested} for global {name} (advertised {advertised})"
            ),
            Self::InvalidShmPoolSize(size) => write!(f, "invalid wl_shm_pool size {size}"),
            Self::InvalidShmResize { current, requested } => write!(
                f,
                "invalid wl_shm_pool resize from {current} to {requested}"
            ),
            Self::InvalidShmBufferBounds => {
                f.write_str("wl_shm_pool.create_buffer exceeded pool bounds")
            }
            Self::ShmWriteOutOfBounds => f.write_str("ShmBufferWrite exceeded buffer bounds"),
            Self::GpuRedeemUnavailable => {
                f.write_str("dmabuf/syncobj requested without GPU redeem bridge")
            }
            Self::InvalidDmabufPlaneBounds => {
                f.write_str("dmabuf plane offset/stride exceeded host dma-buf size")
            }
            Self::InvalidDmabufDimensions => {
                f.write_str("dmabuf buffer width/height must be positive")
            }
            Self::FdPayloadTooLarge { kind, size, max } => {
                write!(f, "host Wayland {kind} size {size} exceeds limit {max}")
            }
            Self::ShortFdRead {
                kind,
                expected,
                got,
            } => write!(
                f,
                "short read from host Wayland {kind} fd ({got}/{expected} bytes)"
            ),
            Self::UnhandledHostFdEvent { interface, opcode } => write!(
                f,
                "unhandled fd-bearing host Wayland event {interface} opcode {opcode}"
            ),
            Self::CompositorError {
                object_id,
                interface,
                code,
                message,
            } => match interface {
                Some(iface) => write!(
                    f,
                    "host Wayland compositor error on {iface}#{object_id} (code {code}): {message}"
                ),
                None => write!(
                    f,
                    "host Wayland compositor error on object {object_id} (code {code}): {message}"
                ),
            },
        }
    }
}

impl Error for ProxyError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Vsock(err) => Some(err),
            Self::Wire(err) => Some(err),
            Self::Schema(err) => Some(err),
            Self::Redeem(err) => Some(err),
            Self::BrokerControl(err) => Some(err),
            Self::PolicyOff
            | Self::UnsupportedProtocolVersion { .. }
            | Self::ExpectedHello
            | Self::UnexpectedHello
            | Self::UnknownObject { .. }
            | Self::InvalidNewObjectId { .. }
            | Self::InterfaceMismatch { .. }
            | Self::UnexpectedFdRequest { .. }
            | Self::DisallowedGlobalBind { .. }
            | Self::GlobalVersionExceeded { .. }
            | Self::InvalidShmPoolSize(_)
            | Self::InvalidShmResize { .. }
            | Self::InvalidShmBufferBounds
            | Self::ShmWriteOutOfBounds
            | Self::GpuRedeemUnavailable
            | Self::InvalidDmabufPlaneBounds
            | Self::InvalidDmabufDimensions
            | Self::FdPayloadTooLarge { .. }
            | Self::ShortFdRead { .. }
            | Self::UnhandledHostFdEvent { .. }
            | Self::CompositorError { .. } => None,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct ObjectEntry {
    interface: Interface,
    version: u32,
    client_destroyed: bool,
}

#[derive(Debug)]
struct ShmPoolState {
    fd: Arc<OwnedFd>,
    size: i32,
}

struct ShmBufferState {
    fd: Arc<OwnedFd>,
    offset: u32,
    byte_len: usize,
}

#[derive(Clone, Copy, Debug)]
struct DmabufAddRequest {
    params_id: u32,
    token: isolated_vm_display_wire::redeem::DisplayToken,
    plane_idx: u32,
    offset: u32,
    stride: u32,
    modifier_hi: u32,
    modifier_lo: u32,
}

#[derive(Clone, Copy, Debug)]
struct DmabufPlane {
    offset: u32,
    stride: u32,
    host_size: u64,
}

#[derive(Clone, Copy, Debug)]
struct PendingAttach {
    buffer_id: u32,
}

#[derive(Debug, Default)]
struct SurfaceState {
    pending_attach: Option<PendingAttach>,
    current_buffer: Option<u32>,
    toplevel_id: Option<u32>,
}

#[derive(Debug)]
struct ToplevelState {
    surface_id: u32,
    title: String,
    app_id: String,
    title_set: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionPhase {
    Handshake,
    Active,
    DrainingRejection,
    Done,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ApprovalState {
    Approved,
    PendingFirstPresent,
    WaitingBroker,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Visibility {
    Shown,
    Hidden,
}

enum GuestAction {
    Forward(Vec<u8>),
    Suppress,
    HoldForApproval,
}

#[derive(Debug, Default)]
struct ControlWriter {
    queue: VecDeque<(Vec<u8>, usize)>,
}

impl ControlWriter {
    fn has_pending(&self) -> bool {
        !self.queue.is_empty()
    }

    fn enqueue(&mut self, msg: &HostToBroker) -> Result<(), ProxyError> {
        let bytes = encode_line(msg).map_err(ProxyError::BrokerControl)?;
        self.queue.push_back((bytes, 0));
        Ok(())
    }

    fn flush(&mut self, fd: BorrowedFd<'_>) -> Result<FlushStatus, ProxyError> {
        while let Some((bytes, offset)) = self.queue.front_mut() {
            match write(fd, &bytes[*offset..]) {
                Ok(0) => {
                    return Err(ProxyError::Io(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "broker control write returned 0 bytes",
                    )));
                }
                Ok(n) => {
                    *offset += n;
                    if *offset == bytes.len() {
                        let done = self.queue.pop_front();
                        debug_assert!(done.is_some());
                    }
                }
                Err(Errno::INTR) => {}
                Err(err) if err == Errno::AGAIN || err == Errno::WOULDBLOCK => {
                    return Ok(FlushStatus::WouldBlock);
                }
                Err(err) => return Err(ProxyError::Io(err.into())),
            }
        }
        Ok(FlushStatus::Drained)
    }
}

/// Per-client Wayland translating proxy between a guest vsock stream and the host compositor.
pub struct Proxy {
    vsock: OwnedFd,
    wayland: OwnedFd,
    control: OwnedFd,
    redeem: Option<RedeemClient>,
    config: ProxyConfig,

    vsock_reader: FrameReader,
    vsock_writer: FrameWriter,
    wayland_reader: WireReader,
    wayland_writer: WireWriter,
    control_reader: LineReader,
    control_writer: ControlWriter,

    phase: SessionPhase,
    approval_state: ApprovalState,
    visibility: Visibility,

    queued_guest_frames: VecDeque<GuestToHost>,

    objects: HashMap<u32, ObjectEntry>,
    next_client_id: u32,
    freed_client_ids: HashSet<u32>,
    allowed_globals: HashMap<u32, (Interface, u32)>,
    shm_pools: HashMap<u32, ShmPoolState>,
    shm_buffers: HashMap<u32, ShmBufferState>,
    dmabuf_params: HashMap<u32, Vec<DmabufPlane>>,
    surfaces: HashMap<u32, SurfaceState>,
    xdg_surfaces: HashMap<u32, u32>,
    toplevels: HashMap<u32, ToplevelState>,
    frame_callbacks: HashMap<u32, u32>,
    held_callback_ids: HashSet<u32>,
    held_frame_events: Vec<HostToGuest>,
}

impl Proxy {
    /// Creates a new per-client display proxy from already-connected descriptors.
    ///
    /// # Errors
    ///
    /// Fails if `config.initial_policy` is [`DisplayPolicy::Off`] or setting non-blocking
    /// flags on any descriptor fails.
    pub fn new(
        vsock: OwnedFd,
        wayland: OwnedFd,
        control: OwnedFd,
        redeem: Option<RedeemClient>,
        config: ProxyConfig,
    ) -> Result<Self, ProxyError> {
        let (approval_state, visibility) = match config.initial_policy {
            DisplayPolicy::Off => return Err(ProxyError::PolicyOff),
            DisplayPolicy::Ask => (ApprovalState::PendingFirstPresent, Visibility::Shown),
            DisplayPolicy::On => (ApprovalState::Approved, Visibility::Shown),
            DisplayPolicy::Hide => (ApprovalState::Approved, Visibility::Hidden),
        };

        set_nonblocking(vsock.as_fd())?;
        set_nonblocking(wayland.as_fd())?;
        set_nonblocking(control.as_fd())?;

        let mut objects = HashMap::new();
        map_put(
            &mut objects,
            WL_DISPLAY_ID,
            ObjectEntry {
                interface: Interface::WlDisplay,
                version: 1,
                client_destroyed: false,
            },
        );

        Ok(Self {
            vsock,
            wayland,
            control,
            redeem,
            config,
            vsock_reader: FrameReader::new(),
            vsock_writer: FrameWriter::new(),
            wayland_reader: WireReader::new(),
            wayland_writer: WireWriter::new(),
            control_reader: LineReader::new(),
            control_writer: ControlWriter::default(),
            phase: SessionPhase::Handshake,
            approval_state,
            visibility,
            queued_guest_frames: VecDeque::new(),
            objects,
            next_client_id: 2,
            freed_client_ids: HashSet::new(),
            allowed_globals: HashMap::new(),
            shm_pools: HashMap::new(),
            shm_buffers: HashMap::new(),
            dmabuf_params: HashMap::new(),
            surfaces: HashMap::new(),
            xdg_surfaces: HashMap::new(),
            toplevels: HashMap::new(),
            frame_callbacks: HashMap::new(),
            held_callback_ids: HashSet::new(),
            held_frame_events: Vec::new(),
        })
    }

    /// Runs the proxy event loop until clean shutdown, peer disconnect, or protocol violation.
    ///
    /// # Errors
    ///
    /// Returns a [`ProxyError`] if the guest violates the protocol firewall, a GPU token
    /// redemption fails, or an unrecoverable transport error occurs.
    pub fn run(&mut self) -> Result<(), ProxyError> {
        loop {
            self.flush_all()?;
            match self.phase {
                SessionPhase::Done => {
                    shutdown_unix_stream_cleanly(self.wayland.as_fd());
                    return Ok(());
                }
                SessionPhase::DrainingRejection => {
                    if !self.vsock_writer.has_pending() {
                        shutdown_unix_stream_cleanly(self.wayland.as_fd());
                        return Ok(());
                    }
                    self.poll_drain_rejection()?;
                    continue;
                }
                SessionPhase::Handshake | SessionPhase::Active => {}
            }

            let want_vsock = self.vsock_poll_flags();
            let want_wayland = self.wayland_poll_flags();
            let want_control = self.control_poll_flags();

            let (ready_vsock, ready_wayland, ready_control) = {
                let mut fds = [
                    PollFd::new(&self.vsock, want_vsock),
                    PollFd::new(&self.wayland, want_wayland),
                    PollFd::new(&self.control, want_control),
                ];
                match poll(&mut fds, None) {
                    Ok(_) => (fds[0].revents(), fds[1].revents(), fds[2].revents()),
                    Err(Errno::INTR) => continue,
                    Err(err) => return Err(ProxyError::Io(err.into())),
                }
            };

            // Process broker control messages first so Shutdown / ApprovalResult / SetVisibility
            // take effect before any queued guest frames are processed.
            if ready_control.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR) {
                self.handle_control_readable()?;
            }
            if ready_control.contains(PollFlags::OUT) && self.control_writer.has_pending() {
                consume_flush(self.control_writer.flush(self.control.as_fd())?);
            }
            if matches!(
                self.phase,
                SessionPhase::Done | SessionPhase::DrainingRejection
            ) {
                continue;
            }

            if ready_vsock.contains(PollFlags::OUT) && self.vsock_writer.has_pending() {
                consume_flush(
                    self.vsock_writer
                        .flush(self.vsock.as_fd())
                        .map_err(ProxyError::Vsock)?,
                );
            }
            if ready_wayland.contains(PollFlags::OUT) && self.wayland_writer.has_pending() {
                self.flush_wayland()?;
            }

            if ready_vsock.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR) {
                self.handle_vsock_readable()?;
            }
            if matches!(
                self.phase,
                SessionPhase::Done | SessionPhase::DrainingRejection
            ) {
                continue;
            }

            if self.phase == SessionPhase::Active
                && ready_wayland.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR)
            {
                self.handle_wayland_readable()?;
            }
        }
    }

    fn vsock_poll_flags(&self) -> PollFlags {
        let mut flags = PollFlags::empty();
        if !self.vsock_reader.is_eof() && self.approval_state != ApprovalState::WaitingBroker {
            flags |= PollFlags::IN;
        }
        if self.vsock_writer.has_pending() {
            flags |= PollFlags::OUT;
        }
        flags
    }

    fn wayland_poll_flags(&self) -> PollFlags {
        let mut flags = PollFlags::empty();
        if self.phase == SessionPhase::Active && !self.wayland_reader.is_eof() {
            flags |= PollFlags::IN;
        }
        if self.wayland_writer.has_pending() {
            flags |= PollFlags::OUT;
        }
        flags
    }

    fn control_poll_flags(&self) -> PollFlags {
        let mut flags = PollFlags::empty();
        if !self.control_reader.is_eof() {
            flags |= PollFlags::IN;
        }
        if self.control_writer.has_pending() {
            flags |= PollFlags::OUT;
        }
        flags
    }

    fn flush_all(&mut self) -> Result<(), ProxyError> {
        if self.control_writer.has_pending() {
            consume_flush(self.control_writer.flush(self.control.as_fd())?);
        }
        if self.wayland_writer.has_pending() {
            self.flush_wayland()?;
        }
        if self.vsock_writer.has_pending() {
            consume_flush(
                self.vsock_writer
                    .flush(self.vsock.as_fd())
                    .map_err(ProxyError::Vsock)?,
            );
        }
        Ok(())
    }

    fn flush_wayland(&mut self) -> Result<(), ProxyError> {
        match self.wayland_writer.flush(self.wayland.as_fd()) {
            Ok(status) => {
                consume_flush(status);
                Ok(())
            }
            Err(WireError::Io(err))
                if matches!(
                    err.kind(),
                    io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                ) =>
            {
                match self.handle_wayland_readable() {
                    Ok(()) => {}
                    Err(drain_err @ ProxyError::CompositorError { .. }) => return Err(drain_err),
                    Err(drain_err) => {
                        log!(
                            "display-host: failed draining compositor socket after write error: {drain_err}"
                        );
                    }
                }
                Err(ProxyError::Wire(WireError::Io(err)))
            }
            Err(err) => Err(ProxyError::Wire(err)),
        }
    }

    fn send_final_vsock_message(&mut self, msg: &HostToGuest) {
        if let Err(err) = self.vsock_writer.enqueue(msg) {
            log!("display-host: failed to enqueue final guest message: {err}");
            return;
        }

        let deadline = Instant::now() + FINAL_VSOCK_DRAIN_DEADLINE;
        loop {
            match self.vsock_writer.flush(self.vsock.as_fd()) {
                Ok(FlushStatus::Drained) => return,
                Ok(FlushStatus::WouldBlock) => {}
                Err(err) => {
                    log!("display-host: failed to flush final guest message: {err}");
                    return;
                }
            }

            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                log!("display-host: timed out draining final guest message");
                return;
            }

            let timeout = duration_to_timespec(remaining);
            let mut fds = [PollFd::new(&self.vsock, PollFlags::OUT)];
            match poll(&mut fds, Some(&timeout)) {
                Ok(0) => {
                    log!("display-host: timed out draining final guest message");
                    return;
                }
                Ok(_) => {
                    if fds[0].revents().intersects(PollFlags::HUP | PollFlags::ERR) {
                        return;
                    }
                }
                Err(Errno::INTR) => {}
                Err(err) => {
                    log!(
                        "display-host: poll failed while draining final guest message: {}",
                        io::Error::from(err)
                    );
                    return;
                }
            }
        }
    }

    fn poll_drain_rejection(&mut self) -> Result<(), ProxyError> {
        let mut fds = [PollFd::new(&self.vsock, PollFlags::OUT)];
        match poll(&mut fds, None) {
            Ok(_) => {
                if fds[0].revents().intersects(PollFlags::HUP | PollFlags::ERR) {
                    self.phase = SessionPhase::Done;
                    return Ok(());
                }
                match self
                    .vsock_writer
                    .flush(self.vsock.as_fd())
                    .map_err(ProxyError::Vsock)?
                {
                    FlushStatus::Drained => self.phase = SessionPhase::Done,
                    FlushStatus::WouldBlock => {}
                }
                Ok(())
            }
            Err(Errno::INTR) => Ok(()),
            Err(err) => Err(ProxyError::Io(err.into())),
        }
    }

    fn handle_control_readable(&mut self) -> Result<(), ProxyError> {
        let status = self
            .control_reader
            .read_from(self.control.as_fd())
            .map_err(ProxyError::BrokerControl)?;
        while let Some(msg) = self
            .control_reader
            .next_message::<BrokerToHost>()
            .map_err(ProxyError::BrokerControl)?
        {
            self.handle_broker_message(msg)?;
            if matches!(
                self.phase,
                SessionPhase::Done | SessionPhase::DrainingRejection
            ) {
                return Ok(());
            }
        }
        if matches!(status, ReadStatus::Eof) || self.control_reader.is_eof() {
            self.phase = SessionPhase::Done;
        }
        Ok(())
    }

    fn handle_broker_message(&mut self, msg: BrokerToHost) -> Result<(), ProxyError> {
        match msg {
            BrokerToHost::ApprovalResult { approved } => {
                if approved {
                    self.approval_state = ApprovalState::Approved;
                    self.drain_queued_guest_frames()?;
                } else {
                    self.vsock_writer
                        .enqueue(&HostToGuest::Rejected {
                            reason: String::from("display access denied"),
                        })
                        .map_err(ProxyError::Vsock)?;
                    self.phase = SessionPhase::DrainingRejection;
                }
            }
            BrokerToHost::SetVisibility { hidden } => {
                let target = if hidden {
                    Visibility::Hidden
                } else {
                    Visibility::Shown
                };
                self.set_visibility(target)?;
            }
            BrokerToHost::Shutdown => {
                self.phase = SessionPhase::Done;
            }
        }
        Ok(())
    }

    fn set_visibility(&mut self, target: Visibility) -> Result<(), ProxyError> {
        if self.visibility == target {
            return Ok(());
        }
        self.visibility = target;

        let mut toplevel_surfaces: Vec<(u32, Option<u32>)> = self
            .surfaces
            .iter()
            .filter_map(|(&surface_id, state)| {
                state
                    .toplevel_id
                    .map(|_| (surface_id, state.current_buffer))
            })
            .collect();
        toplevel_surfaces.sort_unstable_by_key(|&(id, _)| id);

        match target {
            Visibility::Hidden => {
                for (surface_id, current_buffer) in toplevel_surfaces {
                    if current_buffer.is_some() && self.is_live_object(surface_id) {
                        self.enqueue_surface_attach_commit(surface_id, 0, false)?;
                    }
                }
            }
            Visibility::Shown => {
                for (surface_id, current_buffer) in toplevel_surfaces {
                    if let Some(buffer_id) = current_buffer {
                        if self.is_live_object(surface_id) && self.is_live_object(buffer_id) {
                            self.enqueue_surface_attach_commit(surface_id, buffer_id, true)?;
                        }
                    }
                }
                let held = std::mem::take(&mut self.held_frame_events);
                self.held_callback_ids.clear();
                for event in held {
                    self.vsock_writer
                        .enqueue(&event)
                        .map_err(ProxyError::Vsock)?;
                }
            }
        }
        Ok(())
    }

    fn enqueue_surface_attach_commit(
        &mut self,
        surface_id: u32,
        buffer_id: u32,
        with_full_damage: bool,
    ) -> Result<(), ProxyError> {
        let mut attach_args = ArgWriter::new();
        attach_args.write_u32(buffer_id);
        attach_args.write_i32(0);
        attach_args.write_i32(0);
        self.wayland_writer
            .enqueue(WireMessage {
                object_id: surface_id,
                opcode: WL_SURFACE_REQ_ATTACH,
                payload: attach_args.into_bytes(),
                fds: Vec::new(),
            })
            .map_err(ProxyError::Wire)?;

        if with_full_damage {
            let surface_version = self
                .objects
                .get(&surface_id)
                .map_or(1, |entry| entry.version);
            let mut damage_args = ArgWriter::new();
            damage_args.write_i32(0);
            damage_args.write_i32(0);
            damage_args.write_i32(i32::MAX);
            damage_args.write_i32(i32::MAX);
            let damage_opcode = if surface_version >= 4 {
                WL_SURFACE_REQ_DAMAGE_BUFFER
            } else {
                WL_SURFACE_REQ_DAMAGE
            };
            self.wayland_writer
                .enqueue(WireMessage {
                    object_id: surface_id,
                    opcode: damage_opcode,
                    payload: damage_args.into_bytes(),
                    fds: Vec::new(),
                })
                .map_err(ProxyError::Wire)?;
        }

        self.wayland_writer
            .enqueue(WireMessage {
                object_id: surface_id,
                opcode: WL_SURFACE_REQ_COMMIT,
                payload: Vec::new(),
                fds: Vec::new(),
            })
            .map_err(ProxyError::Wire)?;
        Ok(())
    }

    fn handle_vsock_readable(&mut self) -> Result<(), ProxyError> {
        let status = self
            .vsock_reader
            .read_from(self.vsock.as_fd())
            .map_err(ProxyError::Vsock)?;

        self.drain_queued_guest_frames()?;

        if self.approval_state != ApprovalState::WaitingBroker
            && (matches!(status, ReadStatus::Eof) || self.vsock_reader.is_eof())
            && self.vsock_reader.buffered_bytes() == 0
        {
            self.phase = SessionPhase::Done;
        }
        Ok(())
    }

    fn drain_queued_guest_frames(&mut self) -> Result<(), ProxyError> {
        while self.approval_state != ApprovalState::WaitingBroker
            && matches!(self.phase, SessionPhase::Handshake | SessionPhase::Active)
        {
            let next = if let Some(queued) = self.queued_guest_frames.pop_front() {
                Some(queued)
            } else {
                self.vsock_reader
                    .next_message::<GuestToHost>()
                    .map_err(ProxyError::Vsock)?
            };
            let Some(frame) = next else {
                break;
            };
            self.handle_guest_frame(frame)?;
        }
        Ok(())
    }

    fn handle_guest_frame(&mut self, frame: GuestToHost) -> Result<(), ProxyError> {
        if self.phase == SessionPhase::Handshake {
            return match frame {
                GuestToHost::Hello { protocol_version } => {
                    if protocol_version != PROTOCOL_VERSION {
                        self.send_final_vsock_message(&HostToGuest::Rejected {
                            reason: format!(
                                "unsupported protocol version {protocol_version} (expected {PROTOCOL_VERSION})"
                            ),
                        });
                        return Err(ProxyError::UnsupportedProtocolVersion {
                            got: protocol_version,
                            expected: PROTOCOL_VERSION,
                        });
                    }
                    self.phase = SessionPhase::Active;
                    self.vsock_writer
                        .enqueue(&HostToGuest::HelloAck {
                            protocol_version: PROTOCOL_VERSION,
                        })
                        .map_err(ProxyError::Vsock)?;
                    Ok(())
                }
                _ => Err(ProxyError::ExpectedHello),
            };
        }

        match frame {
            GuestToHost::Hello { .. } => Err(ProxyError::UnexpectedHello),
            GuestToHost::WlMessage {
                object_id,
                opcode,
                payload,
            } => self.handle_guest_wl_message(object_id, opcode, payload),
            GuestToHost::DmabufAdd {
                params_id,
                token,
                plane_idx,
                offset,
                stride,
                modifier_hi,
                modifier_lo,
            } => self.handle_dmabuf_add(DmabufAddRequest {
                params_id,
                token,
                plane_idx,
                offset,
                stride,
                modifier_hi,
                modifier_lo,
            }),
            GuestToHost::SyncobjImportTimeline {
                manager_id,
                timeline_id,
                token,
            } => self.handle_syncobj_import_timeline(manager_id, timeline_id, token),
            GuestToHost::ShmCreatePool {
                shm_id,
                pool_id,
                size,
            } => self.handle_shm_create_pool(shm_id, pool_id, size),
            GuestToHost::ShmBufferWrite {
                buffer_id,
                offset,
                bytes,
            } => self.handle_shm_buffer_write(buffer_id, offset, &bytes),
        }
    }

    fn handle_guest_wl_message(
        &mut self,
        object_id: u32,
        opcode: u16,
        payload: Vec<u8>,
    ) -> Result<(), ProxyError> {
        let entry = self.require_live_object(object_id)?;
        let inspected =
            schema::inspect_message(entry.interface, Direction::Request, opcode, &payload)
                .map_err(ProxyError::Schema)?;

        if inspected.expected_fds != 0 {
            return Err(ProxyError::UnexpectedFdRequest {
                interface: entry.interface,
                opcode,
            });
        }

        for &(ref_id, expected_iface) in &inspected.object_refs {
            let ref_entry = self.require_live_object(ref_id)?;
            if let Some(expected) = expected_iface {
                if ref_entry.interface != expected {
                    return Err(ProxyError::InterfaceMismatch {
                        id: ref_id,
                        expected,
                        actual: ref_entry.interface,
                    });
                }
            }
        }

        let action = self.apply_guest_request_policy(entry.interface, object_id, opcode, payload)?;
        let out_payload = match action {
            GuestAction::HoldForApproval => return Ok(()),
            GuestAction::Suppress => None,
            GuestAction::Forward(bytes) => Some(bytes),
        };

        self.register_client_new_objects(&inspected, entry.version)?;
        if inspected.is_destructor {
            self.mark_client_destroyed(object_id);
        }

        if let Some(bytes) = out_payload {
            self.wayland_writer
                .enqueue(WireMessage {
                    object_id,
                    opcode,
                    payload: bytes,
                    fds: Vec::new(),
                })
                .map_err(ProxyError::Wire)?;
        }
        Ok(())
    }

    fn apply_guest_request_policy(
        &mut self,
        interface: Interface,
        object_id: u32,
        opcode: u16,
        payload: Vec<u8>,
    ) -> Result<GuestAction, ProxyError> {
        match (interface, opcode) {
            (Interface::WlRegistry, WL_REGISTRY_REQ_BIND) => {
                self.validate_registry_bind(&payload)?;
                Ok(GuestAction::Forward(payload))
            }
            (Interface::WlShmPool, WL_SHM_POOL_REQ_RESIZE) => {
                self.handle_shm_pool_resize(object_id, &payload)?;
                Ok(GuestAction::Forward(payload))
            }
            (Interface::WlShmPool, WL_SHM_POOL_REQ_CREATE_BUFFER) => {
                self.register_shm_buffer(object_id, &payload)?;
                Ok(GuestAction::Forward(payload))
            }
            (
                Interface::ZwpLinuxBufferParamsV1,
                ZWP_DMABUF_PARAMS_REQ_CREATE | ZWP_DMABUF_PARAMS_REQ_CREATE_IMMED,
            ) => {
                self.validate_dmabuf_create(object_id, opcode, &payload)?;
                Ok(GuestAction::Forward(payload))
            }
            (Interface::XdgWmBase, XDG_WM_BASE_REQ_GET_XDG_SURFACE) => {
                let mut args = ArgReader::new(&payload);
                let xdg_surface_id = args.read_u32().map_err(ProxyError::Wire)?;
                let surface_id = args.read_u32().map_err(ProxyError::Wire)?;
                map_put(&mut self.xdg_surfaces, xdg_surface_id, surface_id);
                Ok(GuestAction::Forward(payload))
            }
            (Interface::XdgSurface, XDG_SURFACE_REQ_GET_TOPLEVEL) => {
                let mut args = ArgReader::new(&payload);
                let toplevel_id = args.read_u32().map_err(ProxyError::Wire)?;
                if let Some(&surface_id) = self.xdg_surfaces.get(&object_id) {
                    self.surfaces.entry(surface_id).or_default().toplevel_id = Some(toplevel_id);
                    map_put(
                        &mut self.toplevels,
                        toplevel_id,
                        ToplevelState {
                            surface_id,
                            title: String::new(),
                            app_id: String::new(),
                            title_set: false,
                        },
                    );
                }
                Ok(GuestAction::Forward(payload))
            }
            (Interface::XdgToplevel, XDG_TOPLEVEL_REQ_SET_TITLE) => {
                let rewritten = self.rewrite_toplevel_title(object_id, &payload)?;
                Ok(GuestAction::Forward(rewritten))
            }
            (Interface::XdgToplevel, XDG_TOPLEVEL_REQ_SET_APP_ID) => {
                let rewritten = self.rewrite_toplevel_app_id(object_id, &payload)?;
                Ok(GuestAction::Forward(rewritten))
            }
            (Interface::WlSurface, WL_SURFACE_REQ_ATTACH) => {
                let mut args = ArgReader::new(&payload);
                let buffer_id = args.read_u32().map_err(ProxyError::Wire)?;
                let surface = self.surfaces.entry(object_id).or_default();
                surface.pending_attach = Some(PendingAttach { buffer_id });
                if self.visibility == Visibility::Hidden && surface.toplevel_id.is_some() {
                    Ok(GuestAction::Suppress)
                } else {
                    Ok(GuestAction::Forward(payload))
                }
            }
            (Interface::WlSurface, WL_SURFACE_REQ_FRAME) => {
                let mut args = ArgReader::new(&payload);
                let callback_id = args.read_u32().map_err(ProxyError::Wire)?;
                map_put(&mut self.frame_callbacks, callback_id, object_id);
                Ok(GuestAction::Forward(payload))
            }
            (Interface::WlSurface, WL_SURFACE_REQ_COMMIT) => {
                if !self.handle_surface_commit(object_id, opcode, &payload)? {
                    return Ok(GuestAction::HoldForApproval);
                }
                let suppress = self.visibility == Visibility::Hidden
                    && self
                        .surfaces
                        .get(&object_id)
                        .is_some_and(|s| s.toplevel_id.is_some() && s.current_buffer.is_some());
                if suppress {
                    Ok(GuestAction::Suppress)
                } else {
                    Ok(GuestAction::Forward(payload))
                }
            }
            _ => Ok(GuestAction::Forward(payload)),
        }
    }

    fn rewrite_toplevel_title(
        &mut self,
        toplevel_id: u32,
        payload: &[u8],
    ) -> Result<Vec<u8>, ProxyError> {
        let mut args = ArgReader::new(payload);
        let raw_title = args.read_string().map_err(ProxyError::Wire)?;
        let sanitized = sanitize_wayland_text(raw_title);
        let prefixed = format_window_title(&self.config.vm_label, &sanitized);
        if let Some(toplevel) = self.toplevels.get_mut(&toplevel_id) {
            toplevel.title = sanitized;
            toplevel.title_set = true;
        }
        let mut out = ArgWriter::new();
        out.write_string(&prefixed).map_err(ProxyError::Wire)?;
        Ok(out.into_bytes())
    }

    fn rewrite_toplevel_app_id(
        &mut self,
        toplevel_id: u32,
        payload: &[u8],
    ) -> Result<Vec<u8>, ProxyError> {
        let mut args = ArgReader::new(payload);
        let raw_app_id = args.read_string().map_err(ProxyError::Wire)?;
        let sanitized = sanitize_wayland_text(raw_app_id);
        if let Some(toplevel) = self.toplevels.get_mut(&toplevel_id) {
            toplevel.app_id.clone_from(&sanitized);
        }
        let mut out = ArgWriter::new();
        out.write_string(&sanitized).map_err(ProxyError::Wire)?;
        Ok(out.into_bytes())
    }

    fn handle_surface_commit(
        &mut self,
        surface_id: u32,
        opcode: u16,
        payload: &[u8],
    ) -> Result<bool, ProxyError> {
        let toplevel_id = self
            .surfaces
            .get(&surface_id)
            .and_then(|state| state.toplevel_id);

        if let Some(tid) = toplevel_id {
            let next_buffer =
                self.surfaces
                    .get(&surface_id)
                    .and_then(|state| match state.pending_attach {
                        Some(PendingAttach { buffer_id: 0 }) => None,
                        Some(PendingAttach { buffer_id }) => Some(buffer_id),
                        None => state.current_buffer,
                    });

            if self.approval_state == ApprovalState::PendingFirstPresent && next_buffer.is_some() {
                let (app_id, title) = self.toplevels.get(&tid).map_or_else(
                    || (String::new(), String::new()),
                    |t| (t.app_id.clone(), t.title.clone()),
                );
                self.queued_guest_frames.push_front(GuestToHost::WlMessage {
                    object_id: surface_id,
                    opcode,
                    payload: payload.to_vec(),
                });
                self.control_writer
                    .enqueue(&HostToBroker::RequestApproval { app_id, title })?;
                self.approval_state = ApprovalState::WaitingBroker;
                return Ok(false);
            }

            let needs_default_title = self
                .toplevels
                .get(&tid)
                .is_some_and(|toplevel| !toplevel.title_set);
            if needs_default_title && self.is_live_object(tid) {
                let mut title_args = ArgWriter::new();
                title_args
                    .write_string(&format_default_title(&self.config.vm_label))
                    .map_err(ProxyError::Wire)?;
                self.wayland_writer
                    .enqueue(WireMessage {
                        object_id: tid,
                        opcode: XDG_TOPLEVEL_REQ_SET_TITLE,
                        payload: title_args.into_bytes(),
                        fds: Vec::new(),
                    })
                    .map_err(ProxyError::Wire)?;
                if let Some(toplevel) = self.toplevels.get_mut(&tid) {
                    toplevel.title_set = true;
                }
            }
        }

        if let Some(surface) = self.surfaces.get_mut(&surface_id) {
            if let Some(pending) = surface.pending_attach.take() {
                surface.current_buffer = if pending.buffer_id == 0 {
                    None
                } else {
                    Some(pending.buffer_id)
                };
            }
        }

        Ok(true)
    }

    fn validate_registry_bind(&self, payload: &[u8]) -> Result<(), ProxyError> {
        let mut args = ArgReader::new(payload);
        let name = args.read_u32().map_err(ProxyError::Wire)?;
        let (iface_name, version, new_id) = args.read_new_id_untyped().map_err(ProxyError::Wire)?;
        args.finish().map_err(ProxyError::Wire)?;

        let Some(&(advertised_iface, advertised_ver)) = self.allowed_globals.get(&name) else {
            return Err(ProxyError::DisallowedGlobalBind { name });
        };
        if advertised_iface.name() != iface_name {
            return Err(ProxyError::DisallowedGlobalBind { name });
        }
        if version == 0 || version > advertised_ver {
            return Err(ProxyError::GlobalVersionExceeded {
                name,
                requested: version,
                advertised: advertised_ver,
            });
        }
        self.validate_client_new_id(new_id)?;
        Ok(())
    }

    fn handle_shm_create_pool(
        &mut self,
        shm_id: u32,
        pool_id: u32,
        size: i32,
    ) -> Result<(), ProxyError> {
        let shm_entry = self.require_live_object_with(shm_id, Interface::WlShm)?;
        self.validate_client_new_id(pool_id)?;
        if size <= 0 {
            return Err(ProxyError::InvalidShmPoolSize(size));
        }

        let size_u64 = u64::try_from(size).map_err(|_| ProxyError::InvalidShmPoolSize(size))?;
        let memfd = memfd_create(c"ivm-shm", MemfdFlags::CLOEXEC)
            .map_err(|err| ProxyError::Io(err.into()))?;
        ftruncate(&memfd, size_u64).map_err(|err| ProxyError::Io(err.into()))?;
        let host_fd = memfd.try_clone().map_err(ProxyError::Io)?;

        let mut args = ArgWriter::new();
        args.write_u32(pool_id);
        args.write_i32(size);
        self.wayland_writer
            .enqueue(WireMessage {
                object_id: shm_id,
                opcode: WL_SHM_REQ_CREATE_POOL,
                payload: args.into_bytes(),
                fds: vec![host_fd],
            })
            .map_err(ProxyError::Wire)?;

        self.register_client_object(pool_id, Interface::WlShmPool, shm_entry.version)?;
        map_put(
            &mut self.shm_pools,
            pool_id,
            ShmPoolState {
                fd: Arc::new(memfd),
                size,
            },
        );
        Ok(())
    }

    fn handle_shm_buffer_write(
        &self,
        buffer_id: u32,
        offset: u32,
        bytes: &[u8],
    ) -> Result<(), ProxyError> {
        self.ensure_live_object_with(buffer_id, Interface::WlBuffer)?;
        let buf = self
            .shm_buffers
            .get(&buffer_id)
            .ok_or(ProxyError::UnknownObject { id: buffer_id })?;
        let buf_start = u64::from(buf.offset);
        let buf_len = u64::try_from(buf.byte_len).map_err(|_| ProxyError::ShmWriteOutOfBounds)?;
        let buf_end = buf_start
            .checked_add(buf_len)
            .ok_or(ProxyError::ShmWriteOutOfBounds)?;
        let write_start = u64::from(offset);
        let write_len = u64::try_from(bytes.len()).map_err(|_| ProxyError::ShmWriteOutOfBounds)?;
        let write_end = write_start
            .checked_add(write_len)
            .ok_or(ProxyError::ShmWriteOutOfBounds)?;
        if write_start < buf_start || write_end > buf_end {
            return Err(ProxyError::ShmWriteOutOfBounds);
        }

        let mut written = 0usize;
        while written < bytes.len() {
            let file_offset = write_start
                .checked_add(u64::try_from(written).map_err(|_| ProxyError::ShmWriteOutOfBounds)?)
                .ok_or(ProxyError::ShmWriteOutOfBounds)?;
            match pwrite(&buf.fd, &bytes[written..], file_offset) {
                Ok(0) => {
                    return Err(ProxyError::Io(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "pwrite to shm memfd wrote 0 bytes",
                    )));
                }
                Ok(n) => written += n,
                Err(Errno::INTR) => {}
                Err(err) => return Err(ProxyError::Io(err.into())),
            }
        }
        Ok(())
    }

    fn handle_shm_pool_resize(&mut self, pool_id: u32, payload: &[u8]) -> Result<(), ProxyError> {
        let mut args = ArgReader::new(payload);
        let new_size = args.read_i32().map_err(ProxyError::Wire)?;
        args.finish().map_err(ProxyError::Wire)?;

        let pool = self
            .shm_pools
            .get_mut(&pool_id)
            .ok_or(ProxyError::UnknownObject { id: pool_id })?;
        if new_size <= pool.size {
            return Err(ProxyError::InvalidShmResize {
                current: pool.size,
                requested: new_size,
            });
        }
        let new_size_u64 =
            u64::try_from(new_size).map_err(|_| ProxyError::InvalidShmPoolSize(new_size))?;
        ftruncate(&pool.fd, new_size_u64).map_err(|err| ProxyError::Io(err.into()))?;
        pool.size = new_size;
        Ok(())
    }

    fn register_shm_buffer(&mut self, pool_id: u32, payload: &[u8]) -> Result<(), ProxyError> {
        let mut args = ArgReader::new(payload);
        let buffer_id = args.read_u32().map_err(ProxyError::Wire)?;
        let offset = args.read_i32().map_err(ProxyError::Wire)?;
        let width = args.read_i32().map_err(ProxyError::Wire)?;
        let height = args.read_i32().map_err(ProxyError::Wire)?;
        let stride = args.read_i32().map_err(ProxyError::Wire)?;
        args.skip_word().map_err(ProxyError::Wire)?;
        args.finish().map_err(ProxyError::Wire)?;

        self.validate_client_new_id(buffer_id)?;
        let pool = self
            .shm_pools
            .get(&pool_id)
            .ok_or(ProxyError::UnknownObject { id: pool_id })?;
        if offset < 0 || width <= 0 || height <= 0 || stride <= 0 {
            return Err(ProxyError::InvalidShmBufferBounds);
        }
        let offset_u32 = u32::try_from(offset).map_err(|_| ProxyError::InvalidShmBufferBounds)?;
        let byte_len_i64 = i64::from(stride)
            .checked_mul(i64::from(height))
            .ok_or(ProxyError::InvalidShmBufferBounds)?;
        let total = i64::from(offset)
            .checked_add(byte_len_i64)
            .ok_or(ProxyError::InvalidShmBufferBounds)?;
        if total > i64::from(pool.size) {
            return Err(ProxyError::InvalidShmBufferBounds);
        }
        let byte_len =
            usize::try_from(byte_len_i64).map_err(|_| ProxyError::InvalidShmBufferBounds)?;
        let fd = Arc::clone(&pool.fd);
        map_put(
            &mut self.shm_buffers,
            buffer_id,
            ShmBufferState {
                fd,
                offset: offset_u32,
                byte_len,
            },
        );
        Ok(())
    }

    fn handle_dmabuf_add(&mut self, req: DmabufAddRequest) -> Result<(), ProxyError> {
        let DmabufAddRequest {
            params_id,
            token,
            plane_idx,
            offset,
            stride,
            modifier_hi,
            modifier_lo,
        } = req;
        self.ensure_live_object_with(params_id, Interface::ZwpLinuxBufferParamsV1)?;
        let redeem = self
            .redeem
            .as_mut()
            .ok_or(ProxyError::GpuRedeemUnavailable)?;

        let (host_fd, host_size) = redeem.redeem_dmabuf(token).map_err(ProxyError::Redeem)?;
        validate_plane_bounds(offset, stride, host_size)?;

        self.dmabuf_params
            .entry(params_id)
            .or_default()
            .push(DmabufPlane {
                offset,
                stride,
                host_size,
            });

        let mut args = ArgWriter::new();
        args.write_u32(plane_idx);
        args.write_u32(offset);
        args.write_u32(stride);
        args.write_u32(modifier_hi);
        args.write_u32(modifier_lo);
        self.wayland_writer
            .enqueue(WireMessage {
                object_id: params_id,
                opcode: ZWP_DMABUF_PARAMS_REQ_ADD,
                payload: args.into_bytes(),
                fds: vec![host_fd],
            })
            .map_err(ProxyError::Wire)?;
        Ok(())
    }

    fn validate_dmabuf_create(
        &self,
        params_id: u32,
        opcode: u16,
        payload: &[u8],
    ) -> Result<(), ProxyError> {
        let mut args = ArgReader::new(payload);
        if opcode == ZWP_DMABUF_PARAMS_REQ_CREATE_IMMED {
            args.skip_word().map_err(ProxyError::Wire)?;
        }
        let width = args.read_i32().map_err(ProxyError::Wire)?;
        let height = args.read_i32().map_err(ProxyError::Wire)?;
        if width <= 0 || height <= 0 {
            return Err(ProxyError::InvalidDmabufDimensions);
        }
        if let Some(planes) = self.dmabuf_params.get(&params_id) {
            for plane in planes {
                validate_plane_bounds(plane.offset, plane.stride, plane.host_size)?;
            }
        }
        Ok(())
    }

    fn handle_syncobj_import_timeline(
        &mut self,
        manager_id: u32,
        timeline_id: u32,
        token: isolated_vm_display_wire::redeem::DisplayToken,
    ) -> Result<(), ProxyError> {
        let manager_entry =
            self.require_live_object_with(manager_id, Interface::WpLinuxDrmSyncobjManagerV1)?;
        self.validate_client_new_id(timeline_id)?;
        let redeem = self
            .redeem
            .as_mut()
            .ok_or(ProxyError::GpuRedeemUnavailable)?;

        let host_fd = redeem.redeem_syncobj(token).map_err(ProxyError::Redeem)?;

        self.register_client_object(
            timeline_id,
            Interface::WpLinuxDrmSyncobjTimelineV1,
            manager_entry.version,
        )?;

        let mut args = ArgWriter::new();
        args.write_u32(timeline_id);
        self.wayland_writer
            .enqueue(WireMessage {
                object_id: manager_id,
                opcode: WP_SYNCOBJ_MANAGER_REQ_IMPORT_TIMELINE,
                payload: args.into_bytes(),
                fds: vec![host_fd],
            })
            .map_err(ProxyError::Wire)?;
        Ok(())
    }

    fn handle_wayland_readable(&mut self) -> Result<(), ProxyError> {
        let status = self
            .wayland_reader
            .read_from(self.wayland.as_fd())
            .map_err(ProxyError::Wire)?;

        while let Some(header) = self
            .wayland_reader
            .peek_header()
            .map_err(ProxyError::Wire)?
        {
            let entry = *self
                .objects
                .get(&header.object_id)
                .ok_or(ProxyError::UnknownObject {
                    id: header.object_id,
                })?;
            let msg_spec = schema::spec(entry.interface, Direction::Event, header.opcode).ok_or(
                ProxyError::Schema(SchemaError::UnknownOpcode {
                    interface: entry.interface,
                    direction: Direction::Event,
                    opcode: header.opcode,
                }),
            )?;
            let expected_fds = msg_spec.expected_fds();
            let Some(msg) = self
                .wayland_reader
                .pop_message(expected_fds)
                .map_err(ProxyError::Wire)?
            else {
                break;
            };

            let inspected = schema::inspect_message(
                entry.interface,
                Direction::Event,
                msg.opcode,
                &msg.payload,
            )
            .map_err(ProxyError::Schema)?;

            self.handle_host_wl_event(entry, msg, &inspected)?;
        }

        if (matches!(status, ReadStatus::Eof) || self.wayland_reader.is_eof())
            && self.wayland_reader.buffered_bytes() == 0
        {
            self.phase = SessionPhase::Done;
        }
        Ok(())
    }

    fn handle_host_wl_event(
        &mut self,
        entry: ObjectEntry,
        msg: WireMessage,
        inspected: &InspectedMessage,
    ) -> Result<(), ProxyError> {
        for &(new_id, new_iface) in &inspected.new_objects {
            if self.objects.contains_key(&new_id) {
                return Err(ProxyError::InvalidNewObjectId { id: new_id });
            }
            map_put(
                &mut self.objects,
                new_id,
                ObjectEntry {
                    interface: new_iface,
                    version: entry.version,
                    client_destroyed: false,
                },
            );
        }

        match (entry.interface, msg.opcode) {
            (Interface::WlDisplay, WL_DISPLAY_EVT_ERROR) => self.handle_host_display_error(msg),
            (Interface::WlDisplay, WL_DISPLAY_EVT_DELETE_ID) => self.handle_host_delete_id(msg),
            (Interface::WlRegistry, WL_REGISTRY_EVT_GLOBAL) => self.handle_host_global(&msg),
            (Interface::WlRegistry, WL_REGISTRY_EVT_GLOBAL_REMOVE) => {
                self.handle_host_global_remove(msg)
            }
            (Interface::WlKeyboard, WL_KEYBOARD_EVT_KEYMAP) => {
                self.handle_host_keyboard_keymap(&msg)
            }
            (Interface::ZwpLinuxDmabufFeedbackV1, ZWP_DMABUF_FEEDBACK_EVT_FORMAT_TABLE) => {
                self.handle_host_format_table(&msg)
            }
            (Interface::WlCallback, WL_CALLBACK_EVT_DONE) => self.handle_host_callback_done(msg),
            _ => {
                if !msg.fds.is_empty() {
                    return Err(ProxyError::UnhandledHostFdEvent {
                        interface: entry.interface,
                        opcode: msg.opcode,
                    });
                }
                self.vsock_writer
                    .enqueue(&HostToGuest::WlMessage {
                        object_id: msg.object_id,
                        opcode: msg.opcode,
                        payload: msg.payload,
                    })
                    .map_err(ProxyError::Vsock)
            }
        }
    }

    fn handle_host_display_error(&mut self, msg: WireMessage) -> Result<(), ProxyError> {
        let mut args = ArgReader::new(&msg.payload);
        let object_id = args.read_u32().map_err(ProxyError::Wire)?;
        let code = args.read_u32().map_err(ProxyError::Wire)?;
        let message = args.read_string().map_err(ProxyError::Wire)?.to_owned();
        args.finish().map_err(ProxyError::Wire)?;

        let interface = self.objects.get(&object_id).map(|entry| entry.interface);
        self.send_final_vsock_message(&HostToGuest::WlMessage {
            object_id: msg.object_id,
            opcode: msg.opcode,
            payload: msg.payload,
        });

        Err(ProxyError::CompositorError {
            object_id,
            interface,
            code,
            message,
        })
    }

    fn handle_host_delete_id(&mut self, msg: WireMessage) -> Result<(), ProxyError> {
        let mut args = ArgReader::new(&msg.payload);
        let deleted_id = args.read_u32().map_err(ProxyError::Wire)?;
        args.finish().map_err(ProxyError::Wire)?;
        if deleted_id >= 2
            && deleted_id < self.next_client_id
            && self.objects.contains_key(&deleted_id)
        {
            set_add(&mut self.freed_client_ids, deleted_id);
        }
        self.remove_object(deleted_id);
        let event = HostToGuest::WlMessage {
            object_id: msg.object_id,
            opcode: msg.opcode,
            payload: msg.payload,
        };
        if self.held_callback_ids.remove(&deleted_id) {
            self.held_frame_events.push(event);
        } else {
            self.vsock_writer
                .enqueue(&event)
                .map_err(ProxyError::Vsock)?;
        }
        Ok(())
    }

    fn handle_host_global(&mut self, msg: &WireMessage) -> Result<(), ProxyError> {
        let mut args = ArgReader::new(&msg.payload);
        let name = args.read_u32().map_err(ProxyError::Wire)?;
        let iface_str = args.read_string().map_err(ProxyError::Wire)?;
        let host_version = args.read_u32().map_err(ProxyError::Wire)?;
        args.finish().map_err(ProxyError::Wire)?;

        let Some((iface, max_version)) = allowed_global(iface_str) else {
            return Ok(());
        };
        if self.redeem.is_none()
            && matches!(
                iface,
                Interface::ZwpLinuxDmabufV1 | Interface::WpLinuxDrmSyncobjManagerV1
            )
        {
            return Ok(());
        }
        let clamped = host_version.min(max_version);
        if clamped == 0 {
            return Ok(());
        }
        map_put(&mut self.allowed_globals, name, (iface, clamped));

        let mut out = ArgWriter::new();
        out.write_u32(name);
        out.write_string(iface_str).map_err(ProxyError::Wire)?;
        out.write_u32(clamped);
        self.vsock_writer
            .enqueue(&HostToGuest::WlMessage {
                object_id: msg.object_id,
                opcode: msg.opcode,
                payload: out.into_bytes(),
            })
            .map_err(ProxyError::Vsock)
    }

    fn handle_host_global_remove(&mut self, msg: WireMessage) -> Result<(), ProxyError> {
        let mut args = ArgReader::new(&msg.payload);
        let name = args.read_u32().map_err(ProxyError::Wire)?;
        args.finish().map_err(ProxyError::Wire)?;
        if self.allowed_globals.remove(&name).is_some() {
            self.vsock_writer
                .enqueue(&HostToGuest::WlMessage {
                    object_id: msg.object_id,
                    opcode: msg.opcode,
                    payload: msg.payload,
                })
                .map_err(ProxyError::Vsock)?;
        }
        Ok(())
    }

    fn handle_host_keyboard_keymap(&mut self, msg: &WireMessage) -> Result<(), ProxyError> {
        let mut args = ArgReader::new(&msg.payload);
        let format = args.read_u32().map_err(ProxyError::Wire)?;
        let size = args.read_u32().map_err(ProxyError::Wire)?;
        args.finish().map_err(ProxyError::Wire)?;
        let size_usize = usize::try_from(size).map_err(|_| ProxyError::FdPayloadTooLarge {
            kind: "keymap",
            size,
            max: MAX_KEYMAP_BYTES,
        })?;
        if size_usize > MAX_KEYMAP_BYTES {
            return Err(ProxyError::FdPayloadTooLarge {
                kind: "keymap",
                size,
                max: MAX_KEYMAP_BYTES,
            });
        }
        let fd = msg
            .fds
            .first()
            .ok_or(ProxyError::Wire(WireError::MissingFd {
                expected: 1,
                available: 0,
            }))?;
        let bytes = read_exact_from_fd(fd.as_fd(), size_usize, "keymap")?;
        self.vsock_writer
            .enqueue(&HostToGuest::KeyboardKeymap {
                keyboard_id: msg.object_id,
                format,
                size,
                bytes,
            })
            .map_err(ProxyError::Vsock)
    }

    fn handle_host_format_table(&mut self, msg: &WireMessage) -> Result<(), ProxyError> {
        let mut args = ArgReader::new(&msg.payload);
        let size = args.read_u32().map_err(ProxyError::Wire)?;
        args.finish().map_err(ProxyError::Wire)?;
        let size_usize = usize::try_from(size).map_err(|_| ProxyError::FdPayloadTooLarge {
            kind: "format_table",
            size,
            max: MAX_FORMAT_TABLE_BYTES,
        })?;
        if size_usize > MAX_FORMAT_TABLE_BYTES {
            return Err(ProxyError::FdPayloadTooLarge {
                kind: "format_table",
                size,
                max: MAX_FORMAT_TABLE_BYTES,
            });
        }
        let fd = msg
            .fds
            .first()
            .ok_or(ProxyError::Wire(WireError::MissingFd {
                expected: 1,
                available: 0,
            }))?;
        let bytes = read_exact_from_fd(fd.as_fd(), size_usize, "format_table")?;
        self.vsock_writer
            .enqueue(&HostToGuest::DmabufFeedbackFormatTable {
                feedback_id: msg.object_id,
                size,
                bytes,
            })
            .map_err(ProxyError::Vsock)
    }

    fn handle_host_callback_done(&mut self, msg: WireMessage) -> Result<(), ProxyError> {
        let is_toplevel_frame = self
            .frame_callbacks
            .remove(&msg.object_id)
            .and_then(|surface_id| self.surfaces.get(&surface_id))
            .is_some_and(|surface| surface.toplevel_id.is_some());
        let event = HostToGuest::WlMessage {
            object_id: msg.object_id,
            opcode: msg.opcode,
            payload: msg.payload,
        };
        if self.visibility == Visibility::Hidden && is_toplevel_frame {
            set_add(&mut self.held_callback_ids, msg.object_id);
            self.held_frame_events.push(event);
        } else {
            self.vsock_writer
                .enqueue(&event)
                .map_err(ProxyError::Vsock)?;
        }
        Ok(())
    }

    fn require_live_object(&self, id: u32) -> Result<ObjectEntry, ProxyError> {
        let entry = self
            .objects
            .get(&id)
            .copied()
            .ok_or(ProxyError::UnknownObject { id })?;
        if entry.client_destroyed {
            return Err(ProxyError::UnknownObject { id });
        }
        Ok(entry)
    }

    fn ensure_live_object_with(&self, id: u32, expected: Interface) -> Result<(), ProxyError> {
        self.require_live_object_with(id, expected).map(|_| ())
    }

    fn require_live_object_with(
        &self,
        id: u32,
        expected: Interface,
    ) -> Result<ObjectEntry, ProxyError> {
        let entry = self.require_live_object(id)?;
        if entry.interface != expected {
            return Err(ProxyError::InterfaceMismatch {
                id,
                expected,
                actual: entry.interface,
            });
        }
        Ok(entry)
    }

    fn is_live_object(&self, id: u32) -> bool {
        self.objects
            .get(&id)
            .is_some_and(|entry| !entry.client_destroyed)
    }

    fn validate_client_new_id(&self, id: u32) -> Result<(), ProxyError> {
        if !(2..WL_MAP_MAX_OBJECTS).contains(&id) || self.objects.contains_key(&id) {
            return Err(ProxyError::InvalidNewObjectId { id });
        }
        if id != self.next_client_id && !self.freed_client_ids.contains(&id) {
            return Err(ProxyError::InvalidNewObjectId { id });
        }
        Ok(())
    }

    fn register_client_object(
        &mut self,
        id: u32,
        interface: Interface,
        version: u32,
    ) -> Result<(), ProxyError> {
        self.validate_client_new_id(id)?;
        if id == self.next_client_id {
            self.next_client_id += 1;
        } else {
            let removed = self.freed_client_ids.remove(&id);
            debug_assert!(removed);
        }
        map_put(
            &mut self.objects,
            id,
            ObjectEntry {
                interface,
                version,
                client_destroyed: false,
            },
        );
        Ok(())
    }

    fn register_client_new_objects(
        &mut self,
        inspected: &InspectedMessage,
        parent_version: u32,
    ) -> Result<(), ProxyError> {
        for &(new_id, new_iface) in &inspected.new_objects {
            let version = inspected.bound_version.unwrap_or(parent_version);
            self.register_client_object(new_id, new_iface, version)?;
        }
        Ok(())
    }

    fn mark_client_destroyed(&mut self, id: u32) {
        if id >= SERVER_ID_START {
            self.remove_object(id);
        } else if let Some(entry) = self.objects.get_mut(&id) {
            entry.client_destroyed = true;
        }
    }

    fn remove_object(&mut self, id: u32) {
        map_remove(&mut self.objects, &id);
        map_remove(&mut self.shm_pools, &id);
        map_remove(&mut self.shm_buffers, &id);
        map_remove(&mut self.dmabuf_params, &id);
        map_remove(&mut self.surfaces, &id);
        map_remove(&mut self.xdg_surfaces, &id);
        map_remove(&mut self.frame_callbacks, &id);
        if let Some(toplevel) = self.toplevels.remove(&id) {
            if let Some(surface) = self.surfaces.get_mut(&toplevel.surface_id) {
                if surface.toplevel_id == Some(id) {
                    surface.toplevel_id = None;
                }
            }
        }
    }
}

fn consume_flush(status: FlushStatus) {
    match status {
        FlushStatus::Drained | FlushStatus::WouldBlock => {}
    }
}

fn map_put<K: Eq + Hash, V>(map: &mut HashMap<K, V>, key: K, value: V) {
    if let Some(previous) = map.insert(key, value) {
        drop(previous);
    }
}

fn map_remove<K: Eq + Hash, V>(map: &mut HashMap<K, V>, key: &K) {
    if let Some(removed) = map.remove(key) {
        drop(removed);
    }
}

fn set_add<T: Eq + Hash>(set: &mut HashSet<T>, value: T) {
    if !set.insert(value) {
        // Already present.
    }
}

fn validate_plane_bounds(offset: u32, stride: u32, host_size: u64) -> Result<(), ProxyError> {
    if stride == 0 {
        return Err(ProxyError::InvalidDmabufPlaneBounds);
    }
    let off = u64::from(offset);
    let end = off
        .checked_add(u64::from(stride))
        .ok_or(ProxyError::InvalidDmabufPlaneBounds)?;
    if off >= host_size || end > host_size {
        return Err(ProxyError::InvalidDmabufPlaneBounds);
    }
    Ok(())
}

fn set_nonblocking(fd: BorrowedFd<'_>) -> Result<(), ProxyError> {
    let flags = fcntl_getfl(fd).map_err(|err| ProxyError::Io(err.into()))?;
    fcntl_setfl(fd, flags | OFlags::NONBLOCK).map_err(|err| ProxyError::Io(err.into()))?;
    Ok(())
}

fn read_exact_from_fd(
    fd: BorrowedFd<'_>,
    expected: usize,
    kind: &'static str,
) -> Result<Vec<u8>, ProxyError> {
    let mut out = vec![0u8; expected];
    let mut offset = 0usize;
    let mut use_stream_read = false;

    while offset < expected {
        let res = if use_stream_read {
            read(fd, &mut out[offset..])
        } else {
            let pos = u64::try_from(offset).map_err(|_| ProxyError::ShortFdRead {
                kind,
                expected,
                got: offset,
            })?;
            match pread(fd, &mut out[offset..], pos) {
                Err(Errno::SPIPE) => {
                    use_stream_read = true;
                    read(fd, &mut out[offset..])
                }
                other => other,
            }
        };

        match res {
            Ok(0) => {
                return Err(ProxyError::ShortFdRead {
                    kind,
                    expected,
                    got: offset,
                });
            }
            Ok(n) => offset += n,
            Err(Errno::INTR) => {}
            Err(err) => return Err(ProxyError::Io(err.into())),
        }
    }

    Ok(out)
}
