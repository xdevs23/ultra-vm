// SPDX-License-Identifier: MIT

//! Per-client Wayland ↔ vsock session bridge with `/dev/ftlproxy-display` export,
//! `wl_shm` `pread` forwarding, sealed `memfd` materialization, `dmabuf` feedback
//! device rewriting, and optional synthetic `xdg-shell` injection for Xwayland.

#![forbid(unsafe_code)]

use std::collections::{BTreeSet, HashMap, HashSet};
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
    self, inspect_message, ArgKind, Direction, Interface, MessageSpec, SchemaError,
};
use isolated_vm_display_wire::wayland::wire::{
    ArgReader, ArgWriter, WireError, WireMessage, WireReader, WireWriter, SERVER_ID_START,
    WL_MAP_MAX_OBJECTS,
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

const SYNTHETIC_ID_BASE: u32 = 0xF000_0000;
const SYNTHETIC_XDG_WM_BASE_ID: u32 = 0xF000_0001;
const SYNTHETIC_SUBCOMPOSITOR_ID: u32 = 0xF000_0002;
const SYNTHETIC_DYNAMIC_START: u32 = 0xF000_0010;
const SYNTHETIC_ID_LIMIT: u32 = 0xFEFF_FFFF;

const MAX_SHM_WRITE_CHUNK: usize = 16 * 1024 * 1024;
const WL_DISPLAY_ID: u32 = 1;

// Wayland opcodes used by bridge interceptors.
const WL_DISPLAY_EVENT_ERROR: u16 = 0;
const WL_DISPLAY_EVENT_DELETE_ID: u16 = 1;
const WL_REGISTRY_REQ_BIND: u16 = 0;
const WL_REGISTRY_EVENT_GLOBAL: u16 = 0;
const WL_CALLBACK_EVENT_DONE: u16 = 0;
const WL_SHM_REQ_CREATE_POOL: u16 = 0;
const WL_SHM_POOL_REQ_CREATE_BUFFER: u16 = 0;
const WL_SHM_POOL_REQ_DESTROY: u16 = 1;
const WL_SHM_POOL_REQ_RESIZE: u16 = 2;
const WL_BUFFER_REQ_DESTROY: u16 = 0;
const WL_SURFACE_REQ_DESTROY: u16 = 0;
const WL_SURFACE_REQ_ATTACH: u16 = 1;
const WL_SURFACE_REQ_FRAME: u16 = 3;
const WL_SURFACE_REQ_SET_OPAQUE_REGION: u16 = 4;
const WL_SURFACE_REQ_SET_INPUT_REGION: u16 = 5;
const WL_SURFACE_REQ_COMMIT: u16 = 6;
const WL_SURFACE_REQ_GET_RELEASE: u16 = 11;
const WL_REGION_REQ_DESTROY: u16 = 0;
const WL_SUBCOMPOSITOR_REQ_GET_SUBSURFACE: u16 = 1;
const WL_POINTER_REQ_SET_CURSOR: u16 = 0;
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
const WP_PRESENTATION_REQ_DESTROY: u16 = 0;
const WP_PRESENTATION_REQ_FEEDBACK: u16 = 1;
const WP_PRESENTATION_FEEDBACK_EVENT_DISCARDED: u16 = 2;
const WP_VIEWPORTER_REQ_GET_VIEWPORT: u16 = 1;
const WP_VIEWPORT_REQ_DESTROY: u16 = 0;
const WP_VIEWPORT_REQ_SET_SOURCE: u16 = 1;
const WP_VIEWPORT_REQ_SET_DESTINATION: u16 = 2;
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
    /// Exhausted dense host wire Wayland client object ID range (`< 0x00F0_0000`).
    WireIdExhausted,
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
            Self::WireIdExhausted => f.write_str("exhausted host wire Wayland client object IDs"),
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
            | Self::SyntheticIdExhausted
            | Self::WireIdExhausted => None,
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

#[derive(Clone, Copy, Debug)]
struct SyntheticWindow {
    wl_surface: u32,
    xdg_surface: u32,
    xdg_toplevel: u32,
}

#[derive(Debug)]
struct PendingAttach {
    x11_window: u32,
    wl_surface_id: u32,
    title: String,
    app_id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ObjectEntry {
    interface: Interface,
    client_destroyed: bool,
}

#[derive(Clone, Copy, Debug)]
struct DeferredCommitSync {
    buffer: Option<(u32, Option<u32>)>,
    acquire: Option<(DisplayToken, u64)>,
    release: Option<(DisplayToken, u64)>,
}

#[derive(Debug)]
enum DeferredPayload {
    Wire(Vec<u8>),
    SurfaceCallback { internal_cb_id: u32 },
    PresentationFeedback {
        wire_surface: u32,
        internal_fb_id: u32,
    },
}

#[derive(Debug)]
struct DeferredSurfaceOp {
    wire_object_id: u32,
    opcode: u16,
    payload: DeferredPayload,
    held_refs: Vec<u32>,
    commit_sync: Option<DeferredCommitSync>,
}

#[derive(Debug)]
enum HeldDestroyKind {
    WlBuffer { internal_id: u32 },
    SyncobjTimeline { internal_id: u32 },
    Other,
}

#[derive(Debug)]
struct HeldDestroy {
    wire_object_id: u32,
    opcode: u16,
    payload: Vec<u8>,
    kind: HeldDestroyKind,
}

#[derive(Debug)]
struct WireIdMap {
    internal_to_wire: HashMap<u32, u32>,
    wire_to_internal: HashMap<u32, u32>,
    next_wire_id: u32,
    freed_wire_ids: BTreeSet<u32>,
}

impl WireIdMap {
    fn new() -> Self {
        Self {
            internal_to_wire: HashMap::new(),
            wire_to_internal: HashMap::new(),
            next_wire_id: 2,
            freed_wire_ids: BTreeSet::new(),
        }
    }

    fn alloc(&mut self, internal_id: u32) -> Result<u32, BridgeError> {
        let wire_id = if let Some(reused) = self.freed_wire_ids.pop_first() {
            reused
        } else {
            if self.next_wire_id >= WL_MAP_MAX_OBJECTS {
                return Err(BridgeError::WireIdExhausted);
            }
            let id = self.next_wire_id;
            self.next_wire_id += 1;
            id
        };
        if let Some(old_wire) = self.internal_to_wire.insert(internal_id, wire_id) {
            let removed = self.wire_to_internal.remove(&old_wire);
            debug_assert_eq!(removed, Some(internal_id));
        }
        let prev_internal = self.wire_to_internal.insert(wire_id, internal_id);
        debug_assert!(prev_internal.is_none());
        Ok(wire_id)
    }

    fn to_wire(&self, internal_id: u32) -> Result<u32, BridgeError> {
        if internal_id == 0 || internal_id == WL_DISPLAY_ID || internal_id >= SERVER_ID_START {
            return Ok(internal_id);
        }
        self.internal_to_wire
            .get(&internal_id)
            .copied()
            .ok_or(BridgeError::UnknownObject(internal_id))
    }

    fn to_internal(&self, wire_id: u32) -> Result<u32, BridgeError> {
        if wire_id == 0 || wire_id == WL_DISPLAY_ID || wire_id >= SERVER_ID_START {
            return Ok(wire_id);
        }
        self.wire_to_internal
            .get(&wire_id)
            .copied()
            .ok_or(BridgeError::UnknownObject(wire_id))
    }

    fn free_wire(&mut self, wire_id: u32) -> Option<u32> {
        let internal_id = self.wire_to_internal.remove(&wire_id)?;
        if self.internal_to_wire.get(&internal_id) == Some(&wire_id) {
            let removed = self.internal_to_wire.remove(&internal_id);
            debug_assert_eq!(removed, Some(wire_id));
        }
        if (2..self.next_wire_id).contains(&wire_id) {
            let inserted = self.freed_wire_ids.insert(wire_id);
            debug_assert!(inserted);
        }
        Some(internal_id)
    }
}

#[derive(Debug)]
struct XwmState {
    channel: XwmChannel,
    id_map: WireIdMap,
    xdg_wm_base_bound: bool,
    subcompositor_bound: bool,
    next_synthetic_id: u32,
    by_x11_window: HashMap<u32, SyntheticWindow>,
    toplevel_to_x11: HashMap<u32, u32>,
    xdg_surface_to_wl: HashMap<u32, u32>,
    wl_surface_to_x11: HashMap<u32, u32>,
    ready_surfaces: HashSet<u32>,
    deferred_surface_ops: HashMap<u32, Vec<DeferredSurfaceOp>>,
    deferred_refcounts: HashMap<u32, usize>,
    held_destroys: HashMap<u32, HeldDestroy>,
    pending_attaches: Vec<PendingAttach>,
}

impl XwmState {
    fn new(channel: XwmChannel) -> Self {
        Self {
            channel,
            id_map: WireIdMap::new(),
            xdg_wm_base_bound: false,
            subcompositor_bound: false,
            next_synthetic_id: SYNTHETIC_DYNAMIC_START,
            by_x11_window: HashMap::new(),
            toplevel_to_x11: HashMap::new(),
            xdg_surface_to_wl: HashMap::new(),
            wl_surface_to_x11: HashMap::new(),
            ready_surfaces: HashSet::new(),
            deferred_surface_ops: HashMap::new(),
            deferred_refcounts: HashMap::new(),
            held_destroys: HashMap::new(),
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

    fn remove_window_by_x11(&mut self, x11_window: u32) -> Option<SyntheticWindow> {
        let win = self.by_x11_window.remove(&x11_window)?;
        let rev = self.toplevel_to_x11.remove(&win.xdg_toplevel);
        debug_assert_eq!(rev, Some(x11_window));
        let surf_rev = self.xdg_surface_to_wl.remove(&win.xdg_surface);
        debug_assert_eq!(surf_rev, Some(win.wl_surface));
        let wl_rev = self.wl_surface_to_x11.remove(&win.wl_surface);
        debug_assert_eq!(wl_rev, Some(x11_window));
        set_remove(&mut self.ready_surfaces, &win.wl_surface);
        Some(win)
    }

    fn remove_window_by_surface(&mut self, wl_surface_id: u32) -> Option<SyntheticWindow> {
        let x11_window = self.wl_surface_to_x11.get(&wl_surface_id).copied()?;
        self.remove_window_by_x11(x11_window)
    }

    fn push_deferred_op(&mut self, surface_id: u32, op: DeferredSurfaceOp) {
        for &ref_id in &op.held_refs {
            *self.deferred_refcounts.entry(ref_id).or_insert(0) += 1;
        }
        self.deferred_surface_ops
            .entry(surface_id)
            .or_default()
            .push(op);
    }

    fn translate_request(
        &mut self,
        objects: &HashMap<u32, ObjectEntry>,
        object_id: u32,
        opcode: u16,
        payload: Vec<u8>,
    ) -> Result<(u32, Vec<u8>), BridgeError> {
        let interface = objects
            .get(&object_id)
            .map(|entry| entry.interface)
            .ok_or(BridgeError::UnknownObject(object_id))?;
        let msg_spec = schema::spec(interface, Direction::Request, opcode).ok_or(
            BridgeError::Schema(SchemaError::UnknownOpcode {
                interface,
                direction: Direction::Request,
                opcode,
            }),
        )?;
        let wire_obj = self.id_map.to_wire(object_id)?;
        let wire_bytes = rewrite_payload_to_wire(msg_spec, payload, &mut self.id_map)?;
        Ok((wire_obj, wire_bytes))
    }

    fn defer_wire_op(
        &mut self,
        objects: &HashMap<u32, ObjectEntry>,
        surface_id: u32,
        msg: WireMessage,
        held_refs: Vec<u32>,
        commit_sync: Option<DeferredCommitSync>,
    ) -> Result<(), BridgeError> {
        let (wire_object_id, wire_payload) =
            self.translate_request(objects, msg.object_id, msg.opcode, msg.payload)?;
        self.push_deferred_op(
            surface_id,
            DeferredSurfaceOp {
                wire_object_id,
                opcode: msg.opcode,
                payload: DeferredPayload::Wire(wire_payload),
                held_refs,
                commit_sync,
            },
        );
        Ok(())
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
    objects: HashMap<u32, ObjectEntry>,
    dmabuf_params: HashMap<u32, DmabufParamsState>,
    dmabuf_buffers: HashMap<u32, Vec<DisplayToken>>,
    syncobj_timelines: HashMap<u32, SyncobjTimelineState>,
    syncobj_surfaces: HashMap<u32, u32>,
    viewports: HashMap<u32, u32>,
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
        let prev = objects.insert(
            WL_DISPLAY_ID,
            ObjectEntry {
                interface: Interface::WlDisplay,
                client_destroyed: false,
            },
        );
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
            viewports: HashMap::new(),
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
                .map(|entry| entry.interface)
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
            let prev = self.objects.insert(
                new_id,
                ObjectEntry {
                    interface: new_iface,
                    client_destroyed: false,
                },
            );
            if let Some(old_entry) = prev {
                vm_log::log!(
                    "guest reused Wayland object ID {new_id} (was {}, now {new_iface})",
                    old_entry.interface
                );
            }
        }
        if inspected.is_destructor {
            self.mark_object_destroyed(msg.object_id);
        }

        match interface {
            Interface::ZwpLinuxBufferParamsV1 => self.handle_dmabuf_params_request(msg),
            Interface::WlBuffer if msg.opcode == WL_BUFFER_REQ_DESTROY => {
                if let Some(payload) = self.hold_destroy_if_referenced(
                    msg.object_id,
                    msg.opcode,
                    msg.payload,
                    HeldDestroyKind::WlBuffer {
                        internal_id: msg.object_id,
                    },
                )? {
                    if let Some(tokens) = self.dmabuf_buffers.remove(&msg.object_id) {
                        self.release_buffer_tokens(&tokens)?;
                    }
                    let removed_shm = self.shm_buffers.remove(&msg.object_id);
                    drop(removed_shm);
                    self.enqueue_wl_to_host(msg.object_id, msg.opcode, payload)
                } else {
                    Ok(())
                }
            }
            Interface::WlRegion if msg.opcode == WL_REGION_REQ_DESTROY => {
                if let Some(payload) = self.hold_destroy_if_referenced(
                    msg.object_id,
                    msg.opcode,
                    msg.payload,
                    HeldDestroyKind::Other,
                )? {
                    self.enqueue_wl_to_host(msg.object_id, msg.opcode, payload)
                } else {
                    Ok(())
                }
            }
            Interface::WpLinuxDrmSyncobjManagerV1
            | Interface::WpLinuxDrmSyncobjTimelineV1
            | Interface::WpLinuxDrmSyncobjSurfaceV1 => {
                self.handle_syncobj_request(interface, msg)
            }
            Interface::WpViewporter | Interface::WpViewport => {
                self.handle_viewport_request(interface, msg)
            }
            Interface::WpPresentation => self.handle_presentation_request(msg),
            Interface::WlShm | Interface::WlShmPool => self.handle_shm_request(interface, msg),
            Interface::WlSurface => self.handle_surface_request(msg),
            Interface::WlSubcompositor if msg.opcode == WL_SUBCOMPOSITOR_REQ_GET_SUBSURFACE => {
                let mut ar = ArgReader::new(&msg.payload);
                ar.skip_word().map_err(BridgeError::Wire)?;
                let surface_id = ar.read_u32().map_err(BridgeError::Wire)?;
                self.enqueue_wl_to_host(msg.object_id, msg.opcode, msg.payload)?;
                if self.is_live_surface(surface_id) {
                    self.mark_surface_ready(surface_id)?;
                }
                Ok(())
            }
            Interface::WlPointer if msg.opcode == WL_POINTER_REQ_SET_CURSOR => {
                let mut ar = ArgReader::new(&msg.payload);
                ar.skip_word().map_err(BridgeError::Wire)?;
                let surface_id = ar.read_u32().map_err(BridgeError::Wire)?;
                self.enqueue_wl_to_host(msg.object_id, msg.opcode, msg.payload)?;
                if surface_id != 0 && self.is_live_surface(surface_id) {
                    self.mark_surface_ready(surface_id)?;
                }
                Ok(())
            }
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
                if let Some(payload) = self.hold_destroy_if_referenced(
                    msg.object_id,
                    msg.opcode,
                    msg.payload,
                    HeldDestroyKind::SyncobjTimeline {
                        internal_id: msg.object_id,
                    },
                )? {
                    if let Some(tl) = self.syncobj_timelines.remove(&msg.object_id) {
                        let exporter = self
                            .exporter
                            .as_mut()
                            .ok_or(BridgeError::ExporterUnavailable)?;
                        exporter
                            .release_timeline(tl.token, tl.drm_handle)
                            .map_err(BridgeError::Export)?;
                    }
                    self.enqueue_wl_to_host(msg.object_id, msg.opcode, payload)
                } else {
                    Ok(())
                }
            }
            (Interface::WpLinuxDrmSyncobjSurfaceV1, SYNCOBJ_SURFACE_REQ_DESTROY) => {
                if self.syncobj_surfaces.remove(&msg.object_id).is_none() {
                    vm_log::log!("destroyed untracked syncobj surface {}", msg.object_id);
                }
                if let Some(payload) = self.hold_destroy_if_referenced(
                    msg.object_id,
                    msg.opcode,
                    msg.payload,
                    HeldDestroyKind::Other,
                )? {
                    self.enqueue_wl_to_host(msg.object_id, msg.opcode, payload)
                } else {
                    Ok(())
                }
            }
            (
                Interface::WpLinuxDrmSyncobjSurfaceV1,
                SYNCOBJ_SURFACE_REQ_SET_ACQUIRE_POINT | SYNCOBJ_SURFACE_REQ_SET_RELEASE_POINT,
            ) => {
                let is_acquire = msg.opcode == SYNCOBJ_SURFACE_REQ_SET_ACQUIRE_POINT;
                let (wl_surface_id, timeline_id) =
                    self.record_syncobj_point(msg.object_id, &msg.payload, is_acquire)?;
                if let Some(xwm) = unready_surface_xwm(&self.objects, &mut self.xwm, wl_surface_id)
                {
                    let held_refs = vec![msg.object_id, timeline_id];
                    return xwm.defer_wire_op(&self.objects, wl_surface_id, msg, held_refs, None);
                }
                self.enqueue_wl_to_host(msg.object_id, msg.opcode, msg.payload)
            }
            _ => self.enqueue_wl_to_host(msg.object_id, msg.opcode, msg.payload),
        }
    }

    fn handle_viewport_request(
        &mut self,
        interface: Interface,
        msg: WireMessage,
    ) -> Result<(), BridgeError> {
        match (interface, msg.opcode) {
            (Interface::WpViewporter, WP_VIEWPORTER_REQ_GET_VIEWPORT) => {
                let mut ar = ArgReader::new(&msg.payload);
                let viewport_id = ar.read_u32().map_err(BridgeError::Wire)?;
                let wl_surface_id = ar.read_u32().map_err(BridgeError::Wire)?;
                if let Some(old_surface) = self.viewports.insert(viewport_id, wl_surface_id) {
                    vm_log::log!(
                        "viewport {viewport_id} reassigned from {old_surface} to {wl_surface_id}"
                    );
                }
                self.enqueue_wl_to_host(msg.object_id, msg.opcode, msg.payload)
            }
            (Interface::WpViewport, WP_VIEWPORT_REQ_DESTROY) => {
                if self.viewports.remove(&msg.object_id).is_none() {
                    vm_log::log!("destroyed untracked viewport {}", msg.object_id);
                }
                if let Some(payload) = self.hold_destroy_if_referenced(
                    msg.object_id,
                    msg.opcode,
                    msg.payload,
                    HeldDestroyKind::Other,
                )? {
                    self.enqueue_wl_to_host(msg.object_id, msg.opcode, payload)
                } else {
                    Ok(())
                }
            }
            (
                Interface::WpViewport,
                WP_VIEWPORT_REQ_SET_SOURCE | WP_VIEWPORT_REQ_SET_DESTINATION,
            ) => {
                if let Some(&wl_surface_id) = self.viewports.get(&msg.object_id) {
                    if let Some(xwm) =
                        unready_surface_xwm(&self.objects, &mut self.xwm, wl_surface_id)
                    {
                        let held_refs = vec![msg.object_id];
                        return xwm.defer_wire_op(
                            &self.objects,
                            wl_surface_id,
                            msg,
                            held_refs,
                            None,
                        );
                    }
                }
                self.enqueue_wl_to_host(msg.object_id, msg.opcode, msg.payload)
            }
            _ => self.enqueue_wl_to_host(msg.object_id, msg.opcode, msg.payload),
        }
    }

    fn handle_presentation_request(&mut self, msg: WireMessage) -> Result<(), BridgeError> {
        match msg.opcode {
            WP_PRESENTATION_REQ_DESTROY => {
                if let Some(payload) = self.hold_destroy_if_referenced(
                    msg.object_id,
                    msg.opcode,
                    msg.payload,
                    HeldDestroyKind::Other,
                )? {
                    self.enqueue_wl_to_host(msg.object_id, msg.opcode, payload)
                } else {
                    Ok(())
                }
            }
            WP_PRESENTATION_REQ_FEEDBACK => {
                let mut ar = ArgReader::new(&msg.payload);
                let wl_surface_id = ar.read_u32().map_err(BridgeError::Wire)?;
                let internal_fb_id = ar.read_u32().map_err(BridgeError::Wire)?;
                ar.finish().map_err(BridgeError::Wire)?;
                if let Some(xwm) = unready_surface_xwm(&self.objects, &mut self.xwm, wl_surface_id)
                {
                    let wire_object_id = xwm.id_map.to_wire(msg.object_id)?;
                    let wire_surface = xwm.id_map.to_wire(wl_surface_id)?;
                    xwm.push_deferred_op(
                        wl_surface_id,
                        DeferredSurfaceOp {
                            wire_object_id,
                            opcode: msg.opcode,
                            payload: DeferredPayload::PresentationFeedback {
                                wire_surface,
                                internal_fb_id,
                            },
                            held_refs: vec![msg.object_id],
                            commit_sync: None,
                        },
                    );
                    return Ok(());
                }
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
        let surface_id = msg.object_id;
        match msg.opcode {
            WL_SURFACE_REQ_ATTACH => {
                let mut ar = ArgReader::new(&msg.payload);
                let buffer_id = ar.read_u32().map_err(BridgeError::Wire)?;
                self.surfaces.entry(surface_id).or_default().buffer =
                    (buffer_id != 0).then_some(buffer_id);
                if let Some(xwm) = unready_surface_xwm(&self.objects, &mut self.xwm, surface_id) {
                    let held_refs = if buffer_id != 0 {
                        vec![buffer_id]
                    } else {
                        Vec::new()
                    };
                    return xwm.defer_wire_op(&self.objects, surface_id, msg, held_refs, None);
                }
                self.enqueue_wl_to_host(surface_id, msg.opcode, msg.payload)
            }
            WL_SURFACE_REQ_FRAME | WL_SURFACE_REQ_GET_RELEASE => {
                if let Some(xwm) = unready_surface_xwm(&self.objects, &mut self.xwm, surface_id) {
                    let mut ar = ArgReader::new(&msg.payload);
                    let internal_cb_id = ar.read_u32().map_err(BridgeError::Wire)?;
                    ar.finish().map_err(BridgeError::Wire)?;
                    let wire_object_id = xwm.id_map.to_wire(surface_id)?;
                    xwm.push_deferred_op(
                        surface_id,
                        DeferredSurfaceOp {
                            wire_object_id,
                            opcode: msg.opcode,
                            payload: DeferredPayload::SurfaceCallback { internal_cb_id },
                            held_refs: Vec::new(),
                            commit_sync: None,
                        },
                    );
                    return Ok(());
                }
                self.enqueue_wl_to_host(surface_id, msg.opcode, msg.payload)
            }
            WL_SURFACE_REQ_SET_OPAQUE_REGION | WL_SURFACE_REQ_SET_INPUT_REGION => {
                if let Some(xwm) = unready_surface_xwm(&self.objects, &mut self.xwm, surface_id) {
                    let mut ar = ArgReader::new(&msg.payload);
                    let region_id = ar.read_u32().map_err(BridgeError::Wire)?;
                    ar.finish().map_err(BridgeError::Wire)?;
                    let held_refs = if region_id != 0 {
                        vec![region_id]
                    } else {
                        Vec::new()
                    };
                    return xwm.defer_wire_op(&self.objects, surface_id, msg, held_refs, None);
                }
                self.enqueue_wl_to_host(surface_id, msg.opcode, msg.payload)
            }
            WL_SURFACE_REQ_COMMIT => {
                let commit_sync = self.take_surface_commit_sync(surface_id)?;
                if let Some(xwm) = unready_surface_xwm(&self.objects, &mut self.xwm, surface_id) {
                    let held_refs = commit_sync
                        .as_ref()
                        .and_then(|sync| sync.buffer)
                        .map(|(buf_id, _)| vec![buf_id])
                        .unwrap_or_default();
                    return xwm.defer_wire_op(
                        &self.objects,
                        surface_id,
                        msg,
                        held_refs,
                        commit_sync,
                    );
                }
                if let Some(sync) = commit_sync {
                    self.run_commit_sync(sync)?;
                }
                self.enqueue_wl_to_host(surface_id, msg.opcode, msg.payload)
            }
            WL_SURFACE_REQ_DESTROY => self.handle_surface_destroy(msg),
            _ => {
                if let Some(xwm) = unready_surface_xwm(&self.objects, &mut self.xwm, surface_id) {
                    return xwm.defer_wire_op(&self.objects, surface_id, msg, Vec::new(), None);
                }
                self.enqueue_wl_to_host(surface_id, msg.opcode, msg.payload)
            }
        }
    }

    fn handle_surface_destroy(&mut self, msg: WireMessage) -> Result<(), BridgeError> {
        let surface_id = msg.object_id;
        if self.surfaces.remove(&surface_id).is_none() {
            debug_assert!(!self.surfaces.contains_key(&surface_id));
        }
        let synthetic_win = if let Some(xwm) = self.xwm.as_mut() {
            set_remove(&mut xwm.ready_surfaces, &surface_id);
            xwm.pending_attaches
                .retain(|item| item.wl_surface_id != surface_id);
            xwm.remove_window_by_surface(surface_id)
        } else {
            None
        };
        self.discard_deferred_surface_ops(surface_id)?;
        if let Some(win) = synthetic_win {
            self.destroy_synthetic_window(win)?;
        }
        self.enqueue_wl_to_host(surface_id, msg.opcode, msg.payload)
    }

    fn is_live_surface(&self, surface_id: u32) -> bool {
        self.objects
            .get(&surface_id)
            .is_some_and(|entry| entry.interface == Interface::WlSurface && !entry.client_destroyed)
    }

    fn mark_object_destroyed(&mut self, object_id: u32) {
        if let Some(entry) = self.objects.get_mut(&object_id) {
            entry.client_destroyed = true;
        }
    }

    fn hold_destroy_if_referenced(
        &mut self,
        object_id: u32,
        opcode: u16,
        payload: Vec<u8>,
        kind: HeldDestroyKind,
    ) -> Result<Option<Vec<u8>>, BridgeError> {
        let is_referenced = self
            .xwm
            .as_ref()
            .is_some_and(|xwm| xwm.deferred_refcounts.contains_key(&object_id));
        if !is_referenced {
            return Ok(Some(payload));
        }
        let (wire_object_id, wire_payload) = self.translate_to_wire(object_id, opcode, payload)?;
        if let Some(xwm) = self.xwm.as_mut() {
            let prev = xwm.held_destroys.insert(
                object_id,
                HeldDestroy {
                    wire_object_id,
                    opcode,
                    payload: wire_payload,
                    kind,
                },
            );
            debug_assert!(prev.is_none());
        }
        Ok(None)
    }

    fn release_deferred_refs(&mut self, held_refs: Vec<u32>) -> Result<(), BridgeError> {
        let mut to_flush = Vec::new();
        if let Some(xwm) = self.xwm.as_mut() {
            for ref_id in held_refs {
                let mut hit_zero = false;
                if let Some(count) = xwm.deferred_refcounts.get_mut(&ref_id) {
                    *count -= 1;
                    if *count == 0 {
                        hit_zero = true;
                    }
                }
                if hit_zero {
                    let removed_count = xwm.deferred_refcounts.remove(&ref_id);
                    debug_assert_eq!(removed_count, Some(0));
                    if let Some(held) = xwm.held_destroys.remove(&ref_id) {
                        to_flush.push(held);
                    }
                }
            }
        }
        for held in to_flush {
            self.finish_held_destroy(held)?;
        }
        Ok(())
    }

    fn finish_held_destroy(&mut self, held: HeldDestroy) -> Result<(), BridgeError> {
        match held.kind {
            HeldDestroyKind::WlBuffer { internal_id } => {
                if let Some(tokens) = self.dmabuf_buffers.remove(&internal_id) {
                    self.release_buffer_tokens(&tokens)?;
                }
                let removed_shm = self.shm_buffers.remove(&internal_id);
                drop(removed_shm);
            }
            HeldDestroyKind::SyncobjTimeline { internal_id } => {
                if let Some(tl) = self.syncobj_timelines.remove(&internal_id) {
                    let exporter = self
                        .exporter
                        .as_mut()
                        .ok_or(BridgeError::ExporterUnavailable)?;
                    exporter
                        .release_timeline(tl.token, tl.drm_handle)
                        .map_err(BridgeError::Export)?;
                }
            }
            HeldDestroyKind::Other => {}
        }
        self.enqueue_translated_wl_to_host(held.wire_object_id, held.opcode, held.payload)
    }

    fn enqueue_client_delete_id(&mut self, internal_id: u32) -> Result<(), BridgeError> {
        let mut aw = ArgWriter::new();
        aw.write_u32(internal_id);
        self.client_writer
            .enqueue(WireMessage {
                object_id: WL_DISPLAY_ID,
                opcode: WL_DISPLAY_EVENT_DELETE_ID,
                payload: aw.into_bytes(),
                fds: Vec::new(),
            })
            .map_err(BridgeError::Wire)
    }

    fn discard_deferred_surface_ops(&mut self, surface_id: u32) -> Result<(), BridgeError> {
        let deferred = self
            .xwm
            .as_mut()
            .and_then(|xwm| xwm.deferred_surface_ops.remove(&surface_id));
        let Some(ops) = deferred else {
            return Ok(());
        };
        let mut all_refs = Vec::new();
        for op in ops {
            match op.payload {
                DeferredPayload::Wire(_) => {}
                DeferredPayload::SurfaceCallback { internal_cb_id } => {
                    let removed = self.objects.remove(&internal_cb_id);
                    debug_assert!(removed.is_some());
                    let mut aw = ArgWriter::new();
                    aw.write_u32(0);
                    self.client_writer
                        .enqueue(WireMessage {
                            object_id: internal_cb_id,
                            opcode: WL_CALLBACK_EVENT_DONE,
                            payload: aw.into_bytes(),
                            fds: Vec::new(),
                        })
                        .map_err(BridgeError::Wire)?;
                    self.enqueue_client_delete_id(internal_cb_id)?;
                }
                DeferredPayload::PresentationFeedback { internal_fb_id, .. } => {
                    let removed = self.objects.remove(&internal_fb_id);
                    debug_assert!(removed.is_some());
                    self.client_writer
                        .enqueue(WireMessage {
                            object_id: internal_fb_id,
                            opcode: WP_PRESENTATION_FEEDBACK_EVENT_DISCARDED,
                            payload: Vec::new(),
                            fds: Vec::new(),
                        })
                        .map_err(BridgeError::Wire)?;
                    self.enqueue_client_delete_id(internal_fb_id)?;
                }
            }
            all_refs.extend(op.held_refs);
        }
        self.release_deferred_refs(all_refs)
    }

    fn mark_surface_ready(&mut self, surface_id: u32) -> Result<(), BridgeError> {
        let deferred = {
            let Some(xwm) = self.xwm.as_mut() else {
                return Ok(());
            };
            set_insert(&mut xwm.ready_surfaces, surface_id);
            xwm.deferred_surface_ops.remove(&surface_id)
        };
        let Some(ops) = deferred else {
            return Ok(());
        };
        let mut all_refs = Vec::new();
        for op in ops {
            if let Some(commit_sync) = op.commit_sync {
                self.run_commit_sync(commit_sync)?;
            }
            let wire_payload = match op.payload {
                DeferredPayload::Wire(bytes) => bytes,
                DeferredPayload::SurfaceCallback { internal_cb_id } => {
                    let wire_cb_id = self.alloc_wire_id(internal_cb_id)?;
                    let mut aw = ArgWriter::new();
                    aw.write_u32(wire_cb_id);
                    aw.into_bytes()
                }
                DeferredPayload::PresentationFeedback {
                    wire_surface,
                    internal_fb_id,
                } => {
                    let wire_fb_id = self.alloc_wire_id(internal_fb_id)?;
                    let mut aw = ArgWriter::new();
                    aw.write_u32(wire_surface);
                    aw.write_u32(wire_fb_id);
                    aw.into_bytes()
                }
            };
            self.enqueue_translated_wl_to_host(op.wire_object_id, op.opcode, wire_payload)?;
            all_refs.extend(op.held_refs);
        }
        self.release_deferred_refs(all_refs)
    }

    fn destroy_synthetic_window(&mut self, win: SyntheticWindow) -> Result<(), BridgeError> {
        self.mark_object_destroyed(win.xdg_toplevel);
        self.mark_object_destroyed(win.xdg_surface);
        self.enqueue_wl_to_host(win.xdg_toplevel, XDG_TOPLEVEL_REQ_DESTROY, Vec::new())?;
        self.enqueue_wl_to_host(win.xdg_surface, XDG_SURFACE_REQ_DESTROY, Vec::new())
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

        let wire_params_id = self.to_wire_id(msg.object_id)?;
        self.host_writer
            .enqueue(&GuestToHost::DmabufAdd {
                params_id: wire_params_id,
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

        let wire_manager_id = self.to_wire_id(msg.object_id)?;
        let wire_timeline_id = self.alloc_wire_id(timeline_id)?;
        self.host_writer
            .enqueue(&GuestToHost::SyncobjImportTimeline {
                manager_id: wire_manager_id,
                timeline_id: wire_timeline_id,
                token,
            })
            .map_err(BridgeError::Vsock)
    }

    fn record_syncobj_point(
        &mut self,
        syncobj_surface_id: u32,
        payload: &[u8],
        is_acquire: bool,
    ) -> Result<(u32, u32), BridgeError> {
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
        Ok((wl_surface_id, timeline_id))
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

        let wire_shm_id = self.to_wire_id(msg.object_id)?;
        let wire_pool_id = self.alloc_wire_id(pool_id)?;
        self.host_writer
            .enqueue(&GuestToHost::ShmCreatePool {
                shm_id: wire_shm_id,
                pool_id: wire_pool_id,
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
                backing_fd: Arc::clone(&pool.fd),
                offset: offset_u32,
                byte_len,
            },
        );
        drop(prev);
        Ok(())
    }

    fn take_surface_commit_sync(
        &mut self,
        surface_id: u32,
    ) -> Result<Option<DeferredCommitSync>, BridgeError> {
        let Some(surface) = self.surfaces.get_mut(&surface_id) else {
            return Ok(None);
        };
        let pending_buffer = surface.buffer.take();
        let pending_acquire = surface.acquire.take();
        let pending_release = surface.release.take();
        if pending_buffer.is_none() && pending_acquire.is_none() && pending_release.is_none() {
            return Ok(None);
        }
        let buffer = match pending_buffer {
            Some(buf_id) => {
                let wire_shm_id = if self.shm_buffers.contains_key(&buf_id) {
                    Some(self.to_wire_id(buf_id)?)
                } else {
                    None
                };
                Some((buf_id, wire_shm_id))
            }
            None => None,
        };
        Ok(Some(DeferredCommitSync {
            buffer,
            acquire: pending_acquire,
            release: pending_release,
        }))
    }

    fn run_commit_sync(&mut self, sync: DeferredCommitSync) -> Result<(), BridgeError> {
        if let Some((buffer_id, wire_shm_id)) = sync.buffer {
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
                let base_offset = shm.offset;
                let total_len = shm.byte_len;
                let backing_fd = Arc::clone(&shm.backing_fd);
                let wire_buffer_id = match wire_shm_id {
                    Some(id) => id,
                    None => self.to_wire_id(buffer_id)?,
                };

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
                        .enqueue(&GuestToHost::ShmBufferWrite {
                            buffer_id: wire_buffer_id,
                            offset: chunk_offset,
                            bytes,
                        })
                        .map_err(BridgeError::Vsock)?;
                    written += chunk_len;
                }
            }
        }

        if let Some((token, point)) = sync.acquire {
            let exporter = self
                .exporter
                .as_mut()
                .ok_or(BridgeError::ExporterUnavailable)?;
            exporter
                .signal_acquire(token, point)
                .map_err(BridgeError::Export)?;
        }

        if let Some((token, point)) = sync.release {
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

    fn to_wire_id(&self, internal_id: u32) -> Result<u32, BridgeError> {
        match &self.xwm {
            Some(xwm) => xwm.id_map.to_wire(internal_id),
            None => Ok(internal_id),
        }
    }

    fn alloc_wire_id(&mut self, internal_id: u32) -> Result<u32, BridgeError> {
        match &mut self.xwm {
            Some(xwm) => xwm.id_map.alloc(internal_id),
            None => Ok(internal_id),
        }
    }

    fn to_internal_id(&self, wire_id: u32) -> Result<u32, BridgeError> {
        match &self.xwm {
            Some(xwm) => xwm.id_map.to_internal(wire_id),
            None => Ok(wire_id),
        }
    }

    fn translate_to_wire(
        &mut self,
        object_id: u32,
        opcode: u16,
        payload: Vec<u8>,
    ) -> Result<(u32, Vec<u8>), BridgeError> {
        let Some(xwm) = self.xwm.as_mut() else {
            return Ok((object_id, payload));
        };
        xwm.translate_request(&self.objects, object_id, opcode, payload)
    }

    fn enqueue_wl_to_host(
        &mut self,
        object_id: u32,
        opcode: u16,
        payload: Vec<u8>,
    ) -> Result<(), BridgeError> {
        let (wire_object_id, wire_payload) = self.translate_to_wire(object_id, opcode, payload)?;
        self.enqueue_translated_wl_to_host(wire_object_id, opcode, wire_payload)
    }

    fn enqueue_translated_wl_to_host(
        &mut self,
        wire_object_id: u32,
        opcode: u16,
        wire_payload: Vec<u8>,
    ) -> Result<(), BridgeError> {
        self.host_writer
            .enqueue(&GuestToHost::WlMessage {
                object_id: wire_object_id,
                opcode,
                payload: wire_payload,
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
                let internal_id = self.to_internal_id(keyboard_id)?;
                let memfd = create_sealed_memfd(c"ivm-keymap", &bytes)?;
                let mut aw = ArgWriter::new();
                aw.write_u32(format);
                aw.write_u32(size);
                self.client_writer
                    .enqueue(WireMessage {
                        object_id: internal_id,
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
                let internal_id = self.to_internal_id(feedback_id)?;
                let memfd = create_sealed_memfd(c"ivm-dmabuf-fmt", &bytes)?;
                let mut aw = ArgWriter::new();
                aw.write_u32(size);
                self.client_writer
                    .enqueue(WireMessage {
                        object_id: internal_id,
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
        wire_object_id: u32,
        opcode: u16,
        mut payload: Vec<u8>,
    ) -> Result<(), BridgeError> {
        let object_id = self.to_internal_id(wire_object_id)?;
        if self.xwm.is_some()
            && (SYNTHETIC_ID_BASE..SERVER_ID_START).contains(&object_id)
        {
            return self.handle_synthetic_event(object_id, opcode, &payload);
        }

        let maybe_iface = self.objects.get(&object_id).map(|entry| entry.interface);
        if let Some(interface) = maybe_iface {
            let inspected = inspect_message(interface, Direction::Event, opcode, &payload)
                .map_err(BridgeError::Schema)?;
            if let Some(xwm) = &self.xwm {
                let allow_unmapped =
                    interface == Interface::WlDisplay && opcode == WL_DISPLAY_EVENT_ERROR;
                payload = rewrite_payload_to_internal(
                    inspected.spec,
                    payload,
                    &xwm.id_map,
                    allow_unmapped,
                )?;
            }
            for &(new_id, new_iface) in &inspected.new_objects {
                if let Some(old_entry) = self.objects.insert(
                    new_id,
                    ObjectEntry {
                        interface: new_iface,
                        client_destroyed: false,
                    },
                ) {
                    vm_log::log!(
                        "host event reused Wayland object ID {new_id} (was {}, now {new_iface})",
                        old_entry.interface
                    );
                }
            }

            match (interface, opcode) {
                (Interface::WlDisplay, WL_DISPLAY_EVENT_DELETE_ID) => {
                    let Some(rewritten) = self.handle_host_delete_id(payload)? else {
                        return Ok(());
                    };
                    payload = rewritten;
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

    fn handle_host_delete_id(&mut self, payload: Vec<u8>) -> Result<Option<Vec<u8>>, BridgeError> {
        let mut ar = ArgReader::new(&payload);
        let wire_deleted_id = ar.read_u32().map_err(BridgeError::Wire)?;
        ar.finish().map_err(BridgeError::Wire)?;
        let deleted_id = if let Some(xwm) = self.xwm.as_mut() {
            let Some(internal_id) = xwm.id_map.free_wire(wire_deleted_id) else {
                vm_log::log!("wl_display.delete_id for untracked wire object {wire_deleted_id}");
                return Ok(None);
            };
            internal_id
        } else {
            wire_deleted_id
        };
        let removed = self.objects.remove(&deleted_id);
        if self.xwm.is_some() && deleted_id >= SYNTHETIC_ID_BASE {
            // Never expose synthetic XWM object deletions to Xwayland.
            debug_assert!(removed.is_some() || !self.objects.contains_key(&deleted_id));
            return Ok(None);
        }
        if removed.is_none() {
            vm_log::log!("wl_display.delete_id for untracked object {deleted_id}");
        }
        if self.xwm.is_some() {
            let mut aw = ArgWriter::new();
            aw.write_u32(deleted_id);
            Ok(Some(aw.into_bytes()))
        } else {
            Ok(Some(payload))
        }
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

        let (bind_xdg, bind_subcomp) = match self.xwm.as_ref() {
            Some(xwm) => (
                iface_name == "xdg_wm_base" && !xwm.xdg_wm_base_bound,
                iface_name == "wl_subcompositor" && !xwm.subcompositor_bound,
            ),
            None => (false, false),
        };

        let mut bound_xdg_now = false;
        if bind_xdg {
            let bind_version = version.clamp(1, 7);
            let mut aw = ArgWriter::new();
            aw.write_u32(name);
            aw.write_new_id_untyped("xdg_wm_base", bind_version, SYNTHETIC_XDG_WM_BASE_ID)
                .map_err(BridgeError::Wire)?;
            self.enqueue_wl_to_host(registry_id, WL_REGISTRY_REQ_BIND, aw.into_bytes())?;
            let prev = self.objects.insert(
                SYNTHETIC_XDG_WM_BASE_ID,
                ObjectEntry {
                    interface: Interface::XdgWmBase,
                    client_destroyed: false,
                },
            );
            debug_assert!(prev.is_none());
            if let Some(xwm) = self.xwm.as_mut() {
                xwm.xdg_wm_base_bound = true;
            }
            bound_xdg_now = true;
        } else if bind_subcomp {
            let mut aw = ArgWriter::new();
            aw.write_u32(name);
            aw.write_new_id_untyped("wl_subcompositor", 1, SYNTHETIC_SUBCOMPOSITOR_ID)
                .map_err(BridgeError::Wire)?;
            self.enqueue_wl_to_host(registry_id, WL_REGISTRY_REQ_BIND, aw.into_bytes())?;
            let prev = self.objects.insert(
                SYNTHETIC_SUBCOMPOSITOR_ID,
                ObjectEntry {
                    interface: Interface::WlSubcompositor,
                    client_destroyed: false,
                },
            );
            debug_assert!(prev.is_none());
            if let Some(xwm) = self.xwm.as_mut() {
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
        let Some(interface) = self.objects.get(&object_id).map(|entry| entry.interface) else {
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
                ar.finish().map_err(BridgeError::Wire)?;
                let mut aw = ArgWriter::new();
                aw.write_u32(serial);
                self.enqueue_wl_to_host(object_id, XDG_SURFACE_REQ_ACK_CONFIGURE, aw.into_bytes())?;
                let wl_surface_id = self
                    .xwm
                    .as_ref()
                    .and_then(|x| x.xdg_surface_to_wl.get(&object_id).copied());
                if let Some(surface_id) = wl_surface_id {
                    self.mark_surface_ready(surface_id)?;
                }
                Ok(())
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
                        if !self.is_live_surface(wl_surface_id) {
                            vm_log::log!(
                                "ignoring XWM override-redirect attach for unknown or destroyed wl_surface {wl_surface_id}"
                            );
                            continue;
                        }
                        self.mark_surface_ready(wl_surface_id)?;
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
                        .map(|w| w.xdg_toplevel);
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
                        x.pending_attaches
                            .retain(|item| item.x11_window != x11_window);
                        x.remove_window_by_x11(x11_window)
                    });
                    if let Some(win) = removed {
                        self.destroy_synthetic_window(win)?;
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
        if !self.is_live_surface(wl_surface_id) {
            vm_log::log!("ignoring XWM attach for unknown or destroyed wl_surface {wl_surface_id}");
            return Ok(());
        }
        let Some(xwm) = self.xwm.as_mut() else {
            return Ok(());
        };
        if xwm.by_x11_window.contains_key(&x11_window)
            || xwm.wl_surface_to_x11.contains_key(&wl_surface_id)
        {
            return Ok(());
        }
        let xdg_surface_id = xwm.alloc_id()?;
        let xdg_toplevel_id = xwm.alloc_id()?;

        let prev_win = xwm.by_x11_window.insert(
            x11_window,
            SyntheticWindow {
                wl_surface: wl_surface_id,
                xdg_surface: xdg_surface_id,
                xdg_toplevel: xdg_toplevel_id,
            },
        );
        debug_assert!(prev_win.is_none());
        let prev_rev = xwm.toplevel_to_x11.insert(xdg_toplevel_id, x11_window);
        debug_assert!(prev_rev.is_none());
        let prev_surf_rev = xwm.xdg_surface_to_wl.insert(xdg_surface_id, wl_surface_id);
        debug_assert!(prev_surf_rev.is_none());
        let prev_wl_rev = xwm.wl_surface_to_x11.insert(wl_surface_id, x11_window);
        debug_assert!(prev_wl_rev.is_none());

        let prev_surf = self.objects.insert(
            xdg_surface_id,
            ObjectEntry {
                interface: Interface::XdgSurface,
                client_destroyed: false,
            },
        );
        debug_assert!(prev_surf.is_none());
        let prev_top = self.objects.insert(
            xdg_toplevel_id,
            ObjectEntry {
                interface: Interface::XdgToplevel,
                client_destroyed: false,
            },
        );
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

fn unready_surface_xwm<'a>(
    objects: &HashMap<u32, ObjectEntry>,
    xwm: &'a mut Option<XwmState>,
    surface_id: u32,
) -> Option<&'a mut XwmState> {
    let live = objects
        .get(&surface_id)
        .is_some_and(|entry| entry.interface == Interface::WlSurface && !entry.client_destroyed);
    if !live {
        return None;
    }
    xwm.as_mut()
        .filter(|state| !state.ready_surfaces.contains(&surface_id))
}

fn set_insert<T: Eq + std::hash::Hash + Copy>(set: &mut HashSet<T>, value: T) {
    if !set.insert(value) {
        debug_assert!(set.contains(&value));
    }
}

fn set_remove<T: Eq + std::hash::Hash>(set: &mut HashSet<T>, value: &T) {
    if set.remove(value) {
        debug_assert!(!set.contains(value));
    }
}

fn has_object_id_arg(msg_spec: &MessageSpec) -> bool {
    msg_spec.args.iter().any(|arg| {
        matches!(
            arg,
            ArgKind::Object { .. } | ArgKind::NewId(_) | ArgKind::NewIdUntyped
        )
    })
}

fn rewrite_payload_to_wire(
    msg_spec: &MessageSpec,
    payload: Vec<u8>,
    id_map: &mut WireIdMap,
) -> Result<Vec<u8>, BridgeError> {
    if !has_object_id_arg(msg_spec) {
        return Ok(payload);
    }
    let mut ar = ArgReader::new(&payload);
    let mut aw = ArgWriter::new();
    for &arg in msg_spec.args {
        match arg {
            ArgKind::Int | ArgKind::Uint | ArgKind::Fixed => {
                aw.write_u32(ar.read_u32().map_err(BridgeError::Wire)?);
            }
            ArgKind::String { allow_null: true } => {
                let s = ar.read_optional_string().map_err(BridgeError::Wire)?;
                aw.write_optional_string(s).map_err(BridgeError::Wire)?;
            }
            ArgKind::String { allow_null: false } => {
                let s = ar.read_string().map_err(BridgeError::Wire)?;
                aw.write_string(s).map_err(BridgeError::Wire)?;
            }
            ArgKind::Object { .. } => {
                let internal_id = ar.read_u32().map_err(BridgeError::Wire)?;
                aw.write_u32(id_map.to_wire(internal_id)?);
            }
            ArgKind::NewId(_) => {
                let internal_id = ar.read_u32().map_err(BridgeError::Wire)?;
                aw.write_u32(id_map.alloc(internal_id)?);
            }
            ArgKind::NewIdUntyped => {
                let (iface, version, internal_id) =
                    ar.read_new_id_untyped().map_err(BridgeError::Wire)?;
                let wire_id = id_map.alloc(internal_id)?;
                aw.write_new_id_untyped(iface, version, wire_id)
                    .map_err(BridgeError::Wire)?;
            }
            ArgKind::Array => {
                let arr = ar.read_array().map_err(BridgeError::Wire)?;
                aw.write_array(arr).map_err(BridgeError::Wire)?;
            }
            ArgKind::Fd => {}
        }
    }
    ar.finish().map_err(BridgeError::Wire)?;
    Ok(aw.into_bytes())
}

fn rewrite_payload_to_internal(
    msg_spec: &MessageSpec,
    payload: Vec<u8>,
    id_map: &WireIdMap,
    allow_unmapped_object: bool,
) -> Result<Vec<u8>, BridgeError> {
    if !has_object_id_arg(msg_spec) {
        return Ok(payload);
    }
    let mut ar = ArgReader::new(&payload);
    let mut aw = ArgWriter::new();
    for &arg in msg_spec.args {
        match arg {
            ArgKind::Int | ArgKind::Uint | ArgKind::Fixed => {
                aw.write_u32(ar.read_u32().map_err(BridgeError::Wire)?);
            }
            ArgKind::String { allow_null: true } => {
                let s = ar.read_optional_string().map_err(BridgeError::Wire)?;
                aw.write_optional_string(s).map_err(BridgeError::Wire)?;
            }
            ArgKind::String { allow_null: false } => {
                let s = ar.read_string().map_err(BridgeError::Wire)?;
                aw.write_string(s).map_err(BridgeError::Wire)?;
            }
            ArgKind::Object { .. } => {
                let wire_id = ar.read_u32().map_err(BridgeError::Wire)?;
                let internal_id = if allow_unmapped_object {
                    id_map.to_internal(wire_id).unwrap_or(WL_DISPLAY_ID)
                } else {
                    id_map.to_internal(wire_id)?
                };
                aw.write_u32(internal_id);
            }
            ArgKind::NewId(_) => {
                let wire_id = ar.read_u32().map_err(BridgeError::Wire)?;
                aw.write_u32(id_map.to_internal(wire_id)?);
            }
            ArgKind::NewIdUntyped => {
                let (iface, version, wire_id) =
                    ar.read_new_id_untyped().map_err(BridgeError::Wire)?;
                let internal_id = id_map.to_internal(wire_id)?;
                aw.write_new_id_untyped(iface, version, internal_id)
                    .map_err(BridgeError::Wire)?;
            }
            ArgKind::Array => {
                let arr = ar.read_array().map_err(BridgeError::Wire)?;
                aw.write_array(arr).map_err(BridgeError::Wire)?;
            }
            ArgKind::Fd => {}
        }
    }
    ar.finish().map_err(BridgeError::Wire)?;
    Ok(aw.into_bytes())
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
        DMABUF_PARAMS_REQ_CREATE_IMMED, SYNCOBJ_MANAGER_REQ_GET_SURFACE,
        SYNCOBJ_MANAGER_REQ_IMPORT_TIMELINE, SYNCOBJ_SURFACE_REQ_SET_ACQUIRE_POINT,
        WL_BUFFER_REQ_DESTROY, WL_CALLBACK_EVENT_DONE, WL_DISPLAY_EVENT_DELETE_ID,
        WL_DISPLAY_EVENT_ERROR, WL_DISPLAY_ID, WL_KEYBOARD_EVENT_KEYMAP, WL_MAP_MAX_OBJECTS,
        WL_REGION_REQ_DESTROY,
        WL_REGISTRY_EVENT_GLOBAL, WL_SHM_POOL_REQ_CREATE_BUFFER, WL_SHM_POOL_REQ_DESTROY,
        WL_SHM_REQ_CREATE_POOL, WL_SUBCOMPOSITOR_REQ_GET_SUBSURFACE, WL_SURFACE_REQ_ATTACH,
        WL_SURFACE_REQ_COMMIT, WL_SURFACE_REQ_DESTROY, WL_SURFACE_REQ_FRAME,
        WL_SURFACE_REQ_SET_OPAQUE_REGION, WP_PRESENTATION_REQ_FEEDBACK,
        WP_VIEWPORTER_REQ_GET_VIEWPORT, WP_VIEWPORT_REQ_SET_DESTINATION,
        XDG_SURFACE_EVENT_CONFIGURE, XDG_SURFACE_REQ_ACK_CONFIGURE, XDG_SURFACE_REQ_DESTROY,
        XDG_SURFACE_REQ_GET_TOPLEVEL, XDG_TOPLEVEL_EVENT_CLOSE, XDG_TOPLEVEL_EVENT_CONFIGURE,
        XDG_TOPLEVEL_REQ_DESTROY, XDG_WM_BASE_EVENT_PING, XDG_WM_BASE_REQ_GET_XDG_SURFACE,
        XDG_WM_BASE_REQ_PONG,
    };
    use crate::ioctl::{DisplayExporter, ExportError};
    use crate::xwm::{xwm_channel_pair, BridgeToXwm, XwmBridgeHandle, XwmChannel, XwmToBridge};

    const WL_SURFACE_REQ_DAMAGE: u16 = 2;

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
            let exporter: Option<Box<dyn DisplayExporter>> =
                Some(Box::new(MockExporter::new(rdev, Arc::clone(&log))));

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

        fn recv_guest_wl(
            &mut self,
            expected_obj: u32,
            expected_op: u16,
        ) -> Result<Vec<u8>, Box<dyn Error>> {
            match self.recv_guest()? {
                GuestToHost::WlMessage {
                    object_id,
                    opcode,
                    payload,
                } if object_id == expected_obj && opcode == expected_op => Ok(payload),
                other => Err(format!(
                    "expected WlMessage({expected_obj}, {expected_op}), got {other:?}"
                )
                .into()),
            }
        }

        fn send_u32_wl(
            &mut self,
            object_id: u32,
            opcode: u16,
            args: &[u32],
        ) -> Result<(), Box<dyn Error>> {
            let mut aw = ArgWriter::new();
            for &val in args {
                aw.write_u32(val);
            }
            self.send_wl(WireMessage {
                object_id,
                opcode,
                payload: aw.into_bytes(),
                fds: Vec::new(),
            })
        }

        fn send_u32_req(&mut self, object_id: u32, opcode: u16, args: &[u32]) -> Result<(), Box<dyn Error>> {
            self.send_u32_wl(object_id, opcode, args)?;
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
            GuestToHost::ShmBufferWrite {
                buffer_id: 31,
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

    struct XwmSetupIds {
        wm_base: u32,
        surface: u32,
        toplevel: u32,
    }

    fn advertise_xwm_global(
        rig: &mut TestRig,
        name: u32,
        iface: &str,
        ver: u32,
    ) -> Result<u32, Box<dyn Error>> {
        let mut gw = ArgWriter::new();
        gw.write_u32(name);
        gw.write_string(iface)?;
        gw.write_u32(ver);
        rig.send_host(&HostToGuest::WlMessage {
            object_id: 2,
            opcode: WL_REGISTRY_EVENT_GLOBAL,
            payload: gw.into_bytes(),
        })?;
        assert_eq!(rig.recv_wl(0)?.opcode, WL_REGISTRY_EVENT_GLOBAL);
        let GuestToHost::WlMessage {
            object_id: 2,
            opcode: 0,
            payload: bind_payload,
        } = rig.recv_guest()?
        else {
            return Err(format!("expected synthetic {iface} bind").into());
        };
        let mut bar = ArgReader::new(&bind_payload);
        assert_eq!(bar.read_u32()?, name);
        let (got_iface, got_ver, wire_id) = bar.read_new_id_untyped()?;
        assert_eq!((got_iface, got_ver), (iface, ver));
        assert!(wire_id < WL_MAP_MAX_OBJECTS);
        bar.finish()?;
        Ok(wire_id)
    }

    fn bind_guest_global(
        rig: &mut TestRig,
        name: u32,
        iface: &str,
        ver: u32,
        guest_id: u32,
    ) -> Result<u32, Box<dyn Error>> {
        let mut bw = ArgWriter::new();
        bw.write_u32(name);
        bw.write_new_id_untyped(iface, ver, guest_id)?;
        rig.send_wl(WireMessage {
            object_id: 2,
            opcode: 0,
            payload: bw.into_bytes(),
            fds: Vec::new(),
        })?;
        let GuestToHost::WlMessage {
            object_id: 2,
            opcode: 0,
            payload,
        } = rig.recv_guest()?
        else {
            return Err(format!("expected {iface} bind").into());
        };
        let mut ar = ArgReader::new(&payload);
        assert_eq!(ar.read_u32()?, name);
        let (_, _, wire_id) = ar.read_new_id_untyped()?;
        assert!(wire_id < WL_MAP_MAX_OBJECTS);
        Ok(wire_id)
    }

    fn create_guest_surface(
        rig: &mut TestRig,
        guest_comp_id: u32,
        wire_comp_id: u32,
        guest_surface_id: u32,
    ) -> Result<u32, Box<dyn Error>> {
        let mut cs = ArgWriter::new();
        cs.write_u32(guest_surface_id);
        rig.send_wl(WireMessage {
            object_id: guest_comp_id,
            opcode: 0,
            payload: cs.into_bytes(),
            fds: Vec::new(),
        })?;
        let GuestToHost::WlMessage {
            object_id: got_comp,
            opcode: 0,
            payload,
        } = rig.recv_guest()?
        else {
            return Err("expected wl_compositor.create_surface".into());
        };
        assert_eq!(got_comp, wire_comp_id);
        let wire_id = ArgReader::new(&payload).read_u32()?;
        assert!(wire_id < WL_MAP_MAX_OBJECTS);
        Ok(wire_id)
    }

    fn expect_synthetic_toplevel_create(
        rig: &mut TestRig,
        wire_wm_base: u32,
        wire_wl_surface: u32,
        expected_xdg_surface: u32,
        expected_xdg_toplevel: u32,
    ) -> Result<(u32, u32), Box<dyn Error>> {
        let xdg_surface_id = match rig.recv_guest()? {
            GuestToHost::WlMessage {
                object_id,
                opcode: XDG_WM_BASE_REQ_GET_XDG_SURFACE,
                payload,
            } => {
                assert_eq!(object_id, wire_wm_base);
                let mut r = ArgReader::new(&payload);
                let sid = r.read_u32()?;
                assert_eq!(r.read_u32()?, wire_wl_surface);
                assert_eq!(sid, expected_xdg_surface);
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
                let tid = ArgReader::new(&payload).read_u32()?;
                assert_eq!(tid, expected_xdg_toplevel);
                tid
            }
            other => return Err(format!("expected get_toplevel, got {other:?}").into()),
        };
        assert!(matches!(
            rig.recv_guest()?,
            GuestToHost::WlMessage { object_id, opcode: 2, .. } if object_id == xdg_toplevel_id
        ));
        assert!(matches!(
            rig.recv_guest()?,
            GuestToHost::WlMessage { object_id, opcode: 3, .. } if object_id == xdg_toplevel_id
        ));
        assert_eq!(
            rig.recv_guest()?,
            GuestToHost::WlMessage {
                object_id: wire_wl_surface,
                opcode: WL_SURFACE_REQ_COMMIT,
                payload: Vec::new(),
            }
        );
        Ok((xdg_surface_id, xdg_toplevel_id))
    }

    fn setup_xwm_toplevel(
        rig: &mut TestRig,
        xwm_handle: &XwmBridgeHandle,
    ) -> Result<XwmSetupIds, Box<dyn Error>> {
        rig.send_u32_req(1, 1, &[2])?;
        let wm_base_id = advertise_xwm_global(rig, 10, "xdg_wm_base", 6)?;
        assert_eq!(wm_base_id, 3);
        let wire_comp = bind_guest_global(rig, 1, "wl_compositor", 5, 3)?;
        assert_eq!(wire_comp, 4);
        let wire_wl_surface = create_guest_surface(rig, 3, wire_comp, 4)?;
        assert_eq!(wire_wl_surface, 5);

        assert!(xwm_handle.tx.send(XwmToBridge::AttachSurface {
            x11_window: 0x500,
            wl_surface_id: 4,
            title: String::from("X11 App"),
            app_id: String::from("XApp"),
            override_redirect: false,
        }));
        let (surface_id, toplevel_id) =
            expect_synthetic_toplevel_create(rig, wm_base_id, wire_wl_surface, 6, 7)?;
        Ok(XwmSetupIds {
            wm_base: wm_base_id,
            surface: surface_id,
            toplevel: toplevel_id,
        })
    }

    fn ping_pong_barrier(rig: &mut TestRig, wm_base_id: u32, serial: u32) -> Result<(), Box<dyn Error>> {
        rig.send_host(&HostToGuest::WlMessage {
            object_id: wm_base_id,
            opcode: XDG_WM_BASE_EVENT_PING,
            payload: serial.to_ne_bytes().to_vec(),
        })?;
        assert_eq!(
            rig.recv_guest()?,
            GuestToHost::WlMessage {
                object_id: wm_base_id,
                opcode: XDG_WM_BASE_REQ_PONG,
                payload: serial.to_ne_bytes().to_vec(),
            }
        );
        Ok(())
    }

    #[test]
    fn xwm_synthetic_xdg_toplevel_and_event_interception() -> Result<(), Box<dyn Error>> {
        let (xwm_ch, xwm_handle) = xwm_channel_pair()?;
        let mut rig = TestRig::start(None, Some(xwm_ch))?;
        let ids = setup_xwm_toplevel(&mut rig, &xwm_handle)?;
        ping_pong_barrier(&mut rig, ids.wm_base, 777)?;

        let mut tc = ArgWriter::new();
        tc.write_i32(800);
        tc.write_i32(600);
        tc.write_array(&[])?;
        rig.send_host(&HostToGuest::WlMessage {
            object_id: ids.toplevel,
            opcode: XDG_TOPLEVEL_EVENT_CONFIGURE,
            payload: tc.into_bytes(),
        })?;
        rig.send_host(&HostToGuest::WlMessage {
            object_id: ids.surface,
            opcode: XDG_SURFACE_EVENT_CONFIGURE,
            payload: 888u32.to_ne_bytes().to_vec(),
        })?;
        rig.send_host(&HostToGuest::WlMessage {
            object_id: ids.toplevel,
            opcode: XDG_TOPLEVEL_EVENT_CLOSE,
            payload: Vec::new(),
        })?;
        assert_eq!(
            rig.recv_guest()?,
            GuestToHost::WlMessage {
                object_id: ids.surface,
                opcode: XDG_SURFACE_REQ_ACK_CONFIGURE,
                payload: 888u32.to_ne_bytes().to_vec(),
            }
        );

        let mut received_from_bridge = Vec::new();
        for _ in 0..50 {
            received_from_bridge.extend(xwm_handle.rx.drain().0);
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

        // Destroy synthetic window, recycle its wire IDs (6, 7), and verify lowest ID (6) is reused.
        assert!(xwm_handle.tx.send(XwmToBridge::DestroySurface {
            x11_window: 0x500,
        }));
        assert_eq!(
            rig.recv_guest()?,
            GuestToHost::WlMessage {
                object_id: ids.toplevel,
                opcode: XDG_TOPLEVEL_REQ_DESTROY,
                payload: Vec::new(),
            }
        );
        assert_eq!(
            rig.recv_guest()?,
            GuestToHost::WlMessage {
                object_id: ids.surface,
                opcode: XDG_SURFACE_REQ_DESTROY,
                payload: Vec::new(),
            }
        );
        for deleted_wire_id in [ids.toplevel, ids.surface] {
            rig.send_host(&HostToGuest::WlMessage {
                object_id: 1,
                opcode: WL_DISPLAY_EVENT_DELETE_ID,
                payload: deleted_wire_id.to_ne_bytes().to_vec(),
            })?;
        }
        ping_pong_barrier(&mut rig, ids.wm_base, 778)?;

        let reused_wire_id = create_guest_surface(&mut rig, 3, 4, 5)?;
        assert_eq!(reused_wire_id, ids.surface);
        assert_eq!(
            rig.client_rx.read_from(rig.client_sock.as_fd())?,
            ReadStatus::WouldBlock
        );
        rig.finish()
    }

    fn create_guest_shm_buffer(
        rig: &mut TestRig,
        guest_shm: u32,
        wire_shm: u32,
        guest_pool: u32,
        guest_buf: u32,
    ) -> Result<(u32, u32), Box<dyn Error>> {
        let shm_fd = make_memfd_with_bytes(&[0xAA; 16])?;
        let mut cp = ArgWriter::new();
        cp.write_u32(guest_pool);
        cp.write_i32(16);
        rig.send_wl(WireMessage {
            object_id: guest_shm,
            opcode: WL_SHM_REQ_CREATE_POOL,
            payload: cp.into_bytes(),
            fds: vec![shm_fd],
        })?;
        let GuestToHost::ShmCreatePool {
            shm_id,
            pool_id: wire_pool_id,
            size: 16,
        } = rig.recv_guest()?
        else {
            return Err("expected ShmCreatePool".into());
        };
        assert_eq!(shm_id, wire_shm);

        let mut cb = ArgWriter::new();
        cb.write_u32(guest_buf);
        cb.write_i32(0);
        cb.write_i32(2);
        cb.write_i32(2);
        cb.write_i32(8);
        cb.write_u32(0);
        rig.send_wl(WireMessage {
            object_id: guest_pool,
            opcode: WL_SHM_POOL_REQ_CREATE_BUFFER,
            payload: cb.into_bytes(),
            fds: Vec::new(),
        })?;
        let GuestToHost::WlMessage {
            object_id,
            opcode: WL_SHM_POOL_REQ_CREATE_BUFFER,
            payload,
        } = rig.recv_guest()?
        else {
            return Err("expected create_buffer".into());
        };
        assert_eq!(object_id, wire_pool_id);
        Ok((wire_pool_id, ArgReader::new(&payload).read_u32()?))
    }

    #[test]
    fn xwm_defers_premature_surface_attach_damage_and_commit_until_ack_configure(
    ) -> Result<(), Box<dyn Error>> {
        let (xwm_ch, xwm_handle) = xwm_channel_pair()?;
        let mut rig = TestRig::start(None, Some(xwm_ch))?;

        rig.send_u32_req(1, 1, &[2])?;
        let wire_wm_base = advertise_xwm_global(&mut rig, 10, "xdg_wm_base", 6)?;
        let wire_comp = bind_guest_global(&mut rig, 1, "wl_compositor", 5, 3)?;
        let wire_shm = bind_guest_global(&mut rig, 2, "wl_shm", 1, 4)?;
        let wire_surface = create_guest_surface(&mut rig, 3, wire_comp, 5)?;
        let (wire_pool, wire_buffer) = create_guest_shm_buffer(&mut rig, 4, wire_shm, 6, 7)?;
        assert_eq!(
            (wire_wm_base, wire_surface, wire_pool, wire_buffer),
            (3, 6, 7, 8)
        );

        // Premature attach + damage + commit before AttachSurface.
        let mut att = ArgWriter::new();
        att.write_u32(7);
        att.write_i32(0);
        att.write_i32(0);
        rig.send_wl(WireMessage {
            object_id: 5,
            opcode: WL_SURFACE_REQ_ATTACH,
            payload: att.into_bytes(),
            fds: Vec::new(),
        })?;
        let mut dmg = ArgWriter::new();
        for v in [0, 0, 2, 2] {
            dmg.write_i32(v);
        }
        rig.send_wl(WireMessage {
            object_id: 5,
            opcode: WL_SURFACE_REQ_DAMAGE,
            payload: dmg.into_bytes(),
            fds: Vec::new(),
        })?;
        rig.send_wl(WireMessage {
            object_id: 5,
            opcode: WL_SURFACE_REQ_COMMIT,
            payload: Vec::new(),
            fds: Vec::new(),
        })?;

        // AttachSurface emits xdg setup + bufferless commit; attach/damage/shm/commit remain held.
        assert!(xwm_handle.tx.send(XwmToBridge::AttachSurface {
            x11_window: 0x600,
            wl_surface_id: 5,
            title: String::from("Deferred"),
            app_id: String::from("DefApp"),
            override_redirect: false,
        }));
        let (wire_xdg_surface, _) =
            expect_synthetic_toplevel_create(&mut rig, wire_wm_base, wire_surface, 9, 10)?;

        // Host xdg_surface.configure -> ack_configure, then deferred attach, damage, shm write, commit!
        rig.send_host(&HostToGuest::WlMessage {
            object_id: wire_xdg_surface,
            opcode: XDG_SURFACE_EVENT_CONFIGURE,
            payload: 999u32.to_ne_bytes().to_vec(),
        })?;
        assert_eq!(
            rig.recv_guest()?,
            GuestToHost::WlMessage {
                object_id: wire_xdg_surface,
                opcode: XDG_SURFACE_REQ_ACK_CONFIGURE,
                payload: 999u32.to_ne_bytes().to_vec(),
            }
        );
        let GuestToHost::WlMessage {
            object_id: att_obj,
            opcode: WL_SURFACE_REQ_ATTACH,
            payload: att_wire,
        } = rig.recv_guest()?
        else {
            return Err("expected deferred wl_surface.attach after ack_configure".into());
        };
        assert_eq!(att_obj, wire_surface);
        assert_eq!(ArgReader::new(&att_wire).read_u32()?, wire_buffer);
        assert!(matches!(
            rig.recv_guest()?,
            GuestToHost::WlMessage { object_id, opcode: WL_SURFACE_REQ_DAMAGE, .. }
                if object_id == wire_surface
        ));
        assert_eq!(
            rig.recv_guest()?,
            GuestToHost::ShmBufferWrite {
                buffer_id: wire_buffer,
                offset: 0,
                bytes: vec![0xAA; 16],
            }
        );
        assert_eq!(
            rig.recv_guest()?,
            GuestToHost::WlMessage {
                object_id: wire_surface,
                opcode: WL_SURFACE_REQ_COMMIT,
                payload: Vec::new(),
            }
        );
        rig.finish()
    }

    #[test]
    fn xwm_flushes_deferred_surface_commit_on_subsurface_attach() -> Result<(), Box<dyn Error>> {
        let (xwm_ch, _xwm_handle) = xwm_channel_pair()?;
        let mut rig = TestRig::start(None, Some(xwm_ch))?;

        rig.send_u32_req(1, 1, &[2])?;
        let wire_comp = bind_guest_global(&mut rig, 1, "wl_compositor", 5, 3)?;
        let wire_subcomp = bind_guest_global(&mut rig, 2, "wl_subcompositor", 1, 4)?;
        let wire_parent = create_guest_surface(&mut rig, 3, wire_comp, 5)?;
        let wire_child = create_guest_surface(&mut rig, 3, wire_comp, 6)?;

        rig.send_wl(WireMessage {
            object_id: 6,
            opcode: WL_SURFACE_REQ_COMMIT,
            payload: Vec::new(),
            fds: Vec::new(),
        })?;
        let mut gsub = ArgWriter::new();
        for id in [7u32, 6, 5] {
            gsub.write_u32(id);
        }
        rig.send_wl(WireMessage {
            object_id: 4,
            opcode: WL_SUBCOMPOSITOR_REQ_GET_SUBSURFACE,
            payload: gsub.into_bytes(),
            fds: Vec::new(),
        })?;
        let GuestToHost::WlMessage {
            object_id,
            opcode: WL_SUBCOMPOSITOR_REQ_GET_SUBSURFACE,
            payload: gsub_wire,
        } = rig.recv_guest()?
        else {
            return Err("expected get_subsurface".into());
        };
        assert_eq!(object_id, wire_subcomp);
        let mut gar = ArgReader::new(&gsub_wire);
        let wire_sub = gar.read_u32()?;
        assert!(wire_sub < WL_MAP_MAX_OBJECTS);
        assert_eq!(gar.read_u32()?, wire_child);
        assert_eq!(gar.read_u32()?, wire_parent);
        assert_eq!(
            rig.recv_guest()?,
            GuestToHost::WlMessage {
                object_id: wire_child,
                opcode: WL_SURFACE_REQ_COMMIT,
                payload: Vec::new(),
            }
        );
        rig.finish()
    }

    struct SyncobjViewportSetup {
        wire_wm_base: u32,
        wire_presentation: u32,
        wire_surface: u32,
        wire_syncobj_surf: u32,
        wire_timeline: u32,
        tl_token: DisplayToken,
        wire_viewport: u32,
    }

    fn setup_xwm_syncobj_and_viewport(
        rig: &mut TestRig,
    ) -> Result<SyncobjViewportSetup, Box<dyn Error>> {
        rig.send_u32_req(1, 1, &[2])?;
        let wire_wm_base = advertise_xwm_global(rig, 10, "xdg_wm_base", 6)?;
        let wire_comp = bind_guest_global(rig, 1, "wl_compositor", 5, 3)?;
        let wire_syncobj_mgr =
            bind_guest_global(rig, 2, "wp_linux_drm_syncobj_manager_v1", 1, 4)?;
        let wire_viewporter = bind_guest_global(rig, 3, "wp_viewporter", 1, 5)?;
        let wire_presentation = bind_guest_global(rig, 4, "wp_presentation", 1, 6)?;
        let wire_surface = create_guest_surface(rig, 3, wire_comp, 7)?;

        rig.send_u32_wl(4, SYNCOBJ_MANAGER_REQ_GET_SURFACE, &[8, 7])?;
        let GuestToHost::WlMessage {
            object_id: got_mgr,
            opcode: SYNCOBJ_MANAGER_REQ_GET_SURFACE,
            payload: syncobj_payload,
        } = rig.recv_guest()?
        else {
            return Err("expected syncobj get_surface".into());
        };
        assert_eq!(got_mgr, wire_syncobj_mgr);
        let wire_syncobj_surf = ArgReader::new(&syncobj_payload).read_u32()?;

        let syncobj_fd = make_memfd_with_bytes(&[1, 2, 3, 4])?;
        let mut imp = ArgWriter::new();
        imp.write_u32(9);
        rig.send_wl(WireMessage {
            object_id: 4,
            opcode: SYNCOBJ_MANAGER_REQ_IMPORT_TIMELINE,
            payload: imp.into_bytes(),
            fds: vec![syncobj_fd],
        })?;
        let (wire_timeline, tl_token) = match rig.recv_guest()? {
            GuestToHost::SyncobjImportTimeline {
                manager_id,
                timeline_id,
                token,
            } => {
                assert_eq!(manager_id, wire_syncobj_mgr);
                (timeline_id, token)
            }
            other => return Err(format!("expected SyncobjImportTimeline, got {other:?}").into()),
        };

        rig.send_u32_wl(5, WP_VIEWPORTER_REQ_GET_VIEWPORT, &[10, 7])?;
        let GuestToHost::WlMessage {
            object_id: got_vp_mgr,
            opcode: WP_VIEWPORTER_REQ_GET_VIEWPORT,
            payload: viewport_payload,
        } = rig.recv_guest()?
        else {
            return Err("expected get_viewport".into());
        };
        assert_eq!(got_vp_mgr, wire_viewporter);
        let wire_viewport = ArgReader::new(&viewport_payload).read_u32()?;

        Ok(SyncobjViewportSetup {
            wire_wm_base,
            wire_presentation,
            wire_surface,
            wire_syncobj_surf,
            wire_timeline,
            tl_token,
            wire_viewport,
        })
    }

    #[test]
    fn xwm_defers_syncobj_acquire_viewport_frame_and_presentation_until_ready(
    ) -> Result<(), Box<dyn Error>> {
        let (xwm_ch, xwm_handle) = xwm_channel_pair()?;
        let mut rig = TestRig::start(None, Some(xwm_ch))?;
        let setup = setup_xwm_syncobj_and_viewport(&mut rig)?;

        // Send premature set_acquire_point, set_destination, frame(11), feedback(12), commit.
        rig.send_u32_wl(8, SYNCOBJ_SURFACE_REQ_SET_ACQUIRE_POINT, &[9, 0, 42])?;
        rig.send_u32_wl(10, WP_VIEWPORT_REQ_SET_DESTINATION, &[640, 480])?;
        rig.send_u32_wl(7, WL_SURFACE_REQ_FRAME, &[11])?;
        rig.send_u32_wl(6, WP_PRESENTATION_REQ_FEEDBACK, &[7, 12])?;
        rig.send_u32_wl(7, WL_SURFACE_REQ_COMMIT, &[])?;

        // AttachSurface must emit synthetic xdg creation + bufferless commit with monotonic IDs,
        // and NONE of the deferred surface state or acquire signals may have fired yet.
        assert!(xwm_handle.tx.send(XwmToBridge::AttachSurface {
            x11_window: 0x700,
            wl_surface_id: 7,
            title: String::from("SyncApp"),
            app_id: String::from("Sync"),
            override_redirect: false,
        }));
        let (wire_xdg_surface, wire_xdg_toplevel) = expect_synthetic_toplevel_create(
            &mut rig,
            setup.wire_wm_base,
            setup.wire_surface,
            12,
            13,
        )?;
        {
            let log = rig.log.lock().map_err(|_| "mutex poisoned")?;
            assert_eq!(log.acquire_signals, Vec::new());
        }

        // Configure makes the surface ready -> ack_configure, then all deferred ops in order.
        rig.send_host(&HostToGuest::WlMessage {
            object_id: wire_xdg_surface,
            opcode: XDG_SURFACE_EVENT_CONFIGURE,
            payload: 123u32.to_ne_bytes().to_vec(),
        })?;
        assert_eq!(
            rig.recv_guest()?,
            GuestToHost::WlMessage {
                object_id: wire_xdg_surface,
                opcode: XDG_SURFACE_REQ_ACK_CONFIGURE,
                payload: 123u32.to_ne_bytes().to_vec(),
            }
        );

        let acq_wire =
            rig.recv_guest_wl(setup.wire_syncobj_surf, SYNCOBJ_SURFACE_REQ_SET_ACQUIRE_POINT)?;
        let mut aar = ArgReader::new(&acq_wire);
        assert_eq!(
            (aar.read_u32()?, aar.read_u32()?, aar.read_u32()?),
            (setup.wire_timeline, 0, 42)
        );
        let dst_wire =
            rig.recv_guest_wl(setup.wire_viewport, WP_VIEWPORT_REQ_SET_DESTINATION)?;
        let mut dar = ArgReader::new(&dst_wire);
        assert_eq!((dar.read_i32()?, dar.read_i32()?), (640, 480));

        let frame_wire = rig.recv_guest_wl(setup.wire_surface, WL_SURFACE_REQ_FRAME)?;
        let wire_frame_cb = ArgReader::new(&frame_wire).read_u32()?;
        assert_eq!(wire_frame_cb, wire_xdg_toplevel + 1);

        let pres_wire =
            rig.recv_guest_wl(setup.wire_presentation, WP_PRESENTATION_REQ_FEEDBACK)?;
        let mut par = ArgReader::new(&pres_wire);
        assert_eq!(par.read_u32()?, setup.wire_surface);
        assert_eq!(par.read_u32()?, wire_frame_cb + 1);

        assert_eq!(
            rig.recv_guest_wl(setup.wire_surface, WL_SURFACE_REQ_COMMIT)?,
            Vec::<u8>::new()
        );
        {
            let log = rig.log.lock().map_err(|_| "mutex poisoned")?;
            assert_eq!(log.acquire_signals, vec![(setup.tl_token, 42)]);
        }

        // Verify host wl_callback.done on wire_frame_cb translates back to guest ID 11.
        rig.send_host(&HostToGuest::WlMessage {
            object_id: wire_frame_cb,
            opcode: WL_CALLBACK_EVENT_DONE,
            payload: 55u32.to_ne_bytes().to_vec(),
        })?;
        let done_ev = rig.recv_wl(0)?;
        assert_eq!((done_ev.object_id, done_ev.opcode), (11, WL_CALLBACK_EVENT_DONE));
        rig.finish()
    }

    #[test]
    fn xwm_holds_buffer_and_region_destroy_until_deferred_commit_flushes(
    ) -> Result<(), Box<dyn Error>> {
        let (xwm_ch, xwm_handle) = xwm_channel_pair()?;
        let mut rig = TestRig::start(None, Some(xwm_ch))?;

        rig.send_u32_req(1, 1, &[2])?;
        let wire_wm_base = advertise_xwm_global(&mut rig, 10, "xdg_wm_base", 6)?;
        let wire_comp = bind_guest_global(&mut rig, 1, "wl_compositor", 5, 3)?;
        let wire_shm = bind_guest_global(&mut rig, 2, "wl_shm", 1, 4)?;
        let wire_surface = create_guest_surface(&mut rig, 3, wire_comp, 5)?;
        let (_, wire_buffer) = create_guest_shm_buffer(&mut rig, 4, wire_shm, 6, 7)?;

        rig.send_u32_wl(3, 1, &[8])?;
        let GuestToHost::WlMessage {
            object_id: cr_comp,
            opcode: 1,
            payload: cr_wire,
        } = rig.recv_guest()?
        else {
            return Err("expected create_region".into());
        };
        assert_eq!(cr_comp, wire_comp);
        let wire_region = ArgReader::new(&cr_wire).read_u32()?;

        // Premature set_opaque_region(8), wl_region.destroy(8), attach(7), commit, wl_buffer.destroy(7).
        rig.send_u32_wl(5, WL_SURFACE_REQ_SET_OPAQUE_REGION, &[8])?;
        rig.send_u32_wl(8, WL_REGION_REQ_DESTROY, &[])?;
        rig.send_u32_wl(5, WL_SURFACE_REQ_ATTACH, &[7, 0, 0])?;
        rig.send_u32_wl(5, WL_SURFACE_REQ_COMMIT, &[])?;
        rig.send_u32_wl(7, WL_BUFFER_REQ_DESTROY, &[])?;

        // AttachSurface arrives; neither wl_region.destroy nor wl_buffer.destroy may precede it.
        assert!(xwm_handle.tx.send(XwmToBridge::AttachSurface {
            x11_window: 0x800,
            wl_surface_id: 5,
            title: String::from("HeldDestroy"),
            app_id: String::from("Held"),
            override_redirect: false,
        }));
        let (wire_xdg_surface, _) =
            expect_synthetic_toplevel_create(&mut rig, wire_wm_base, wire_surface, 10, 11)?;

        rig.send_host(&HostToGuest::WlMessage {
            object_id: wire_xdg_surface,
            opcode: XDG_SURFACE_EVENT_CONFIGURE,
            payload: 321u32.to_ne_bytes().to_vec(),
        })?;
        assert_eq!(
            rig.recv_guest()?,
            GuestToHost::WlMessage {
                object_id: wire_xdg_surface,
                opcode: XDG_SURFACE_REQ_ACK_CONFIGURE,
                payload: 321u32.to_ne_bytes().to_vec(),
            }
        );

        let GuestToHost::WlMessage {
            object_id: reg_surf,
            opcode: WL_SURFACE_REQ_SET_OPAQUE_REGION,
            payload: reg_wire,
        } = rig.recv_guest()?
        else {
            return Err("expected deferred set_opaque_region".into());
        };
        assert_eq!((reg_surf, ArgReader::new(&reg_wire).read_u32()?), (wire_surface, wire_region));

        let GuestToHost::WlMessage {
            object_id: att_surf,
            opcode: WL_SURFACE_REQ_ATTACH,
            payload: att_wire,
        } = rig.recv_guest()?
        else {
            return Err("expected deferred attach".into());
        };
        assert_eq!((att_surf, ArgReader::new(&att_wire).read_u32()?), (wire_surface, wire_buffer));

        assert_eq!(
            rig.recv_guest()?,
            GuestToHost::ShmBufferWrite {
                buffer_id: wire_buffer,
                offset: 0,
                bytes: vec![0xAA; 16],
            }
        );
        assert_eq!(
            rig.recv_guest()?,
            GuestToHost::WlMessage {
                object_id: wire_surface,
                opcode: WL_SURFACE_REQ_COMMIT,
                payload: Vec::new(),
            }
        );
        assert_eq!(
            rig.recv_guest()?,
            GuestToHost::WlMessage {
                object_id: wire_region,
                opcode: WL_REGION_REQ_DESTROY,
                payload: Vec::new(),
            }
        );
        assert_eq!(
            rig.recv_guest()?,
            GuestToHost::WlMessage {
                object_id: wire_buffer,
                opcode: WL_BUFFER_REQ_DESTROY,
                payload: Vec::new(),
            }
        );
        rig.finish()
    }

    #[test]
    fn xwm_destroys_synthetic_xdg_before_wl_surface_destroy_and_rejects_destroyed_attach(
    ) -> Result<(), Box<dyn Error>> {
        let (xwm_ch, xwm_handle) = xwm_channel_pair()?;
        let mut rig = TestRig::start(None, Some(xwm_ch))?;
        let ids = setup_xwm_toplevel(&mut rig, &xwm_handle)?;

        rig.send_u32_wl(4, WL_SURFACE_REQ_DESTROY, &[])?;
        assert_eq!(
            rig.recv_guest()?,
            GuestToHost::WlMessage {
                object_id: ids.toplevel,
                opcode: XDG_TOPLEVEL_REQ_DESTROY,
                payload: Vec::new(),
            }
        );
        assert_eq!(
            rig.recv_guest()?,
            GuestToHost::WlMessage {
                object_id: ids.surface,
                opcode: XDG_SURFACE_REQ_DESTROY,
                payload: Vec::new(),
            }
        );
        assert_eq!(
            rig.recv_guest()?,
            GuestToHost::WlMessage {
                object_id: 5,
                opcode: WL_SURFACE_REQ_DESTROY,
                payload: Vec::new(),
            }
        );

        // Before host sends wl_display.delete_id for surface 4, XWM AttachSurface (both managed
        // and override_redirect) must be ignored because surface 4 is already client-destroyed.
        assert!(xwm_handle.tx.send(XwmToBridge::AttachSurface {
            x11_window: 0x501,
            wl_surface_id: 4,
            title: String::from("Zombie"),
            app_id: String::from("Zombie"),
            override_redirect: false,
        }));
        assert!(xwm_handle.tx.send(XwmToBridge::AttachSurface {
            x11_window: 0x502,
            wl_surface_id: 4,
            title: String::new(),
            app_id: String::new(),
            override_redirect: true,
        }));
        ping_pong_barrier(&mut rig, ids.wm_base, 900)?;
        rig.finish()
    }

    #[test]
    fn xwm_destroying_unready_surface_flushes_held_buffer_destroy_and_completes_callback(
    ) -> Result<(), Box<dyn Error>> {
        let (xwm_ch, _xwm_handle) = xwm_channel_pair()?;
        let mut rig = TestRig::start(None, Some(xwm_ch))?;

        rig.send_u32_req(1, 1, &[2])?;
        let wire_comp = bind_guest_global(&mut rig, 1, "wl_compositor", 5, 3)?;
        let wire_shm = bind_guest_global(&mut rig, 2, "wl_shm", 1, 4)?;
        let wire_surface = create_guest_surface(&mut rig, 3, wire_comp, 5)?;
        let (_, wire_buffer) = create_guest_shm_buffer(&mut rig, 4, wire_shm, 6, 7)?;

        rig.send_u32_wl(5, WL_SURFACE_REQ_ATTACH, &[7, 0, 0])?;
        rig.send_u32_wl(5, WL_SURFACE_REQ_FRAME, &[8])?;
        rig.send_u32_wl(7, WL_BUFFER_REQ_DESTROY, &[])?;
        rig.send_u32_wl(5, WL_SURFACE_REQ_DESTROY, &[])?;

        assert_eq!(
            rig.recv_guest()?,
            GuestToHost::WlMessage {
                object_id: wire_buffer,
                opcode: WL_BUFFER_REQ_DESTROY,
                payload: Vec::new(),
            }
        );
        assert_eq!(
            rig.recv_guest()?,
            GuestToHost::WlMessage {
                object_id: wire_surface,
                opcode: WL_SURFACE_REQ_DESTROY,
                payload: Vec::new(),
            }
        );
        let cb_done = rig.recv_wl(0)?;
        assert_eq!((cb_done.object_id, cb_done.opcode), (8, WL_CALLBACK_EVENT_DONE));
        let cb_del = rig.recv_wl(0)?;
        assert_eq!((cb_del.object_id, cb_del.opcode), (1, WL_DISPLAY_EVENT_DELETE_ID));
        assert_eq!(ArgReader::new(&cb_del.payload).read_u32()?, 8);
        rig.finish()
    }

    #[test]
    fn xwm_rewrites_wl_display_error_object_id_and_falls_back_to_display(
    ) -> Result<(), Box<dyn Error>> {
        let (xwm_ch, xwm_handle) = xwm_channel_pair()?;
        let mut rig = TestRig::start(None, Some(xwm_ch))?;

        rig.send_u32_req(1, 1, &[2])?;
        let wire_wm_base = advertise_xwm_global(&mut rig, 10, "xdg_wm_base", 6)?;
        assert_eq!(wire_wm_base, 3);
        let wire_comp = bind_guest_global(&mut rig, 1, "wl_compositor", 5, 3)?;
        assert_eq!(wire_comp, 4);
        let wire_surface = create_guest_surface(&mut rig, 3, wire_comp, 4)?;
        assert_eq!(wire_surface, 5);

        let mut mapped_err = ArgWriter::new();
        mapped_err.write_u32(wire_comp);
        mapped_err.write_u32(7);
        mapped_err.write_string("compositor error")?;
        rig.send_host(&HostToGuest::WlMessage {
            object_id: WL_DISPLAY_ID,
            opcode: WL_DISPLAY_EVENT_ERROR,
            payload: mapped_err.into_bytes(),
        })?;
        let mapped_ev = rig.recv_wl(0)?;
        assert_eq!(
            (mapped_ev.object_id, mapped_ev.opcode),
            (WL_DISPLAY_ID, WL_DISPLAY_EVENT_ERROR)
        );
        let mut mar = ArgReader::new(&mapped_ev.payload);
        assert_eq!(mar.read_u32()?, 3);
        assert_eq!(mar.read_u32()?, 7);
        assert_eq!(mar.read_string()?, "compositor error");
        mar.finish()?;

        // Free wire_surface (wire ID 5 -> guest ID 4), then send wl_display.error referencing
        // the now-unmapped wire ID 5. It must map to WL_DISPLAY_ID (1), not raw wire ID 5.
        rig.send_host(&HostToGuest::WlMessage {
            object_id: WL_DISPLAY_ID,
            opcode: WL_DISPLAY_EVENT_DELETE_ID,
            payload: wire_surface.to_ne_bytes().to_vec(),
        })?;
        let del_ev = rig.recv_wl(0)?;
        assert_eq!(
            (del_ev.object_id, del_ev.opcode),
            (WL_DISPLAY_ID, WL_DISPLAY_EVENT_DELETE_ID)
        );
        assert_eq!(ArgReader::new(&del_ev.payload).read_u32()?, 4);

        let mut unmapped_err = ArgWriter::new();
        unmapped_err.write_u32(wire_surface);
        unmapped_err.write_u32(2);
        unmapped_err.write_string("unmapped object error")?;
        rig.send_host(&HostToGuest::WlMessage {
            object_id: WL_DISPLAY_ID,
            opcode: WL_DISPLAY_EVENT_ERROR,
            payload: unmapped_err.into_bytes(),
        })?;
        let unmapped_ev = rig.recv_wl(0)?;
        assert_eq!(
            (unmapped_ev.object_id, unmapped_ev.opcode),
            (WL_DISPLAY_ID, WL_DISPLAY_EVENT_ERROR)
        );
        let mut uar = ArgReader::new(&unmapped_ev.payload);
        assert_eq!(uar.read_u32()?, WL_DISPLAY_ID);
        assert_eq!(uar.read_u32()?, 2);
        assert_eq!(uar.read_string()?, "unmapped object error");
        uar.finish()?;

        rig.finish()?;
        drop(xwm_handle);
        Ok(())
    }
}
