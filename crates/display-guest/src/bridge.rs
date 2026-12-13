// SPDX-License-Identifier: MIT

//! Per-client Wayland ↔ vsock session bridge with `/dev/ftlproxy-display` export,
//! `wl_shm` `pread` forwarding, sealed `memfd` materialization, `dmabuf` feedback
//! device rewriting, and optional synthetic `xdg-shell` injection for Xwayland.

#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::ffi::CStr;
use std::fmt;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::Arc;

use isolated_vm_display_wire::redeem::DisplayToken;
use isolated_vm_display_wire::vsock_proto::{
    FrameReader, FrameWriter, GuestToHost, HostToGuest, VsockProtoError, PROTOCOL_VERSION,
};
use isolated_vm_display_wire::wayland::schema::{
    self, inspect_message, Direction, Interface, SchemaError,
};
use isolated_vm_display_wire::wayland::wire::{
    ArgReader, ArgWriter, WireError, WireMessage, WireReader, WireWriter,
};
use isolated_vm_display_wire::{FlushStatus, ReadStatus};
use rustix::event::{poll, PollFd, PollFlags};
use rustix::fs::{
    fcntl_add_seals, fcntl_getfl, fcntl_setfl, fstat, memfd_create, seek, MemfdFlags, OFlags,
    SealFlags, SeekFrom,
};
use rustix::io::Errno;

use crate::ioctl::{DisplayExporter, ExportError};
use crate::xwm::{BridgeToXwm, XwmChannel, XwmToBridge};

/// Base Wayland object ID reserved for synthetic objects created on behalf of XWM.
pub const SYNTHETIC_ID_BASE: u32 = 0xF000_0000;
/// Synthetic `xdg_wm_base` object ID bound by the Xwayland bridge.
pub const SYNTHETIC_XDG_WM_BASE_ID: u32 = 0xF000_0001;
/// Synthetic `wl_subcompositor` object ID bound by the Xwayland bridge.
pub const SYNTHETIC_SUBCOMPOSITOR_ID: u32 = 0xF000_0002;
const SYNTHETIC_DYNAMIC_START: u32 = 0xF000_0010;
const SYNTHETIC_ID_LIMIT: u32 = 0xFEFF_FFFF;

const MAX_SHM_WRITE_CHUNK: usize = 16 * 1024 * 1024;
const WL_DISPLAY_ID: u32 = 1;

// Wayland opcodes used by bridge interceptors.
const WL_DISPLAY_EVENT_DELETE_ID: u16 = 1;
const WL_REGISTRY_REQ_BIND: u16 = 0;
const WL_REGISTRY_EVENT_GLOBAL: u16 = 0;
const WL_SHM_REQ_CREATE_POOL: u16 = 0;
const WL_SHM_POOL_REQ_CREATE_BUFFER: u16 = 0;
const WL_SHM_POOL_REQ_DESTROY: u16 = 1;
const WL_SHM_POOL_REQ_RESIZE: u16 = 2;
const WL_BUFFER_REQ_DESTROY: u16 = 0;
const WL_SURFACE_REQ_DESTROY: u16 = 0;
const WL_SURFACE_REQ_ATTACH: u16 = 1;
const WL_SURFACE_REQ_COMMIT: u16 = 6;
const WL_KEYBOARD_EVENT_KEYMAP: u16 = 0;
const DMABUF_PARAMS_REQ_DESTROY: u16 = 0;
const DMABUF_PARAMS_REQ_ADD: u16 = 1;
const DMABUF_PARAMS_REQ_CREATE: u16 = 2;
const DMABUF_PARAMS_REQ_CREATE_IMMED: u16 = 3;
const DMABUF_PARAMS_EVENT_CREATED: u16 = 0;
const DMABUF_PARAMS_EVENT_FAILED: u16 = 1;
const DMABUF_FEEDBACK_EVENT_FORMAT_TABLE: u16 = 1;
const DMABUF_FEEDBACK_EVENT_MAIN_DEVICE: u16 = 2;
const DMABUF_FEEDBACK_EVENT_TRANCHE_TARGET_DEVICE: u16 = 4;
const SYNCOBJ_MANAGER_REQ_GET_SURFACE: u16 = 1;
const SYNCOBJ_MANAGER_REQ_IMPORT_TIMELINE: u16 = 2;
const SYNCOBJ_TIMELINE_REQ_DESTROY: u16 = 0;
const SYNCOBJ_SURFACE_REQ_DESTROY: u16 = 0;
const SYNCOBJ_SURFACE_REQ_SET_ACQUIRE_POINT: u16 = 1;
const SYNCOBJ_SURFACE_REQ_SET_RELEASE_POINT: u16 = 2;
const XDG_WM_BASE_REQ_GET_XDG_SURFACE: u16 = 2;
const XDG_WM_BASE_REQ_PONG: u16 = 3;
const XDG_WM_BASE_EVENT_PING: u16 = 0;
const XDG_SURFACE_REQ_DESTROY: u16 = 0;
const XDG_SURFACE_REQ_GET_TOPLEVEL: u16 = 1;
const XDG_SURFACE_REQ_ACK_CONFIGURE: u16 = 4;
const XDG_SURFACE_EVENT_CONFIGURE: u16 = 0;
const XDG_TOPLEVEL_REQ_DESTROY: u16 = 0;
const XDG_TOPLEVEL_REQ_SET_TITLE: u16 = 2;
const XDG_TOPLEVEL_REQ_SET_APP_ID: u16 = 3;
const XDG_TOPLEVEL_EVENT_CONFIGURE: u16 = 0;
const XDG_TOPLEVEL_EVENT_CLOSE: u16 = 1;

/// Errors produced by a per-client Wayland ↔ vsock session bridge.
#[derive(Debug)]
pub enum BridgeError {
    /// Failed to configure non-blocking mode or `poll()` descriptors.
    Io(io::Error),
    /// Guest Wayland wire framing or argument decoding error.
    Wire(WireError),
    /// Host vsock framing or decoding error.
    Vsock(VsockProtoError),
    /// Wayland schema validation error on a client request or host event.
    Schema(SchemaError),
    /// `/dev/ftlproxy-display` or DRM syncobj exporter error.
    Export(ExportError),
    /// Host negotiated an unsupported display wire protocol version.
    ProtocolVersionMismatch {
        /// Version supported by this guest proxy.
        expected: u32,
        /// Version returned by the host proxy.
        got: u32,
    },
    /// Host sent `HelloAck` after the initial handshake already completed.
    UnexpectedHelloAck,
    /// Client referenced an unknown Wayland object ID.
    UnknownObject(u32),
    /// Client attempted a `dma-buf` or `drm_syncobj` operation without an active GPU exporter.
    ExporterUnavailable,
    /// Client passed invalid `wl_shm` pool or buffer geometry.
    InvalidShmGeometry,
    /// Client's `wl_shm` backing file ended before the committed buffer's byte range.
    ShmShortRead {
        /// Bytes required by `stride * height`.
        expected: usize,
        /// Bytes available before EOF.
        got: usize,
    },
    /// Failed to `fstat` an incoming `dma-buf` file descriptor.
    StatDmabuf(io::Error),
    /// Failed to create, populate, or seal a guest `memfd`.
    Memfd(io::Error),
    /// Failed to read bytes from a guest `wl_shm` file descriptor.
    ShmRead(io::Error),
    /// Client attempted to create a synthetic-range Wayland object ID directly.
    ReservedObjectId(u32),
    /// Exhausted synthetic Wayland object ID range.
    SyntheticIdExhausted,
}

impl fmt::Display for BridgeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(_) => f.write_str("bridge socket/poll I/O error"),
            Self::Wire(_) => f.write_str("Wayland wire protocol error"),
            Self::Vsock(_) => f.write_str("display vsock protocol error"),
            Self::Schema(_) => f.write_str("Wayland schema validation failed"),
            Self::Export(_) => f.write_str("display buffer/timeline export failed"),
            Self::ProtocolVersionMismatch { expected, got } => write!(
                f,
                "display protocol version mismatch: expected {expected}, host replied {got}"
            ),
            Self::UnexpectedHelloAck => {
                f.write_str("received unexpected HelloAck after handshake completed")
            }
            Self::UnknownObject(id) => write!(f, "unknown Wayland object ID {id}"),
            Self::ExporterUnavailable => {
                f.write_str("dmabuf/syncobj requested without an active /dev/ftlproxy-display session")
            }
            Self::InvalidShmGeometry => f.write_str("invalid wl_shm pool or buffer dimensions"),
            Self::ShmShortRead { expected, got } => {
                write!(f, "wl_shm backing file truncated ({got}/{expected} bytes)")
            }
            Self::StatDmabuf(_) => f.write_str("cannot fstat incoming dma-buf fd"),
            Self::Memfd(_) => f.write_str("cannot create or seal guest memfd"),
            Self::ShmRead(_) => f.write_str("cannot pread guest wl_shm buffer"),
            Self::ReservedObjectId(id) => {
                write!(f, "guest client attempted to allocate reserved object ID {id:#x}")
            }
            Self::SyntheticIdExhausted => f.write_str("exhausted synthetic XWM Wayland object IDs"),
        }
    }
}

impl Error for BridgeError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err)
            | Self::StatDmabuf(err)
            | Self::Memfd(err)
            | Self::ShmRead(err) => Some(err),
            Self::Wire(err) => Some(err),
            Self::Vsock(err) => Some(err),
            Self::Schema(err) => Some(err),
            Self::Export(err) => Some(err),
            Self::ProtocolVersionMismatch { .. }
            | Self::UnexpectedHelloAck
            | Self::UnknownObject(_)
            | Self::ExporterUnavailable
            | Self::InvalidShmGeometry
            | Self::ShmShortRead { .. }
            | Self::ReservedObjectId(_)
            | Self::SyntheticIdExhausted => None,
        }
    }
}

#[derive(Debug, Default)]
struct DmabufParamsState {
    exported_by_inode: HashMap<(u64, u64), DisplayToken>,
    tokens: Vec<DisplayToken>,
    awaiting_created: bool,
}

#[derive(Debug)]
struct SyncobjTimelineState {
    token: DisplayToken,
    drm_handle: u32,
}

#[derive(Debug)]
struct ShmPoolState {
    fd: Arc<OwnedFd>,
    size: i32,
}

#[derive(Debug)]
struct ShmBufferState {
    pool_id: u32,
    backing_fd: Arc<OwnedFd>,
    offset: u32,
    byte_len: usize,
}

#[derive(Debug, Default)]
struct SurfaceState {
    buffer: Option<u32>,
    acquire: Option<(DisplayToken, u64)>,
    release: Option<(DisplayToken, u64)>,
}

#[derive(Debug)]
struct SyntheticWindow {
    xdg_surface_id: u32,
    xdg_toplevel_id: u32,
}

#[derive(Debug)]
struct PendingAttach {
    x11_window: u32,
    wl_surface_id: u32,
    title: String,
    app_id: String,
}

#[derive(Debug)]
struct XwmState {
    channel: XwmChannel,
    xdg_wm_base_bound: bool,
    subcompositor_bound: bool,
    next_synthetic_id: u32,
    by_x11_window: HashMap<u32, SyntheticWindow>,
    toplevel_to_x11: HashMap<u32, u32>,
    pending_attaches: Vec<PendingAttach>,
}

impl XwmState {
    fn new(channel: XwmChannel) -> Self {
        Self {
            channel,
            xdg_wm_base_bound: false,
            subcompositor_bound: false,
            next_synthetic_id: SYNTHETIC_DYNAMIC_START,
            by_x11_window: HashMap::new(),
            toplevel_to_x11: HashMap::new(),
            pending_attaches: Vec::new(),
        }
    }

    fn alloc_id(&mut self) -> Result<u32, BridgeError> {
        let id = self.next_synthetic_id;
        if id > SYNTHETIC_ID_LIMIT {
            return Err(BridgeError::SyntheticIdExhausted);
        }
        self.next_synthetic_id += 1;
        Ok(id)
    }
}

/// Per-client Wayland ↔ vsock session bridge.
pub struct Bridge {
    client_wl: OwnedFd,
    host_stream: OwnedFd,
    exporter: Option<Box<dyn DisplayExporter>>,
    xwm: Option<XwmState>,
    client_reader: WireReader,
    client_writer: WireWriter,
    host_reader: FrameReader,
    host_writer: FrameWriter,
    objects: HashMap<u32, Interface>,
    dmabuf_params: HashMap<u32, DmabufParamsState>,
    dmabuf_buffers: HashMap<u32, Vec<DisplayToken>>,
    syncobj_timelines: HashMap<u32, SyncobjTimelineState>,
    syncobj_surfaces: HashMap<u32, u32>,
    shm_pools: HashMap<u32, ShmPoolState>,
    shm_buffers: HashMap<u32, ShmBufferState>,
    surfaces: HashMap<u32, SurfaceState>,
    rejected: bool,
}

impl Bridge {
    /// Constructs a new bridge over an accepted guest Wayland client fd and a dialed host stream.
    ///
    /// Both file descriptors are switched to `O_NONBLOCK` immediately.
    ///
    /// # Errors
    ///
    /// Fails if setting `O_NONBLOCK` on either socket fails.
    pub fn new(
        client_wl: OwnedFd,
        host_stream: OwnedFd,
        exporter: Option<Box<dyn DisplayExporter>>,
        xwm_bridge: Option<XwmChannel>,
    ) -> Result<Self, BridgeError> {
        set_nonblocking(client_wl.as_fd()).map_err(BridgeError::Io)?;
        set_nonblocking(host_stream.as_fd()).map_err(BridgeError::Io)?;

        let mut objects = HashMap::new();
        let prev = objects.insert(WL_DISPLAY_ID, Interface::WlDisplay);
        debug_assert!(prev.is_none());

        Ok(Self {
            client_wl,
            host_stream,
            exporter,
            xwm: xwm_bridge.map(XwmState::new),
            client_reader: WireReader::new(),
            client_writer: WireWriter::new(),
            host_reader: FrameReader::new(),
            host_writer: FrameWriter::new(),
            objects,
            dmabuf_params: HashMap::new(),
            dmabuf_buffers: HashMap::new(),
            syncobj_timelines: HashMap::new(),
            syncobj_surfaces: HashMap::new(),
            shm_pools: HashMap::new(),
            shm_buffers: HashMap::new(),
            surfaces: HashMap::new(),
            rejected: false,
        })
    }

    /// Runs the protocol handshake and main non-blocking `poll()` proxy loop until either peer
    /// closes cleanly or the host rejects the session.
    ///
    /// # Errors
    ///
    /// Fails on protocol violations, export failures, or socket I/O errors.
    pub fn run(&mut self) -> Result<(), BridgeError> {
        if !self.perform_handshake()? {
            return Ok(());
        }

        loop {
            self.flush_both()?;
            if self.should_stop() {
                return Ok(());
            }

            let mut client_flags = PollFlags::empty();
            if !self.client_reader.is_eof() {
                client_flags |= PollFlags::IN;
            }
            if self.client_writer.has_pending() {
                client_flags |= PollFlags::OUT;
            }

            let mut host_flags = PollFlags::empty();
            if !self.host_reader.is_eof() {
                host_flags |= PollFlags::IN;
            }
            if self.host_writer.has_pending() {
                host_flags |= PollFlags::OUT;
            }

            let (client_revents, host_revents, xwm_revents) = self.poll_once(client_flags, host_flags)?;

            if client_revents.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR) {
                match self
                    .client_reader
                    .read_from(self.client_wl.as_fd())
                    .map_err(BridgeError::Wire)?
                {
                    ReadStatus::Progress(_) | ReadStatus::WouldBlock | ReadStatus::Eof => {}
                }
                self.drain_client_messages()?;
            }

            if host_revents.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR) {
                match self
                    .host_reader
                    .read_from(self.host_stream.as_fd())
                    .map_err(BridgeError::Vsock)?
                {
                    ReadStatus::Progress(_) | ReadStatus::WouldBlock | ReadStatus::Eof => {}
                }
                self.drain_host_messages()?;
            }

            if xwm_revents.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR) {
                self.drain_xwm_commands()?;
            }

            if client_revents.contains(PollFlags::OUT) || self.client_writer.has_pending() {
                let status = self
                    .client_writer
                    .flush(self.client_wl.as_fd())
                    .map_err(BridgeError::Wire)?;
                if matches!(status, FlushStatus::Drained | FlushStatus::WouldBlock) {}
            }

            if host_revents.contains(PollFlags::OUT) || self.host_writer.has_pending() {
                let status = self
                    .host_writer
                    .flush(self.host_stream.as_fd())
                    .map_err(BridgeError::Vsock)?;
                if matches!(status, FlushStatus::Drained | FlushStatus::WouldBlock) {}
            }

            if self.should_stop() {
                return Ok(());
            }
        }
    }

    fn should_stop(&self) -> bool {
        self.rejected
            || (self.client_reader.is_eof() && !self.host_writer.has_pending())
            || (self.host_reader.is_eof() && !self.client_writer.has_pending())
    }

    fn poll_once(
        &self,
        client_flags: PollFlags,
        host_flags: PollFlags,
    ) -> Result<(PollFlags, PollFlags, PollFlags), BridgeError> {
        loop {
            if let Some(xwm) = &self.xwm {
                let wake_fd = xwm.channel.rx.wakeup_fd();
                let mut fds = [
                    PollFd::new(&self.client_wl, client_flags),
                    PollFd::new(&self.host_stream, host_flags),
                    PollFd::new(&wake_fd, PollFlags::IN),
                ];
                match poll(&mut fds, None) {
                    Ok(_) => return Ok((fds[0].revents(), fds[1].revents(), fds[2].revents())),
                    Err(Errno::INTR) => {}
                    Err(err) => return Err(BridgeError::Io(err.into())),
                }
            } else {
                let mut fds = [
                    PollFd::new(&self.client_wl, client_flags),
                    PollFd::new(&self.host_stream, host_flags),
                ];
                match poll(&mut fds, None) {
                    Ok(_) => return Ok((fds[0].revents(), fds[1].revents(), PollFlags::empty())),
                    Err(Errno::INTR) => {}
                    Err(err) => return Err(BridgeError::Io(err.into())),
                }
            }
        }
    }

    fn flush_both(&mut self) -> Result<(), BridgeError> {
        if self.host_writer.has_pending() {
            let status = self
                .host_writer
                .flush(self.host_stream.as_fd())
                .map_err(BridgeError::Vsock)?;
            if matches!(status, FlushStatus::Drained | FlushStatus::WouldBlock) {}
        }
        if self.client_writer.has_pending() {
            let status = self
                .client_writer
                .flush(self.client_wl.as_fd())
                .map_err(BridgeError::Wire)?;
            if matches!(status, FlushStatus::Drained | FlushStatus::WouldBlock) {}
        }
        Ok(())
    }

    /// Sends `GuestToHost::Hello` and waits for `HostToGuest::HelloAck` or `Rejected`.
    /// Returns `Ok(true)` if the session is established, `Ok(false)` on clean rejection/EOF.
    fn perform_handshake(&mut self) -> Result<bool, BridgeError> {
        self.host_writer
            .enqueue(&GuestToHost::Hello {
                protocol_version: PROTOCOL_VERSION,
            })
            .map_err(BridgeError::Vsock)?;

        loop {
            if self.host_writer.has_pending() {
                let status = self
                    .host_writer
                    .flush(self.host_stream.as_fd())
                    .map_err(BridgeError::Vsock)?;
                if matches!(status, FlushStatus::Drained | FlushStatus::WouldBlock) {}
            }

            if let Some(msg) = self
                .host_reader
                .next_message::<HostToGuest>()
                .map_err(BridgeError::Vsock)?
            {
                match msg {
                    HostToGuest::HelloAck { protocol_version } => {
                        if protocol_version != PROTOCOL_VERSION {
                            return Err(BridgeError::ProtocolVersionMismatch {
                                expected: PROTOCOL_VERSION,
                                got: protocol_version,
                            });
                        }
                        return Ok(true);
                    }
                    HostToGuest::Rejected { reason } => {
                        vm_log::log!("display session rejected by host: {reason}");
                        self.rejected = true;
                        return Ok(false);
                    }
                    HostToGuest::WlMessage { .. }
                    | HostToGuest::KeyboardKeymap { .. }
                    | HostToGuest::DmabufFeedbackFormatTable { .. } => {
                        return Err(BridgeError::ProtocolVersionMismatch {
                            expected: PROTOCOL_VERSION,
                            got: 0,
                        });
                    }
                }
            }

            if self.host_reader.is_eof() {
                return Ok(false);
            }

            let mut host_flags = PollFlags::IN;
            if self.host_writer.has_pending() {
                host_flags |= PollFlags::OUT;
            }
            let mut fds = [PollFd::new(&self.host_stream, host_flags)];
            match poll(&mut fds, None) {
                Ok(_) => {}
                Err(Errno::INTR) => continue,
                Err(err) => return Err(BridgeError::Io(err.into())),
            }

            if fds[0]
                .revents()
                .intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR)
            {
                let status = self
                    .host_reader
                    .read_from(self.host_stream.as_fd())
                    .map_err(BridgeError::Vsock)?;
                if matches!(
                    status,
                    ReadStatus::Progress(_) | ReadStatus::WouldBlock | ReadStatus::Eof
                ) {}
            }
        }
    }

    fn drain_client_messages(&mut self) -> Result<(), BridgeError> {
        loop {
            let Some(header) = self
                .client_reader
                .peek_header()
                .map_err(BridgeError::Wire)?
            else {
                return Ok(());
            };
            let interface = self
                .objects
                .get(&header.object_id)
                .copied()
                .ok_or(BridgeError::UnknownObject(header.object_id))?;
            let msg_spec = schema::spec(interface, Direction::Request, header.opcode).ok_or(
                BridgeError::Schema(SchemaError::UnknownOpcode {
                    interface,
                    direction: Direction::Request,
                    opcode: header.opcode,
                }),
            )?;

            let Some(msg) = self
                .client_reader
                .pop_message(msg_spec.expected_fds())
                .map_err(BridgeError::Wire)?
            else {
                return Ok(());
            };

            self.handle_client_request(interface, msg)?;
        }
    }

    fn handle_client_request(
        &mut self,
        interface: Interface,
        msg: WireMessage,
    ) -> Result<(), BridgeError> {
        let inspected = inspect_message(interface, Direction::Request, msg.opcode, &msg.payload)
            .map_err(BridgeError::Schema)?;

        for &(new_id, new_iface) in &inspected.new_objects {
            if self.xwm.is_some() && new_id >= SYNTHETIC_ID_BASE {
                return Err(BridgeError::ReservedObjectId(new_id));
            }
            let prev = self.objects.insert(new_id, new_iface);
            if let Some(old_iface) = prev {
                vm_log::log!(
                    "guest reused Wayland object ID {new_id} (was {old_iface}, now {new_iface})"
                );
            }
        }

        match interface {
            Interface::ZwpLinuxBufferParamsV1 => self.handle_dmabuf_params_request(msg),
            Interface::WlBuffer if msg.opcode == WL_BUFFER_REQ_DESTROY => {
                if let Some(tokens) = self.dmabuf_buffers.remove(&msg.object_id) {
                    self.release_buffer_tokens(&tokens)?;
                }
                let removed_shm = self.shm_buffers.remove(&msg.object_id);
                drop(removed_shm);
                self.enqueue_wl_to_host(msg.object_id, msg.opcode, msg.payload)
            }
            Interface::WpLinuxDrmSyncobjManagerV1
            | Interface::WpLinuxDrmSyncobjTimelineV1
            | Interface::WpLinuxDrmSyncobjSurfaceV1 => {
                self.handle_syncobj_request(interface, msg)
            }
            Interface::WlShm | Interface::WlShmPool => self.handle_shm_request(interface, msg),
            Interface::WlSurface => self.handle_surface_request(msg),
            _ => self.enqueue_wl_to_host(msg.object_id, msg.opcode, msg.payload),
        }
    }

    fn handle_dmabuf_params_request(&mut self, msg: WireMessage) -> Result<(), BridgeError> {
        match msg.opcode {
            DMABUF_PARAMS_REQ_ADD => self.handle_dmabuf_add(msg),
            DMABUF_PARAMS_REQ_CREATE => {
                let entry = self.dmabuf_params.entry(msg.object_id).or_default();
                entry.awaiting_created = true;
                self.enqueue_wl_to_host(msg.object_id, msg.opcode, msg.payload)
            }
            DMABUF_PARAMS_REQ_CREATE_IMMED => {
                let mut ar = ArgReader::new(&msg.payload);
                let buffer_id = ar.read_u32().map_err(BridgeError::Wire)?;
                if let Some(params) = self.dmabuf_params.remove(&msg.object_id) {
                    if !params.tokens.is_empty() {
                        if let Some(old_tokens) =
                            self.dmabuf_buffers.insert(buffer_id, params.tokens)
                        {
                            self.release_buffer_tokens(&old_tokens)?;
                        }
                    }
                }
                self.enqueue_wl_to_host(msg.object_id, msg.opcode, msg.payload)
            }
            DMABUF_PARAMS_REQ_DESTROY => {
                if let Some(params) = self.dmabuf_params.remove(&msg.object_id) {
                    self.release_buffer_tokens(&params.tokens)?;
                }
                self.enqueue_wl_to_host(msg.object_id, msg.opcode, msg.payload)
            }
            _ => self.enqueue_wl_to_host(msg.object_id, msg.opcode, msg.payload),
        }
    }

    fn handle_syncobj_request(
        &mut self,
        interface: Interface,
        msg: WireMessage,
    ) -> Result<(), BridgeError> {
        match (interface, msg.opcode) {
            (Interface::WpLinuxDrmSyncobjManagerV1, SYNCOBJ_MANAGER_REQ_GET_SURFACE) => {
                let mut ar = ArgReader::new(&msg.payload);
                let syncobj_surface_id = ar.read_u32().map_err(BridgeError::Wire)?;
                let wl_surface_id = ar.read_u32().map_err(BridgeError::Wire)?;
                if let Some(old_surface) = self
                    .syncobj_surfaces
                    .insert(syncobj_surface_id, wl_surface_id)
                {
                    vm_log::log!(
                        "syncobj surface {syncobj_surface_id} reassigned from {old_surface} to {wl_surface_id}"
                    );
                }
                self.enqueue_wl_to_host(msg.object_id, msg.opcode, msg.payload)
            }
            (Interface::WpLinuxDrmSyncobjManagerV1, SYNCOBJ_MANAGER_REQ_IMPORT_TIMELINE) => {
                self.handle_syncobj_import_timeline(msg)
            }
            (Interface::WpLinuxDrmSyncobjTimelineV1, SYNCOBJ_TIMELINE_REQ_DESTROY) => {
                if let Some(tl) = self.syncobj_timelines.remove(&msg.object_id) {
                    let exporter = self
                        .exporter
                        .as_mut()
                        .ok_or(BridgeError::ExporterUnavailable)?;
                    exporter
                        .release_timeline(tl.token, tl.drm_handle)
                        .map_err(BridgeError::Export)?;
                }
                self.enqueue_wl_to_host(msg.object_id, msg.opcode, msg.payload)
            }
            (Interface::WpLinuxDrmSyncobjSurfaceV1, SYNCOBJ_SURFACE_REQ_DESTROY) => {
                if self.syncobj_surfaces.remove(&msg.object_id).is_none() {
                    vm_log::log!("destroyed untracked syncobj surface {}", msg.object_id);
                }
                self.enqueue_wl_to_host(msg.object_id, msg.opcode, msg.payload)
            }
            (Interface::WpLinuxDrmSyncobjSurfaceV1, SYNCOBJ_SURFACE_REQ_SET_ACQUIRE_POINT) => {
                self.record_syncobj_point(msg.object_id, &msg.payload, true)?;
                self.enqueue_wl_to_host(msg.object_id, msg.opcode, msg.payload)
            }
            (Interface::WpLinuxDrmSyncobjSurfaceV1, SYNCOBJ_SURFACE_REQ_SET_RELEASE_POINT) => {
                self.record_syncobj_point(msg.object_id, &msg.payload, false)?;
                self.enqueue_wl_to_host(msg.object_id, msg.opcode, msg.payload)
            }
            _ => self.enqueue_wl_to_host(msg.object_id, msg.opcode, msg.payload),
        }
    }

    fn handle_shm_request(
        &mut self,
        interface: Interface,
        msg: WireMessage,
    ) -> Result<(), BridgeError> {
        match (interface, msg.opcode) {
            (Interface::WlShm, WL_SHM_REQ_CREATE_POOL) => self.handle_shm_create_pool(msg),
            (Interface::WlShmPool, WL_SHM_POOL_REQ_RESIZE) => {
                let mut ar = ArgReader::new(&msg.payload);
                let new_size = ar.read_i32().map_err(BridgeError::Wire)?;
                if new_size <= 0 {
                    return Err(BridgeError::InvalidShmGeometry);
                }
                if let Some(pool) = self.shm_pools.get_mut(&msg.object_id) {
                    pool.size = new_size;
                }
                self.enqueue_wl_to_host(msg.object_id, msg.opcode, msg.payload)
            }
            (Interface::WlShmPool, WL_SHM_POOL_REQ_CREATE_BUFFER) => {
                self.handle_shm_create_buffer(&msg)?;
                self.enqueue_wl_to_host(msg.object_id, msg.opcode, msg.payload)
            }
            (Interface::WlShmPool, WL_SHM_POOL_REQ_DESTROY) => {
                // Active ShmBuffer entries hold their own Arc<OwnedFd>, so commits
                // after wl_shm_pool.destroy continue to work cleanly.
                let removed = self.shm_pools.remove(&msg.object_id);
                drop(removed);
                self.enqueue_wl_to_host(msg.object_id, msg.opcode, msg.payload)
            }
            _ => self.enqueue_wl_to_host(msg.object_id, msg.opcode, msg.payload),
        }
    }

    fn handle_surface_request(&mut self, msg: WireMessage) -> Result<(), BridgeError> {
        match msg.opcode {
            WL_SURFACE_REQ_ATTACH => {
                let mut ar = ArgReader::new(&msg.payload);
                let buffer_id = ar.read_u32().map_err(BridgeError::Wire)?;
                let surface = self.surfaces.entry(msg.object_id).or_default();
                surface.buffer = (buffer_id != 0).then_some(buffer_id);
                self.enqueue_wl_to_host(msg.object_id, msg.opcode, msg.payload)
            }
            WL_SURFACE_REQ_COMMIT => {
                self.handle_surface_commit(msg.object_id)?;
                self.enqueue_wl_to_host(msg.object_id, msg.opcode, msg.payload)
            }
            WL_SURFACE_REQ_DESTROY => {
                if self.surfaces.remove(&msg.object_id).is_none() {
                    debug_assert!(!self.surfaces.contains_key(&msg.object_id));
                }
                self.enqueue_wl_to_host(msg.object_id, msg.opcode, msg.payload)
            }
            _ => self.enqueue_wl_to_host(msg.object_id, msg.opcode, msg.payload),
        }
    }

    fn handle_dmabuf_add(&mut self, msg: WireMessage) -> Result<(), BridgeError> {
        let mut ar = ArgReader::new(&msg.payload);
        let plane_idx = ar.read_u32().map_err(BridgeError::Wire)?;
        let offset = ar.read_u32().map_err(BridgeError::Wire)?;
        let stride = ar.read_u32().map_err(BridgeError::Wire)?;
        let modifier_hi = ar.read_u32().map_err(BridgeError::Wire)?;
        let modifier_lo = ar.read_u32().map_err(BridgeError::Wire)?;
        ar.finish().map_err(BridgeError::Wire)?;

        let dmabuf_fd = msg
            .fds
            .into_iter()
            .next()
            .ok_or(BridgeError::Wire(WireError::MissingFd {
                expected: 1,
                available: 0,
            }))?;

        let st = fstat(dmabuf_fd.as_fd())
            .map_err(|err| BridgeError::StatDmabuf(err.into()))?;
        let file_key = (st.st_dev, st.st_ino);

        let existing_token = self
            .dmabuf_params
            .get(&msg.object_id)
            .and_then(|params| params.exported_by_inode.get(&file_key).copied());

        let token = if let Some(tok) = existing_token {
            tok
        } else {
            let exporter = self
                .exporter
                .as_mut()
                .ok_or(BridgeError::ExporterUnavailable)?;
            let (tok, exported_size) = exporter
                .export_dmabuf(dmabuf_fd.as_fd())
                .map_err(BridgeError::Export)?;
            if exported_size == 0 {
                vm_log::log!("exported dma-buf on params {} reported 0 bytes", msg.object_id);
            }
            let params = self.dmabuf_params.entry(msg.object_id).or_default();
            let prev = params.exported_by_inode.insert(file_key, tok);
            debug_assert!(prev.is_none());
            params.tokens.push(tok);
            tok
        };

        self.host_writer
            .enqueue(&GuestToHost::DmabufAdd {
                params_id: msg.object_id,
                token,
                plane_idx,
                offset,
                stride,
                modifier_hi,
                modifier_lo,
            })
            .map_err(BridgeError::Vsock)
    }

    fn handle_syncobj_import_timeline(&mut self, msg: WireMessage) -> Result<(), BridgeError> {
        let mut ar = ArgReader::new(&msg.payload);
        let timeline_id = ar.read_u32().map_err(BridgeError::Wire)?;
        ar.finish().map_err(BridgeError::Wire)?;

        let syncobj_fd = msg
            .fds
            .into_iter()
            .next()
            .ok_or(BridgeError::Wire(WireError::MissingFd {
                expected: 1,
                available: 0,
            }))?;

        let exporter = self
            .exporter
            .as_mut()
            .ok_or(BridgeError::ExporterUnavailable)?;
        let (token, drm_handle) = exporter
            .export_timeline_fd(syncobj_fd.as_fd())
            .map_err(BridgeError::Export)?;

        if let Some(old) = self
            .syncobj_timelines
            .insert(timeline_id, SyncobjTimelineState { token, drm_handle })
        {
            exporter
                .release_timeline(old.token, old.drm_handle)
                .map_err(BridgeError::Export)?;
        }

        self.host_writer
            .enqueue(&GuestToHost::SyncobjImportTimeline {
                manager_id: msg.object_id,
                timeline_id,
                token,
            })
            .map_err(BridgeError::Vsock)
    }

    fn record_syncobj_point(
        &mut self,
        syncobj_surface_id: u32,
        payload: &[u8],
        is_acquire: bool,
    ) -> Result<(), BridgeError> {
        let mut ar = ArgReader::new(payload);
        let timeline_id = ar.read_u32().map_err(BridgeError::Wire)?;
        let point_hi = ar.read_u32().map_err(BridgeError::Wire)?;
        let point_lo = ar.read_u32().map_err(BridgeError::Wire)?;
        ar.finish().map_err(BridgeError::Wire)?;

        let Some(&wl_surface_id) = self.syncobj_surfaces.get(&syncobj_surface_id) else {
            return Err(BridgeError::UnknownObject(syncobj_surface_id));
        };
        let Some(timeline) = self.syncobj_timelines.get(&timeline_id) else {
            return Err(BridgeError::UnknownObject(timeline_id));
        };
        let point = (u64::from(point_hi) << 32) | u64::from(point_lo);
        let surface = self.surfaces.entry(wl_surface_id).or_default();
        if is_acquire {
            surface.acquire = Some((timeline.token, point));
        } else {
            surface.release = Some((timeline.token, point));
        }
        Ok(())
    }

    fn handle_shm_create_pool(&mut self, msg: WireMessage) -> Result<(), BridgeError> {
        let mut ar = ArgReader::new(&msg.payload);
        let pool_id = ar.read_u32().map_err(BridgeError::Wire)?;
        let size = ar.read_i32().map_err(BridgeError::Wire)?;
        ar.finish().map_err(BridgeError::Wire)?;
        if size <= 0 {
            return Err(BridgeError::InvalidShmGeometry);
        }

        let fd = msg
            .fds
            .into_iter()
            .next()
            .ok_or(BridgeError::Wire(WireError::MissingFd {
                expected: 1,
                available: 0,
            }))?;

        let prev = self.shm_pools.insert(
            pool_id,
            ShmPoolState {
                fd: Arc::new(fd),
                size,
            },
        );
        drop(prev);

        self.host_writer
            .enqueue(&GuestToHost::ShmCreatePool {
                shm_id: msg.object_id,
                pool_id,
                size,
            })
            .map_err(BridgeError::Vsock)
    }

    fn handle_shm_create_buffer(&mut self, msg: &WireMessage) -> Result<(), BridgeError> {
        let mut ar = ArgReader::new(&msg.payload);
        let buffer_id = ar.read_u32().map_err(BridgeError::Wire)?;
        let offset = ar.read_i32().map_err(BridgeError::Wire)?;
        let width = ar.read_i32().map_err(BridgeError::Wire)?;
        let height = ar.read_i32().map_err(BridgeError::Wire)?;
        let stride = ar.read_i32().map_err(BridgeError::Wire)?;
        ar.skip_word().map_err(BridgeError::Wire)?;
        ar.finish().map_err(BridgeError::Wire)?;

        if offset < 0 || width <= 0 || height <= 0 || stride <= 0 {
            return Err(BridgeError::InvalidShmGeometry);
        }
        let offset_u32 = u32::try_from(offset).map_err(|_| BridgeError::InvalidShmGeometry)?;
        let stride_usize = usize::try_from(stride).map_err(|_| BridgeError::InvalidShmGeometry)?;
        let height_usize = usize::try_from(height).map_err(|_| BridgeError::InvalidShmGeometry)?;
        let byte_len = stride_usize
            .checked_mul(height_usize)
            .ok_or(BridgeError::InvalidShmGeometry)?;

        let Some(pool) = self.shm_pools.get(&msg.object_id) else {
            return Err(BridgeError::UnknownObject(msg.object_id));
        };
        let pool_size = usize::try_from(pool.size).map_err(|_| BridgeError::InvalidShmGeometry)?;
        let end_offset = usize::try_from(offset_u32)
            .ok()
            .and_then(|off| off.checked_add(byte_len))
            .ok_or(BridgeError::InvalidShmGeometry)?;
        if end_offset > pool_size {
            return Err(BridgeError::InvalidShmGeometry);
        }

        let prev = self.shm_buffers.insert(
            buffer_id,
            ShmBufferState {
                pool_id: msg.object_id,
                backing_fd: Arc::clone(&pool.fd),
                offset: offset_u32,
                byte_len,
            },
        );
        drop(prev);
        Ok(())
    }

    fn handle_surface_commit(&mut self, surface_id: u32) -> Result<(), BridgeError> {
        let Some(surface) = self.surfaces.get_mut(&surface_id) else {
            return Ok(());
        };
        let pending_buffer = surface.buffer.take();
        let pending_acquire = surface.acquire.take();
        let pending_release = surface.release.take();

        if let Some(buffer_id) = pending_buffer {
            if let Some(tokens) = self.dmabuf_buffers.get(&buffer_id).cloned() {
                let exporter = self
                    .exporter
                    .as_mut()
                    .ok_or(BridgeError::ExporterUnavailable)?;
                let mut synced = HashSet::with_capacity(tokens.len());
                for token in tokens {
                    if synced.insert(token) {
                        exporter.sync_buffer(token).map_err(BridgeError::Export)?;
                    }
                }
            } else if let Some(shm) = self.shm_buffers.get(&buffer_id) {
                let pool_id = shm.pool_id;
                let base_offset = shm.offset;
                let total_len = shm.byte_len;
                let backing_fd = Arc::clone(&shm.backing_fd);

                let mut written = 0usize;
                while written < total_len {
                    let chunk_len = (total_len - written).min(MAX_SHM_WRITE_CHUNK);
                    let chunk_offset = base_offset
                        .checked_add(
                            u32::try_from(written).map_err(|_| BridgeError::InvalidShmGeometry)?,
                        )
                        .ok_or(BridgeError::InvalidShmGeometry)?;
                    let bytes =
                        pread_exact(backing_fd.as_fd(), u64::from(chunk_offset), chunk_len)?;
                    self.host_writer
                        .enqueue(&GuestToHost::ShmPoolWrite {
                            pool_id,
                            offset: chunk_offset,
                            bytes,
                        })
                        .map_err(BridgeError::Vsock)?;
                    written += chunk_len;
                }
            }
        }

        if let Some((token, point)) = pending_acquire {
            let exporter = self
                .exporter
                .as_mut()
                .ok_or(BridgeError::ExporterUnavailable)?;
            exporter
                .signal_acquire(token, point)
                .map_err(BridgeError::Export)?;
        }

        if let Some((token, point)) = pending_release {
            let exporter = self
                .exporter
                .as_mut()
                .ok_or(BridgeError::ExporterUnavailable)?;
            exporter
                .wait_release(token, point)
                .map_err(BridgeError::Export)?;
        }

        Ok(())
    }

    fn release_buffer_tokens(&mut self, tokens: &[DisplayToken]) -> Result<(), BridgeError> {
        if tokens.is_empty() {
            return Ok(());
        }
        let exporter = self
            .exporter
            .as_mut()
            .ok_or(BridgeError::ExporterUnavailable)?;
        let mut released = HashSet::with_capacity(tokens.len());
        for &token in tokens {
            if released.insert(token) {
                exporter
                    .release_buffer(token)
                    .map_err(BridgeError::Export)?;
            }
        }
        Ok(())
    }

    fn enqueue_wl_to_host(
        &mut self,
        object_id: u32,
        opcode: u16,
        payload: Vec<u8>,
    ) -> Result<(), BridgeError> {
        self.host_writer
            .enqueue(&GuestToHost::WlMessage {
                object_id,
                opcode,
                payload,
            })
            .map_err(BridgeError::Vsock)
    }

    fn drain_host_messages(&mut self) -> Result<(), BridgeError> {
        while let Some(msg) = self
            .host_reader
            .next_message::<HostToGuest>()
            .map_err(BridgeError::Vsock)?
        {
            self.handle_host_message(msg)?;
            if self.rejected {
                return Ok(());
            }
        }
        Ok(())
    }

    fn handle_host_message(&mut self, msg: HostToGuest) -> Result<(), BridgeError> {
        match msg {
            HostToGuest::HelloAck { .. } => Err(BridgeError::UnexpectedHelloAck),
            HostToGuest::Rejected { reason } => {
                vm_log::log!("display session rejected by host: {reason}");
                self.rejected = true;
                Ok(())
            }
            HostToGuest::KeyboardKeymap {
                keyboard_id,
                format,
                size,
                bytes,
            } => {
                let memfd = create_sealed_memfd(c"ivm-keymap", &bytes)?;
                let mut aw = ArgWriter::new();
                aw.write_u32(format);
                aw.write_u32(size);
                self.client_writer
                    .enqueue(WireMessage {
                        object_id: keyboard_id,
                        opcode: WL_KEYBOARD_EVENT_KEYMAP,
                        payload: aw.into_bytes(),
                        fds: vec![memfd],
                    })
                    .map_err(BridgeError::Wire)
            }
            HostToGuest::DmabufFeedbackFormatTable {
                feedback_id,
                size,
                bytes,
            } => {
                let memfd = create_sealed_memfd(c"ivm-dmabuf-fmt", &bytes)?;
                let mut aw = ArgWriter::new();
                aw.write_u32(size);
                self.client_writer
                    .enqueue(WireMessage {
                        object_id: feedback_id,
                        opcode: DMABUF_FEEDBACK_EVENT_FORMAT_TABLE,
                        payload: aw.into_bytes(),
                        fds: vec![memfd],
                    })
                    .map_err(BridgeError::Wire)
            }
            HostToGuest::WlMessage {
                object_id,
                opcode,
                payload,
            } => self.handle_host_wl_message(object_id, opcode, payload),
        }
    }

    fn handle_host_wl_message(
        &mut self,
        object_id: u32,
        opcode: u16,
        mut payload: Vec<u8>,
    ) -> Result<(), BridgeError> {
        if self.xwm.is_some() && object_id >= SYNTHETIC_ID_BASE {
            return self.handle_synthetic_event(object_id, opcode, &payload);
        }

        let maybe_iface = self.objects.get(&object_id).copied();
        if let Some(interface) = maybe_iface {
            let inspected = inspect_message(interface, Direction::Event, opcode, &payload)
                .map_err(BridgeError::Schema)?;
            for &(new_id, new_iface) in &inspected.new_objects {
                if let Some(old_iface) = self.objects.insert(new_id, new_iface) {
                    vm_log::log!(
                        "host event reused Wayland object ID {new_id} (was {old_iface}, now {new_iface})"
                    );
                }
            }

            match (interface, opcode) {
                (Interface::WlDisplay, WL_DISPLAY_EVENT_DELETE_ID) => {
                    let mut ar = ArgReader::new(&payload);
                    let deleted_id = ar.read_u32().map_err(BridgeError::Wire)?;
                    let removed = self.objects.remove(&deleted_id);
                    if self.xwm.is_some() && deleted_id >= SYNTHETIC_ID_BASE {
                        // Never expose synthetic XWM object deletions to Xwayland.
                        debug_assert!(removed.is_some() || !self.objects.contains_key(&deleted_id));
                        return Ok(());
                    }
                    if removed.is_none() {
                        vm_log::log!("wl_display.delete_id for untracked object {deleted_id}");
                    }
                }
                (Interface::WlRegistry, WL_REGISTRY_EVENT_GLOBAL) => {
                    if self.xwm.is_some() {
                        self.intercept_xwm_registry_global(object_id, &payload)?;
                    }
                }
                (Interface::ZwpLinuxBufferParamsV1, DMABUF_PARAMS_EVENT_CREATED) => {
                    let mut ar = ArgReader::new(&payload);
                    let buffer_id = ar.read_u32().map_err(BridgeError::Wire)?;
                    if let Some(params) = self.dmabuf_params.remove(&object_id) {
                        if !params.tokens.is_empty() {
                            if let Some(old) = self.dmabuf_buffers.insert(buffer_id, params.tokens)
                            {
                                self.release_buffer_tokens(&old)?;
                            }
                        }
                    }
                }
                (Interface::ZwpLinuxBufferParamsV1, DMABUF_PARAMS_EVENT_FAILED) => {
                    if let Some(params) = self.dmabuf_params.remove(&object_id) {
                        self.release_buffer_tokens(&params.tokens)?;
                    }
                }
                (
                    Interface::ZwpLinuxDmabufFeedbackV1,
                    DMABUF_FEEDBACK_EVENT_MAIN_DEVICE
                    | DMABUF_FEEDBACK_EVENT_TRANCHE_TARGET_DEVICE,
                ) => {
                    if let Some(rdev) = self
                        .exporter
                        .as_ref()
                        .and_then(|exp| exp.render_node_rdev())
                    {
                        let mut aw = ArgWriter::new();
                        aw.write_array(&rdev.to_ne_bytes())
                            .map_err(BridgeError::Wire)?;
                        payload = aw.into_bytes();
                    }
                }
                _ => {}
            }
        }

        self.client_writer
            .enqueue(WireMessage {
                object_id,
                opcode,
                payload,
                fds: Vec::new(),
            })
            .map_err(BridgeError::Wire)
    }

    fn intercept_xwm_registry_global(
        &mut self,
        registry_id: u32,
        payload: &[u8],
    ) -> Result<(), BridgeError> {
        let mut ar = ArgReader::new(payload);
        let name = ar.read_u32().map_err(BridgeError::Wire)?;
        let iface_name = ar.read_string().map_err(BridgeError::Wire)?;
        let version = ar.read_u32().map_err(BridgeError::Wire)?;
        ar.finish().map_err(BridgeError::Wire)?;

        let mut bound_xdg_now = false;
        if let Some(xwm) = self.xwm.as_mut() {
            if iface_name == "xdg_wm_base" && !xwm.xdg_wm_base_bound {
                let bind_version = version.clamp(1, 7);
                let mut aw = ArgWriter::new();
                aw.write_u32(name);
                aw.write_new_id_untyped("xdg_wm_base", bind_version, SYNTHETIC_XDG_WM_BASE_ID)
                    .map_err(BridgeError::Wire)?;
                self.host_writer
                    .enqueue(&GuestToHost::WlMessage {
                        object_id: registry_id,
                        opcode: WL_REGISTRY_REQ_BIND,
                        payload: aw.into_bytes(),
                    })
                    .map_err(BridgeError::Vsock)?;
                let prev = self
                    .objects
                    .insert(SYNTHETIC_XDG_WM_BASE_ID, Interface::XdgWmBase);
                debug_assert!(prev.is_none());
                xwm.xdg_wm_base_bound = true;
                bound_xdg_now = true;
            } else if iface_name == "wl_subcompositor" && !xwm.subcompositor_bound {
                let mut aw = ArgWriter::new();
                aw.write_u32(name);
                aw.write_new_id_untyped("wl_subcompositor", 1, SYNTHETIC_SUBCOMPOSITOR_ID)
                    .map_err(BridgeError::Wire)?;
                self.host_writer
                    .enqueue(&GuestToHost::WlMessage {
                        object_id: registry_id,
                        opcode: WL_REGISTRY_REQ_BIND,
                        payload: aw.into_bytes(),
                    })
                    .map_err(BridgeError::Vsock)?;
                let prev = self
                    .objects
                    .insert(SYNTHETIC_SUBCOMPOSITOR_ID, Interface::WlSubcompositor);
                debug_assert!(prev.is_none());
                xwm.subcompositor_bound = true;
            }
        }

        if bound_xdg_now {
            let pending = self
                .xwm
                .as_mut()
                .map(|x| std::mem::take(&mut x.pending_attaches))
                .unwrap_or_default();
            for item in pending {
                self.create_synthetic_toplevel(
                    item.x11_window,
                    item.wl_surface_id,
                    &item.title,
                    &item.app_id,
                )?;
            }
        }
        Ok(())
    }

    fn handle_synthetic_event(
        &mut self,
        object_id: u32,
        opcode: u16,
        payload: &[u8],
    ) -> Result<(), BridgeError> {
        let Some(interface) = self.objects.get(&object_id).copied() else {
            return Ok(());
        };
        let inspected = inspect_message(interface, Direction::Event, opcode, payload)
            .map_err(BridgeError::Schema)?;
        debug_assert_eq!(inspected.expected_fds, 0);

        match (interface, opcode) {
            (Interface::XdgWmBase, XDG_WM_BASE_EVENT_PING) => {
                let mut ar = ArgReader::new(payload);
                let serial = ar.read_u32().map_err(BridgeError::Wire)?;
                let mut aw = ArgWriter::new();
                aw.write_u32(serial);
                self.enqueue_wl_to_host(object_id, XDG_WM_BASE_REQ_PONG, aw.into_bytes())
            }
            (Interface::XdgSurface, XDG_SURFACE_EVENT_CONFIGURE) => {
                let mut ar = ArgReader::new(payload);
                let serial = ar.read_u32().map_err(BridgeError::Wire)?;
                let mut aw = ArgWriter::new();
                aw.write_u32(serial);
                self.enqueue_wl_to_host(object_id, XDG_SURFACE_REQ_ACK_CONFIGURE, aw.into_bytes())
            }
            (Interface::XdgToplevel, XDG_TOPLEVEL_EVENT_CONFIGURE) => {
                let mut ar = ArgReader::new(payload);
                let width = ar.read_i32().map_err(BridgeError::Wire)?;
                let height = ar.read_i32().map_err(BridgeError::Wire)?;
                ar.skip_array().map_err(BridgeError::Wire)?;
                ar.finish().map_err(BridgeError::Wire)?;

                if width > 0 && height > 0 {
                    if let Some(xwm) = &self.xwm {
                        if let Some(&x11_window) = xwm.toplevel_to_x11.get(&object_id) {
                            let sent = xwm.channel.tx.send(BridgeToXwm::Resize {
                                x11_window,
                                width,
                                height,
                            });
                            if !sent {
                                vm_log::log!("xwm channel closed while forwarding resize");
                            }
                        }
                    }
                }
                Ok(())
            }
            (Interface::XdgToplevel, XDG_TOPLEVEL_EVENT_CLOSE) => {
                if let Some(xwm) = &self.xwm {
                    if let Some(&x11_window) = xwm.toplevel_to_x11.get(&object_id) {
                        let sent = xwm.channel.tx.send(BridgeToXwm::Close { x11_window });
                        if !sent {
                            vm_log::log!("xwm channel closed while forwarding close");
                        }
                    }
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn drain_xwm_commands(&mut self) -> Result<(), BridgeError> {
        let Some(commands) = self.xwm.as_ref().map(|x| x.channel.rx.drain().0) else {
            return Ok(());
        };
        for cmd in commands {
            match cmd {
                XwmToBridge::AttachSurface {
                    x11_window,
                    wl_surface_id,
                    title,
                    app_id,
                    override_redirect,
                } => {
                    if override_redirect {
                        continue;
                    }
                    let ready = self.xwm.as_ref().is_some_and(|x| x.xdg_wm_base_bound);
                    if ready {
                        self.create_synthetic_toplevel(
                            x11_window,
                            wl_surface_id,
                            &title,
                            &app_id,
                        )?;
                    } else if let Some(xwm) = self.xwm.as_mut() {
                        xwm.pending_attaches.push(PendingAttach {
                            x11_window,
                            wl_surface_id,
                            title,
                            app_id,
                        });
                    }
                }
                XwmToBridge::UpdateMetadata {
                    x11_window,
                    title,
                    app_id,
                } => {
                    let toplevel_id = self
                        .xwm
                        .as_ref()
                        .and_then(|x| x.by_x11_window.get(&x11_window))
                        .map(|w| w.xdg_toplevel_id);
                    if let Some(xdg_toplevel_id) = toplevel_id {
                        if !title.is_empty() {
                            let mut aw = ArgWriter::new();
                            aw.write_string(&title).map_err(BridgeError::Wire)?;
                            self.enqueue_wl_to_host(
                                xdg_toplevel_id,
                                XDG_TOPLEVEL_REQ_SET_TITLE,
                                aw.into_bytes(),
                            )?;
                        }
                        if !app_id.is_empty() {
                            let mut aw = ArgWriter::new();
                            aw.write_string(&app_id).map_err(BridgeError::Wire)?;
                            self.enqueue_wl_to_host(
                                xdg_toplevel_id,
                                XDG_TOPLEVEL_REQ_SET_APP_ID,
                                aw.into_bytes(),
                            )?;
                        }
                    }
                }
                XwmToBridge::DestroySurface { x11_window } => {
                    let removed = self.xwm.as_mut().and_then(|x| {
                        let win = x.by_x11_window.remove(&x11_window)?;
                        let rev = x.toplevel_to_x11.remove(&win.xdg_toplevel_id);
                        debug_assert_eq!(rev, Some(x11_window));
                        Some(win)
                    });
                    if let Some(win) = removed {
                        self.enqueue_wl_to_host(
                            win.xdg_toplevel_id,
                            XDG_TOPLEVEL_REQ_DESTROY,
                            Vec::new(),
                        )?;
                        self.enqueue_wl_to_host(
                            win.xdg_surface_id,
                            XDG_SURFACE_REQ_DESTROY,
                            Vec::new(),
                        )?;
                    }
                }
            }
        }
        Ok(())
    }

    fn create_synthetic_toplevel(
        &mut self,
        x11_window: u32,
        wl_surface_id: u32,
        title: &str,
        app_id: &str,
    ) -> Result<(), BridgeError> {
        let Some(xwm) = self.xwm.as_mut() else {
            return Ok(());
        };
        if xwm.by_x11_window.contains_key(&x11_window) {
            return Ok(());
        }
        let xdg_surface_id = xwm.alloc_id()?;
        let xdg_toplevel_id = xwm.alloc_id()?;

        let prev_win = xwm.by_x11_window.insert(
            x11_window,
            SyntheticWindow {
                xdg_surface_id,
                xdg_toplevel_id,
            },
        );
        debug_assert!(prev_win.is_none());
        let prev_rev = xwm.toplevel_to_x11.insert(xdg_toplevel_id, x11_window);
        debug_assert!(prev_rev.is_none());

        let prev_surf = self.objects.insert(xdg_surface_id, Interface::XdgSurface);
        debug_assert!(prev_surf.is_none());
        let prev_top = self
            .objects
            .insert(xdg_toplevel_id, Interface::XdgToplevel);
        debug_assert!(prev_top.is_none());

        // 1. xdg_wm_base.get_xdg_surface(xdg_surface_id, wl_surface_id)
        let mut get_surf = ArgWriter::new();
        get_surf.write_u32(xdg_surface_id);
        get_surf.write_u32(wl_surface_id);
        self.enqueue_wl_to_host(
            SYNTHETIC_XDG_WM_BASE_ID,
            XDG_WM_BASE_REQ_GET_XDG_SURFACE,
            get_surf.into_bytes(),
        )?;

        // 2. xdg_surface.get_toplevel(xdg_toplevel_id)
        let mut get_top = ArgWriter::new();
        get_top.write_u32(xdg_toplevel_id);
        self.enqueue_wl_to_host(
            xdg_surface_id,
            XDG_SURFACE_REQ_GET_TOPLEVEL,
            get_top.into_bytes(),
        )?;

        // 3. Initial title and app_id
        if !title.is_empty() {
            let mut title_args = ArgWriter::new();
            title_args.write_string(title).map_err(BridgeError::Wire)?;
            self.enqueue_wl_to_host(
                xdg_toplevel_id,
                XDG_TOPLEVEL_REQ_SET_TITLE,
                title_args.into_bytes(),
            )?;
        }
        if !app_id.is_empty() {
            let mut app_args = ArgWriter::new();
            app_args.write_string(app_id).map_err(BridgeError::Wire)?;
            self.enqueue_wl_to_host(
                xdg_toplevel_id,
                XDG_TOPLEVEL_REQ_SET_APP_ID,
                app_args.into_bytes(),
            )?;
        }

        // 4. Commit wl_surface so the host compositor emits initial xdg_surface.configure.
        self.enqueue_wl_to_host(wl_surface_id, WL_SURFACE_REQ_COMMIT, Vec::new())
    }
}

fn set_nonblocking(fd: BorrowedFd<'_>) -> io::Result<()> {
    let flags = fcntl_getfl(fd).map_err(io::Error::from)?;
    fcntl_setfl(fd, flags | OFlags::NONBLOCK).map_err(io::Error::from)
}

fn pread_exact(fd: BorrowedFd<'_>, offset: u64, len: usize) -> Result<Vec<u8>, BridgeError> {
    let mut buf = vec![0u8; len];
    let mut done = 0usize;
    while done < len {
        let pos = offset
            .checked_add(u64::try_from(done).map_err(|_| BridgeError::InvalidShmGeometry)?)
            .ok_or(BridgeError::InvalidShmGeometry)?;
        match rustix::io::pread(fd, &mut buf[done..], pos) {
            Ok(0) => {
                return Err(BridgeError::ShmShortRead {
                    expected: len,
                    got: done,
                });
            }
            Ok(n) => done += n,
            Err(Errno::INTR) => {}
            Err(err) => return Err(BridgeError::ShmRead(err.into())),
        }
    }
    Ok(buf)
}

fn create_sealed_memfd(name: &CStr, bytes: &[u8]) -> Result<OwnedFd, BridgeError> {
    let fd = memfd_create(name, MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING)
        .map_err(|err| BridgeError::Memfd(err.into()))?;
    let mut written = 0usize;
    while written < bytes.len() {
        match rustix::io::write(fd.as_fd(), &bytes[written..]) {
            Ok(0) => {
                return Err(BridgeError::Memfd(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "memfd write returned zero bytes",
                )));
            }
            Ok(n) => written += n,
            Err(Errno::INTR) => {}
            Err(err) => return Err(BridgeError::Memfd(err.into())),
        }
    }
    let pos = seek(fd.as_fd(), SeekFrom::Start(0)).map_err(|err| BridgeError::Memfd(err.into()))?;
    debug_assert_eq!(pos, 0);
    fcntl_add_seals(
        fd.as_fd(),
        SealFlags::SEAL | SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE,
    )
    .map_err(|err| BridgeError::Memfd(err.into()))?;
    Ok(fd)
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
    use std::os::unix::net::UnixStream;
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};

    use isolated_vm_display_wire::redeem::DisplayToken;
    use isolated_vm_display_wire::vsock_proto::{
        FrameReader, FrameWriter, GuestToHost, HostToGuest, PROTOCOL_VERSION,
    };
    use isolated_vm_display_wire::wayland::wire::{
        ArgReader, ArgWriter, WireMessage, WireReader, WireWriter,
    };
    use isolated_vm_display_wire::{FlushStatus, ReadStatus};
    use rustix::fs::{fcntl_get_seals, memfd_create, MemfdFlags, SealFlags};

    use super::{
        Bridge, DMABUF_PARAMS_EVENT_FAILED, DMABUF_PARAMS_REQ_ADD, DMABUF_PARAMS_REQ_CREATE,
        DMABUF_PARAMS_REQ_CREATE_IMMED, SYNTHETIC_XDG_WM_BASE_ID, WL_KEYBOARD_EVENT_KEYMAP,
        WL_REGISTRY_EVENT_GLOBAL, WL_SHM_POOL_REQ_CREATE_BUFFER, WL_SHM_POOL_REQ_DESTROY,
        WL_SHM_REQ_CREATE_POOL, WL_SURFACE_REQ_ATTACH, WL_SURFACE_REQ_COMMIT,
        XDG_SURFACE_EVENT_CONFIGURE, XDG_SURFACE_REQ_ACK_CONFIGURE, XDG_SURFACE_REQ_GET_TOPLEVEL,
        XDG_TOPLEVEL_EVENT_CLOSE, XDG_TOPLEVEL_EVENT_CONFIGURE, XDG_WM_BASE_EVENT_PING,
        XDG_WM_BASE_REQ_GET_XDG_SURFACE, XDG_WM_BASE_REQ_PONG,
    };
    use crate::ioctl::{DisplayExporter, ExportError};
    use crate::xwm::{xwm_channel_pair, BridgeToXwm, XwmBridgeHandle, XwmChannel, XwmToBridge};

    #[derive(Debug, Default)]
    struct MockLog {
        dmabuf_exports: usize,
        synced_buffers: Vec<DisplayToken>,
        released_buffers: Vec<DisplayToken>,
        timeline_exports: usize,
        acquire_signals: Vec<(DisplayToken, u64)>,
        release_waits: Vec<(DisplayToken, u64)>,
        released_timelines: Vec<(DisplayToken, u32)>,
    }

    struct MockExporter {
        rdev: Option<u64>,
        next_token_byte: u8,
        next_drm_handle: u32,
        log: Arc<Mutex<MockLog>>,
    }

    impl MockExporter {
        fn new(rdev: Option<u64>, log: Arc<Mutex<MockLog>>) -> Self {
            Self {
                rdev,
                next_token_byte: 1,
                next_drm_handle: 700,
                log,
            }
        }

        fn next_token(&mut self) -> DisplayToken {
            let b = self.next_token_byte;
            self.next_token_byte = self.next_token_byte.wrapping_add(1).max(1);
            DisplayToken([b; 16])
        }
    }

    impl DisplayExporter for MockExporter {
        fn render_node_rdev(&self) -> Option<u64> {
            self.rdev
        }

        fn export_dmabuf(
            &mut self,
            dmabuf_fd: BorrowedFd<'_>,
        ) -> Result<(DisplayToken, u64), ExportError> {
            let st = rustix::fs::fstat(dmabuf_fd)
                .map_err(|err| ExportError::ExportBuffer(err.into()))?;
            let tok = self.next_token();
            let mut log = self.log.lock().map_err(|_| ExportError::ZeroToken)?;
            log.dmabuf_exports += 1;
            let size = u64::try_from(st.st_size).unwrap_or(4096);
            Ok((tok, size))
        }

        fn sync_buffer(&mut self, token: DisplayToken) -> Result<(), ExportError> {
            let mut log = self.log.lock().map_err(|_| ExportError::ZeroToken)?;
            log.synced_buffers.push(token);
            Ok(())
        }

        fn export_timeline_fd(
            &mut self,
            syncobj_fd: BorrowedFd<'_>,
        ) -> Result<(DisplayToken, u32), ExportError> {
            let st = rustix::fs::fstat(syncobj_fd)
                .map_err(|err| ExportError::ImportSyncobjHandle(err.into()))?;
            debug_assert!(st.st_size >= 0);
            let tok = self.next_token();
            let handle = self.next_drm_handle;
            self.next_drm_handle += 1;
            let mut log = self.log.lock().map_err(|_| ExportError::ZeroToken)?;
            log.timeline_exports += 1;
            Ok((tok, handle))
        }

        fn signal_acquire(&mut self, token: DisplayToken, point: u64) -> Result<(), ExportError> {
            let mut log = self.log.lock().map_err(|_| ExportError::ZeroToken)?;
            log.acquire_signals.push((token, point));
            Ok(())
        }

        fn wait_release(&mut self, token: DisplayToken, point: u64) -> Result<(), ExportError> {
            let mut log = self.log.lock().map_err(|_| ExportError::ZeroToken)?;
            log.release_waits.push((token, point));
            Ok(())
        }

        fn release_buffer(&mut self, token: DisplayToken) -> Result<(), ExportError> {
            let mut log = self.log.lock().map_err(|_| ExportError::ZeroToken)?;
            log.released_buffers.push(token);
            Ok(())
        }

        fn release_timeline(
            &mut self,
            token: DisplayToken,
            drm_handle: u32,
        ) -> Result<(), ExportError> {
            let mut log = self.log.lock().map_err(|_| ExportError::ZeroToken)?;
            log.released_timelines.push((token, drm_handle));
            Ok(())
        }
    }

    struct TestRig {
        client_sock: UnixStream,
        host_sock: UnixStream,
        client_rx: WireReader,
        client_tx: WireWriter,
        host_rx: FrameReader,
        host_tx: FrameWriter,
        log: Arc<Mutex<MockLog>>,
        bridge_thread: JoinHandle<Result<(), String>>,
    }

    impl TestRig {
        fn start(
            rdev: Option<u64>,
            xwm_channel: Option<XwmChannel>,
        ) -> Result<Self, Box<dyn Error>> {
            let (client_sock, bridge_client_sock) = UnixStream::pair()?;
            let (host_sock, bridge_host_sock) = UnixStream::pair()?;
            client_sock.set_nonblocking(true)?;
            host_sock.set_nonblocking(true)?;

            let log = Arc::new(Mutex::new(MockLog::default()));
            let exporter: Option<Box<dyn DisplayExporter>> = if xwm_channel.is_some() {
                None
            } else {
                Some(Box::new(MockExporter::new(rdev, Arc::clone(&log))))
            };

            let bridge_thread = thread::spawn(move || -> Result<(), String> {
                let mut bridge = Bridge::new(
                    OwnedFd::from(bridge_client_sock),
                    OwnedFd::from(bridge_host_sock),
                    exporter,
                    xwm_channel,
                )
                .map_err(|e| e.to_string())?;
                bridge.run().map_err(|e| e.to_string())
            });

            let mut rig = Self {
                client_sock,
                host_sock,
                client_rx: WireReader::new(),
                client_tx: WireWriter::new(),
                host_rx: FrameReader::new(),
                host_tx: FrameWriter::new(),
                log,
                bridge_thread,
            };

            let hello = rig.recv_guest()?;
            assert_eq!(
                hello,
                GuestToHost::Hello {
                    protocol_version: PROTOCOL_VERSION
                }
            );
            rig.send_host(&HostToGuest::HelloAck {
                protocol_version: PROTOCOL_VERSION,
            })?;
            Ok(rig)
        }

        fn send_wl(&mut self, msg: WireMessage) -> Result<(), Box<dyn Error>> {
            self.client_tx.enqueue(msg)?;
            while self.client_tx.flush(self.client_sock.as_fd())? == FlushStatus::WouldBlock {
                thread::sleep(std::time::Duration::from_millis(1));
            }
            Ok(())
        }

        fn recv_wl(&mut self, expected_fds: usize) -> Result<WireMessage, Box<dyn Error>> {
            loop {
                if let Some(msg) = self.client_rx.pop_message(expected_fds)? {
                    return Ok(msg);
                }
                match self.client_rx.read_from(self.client_sock.as_fd())? {
                    ReadStatus::Progress(_) => {}
                    ReadStatus::WouldBlock => thread::sleep(std::time::Duration::from_millis(1)),
                    ReadStatus::Eof => return Err("unexpected EOF on Wayland socket".into()),
                }
            }
        }

        fn send_host(&mut self, msg: &HostToGuest) -> Result<(), Box<dyn Error>> {
            self.host_tx.enqueue(msg)?;
            while self.host_tx.flush(self.host_sock.as_fd())? == FlushStatus::WouldBlock {
                thread::sleep(std::time::Duration::from_millis(1));
            }
            Ok(())
        }

        fn recv_guest(&mut self) -> Result<GuestToHost, Box<dyn Error>> {
            loop {
                if let Some(msg) = self.host_rx.next_message::<GuestToHost>()? {
                    return Ok(msg);
                }
                match self.host_rx.read_from(self.host_sock.as_fd())? {
                    ReadStatus::Progress(_) => {}
                    ReadStatus::WouldBlock => thread::sleep(std::time::Duration::from_millis(1)),
                    ReadStatus::Eof => return Err("unexpected EOF on host socket".into()),
                }
            }
        }

        fn send_u32_req(&mut self, object_id: u32, opcode: u16, args: &[u32]) -> Result<(), Box<dyn Error>> {
            let mut aw = ArgWriter::new();
            for &val in args {
                aw.write_u32(val);
            }
            self.send_wl(WireMessage {
                object_id,
                opcode,
                payload: aw.into_bytes(),
                fds: Vec::new(),
            })?;
            let fwd = self.recv_guest()?;
            assert!(matches!(
                fwd,
                GuestToHost::WlMessage {
                    object_id: got_obj,
                    opcode: got_op,
                    ..
                } if got_obj == object_id && got_op == opcode
            ));
            Ok(())
        }

        fn bind_global(
            &mut self,
            registry_id: u32,
            global_name: u32,
            iface: &str,
            version: u32,
            new_id: u32,
        ) -> Result<(), Box<dyn Error>> {
            let mut bw = ArgWriter::new();
            bw.write_u32(global_name);
            bw.write_new_id_untyped(iface, version, new_id)?;
            self.send_wl(WireMessage {
                object_id: registry_id,
                opcode: 0,
                payload: bw.into_bytes(),
                fds: Vec::new(),
            })?;
            let bound = self.recv_guest()?;
            assert!(matches!(
                bound,
                GuestToHost::WlMessage {
                    object_id,
                    opcode: 0,
                    ..
                } if object_id == registry_id
            ));
            Ok(())
        }

        fn finish(self) -> Result<(), Box<dyn Error>> {
            drop(self.client_sock);
            drop(self.host_sock);
            let res = self.bridge_thread.join().map_err(|_| "bridge thread panicked")?;
            assert!(res.is_ok(), "bridge failed: {res:?}");
            Ok(())
        }
    }

    fn make_memfd_with_bytes(data: &[u8]) -> Result<OwnedFd, Box<dyn Error>> {
        let fd = memfd_create(c"test-buf", MemfdFlags::CLOEXEC)?;
        let n = rustix::io::write(fd.as_fd(), data)?;
        assert_eq!(n, data.len());
        Ok(fd)
    }

    #[test]
    fn dmabuf_multiplane_dedup_sync_and_release() -> Result<(), Box<dyn Error>> {
        let mut rig = TestRig::start(None, None)?;
        rig.send_u32_req(1, 1, &[2])?;
        rig.bind_global(2, 1, "wl_compositor", 5, 3)?;
        rig.bind_global(2, 2, "zwp_linux_dmabuf_v1", 4, 4)?;
        rig.send_u32_req(3, 0, &[10])?;
        rig.send_u32_req(4, 1, &[11])?;

        let fd0 = make_memfd_with_bytes(&[0xAB; 64])?;
        let fd1 = fd0.as_fd().try_clone_to_owned()?;
        for (plane_idx, fd) in [(0u32, fd0), (1u32, fd1)] {
            let mut aw = ArgWriter::new();
            aw.write_u32(plane_idx);
            aw.write_u32(plane_idx * 32);
            aw.write_u32(64);
            aw.write_u32(0);
            aw.write_u32(0);
            rig.send_wl(WireMessage {
                object_id: 11,
                opcode: DMABUF_PARAMS_REQ_ADD,
                payload: aw.into_bytes(),
                fds: vec![fd],
            })?;
        }
        let add0 = rig.recv_guest()?;
        let add1 = rig.recv_guest()?;
        let tok0 = match add0 {
            GuestToHost::DmabufAdd {
                params_id: 11,
                token,
                plane_idx: 0,
                ..
            } => token,
            other => return Err(format!("expected DmabufAdd plane 0, got {other:?}").into()),
        };
        assert!(matches!(
            add1,
            GuestToHost::DmabufAdd {
                params_id: 11,
                token,
                plane_idx: 1,
                ..
            } if token == tok0
        ));

        rig.send_u32_req(11, DMABUF_PARAMS_REQ_CREATE_IMMED, &[20, 4, 4, 0x3432_5241, 0])?;
        rig.send_u32_req(10, WL_SURFACE_REQ_ATTACH, &[20, 0, 0])?;
        rig.send_u32_req(10, WL_SURFACE_REQ_COMMIT, &[])?;
        rig.send_u32_req(20, 0, &[])?;

        {
            let log = rig.log.lock().map_err(|_| "mutex poisoned")?;
            assert_eq!(log.dmabuf_exports, 1);
            assert_eq!(log.synced_buffers, vec![tok0]);
            assert_eq!(log.released_buffers, vec![tok0]);
        }
        rig.finish()
    }

    #[test]
    fn dmabuf_async_create_failed_releases_tokens() -> Result<(), Box<dyn Error>> {
        let mut rig = TestRig::start(None, None)?;
        rig.send_u32_req(1, 1, &[2])?;
        rig.bind_global(2, 2, "zwp_linux_dmabuf_v1", 4, 4)?;
        rig.send_u32_req(4, 1, &[11])?;

        let fd = make_memfd_with_bytes(&[0xCD; 64])?;
        let mut aw = ArgWriter::new();
        aw.write_u32(0);
        aw.write_u32(0);
        aw.write_u32(64);
        aw.write_u32(0);
        aw.write_u32(0);
        rig.send_wl(WireMessage {
            object_id: 11,
            opcode: DMABUF_PARAMS_REQ_ADD,
            payload: aw.into_bytes(),
            fds: vec![fd],
        })?;
        let tok = match rig.recv_guest()? {
            GuestToHost::DmabufAdd { token, .. } => token,
            other => return Err(format!("expected DmabufAdd, got {other:?}").into()),
        };

        rig.send_u32_req(11, DMABUF_PARAMS_REQ_CREATE, &[4, 4, 0x3432_5241, 0])?;
        rig.send_host(&HostToGuest::WlMessage {
            object_id: 11,
            opcode: DMABUF_PARAMS_EVENT_FAILED,
            payload: Vec::new(),
        })?;
        let failed_ev = rig.recv_wl(0)?;
        assert_eq!(failed_ev.object_id, 11);
        assert_eq!(failed_ev.opcode, DMABUF_PARAMS_EVENT_FAILED);

        {
            let log = rig.log.lock().map_err(|_| "mutex poisoned")?;
            assert_eq!(log.released_buffers, vec![tok]);
        }
        rig.finish()
    }

    #[test]
    fn syncobj_timeline_acquire_release_and_destroy() -> Result<(), Box<dyn Error>> {
        let mut rig = TestRig::start(None, None)?;
        rig.send_u32_req(1, 1, &[2])?;
        rig.bind_global(2, 1, "wl_compositor", 5, 3)?;
        rig.bind_global(2, 3, "wp_linux_drm_syncobj_manager_v1", 1, 5)?;
        rig.send_u32_req(3, 0, &[10])?;
        rig.send_u32_req(5, 1, &[14, 10])?;

        let syncobj_fd = make_memfd_with_bytes(&[1, 2, 3, 4])?;
        let mut imp = ArgWriter::new();
        imp.write_u32(21);
        rig.send_wl(WireMessage {
            object_id: 5,
            opcode: 2,
            payload: imp.into_bytes(),
            fds: vec![syncobj_fd],
        })?;
        let tl_token = match rig.recv_guest()? {
            GuestToHost::SyncobjImportTimeline {
                manager_id: 5,
                timeline_id: 21,
                token,
            } => token,
            other => return Err(format!("expected SyncobjImportTimeline, got {other:?}").into()),
        };

        rig.send_u32_req(14, 1, &[21, 1, 2])?;
        rig.send_u32_req(14, 2, &[21, 0, 9])?;
        rig.send_u32_req(10, WL_SURFACE_REQ_COMMIT, &[])?;
        rig.send_u32_req(21, 0, &[])?;

        {
            let log = rig.log.lock().map_err(|_| "mutex poisoned")?;
            assert_eq!(log.timeline_exports, 1);
            assert_eq!(log.acquire_signals, vec![(tl_token, (1u64 << 32) | 2)]);
            assert_eq!(log.release_waits, vec![(tl_token, 9)]);
            assert_eq!(log.released_timelines, vec![(tl_token, 700)]);
        }
        rig.finish()
    }

    #[test]
    fn shm_pool_pread_and_commit_after_pool_destroy() -> Result<(), Box<dyn Error>> {
        let mut rig = TestRig::start(None, None)?;
        rig.send_u32_req(1, 1, &[2])?;
        rig.bind_global(2, 1, "wl_compositor", 5, 3)?;
        rig.bind_global(2, 4, "wl_shm", 1, 6)?;
        rig.send_u32_req(3, 0, &[10])?;

        let shm_pixels: Vec<u8> = (0u8..32).collect();
        let shm_fd = make_memfd_with_bytes(&shm_pixels)?;
        let mut cp = ArgWriter::new();
        cp.write_u32(30);
        cp.write_i32(32);
        rig.send_wl(WireMessage {
            object_id: 6,
            opcode: WL_SHM_REQ_CREATE_POOL,
            payload: cp.into_bytes(),
            fds: vec![shm_fd],
        })?;
        assert_eq!(
            rig.recv_guest()?,
            GuestToHost::ShmCreatePool {
                shm_id: 6,
                pool_id: 30,
                size: 32,
            }
        );

        rig.send_u32_req(30, WL_SHM_POOL_REQ_CREATE_BUFFER, &[31, 8, 2, 2, 8, 0])?;
        rig.send_u32_req(30, WL_SHM_POOL_REQ_DESTROY, &[])?;
        rig.send_u32_req(10, WL_SURFACE_REQ_ATTACH, &[31, 0, 0])?;

        rig.send_wl(WireMessage {
            object_id: 10,
            opcode: WL_SURFACE_REQ_COMMIT,
            payload: Vec::new(),
            fds: Vec::new(),
        })?;
        assert_eq!(
            rig.recv_guest()?,
            GuestToHost::ShmPoolWrite {
                pool_id: 30,
                offset: 8,
                bytes: shm_pixels[8..24].to_vec(),
            }
        );
        assert!(matches!(
            rig.recv_guest()?,
            GuestToHost::WlMessage {
                object_id: 10,
                opcode: WL_SURFACE_REQ_COMMIT,
                ..
            }
        ));
        rig.finish()
    }

    #[test]
    fn host_keymap_format_table_feedback_rewrite_and_rejected() -> Result<(), Box<dyn Error>> {
        let guest_rdev = 0x0000_0000_00E2_8080u64;
        let mut rig = TestRig::start(Some(guest_rdev), None)?;
        rig.send_u32_req(1, 1, &[2])?;
        rig.bind_global(2, 2, "zwp_linux_dmabuf_v1", 4, 4)?;
        rig.bind_global(2, 5, "wl_seat", 7, 7)?;
        rig.send_u32_req(4, 2, &[12])?;
        rig.send_u32_req(7, 1, &[13])?;

        rig.send_host(&HostToGuest::KeyboardKeymap {
            keyboard_id: 13,
            format: 1,
            size: 11,
            bytes: b"xkb_keymap\0".to_vec(),
        })?;
        let km_ev = rig.recv_wl(1)?;
        assert_eq!(km_ev.object_id, 13);
        assert_eq!(km_ev.opcode, WL_KEYBOARD_EVENT_KEYMAP);
        let seals = fcntl_get_seals(km_ev.fds[0].as_fd())?;
        assert!(seals.contains(
            SealFlags::SEAL | SealFlags::WRITE | SealFlags::SHRINK | SealFlags::GROW
        ));
        let mut km_buf = [0u8; 11];
        let km_len = rustix::io::read(km_ev.fds[0].as_fd(), &mut km_buf)?;
        assert_eq!(&km_buf[..km_len], b"xkb_keymap\0");

        rig.send_host(&HostToGuest::DmabufFeedbackFormatTable {
            feedback_id: 12,
            size: 16,
            bytes: vec![0x55; 16],
        })?;
        let ft_ev = rig.recv_wl(1)?;
        assert_eq!(ft_ev.object_id, 12);
        assert_eq!(ft_ev.opcode, 1);
        let mut ft_buf = [0u8; 16];
        let ft_len = rustix::io::read(ft_ev.fds[0].as_fd(), &mut ft_buf)?;
        assert_eq!(&ft_buf[..ft_len], &[0x55; 16]);

        for ev_opcode in [2u16, 4u16] {
            let mut host_dev = ArgWriter::new();
            host_dev.write_array(&0xDEAD_BEEF_1234_5678u64.to_ne_bytes())?;
            rig.send_host(&HostToGuest::WlMessage {
                object_id: 12,
                opcode: ev_opcode,
                payload: host_dev.into_bytes(),
            })?;
            let ev = rig.recv_wl(0)?;
            let mut ar = ArgReader::new(&ev.payload);
            assert_eq!(ar.read_array()?, &guest_rdev.to_ne_bytes());
            ar.finish()?;
        }

        rig.send_host(&HostToGuest::Rejected {
            reason: String::from("policy switched to off"),
        })?;
        let res = rig.bridge_thread.join().map_err(|_| "bridge thread panicked")?;
        assert!(res.is_ok(), "bridge failed: {res:?}");
        Ok(())
    }

    fn setup_xwm_toplevel(
        rig: &mut TestRig,
        xwm_handle: &XwmBridgeHandle,
    ) -> Result<(u32, u32), Box<dyn Error>> {
        rig.send_u32_req(1, 1, &[2])?;
        let mut gw = ArgWriter::new();
        gw.write_u32(10);
        gw.write_string("xdg_wm_base")?;
        gw.write_u32(6);
        rig.send_host(&HostToGuest::WlMessage {
            object_id: 2,
            opcode: WL_REGISTRY_EVENT_GLOBAL,
            payload: gw.into_bytes(),
        })?;
        let global_ev = rig.recv_wl(0)?;
        assert_eq!(global_ev.opcode, WL_REGISTRY_EVENT_GLOBAL);

        let GuestToHost::WlMessage {
            object_id: 2,
            opcode: 0,
            payload: bind_payload,
        } = rig.recv_guest()?
        else {
            return Err("expected synthetic xdg_wm_base bind".into());
        };
        let mut bar = ArgReader::new(&bind_payload);
        assert_eq!(bar.read_u32()?, 10);
        assert_eq!(
            bar.read_new_id_untyped()?,
            ("xdg_wm_base", 6, SYNTHETIC_XDG_WM_BASE_ID)
        );
        bar.finish()?;

        assert!(xwm_handle.tx.send(XwmToBridge::AttachSurface {
            x11_window: 0x500,
            wl_surface_id: 42,
            title: String::from("X11 App"),
            app_id: String::from("XApp"),
            override_redirect: false,
        }));

        let xdg_surface_id = match rig.recv_guest()? {
            GuestToHost::WlMessage {
                object_id,
                opcode: XDG_WM_BASE_REQ_GET_XDG_SURFACE,
                payload,
            } => {
                assert_eq!(object_id, SYNTHETIC_XDG_WM_BASE_ID);
                let mut r = ArgReader::new(&payload);
                let sid = r.read_u32()?;
                assert_eq!(r.read_u32()?, 42);
                sid
            }
            other => return Err(format!("expected get_xdg_surface, got {other:?}").into()),
        };
        let xdg_toplevel_id = match rig.recv_guest()? {
            GuestToHost::WlMessage {
                object_id,
                opcode: XDG_SURFACE_REQ_GET_TOPLEVEL,
                payload,
            } => {
                assert_eq!(object_id, xdg_surface_id);
                ArgReader::new(&payload).read_u32()?
            }
            other => return Err(format!("expected get_toplevel, got {other:?}").into()),
        };
        assert!(matches!(rig.recv_guest()?, GuestToHost::WlMessage { opcode: 2, .. }));
        assert!(matches!(rig.recv_guest()?, GuestToHost::WlMessage { opcode: 3, .. }));
        assert!(matches!(
            rig.recv_guest()?,
            GuestToHost::WlMessage {
                object_id: 42,
                opcode: WL_SURFACE_REQ_COMMIT,
                ..
            }
        ));
        Ok((xdg_surface_id, xdg_toplevel_id))
    }

    #[test]
    fn xwm_synthetic_xdg_toplevel_and_event_interception() -> Result<(), Box<dyn Error>> {
        let (xwm_ch, xwm_handle) = xwm_channel_pair()?;
        let mut rig = TestRig::start(None, Some(xwm_ch))?;
        let (xdg_surface_id, xdg_toplevel_id) = setup_xwm_toplevel(&mut rig, &xwm_handle)?;

        rig.send_host(&HostToGuest::WlMessage {
            object_id: SYNTHETIC_XDG_WM_BASE_ID,
            opcode: XDG_WM_BASE_EVENT_PING,
            payload: 777u32.to_ne_bytes().to_vec(),
        })?;
        assert_eq!(
            rig.recv_guest()?,
            GuestToHost::WlMessage {
                object_id: SYNTHETIC_XDG_WM_BASE_ID,
                opcode: XDG_WM_BASE_REQ_PONG,
                payload: 777u32.to_ne_bytes().to_vec(),
            }
        );

        let mut tc = ArgWriter::new();
        tc.write_i32(800);
        tc.write_i32(600);
        tc.write_array(&[])?;
        rig.send_host(&HostToGuest::WlMessage {
            object_id: xdg_toplevel_id,
            opcode: XDG_TOPLEVEL_EVENT_CONFIGURE,
            payload: tc.into_bytes(),
        })?;
        rig.send_host(&HostToGuest::WlMessage {
            object_id: xdg_surface_id,
            opcode: XDG_SURFACE_EVENT_CONFIGURE,
            payload: 888u32.to_ne_bytes().to_vec(),
        })?;
        rig.send_host(&HostToGuest::WlMessage {
            object_id: xdg_toplevel_id,
            opcode: XDG_TOPLEVEL_EVENT_CLOSE,
            payload: Vec::new(),
        })?;

        assert_eq!(
            rig.recv_guest()?,
            GuestToHost::WlMessage {
                object_id: xdg_surface_id,
                opcode: XDG_SURFACE_REQ_ACK_CONFIGURE,
                payload: 888u32.to_ne_bytes().to_vec(),
            }
        );

        let mut received_from_bridge = Vec::new();
        for _ in 0..50 {
            let (msgs, _) = xwm_handle.rx.drain();
            received_from_bridge.extend(msgs);
            if received_from_bridge.len() >= 2 {
                break;
            }
            thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(
            received_from_bridge,
            vec![
                BridgeToXwm::Resize {
                    x11_window: 0x500,
                    width: 800,
                    height: 600,
                },
                BridgeToXwm::Close { x11_window: 0x500 },
            ]
        );
        assert_eq!(
            rig.client_rx.read_from(rig.client_sock.as_fd())?,
            ReadStatus::WouldBlock
        );
        rig.finish()
    }
}
