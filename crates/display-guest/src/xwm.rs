// SPDX-License-Identifier: MIT

//! Pure safe Rust rootless X11 window manager (`Xwayland -wm`) and its
//! wakeable channel to the Xwayland Wayland bridge.

#![forbid(unsafe_code)]

use std::collections::{HashMap, VecDeque};
use std::error::Error;
use std::fmt;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::Arc;

use rustix::event::{eventfd, poll, EventfdFlags, PollFd, PollFlags};
use rustix::fs::{fcntl_getfl, fcntl_setfl, OFlags};
use rustix::io::Errno;

// Standard X11 core protocol opcodes.
const OP_CREATE_WINDOW: u8 = 1;
const OP_CHANGE_WINDOW_ATTRIBUTES: u8 = 2;
const OP_MAP_WINDOW: u8 = 8;
const OP_CONFIGURE_WINDOW: u8 = 12;
const OP_INTERN_ATOM: u8 = 16;
const OP_CHANGE_PROPERTY: u8 = 18;
const OP_GET_PROPERTY: u8 = 20;
const OP_SEND_EVENT: u8 = 25;
const OP_SET_INPUT_FOCUS: u8 = 42;

// Standard X11 event codes.
const EV_CREATE_NOTIFY: u8 = 16;
const EV_DESTROY_NOTIFY: u8 = 17;
const EV_UNMAP_NOTIFY: u8 = 18;
const EV_MAP_NOTIFY: u8 = 19;
const EV_MAP_REQUEST: u8 = 20;
const EV_CONFIGURE_REQUEST: u8 = 23;
const EV_PROPERTY_NOTIFY: u8 = 28;
const EV_CLIENT_MESSAGE: u8 = 33;

// Predefined X11 atoms.
const XA_ATOM: u32 = 4;
const XA_WINDOW: u32 = 33;

// X11 ChangeWindowAttributes value masks and event masks.
const CW_EVENT_MASK: u32 = 0x0000_0800;
const EVENT_SUBSTRUCTURE_NOTIFY: u32 = 0x0008_0000;
const EVENT_SUBSTRUCTURE_REDIRECT: u32 = 0x0010_0000;
const EVENT_PROPERTY_CHANGE: u32 = 0x0040_0000;

// X11 ConfigureWindow value mask bits.
const CONFIG_X: u16 = 0x0001;
const CONFIG_Y: u16 = 0x0002;
const CONFIG_WIDTH: u16 = 0x0004;
const CONFIG_HEIGHT: u16 = 0x0008;
const CONFIG_BORDER_WIDTH: u16 = 0x0010;
const CONFIG_SIBLING: u16 = 0x0020;
const CONFIG_STACK_MODE: u16 = 0x0040;

const WINDOW_CLASS_INPUT_ONLY: u16 = 2;
const PROP_MODE_REPLACE: u8 = 0;
const WM_STATE_NORMAL: u32 = 1;
const REVERT_TO_POINTER_ROOT: u8 = 1;
const PACKET_HEADER_LEN: usize = 32;
const READ_CHUNK_LEN: usize = 16 * 1024;
const COMPACT_THRESHOLD: usize = 4096;
const MAX_REPLY_ADDITIONAL_BYTES: usize = 4 * 1024 * 1024;

/// Commands sent from the rootless X11 window manager to the Xwayland Wayland bridge.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum XwmToBridge {
    /// Links an X11 window to its `wl_surface` ID so the bridge creates a synthetic `xdg_toplevel`.
    AttachSurface {
        /// X11 window identifier.
        x11_window: u32,
        /// Guest Wayland `wl_surface` object ID created by `Xwayland`.
        wl_surface_id: u32,
        /// Current window title (NUL-free UTF-8).
        title: String,
        /// Current application ID derived from `WM_CLASS` (NUL-free UTF-8).
        app_id: String,
        /// Whether the X11 window has `override_redirect` set.
        override_redirect: bool,
    },
    /// Updates title or application ID metadata for an already-attached X11 window.
    UpdateMetadata {
        /// X11 window identifier.
        x11_window: u32,
        /// Updated window title (NUL-free UTF-8).
        title: String,
        /// Updated application ID (NUL-free UTF-8).
        app_id: String,
    },
    /// Destroys the synthetic `xdg_toplevel`/`xdg_surface` associated with an X11 window.
    DestroySurface {
        /// X11 window identifier.
        x11_window: u32,
    },
}

/// Commands sent from the Xwayland Wayland bridge to the rootless X11 window manager.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BridgeToXwm {
    /// Requests the X11 window be resized to match a host `xdg_toplevel.configure` event.
    Resize {
        /// Target X11 window identifier.
        x11_window: u32,
        /// Requested logical width in pixels.
        width: i32,
        /// Requested logical height in pixels.
        height: i32,
    },
    /// Requests the X11 window close via `WM_PROTOCOLS` / `WM_DELETE_WINDOW`.
    Close {
        /// Target X11 window identifier.
        x11_window: u32,
    },
}

/// Sender paired with an `eventfd` so a receiving `poll()` loop wakes immediately.
#[derive(Debug)]
pub struct WakeSender<T> {
    tx: Sender<T>,
    wake_fd: Arc<OwnedFd>,
}

impl<T> WakeSender<T> {
    /// Enqueues `msg` and wakes the peer's `poll()` loop.
    ///
    /// Returns `false` if the receiver has already been dropped.
    pub fn send(&self, msg: T) -> bool {
        if self.tx.send(msg).is_err() {
            return false;
        }
        signal_eventfd(self.wake_fd.as_fd());
        true
    }
}

/// Receiver paired with an `eventfd` suitable for `poll()`.
#[derive(Debug)]
pub struct WakeReceiver<T> {
    rx: Receiver<T>,
    wake_fd: Arc<OwnedFd>,
}

impl<T> WakeReceiver<T> {
    /// Borrows the wake `eventfd` for registration in `poll()`.
    #[must_use]
    pub fn wakeup_fd(&self) -> BorrowedFd<'_> {
        self.wake_fd.as_fd()
    }

    /// Clears the `eventfd` counter and drains all currently queued messages.
    ///
    /// Returns `(messages, disconnected)`.
    #[must_use]
    pub fn drain(&self) -> (Vec<T>, bool) {
        drain_eventfd(self.wake_fd.as_fd());
        let mut out = Vec::new();
        loop {
            match self.rx.try_recv() {
                Ok(msg) => out.push(msg),
                Err(TryRecvError::Empty) => return (out, false),
                Err(TryRecvError::Disconnected) => return (out, true),
            }
        }
    }
}

fn signal_eventfd(fd: BorrowedFd<'_>) {
    let one = 1u64.to_ne_bytes();
    loop {
        match rustix::io::write(fd, &one) {
            Ok(_) => return,
            Err(Errno::INTR) => {}
            Err(err) if err == Errno::AGAIN || err == Errno::WOULDBLOCK => return,
            Err(err) => {
                vm_log::log!("xwm eventfd wakeup write failed: {err}");
                return;
            }
        }
    }
}

fn drain_eventfd(fd: BorrowedFd<'_>) {
    let mut counter = [0u8; 8];
    loop {
        match rustix::io::read(fd, &mut counter) {
            Ok(_) => return,
            Err(Errno::INTR) => {}
            Err(err) if err == Errno::AGAIN || err == Errno::WOULDBLOCK => return,
            Err(err) => {
                vm_log::log!("xwm eventfd drain read failed: {err}");
                return;
            }
        }
    }
}

/// Bridge-side handle to communicate with the rootless XWM thread.
#[derive(Debug)]
pub struct XwmChannel {
    /// Receiver for window lifecycle events coming from XWM.
    pub rx: WakeReceiver<XwmToBridge>,
    /// Sender for resize/close events going to XWM.
    pub tx: WakeSender<BridgeToXwm>,
}

/// XWM-side handle to communicate with the Xwayland Wayland bridge thread.
#[derive(Debug)]
pub struct XwmBridgeHandle {
    /// Sender for window lifecycle events going to the bridge.
    pub tx: WakeSender<XwmToBridge>,
    /// Receiver for resize/close events coming from the bridge.
    pub rx: WakeReceiver<BridgeToXwm>,
}

/// Creates a bidirectional `poll()`-wakeable channel pair between the Xwayland bridge and XWM.
///
/// # Errors
///
/// Fails if creating either `eventfd` fails.
pub fn xwm_channel_pair() -> io::Result<(XwmChannel, XwmBridgeHandle)> {
    let bridge_wake = Arc::new(
        eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK).map_err(io::Error::from)?,
    );
    let xwm_wake = Arc::new(
        eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK).map_err(io::Error::from)?,
    );
    let (xwm_to_bridge_tx, xwm_to_bridge_rx) = mpsc::channel();
    let (bridge_to_xwm_tx, bridge_to_xwm_rx) = mpsc::channel();

    let bridge_end = XwmChannel {
        rx: WakeReceiver {
            rx: xwm_to_bridge_rx,
            wake_fd: Arc::clone(&bridge_wake),
        },
        tx: WakeSender {
            tx: bridge_to_xwm_tx,
            wake_fd: Arc::clone(&xwm_wake),
        },
    };
    let xwm_end = XwmBridgeHandle {
        tx: WakeSender {
            tx: xwm_to_bridge_tx,
            wake_fd: bridge_wake,
        },
        rx: WakeReceiver {
            rx: bridge_to_xwm_rx,
            wake_fd: xwm_wake,
        },
    };
    Ok((bridge_end, xwm_end))
}

/// Errors produced by the rootless X11 window manager.
#[derive(Debug)]
pub enum XwmError {
    /// Failed to configure or poll the X11 socket.
    Io(io::Error),
    /// X11 server closed the connection unexpectedly during setup or mid-packet.
    UnexpectedEof,
    /// X11 connection setup failed or returned an unsupported status.
    SetupFailed {
        /// Status byte returned by the X11 server (`0` = Failed, `2` = Authenticate).
        status: u8,
        /// Optional failure reason string from the server.
        reason: String,
    },
    /// X11 connection setup reply was too short or contained zero screens.
    MalformedSetup,
    /// X11 server sent a reply exceeding the safety bound.
    ReplyTooLarge(usize),
    /// X11 server sent an error packet during initial atom interning.
    InitAtomFailed(u8),
    /// Request payload exceeded X11 16-bit request length limit.
    RequestTooLarge,
}

impl fmt::Display for XwmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(_) => f.write_str("X11 socket I/O error"),
            Self::UnexpectedEof => f.write_str("Xwayland closed WM socket unexpectedly"),
            Self::SetupFailed { status, reason } => {
                write!(f, "X11 connection setup failed (status {status}): {reason}")
            }
            Self::MalformedSetup => f.write_str("malformed X11 connection setup reply"),
            Self::ReplyTooLarge(bytes) => {
                write!(f, "X11 reply payload length {bytes} exceeds safety bound")
            }
            Self::InitAtomFailed(code) => {
                write!(f, "X11 InternAtom failed during XWM startup (error {code})")
            }
            Self::RequestTooLarge => f.write_str("X11 request exceeds protocol length limit"),
        }
    }
}

impl Error for XwmError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::UnexpectedEof
            | Self::SetupFailed { .. }
            | Self::MalformedSetup
            | Self::ReplyTooLarge(_)
            | Self::InitAtomFailed(_)
            | Self::RequestTooLarge => None,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Atoms {
    wl_surface_id: u32,
    wl_surface_serial: u32,
    wm_protocols: u32,
    wm_delete_window: u32,
    wm_state: u32,
    wm_name: u32,
    net_wm_name: u32,
    utf8_string: u32,
    wm_class: u32,
    net_supporting_wm_check: u32,
    net_supported: u32,
    net_wm_window_type: u32,
    net_wm_state: u32,
}

const ATOM_NAMES: [&str; 13] = [
    "WL_SURFACE_ID",
    "WL_SURFACE_SERIAL",
    "WM_PROTOCOLS",
    "WM_DELETE_WINDOW",
    "WM_STATE",
    "WM_NAME",
    "_NET_WM_NAME",
    "UTF8_STRING",
    "WM_CLASS",
    "_NET_SUPPORTING_WM_CHECK",
    "_NET_SUPPORTED",
    "_NET_WM_WINDOW_TYPE",
    "_NET_WM_STATE",
];

#[derive(Clone, Copy, Debug)]
enum PropertyKind {
    NetWmName,
    WmName,
    WmClass,
}

#[derive(Debug)]
struct PendingProperty {
    window: u32,
    kind: PropertyKind,
}

#[derive(Debug, Default)]
struct X11Window {
    override_redirect: bool,
    x: i16,
    y: i16,
    width: u16,
    height: u16,
    net_wm_name: String,
    wm_name: String,
    app_id: String,
    wl_surface_id: Option<u32>,
    attached_wl_surface_id: Option<u32>,
    mapped: bool,
}

impl X11Window {
    fn effective_title(&self) -> &str {
        if self.net_wm_name.is_empty() {
            &self.wm_name
        } else {
            &self.net_wm_name
        }
    }
}

/// Pure safe Rust rootless X11 window manager speaking X11 protocol v11.0 over `-wm`.
pub struct Xwm {
    x11_fd: OwnedFd,
    bridge: XwmBridgeHandle,
    read_buf: Vec<u8>,
    read_pos: usize,
    write_queue: VecDeque<Vec<u8>>,
    write_offset: usize,
    eof: bool,
    seq: u16,
    resource_id_base: u32,
    resource_id_mask: u32,
    next_resource_offset: u32,
    root: u32,
    atoms: Atoms,
    windows: HashMap<u32, X11Window>,
    pending_props: HashMap<u16, PendingProperty>,
}

impl Xwm {
    /// Connects over `x11_fd`, performs X11 v11.0 handshake, interns atoms, claims
    /// `SubstructureRedirect` on the root window, and initializes EWMH properties.
    ///
    /// # Errors
    ///
    /// Fails if the X11 handshake, atom interning, or socket configuration fails.
    pub fn connect(x11_fd: OwnedFd, bridge: XwmBridgeHandle) -> Result<Self, XwmError> {
        let mut xwm = Self {
            x11_fd,
            bridge,
            read_buf: Vec::new(),
            read_pos: 0,
            write_queue: VecDeque::new(),
            write_offset: 0,
            eof: false,
            seq: 0,
            resource_id_base: 0,
            resource_id_mask: 0,
            next_resource_offset: 1,
            root: 0,
            atoms: Atoms {
                wl_surface_id: 0,
                wl_surface_serial: 0,
                wm_protocols: 0,
                wm_delete_window: 0,
                wm_state: 0,
                wm_name: 0,
                net_wm_name: 0,
                utf8_string: 0,
                wm_class: 0,
                net_supporting_wm_check: 0,
                net_supported: 0,
                net_wm_window_type: 0,
                net_wm_state: 0,
            },
            windows: HashMap::new(),
            pending_props: HashMap::new(),
        };

        set_nonblocking(xwm.x11_fd.as_fd()).map_err(XwmError::Io)?;
        xwm.perform_handshake()?;
        xwm.intern_startup_atoms()?;
        xwm.configure_root_and_ewmh()?;
        xwm.flush_blocking()?;
        Ok(xwm)
    }

    /// Runs the XWM `poll()` event loop until Xwayland closes the `-wm` socket or the
    /// Wayland bridge disconnects.
    ///
    /// # Errors
    ///
    /// Fails on X11 socket I/O errors or malformed X11 framing.
    pub fn run(&mut self) -> Result<(), XwmError> {
        loop {
            self.flush_nonblocking()?;
            self.process_buffered_packets()?;

            if self.eof {
                return Ok(());
            }

            let mut x11_interest = PollFlags::IN;
            if !self.write_queue.is_empty() {
                x11_interest |= PollFlags::OUT;
            }
            let bridge_wake_fd = self.bridge.rx.wakeup_fd();
            let mut poll_fds = [
                PollFd::new(&self.x11_fd, x11_interest),
                PollFd::new(&bridge_wake_fd, PollFlags::IN),
            ];

            match poll(&mut poll_fds, None) {
                Ok(_) => {}
                Err(Errno::INTR) => continue,
                Err(err) => return Err(XwmError::Io(err.into())),
            }

            let x11_ready = poll_fds[0].revents();
            let bridge_ready = poll_fds[1].revents();

            if x11_ready.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR) {
                self.read_nonblocking()?;
                self.process_buffered_packets()?;
            }

            if bridge_ready.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR) {
                let (commands, disconnected) = self.bridge.rx.drain();
                for cmd in commands {
                    self.handle_bridge_command(cmd);
                }
                if disconnected {
                    self.flush_nonblocking()?;
                    return Ok(());
                }
            }

            if x11_ready.contains(PollFlags::OUT) || !self.write_queue.is_empty() {
                self.flush_nonblocking()?;
            }

            if self.eof {
                return Ok(());
            }
        }
    }

    fn perform_handshake(&mut self) -> Result<(), XwmError> {
        let mut setup_req = [0u8; 12];
        setup_req[0] = b'l';
        setup_req[2..4].copy_from_slice(&11u16.to_le_bytes());
        setup_req[4..6].copy_from_slice(&0u16.to_le_bytes());
        self.write_queue.push_back(setup_req.to_vec());
        self.flush_blocking()?;

        self.read_exact_blocking(8)?;
        let header = &self.read_buf[self.read_pos..self.read_pos + 8];
        let status = header[0];
        let reason_len = usize::from(header[1]);
        let extra_words = usize::from(read_u16_le(header, 6));
        let extra_bytes = extra_words * 4;
        self.consume_read(8);

        self.read_exact_blocking(extra_bytes)?;
        let body = self.read_buf[self.read_pos..self.read_pos + extra_bytes].to_vec();
        self.consume_read(extra_bytes);

        if status != 1 {
            let clamped_len = reason_len.min(body.len());
            let reason = String::from_utf8_lossy(&body[..clamped_len]).into_owned();
            return Err(XwmError::SetupFailed { status, reason });
        }

        if body.len() < 32 {
            return Err(XwmError::MalformedSetup);
        }

        self.resource_id_base = read_u32_le(&body, 4);
        self.resource_id_mask = read_u32_le(&body, 8);
        let vendor_len = usize::from(read_u16_le(&body, 16));
        let num_roots = body[20];
        let num_pixmap_formats = usize::from(body[21]);
        if num_roots == 0 {
            return Err(XwmError::MalformedSetup);
        }

        let screen_offset = 32usize
            .checked_add(round_up_4(vendor_len))
            .and_then(|v| v.checked_add(num_pixmap_formats.saturating_mul(8)))
            .ok_or(XwmError::MalformedSetup)?;
        if screen_offset.saturating_add(4) > body.len() {
            return Err(XwmError::MalformedSetup);
        }
        self.root = read_u32_le(&body, screen_offset);
        Ok(())
    }

    fn intern_startup_atoms(&mut self) -> Result<(), XwmError> {
        let mut expected_seqs = [0u16; 13];
        for (idx, name) in ATOM_NAMES.iter().enumerate() {
            expected_seqs[idx] = self.send_intern_atom(name)?;
        }
        self.flush_blocking()?;

        let mut resolved = [0u32; 13];
        let mut remaining = ATOM_NAMES.len();
        while remaining > 0 {
            let packet = self.read_next_packet_blocking()?;
            match packet[0] {
                0 => return Err(XwmError::InitAtomFailed(packet[1])),
                1 => {
                    let seq = read_u16_le(&packet, 2);
                    let atom = read_u32_le(&packet, 8);
                    for (idx, &expected) in expected_seqs.iter().enumerate() {
                        if expected == seq {
                            resolved[idx] = atom;
                            remaining -= 1;
                            break;
                        }
                    }
                }
                _ => {
                    // Events can arrive during startup; handle them right away.
                    self.handle_event(&packet)?;
                }
            }
        }

        self.atoms = Atoms {
            wl_surface_id: resolved[0],
            wl_surface_serial: resolved[1],
            wm_protocols: resolved[2],
            wm_delete_window: resolved[3],
            wm_state: resolved[4],
            wm_name: resolved[5],
            net_wm_name: resolved[6],
            utf8_string: resolved[7],
            wm_class: resolved[8],
            net_supporting_wm_check: resolved[9],
            net_supported: resolved[10],
            net_wm_window_type: resolved[11],
            net_wm_state: resolved[12],
        };
        Ok(())
    }

    fn configure_root_and_ewmh(&mut self) -> Result<(), XwmError> {
        let root_mask =
            EVENT_SUBSTRUCTURE_REDIRECT | EVENT_SUBSTRUCTURE_NOTIFY | EVENT_PROPERTY_CHANGE;
        self.send_change_window_attributes(self.root, root_mask);

        let check_win = self.alloc_resource_id();
        self.send_create_input_only_window(check_win, self.root);

        let check_win_bytes = check_win.to_le_bytes();
        self.send_change_property(
            check_win,
            self.atoms.net_supporting_wm_check,
            XA_WINDOW,
            32,
            1,
            &check_win_bytes,
        )?;
        self.send_change_property(
            self.root,
            self.atoms.net_supporting_wm_check,
            XA_WINDOW,
            32,
            1,
            &check_win_bytes,
        )?;
        let wm_name = b"isolated-vm-xwm";
        self.send_change_property(
            check_win,
            self.atoms.net_wm_name,
            self.atoms.utf8_string,
            8,
            u32::try_from(wm_name.len()).map_err(|_| XwmError::RequestTooLarge)?,
            wm_name,
        )?;

        let supported = [
            self.atoms.net_supporting_wm_check,
            self.atoms.net_wm_name,
            self.atoms.net_wm_window_type,
            self.atoms.net_wm_state,
            self.atoms.wl_surface_id,
            self.atoms.wl_surface_serial,
        ];
        let mut supported_bytes = Vec::with_capacity(supported.len() * 4);
        for atom in supported {
            supported_bytes.extend_from_slice(&atom.to_le_bytes());
        }
        self.send_change_property(
            self.root,
            self.atoms.net_supported,
            XA_ATOM,
            32,
            u32::try_from(supported.len()).map_err(|_| XwmError::RequestTooLarge)?,
            &supported_bytes,
        )?;
        Ok(())
    }

    fn alloc_resource_id(&mut self) -> u32 {
        let offset = self.next_resource_offset;
        self.next_resource_offset = self.next_resource_offset.wrapping_add(1);
        self.resource_id_base | (offset & self.resource_id_mask)
    }

    fn next_seq(&mut self) -> u16 {
        self.seq = self.seq.wrapping_add(1);
        self.seq
    }

    fn send_intern_atom(&mut self, name: &str) -> Result<u16, XwmError> {
        let name_bytes = name.as_bytes();
        let name_len = u16::try_from(name_bytes.len()).map_err(|_| XwmError::RequestTooLarge)?;
        let padded = round_up_4(name_bytes.len());
        let req_words = u16::try_from(2 + padded / 4).map_err(|_| XwmError::RequestTooLarge)?;

        let mut req = Vec::with_capacity(8 + padded);
        req.push(OP_INTERN_ATOM);
        req.push(0); // only_if_exists = false
        req.extend_from_slice(&req_words.to_le_bytes());
        req.extend_from_slice(&name_len.to_le_bytes());
        req.extend_from_slice(&0u16.to_le_bytes());
        req.extend_from_slice(name_bytes);
        req.resize(8 + padded, 0);

        self.write_queue.push_back(req);
        Ok(self.next_seq())
    }

    fn send_create_input_only_window(&mut self, wid: u32, parent: u32) {
        let mut req = Vec::with_capacity(32);
        req.push(OP_CREATE_WINDOW);
        req.push(0); // depth = CopyFromParent
        req.extend_from_slice(&8u16.to_le_bytes());
        req.extend_from_slice(&wid.to_le_bytes());
        req.extend_from_slice(&parent.to_le_bytes());
        req.extend_from_slice(&0i16.to_le_bytes()); // x
        req.extend_from_slice(&0i16.to_le_bytes()); // y
        req.extend_from_slice(&1u16.to_le_bytes()); // width
        req.extend_from_slice(&1u16.to_le_bytes()); // height
        req.extend_from_slice(&0u16.to_le_bytes()); // border_width
        req.extend_from_slice(&WINDOW_CLASS_INPUT_ONLY.to_le_bytes());
        req.extend_from_slice(&0u32.to_le_bytes()); // visual = CopyFromParent
        req.extend_from_slice(&0u32.to_le_bytes()); // value_mask = 0
        self.write_queue.push_back(req);
        let seq = self.next_seq();
        debug_assert!(seq > 0 || self.seq == 0);
    }

    fn send_change_window_attributes(&mut self, window: u32, event_mask: u32) {
        let mut req = Vec::with_capacity(16);
        req.push(OP_CHANGE_WINDOW_ATTRIBUTES);
        req.push(0);
        req.extend_from_slice(&4u16.to_le_bytes());
        req.extend_from_slice(&window.to_le_bytes());
        req.extend_from_slice(&CW_EVENT_MASK.to_le_bytes());
        req.extend_from_slice(&event_mask.to_le_bytes());
        self.write_queue.push_back(req);
        let seq = self.next_seq();
        debug_assert!(seq > 0 || self.seq == 0);
    }

    fn send_map_window(&mut self, window: u32) {
        let mut req = Vec::with_capacity(8);
        req.push(OP_MAP_WINDOW);
        req.push(0);
        req.extend_from_slice(&2u16.to_le_bytes());
        req.extend_from_slice(&window.to_le_bytes());
        self.write_queue.push_back(req);
        let seq = self.next_seq();
        debug_assert!(seq > 0 || self.seq == 0);
    }

    fn send_configure_window(&mut self, window: u32, value_mask: u16, values: &[u32]) {
        let words = u16::try_from(3 + values.len()).unwrap_or(u16::MAX);
        let mut req = Vec::with_capacity(usize::from(words) * 4);
        req.push(OP_CONFIGURE_WINDOW);
        req.push(0);
        req.extend_from_slice(&words.to_le_bytes());
        req.extend_from_slice(&window.to_le_bytes());
        req.extend_from_slice(&value_mask.to_le_bytes());
        req.extend_from_slice(&0u16.to_le_bytes());
        for &val in values {
            req.extend_from_slice(&val.to_le_bytes());
        }
        self.write_queue.push_back(req);
        let seq = self.next_seq();
        debug_assert!(seq > 0 || self.seq == 0);
    }

    fn send_change_property(
        &mut self,
        window: u32,
        property: u32,
        prop_type: u32,
        format: u8,
        data_len: u32,
        data: &[u8],
    ) -> Result<(), XwmError> {
        let padded = round_up_4(data.len());
        let req_words = u16::try_from(6 + padded / 4).map_err(|_| XwmError::RequestTooLarge)?;
        let mut req = Vec::with_capacity(24 + padded);
        req.push(OP_CHANGE_PROPERTY);
        req.push(PROP_MODE_REPLACE);
        req.extend_from_slice(&req_words.to_le_bytes());
        req.extend_from_slice(&window.to_le_bytes());
        req.extend_from_slice(&property.to_le_bytes());
        req.extend_from_slice(&prop_type.to_le_bytes());
        req.push(format);
        req.extend_from_slice(&[0u8; 3]);
        req.extend_from_slice(&data_len.to_le_bytes());
        req.extend_from_slice(data);
        req.resize(24 + padded, 0);
        self.write_queue.push_back(req);
        let seq = self.next_seq();
        debug_assert!(seq > 0 || self.seq == 0);
        Ok(())
    }

    fn send_get_property(&mut self, window: u32, property: u32, kind: PropertyKind) {
        let mut req = Vec::with_capacity(24);
        req.push(OP_GET_PROPERTY);
        req.push(0); // delete = false
        req.extend_from_slice(&6u16.to_le_bytes());
        req.extend_from_slice(&window.to_le_bytes());
        req.extend_from_slice(&property.to_le_bytes());
        req.extend_from_slice(&0u32.to_le_bytes()); // AnyPropertyType
        req.extend_from_slice(&0u32.to_le_bytes()); // long_offset
        req.extend_from_slice(&1024u32.to_le_bytes()); // long_length (4096 bytes)
        self.write_queue.push_back(req);
        let seq = self.next_seq();
        if let Some(replaced) = self
            .pending_props
            .insert(seq, PendingProperty { window, kind })
        {
            vm_log::log!(
                "xwm replaced pending GetProperty for window {} on seq wrap",
                replaced.window
            );
        }
    }

    fn send_set_input_focus(&mut self, window: u32) {
        let mut req = Vec::with_capacity(12);
        req.push(OP_SET_INPUT_FOCUS);
        req.push(REVERT_TO_POINTER_ROOT);
        req.extend_from_slice(&3u16.to_le_bytes());
        req.extend_from_slice(&window.to_le_bytes());
        req.extend_from_slice(&0u32.to_le_bytes()); // CurrentTime
        self.write_queue.push_back(req);
        let seq = self.next_seq();
        debug_assert!(seq > 0 || self.seq == 0);
    }

    fn send_wm_delete_window(&mut self, window: u32) {
        let mut req = Vec::with_capacity(44);
        req.push(OP_SEND_EVENT);
        req.push(0); // propagate = false
        req.extend_from_slice(&11u16.to_le_bytes());
        req.extend_from_slice(&window.to_le_bytes());
        req.extend_from_slice(&0u32.to_le_bytes()); // NoEventMask
        // 32-byte ClientMessage event
        req.push(EV_CLIENT_MESSAGE);
        req.push(32); // format = 32
        req.extend_from_slice(&0u16.to_le_bytes()); // seq
        req.extend_from_slice(&window.to_le_bytes());
        req.extend_from_slice(&self.atoms.wm_protocols.to_le_bytes());
        req.extend_from_slice(&self.atoms.wm_delete_window.to_le_bytes());
        req.extend_from_slice(&0u32.to_le_bytes()); // CurrentTime
        req.resize(44, 0);
        self.write_queue.push_back(req);
        let seq = self.next_seq();
        debug_assert!(seq > 0 || self.seq == 0);
    }

    fn handle_bridge_command(&mut self, cmd: BridgeToXwm) {
        match cmd {
            BridgeToXwm::Resize {
                x11_window,
                width,
                height,
            } => {
                if width > 0 && height > 0 {
                    let clamped_w = u16::try_from(width).unwrap_or(u16::MAX);
                    let clamped_h = u16::try_from(height).unwrap_or(u16::MAX);
                    self.send_configure_window(
                        x11_window,
                        CONFIG_WIDTH | CONFIG_HEIGHT,
                        &[u32::from(clamped_w), u32::from(clamped_h)],
                    );
                    if let Some(win) = self.windows.get_mut(&x11_window) {
                        win.width = clamped_w;
                        win.height = clamped_h;
                    }
                }
            }
            BridgeToXwm::Close { x11_window } => {
                self.send_wm_delete_window(x11_window);
            }
        }
    }

    fn process_buffered_packets(&mut self) -> Result<(), XwmError> {
        while let Some(packet) = self.try_pop_packet()? {
            match packet[0] {
                0 => {
                    let err_code = packet[1];
                    let seq = read_u16_le(&packet, 2);
                    if let Some(pending) = self.pending_props.remove(&seq) {
                        vm_log::log!(
                            "xwm GetProperty error {err_code} for window {}",
                            pending.window
                        );
                    }
                }
                1 => self.handle_reply(&packet),
                _ => self.handle_event(&packet)?,
            }
        }
        Ok(())
    }

    fn handle_reply(&mut self, packet: &[u8]) {
        let seq = read_u16_le(packet, 2);
        let Some(pending) = self.pending_props.remove(&seq) else {
            return;
        };
        let format = packet[1];
        if format != 8 {
            return;
        }
        let value_len = usize::try_from(read_u32_le(packet, 16)).unwrap_or(0);
        let available = packet.len().saturating_sub(PACKET_HEADER_LEN);
        let data = &packet[PACKET_HEADER_LEN..PACKET_HEADER_LEN + value_len.min(available)];

        let Some(win) = self.windows.get_mut(&pending.window) else {
            return;
        };
        match pending.kind {
            PropertyKind::NetWmName => {
                win.net_wm_name = sanitize_x11_string(data);
            }
            PropertyKind::WmName => {
                win.wm_name = sanitize_x11_string(data);
            }
            PropertyKind::WmClass => {
                win.app_id = parse_wm_class(data);
            }
        }

        if win.attached_wl_surface_id.is_some() && !win.override_redirect {
            let sent = self.bridge.tx.send(XwmToBridge::UpdateMetadata {
                x11_window: pending.window,
                title: win.effective_title().to_owned(),
                app_id: win.app_id.clone(),
            });
            if !sent {
                vm_log::log!("xwm bridge channel closed while sending metadata update");
            }
        }
    }

    fn handle_event(&mut self, packet: &[u8]) -> Result<(), XwmError> {
        let event_code = packet[0] & 0x7F;
        match event_code {
            EV_CREATE_NOTIFY => self.handle_create_notify(packet),
            EV_DESTROY_NOTIFY => self.handle_destroy_notify(packet),
            EV_UNMAP_NOTIFY => self.handle_unmap_notify(packet),
            EV_MAP_NOTIFY => self.handle_map_notify(packet),
            EV_MAP_REQUEST => return self.handle_map_request(packet),
            EV_CONFIGURE_REQUEST => self.handle_configure_request(packet),
            EV_PROPERTY_NOTIFY => self.handle_property_notify(packet),
            EV_CLIENT_MESSAGE => self.handle_client_message(packet),
            _ => {}
        }
        Ok(())
    }

    fn handle_create_notify(&mut self, packet: &[u8]) {
        let window = read_u32_le(packet, 8);
        let x = read_i16_le(packet, 12);
        let y = read_i16_le(packet, 14);
        let width = read_u16_le(packet, 16);
        let height = read_u16_le(packet, 18);
        let override_redirect = packet[22] != 0;

        let entry = self.windows.entry(window).or_default();
        entry.override_redirect = override_redirect;
        entry.x = x;
        entry.y = y;
        entry.width = width;
        entry.height = height;

        if !override_redirect {
            self.send_change_window_attributes(window, EVENT_PROPERTY_CHANGE);
        }
    }

    fn handle_destroy_notify(&mut self, packet: &[u8]) {
        let window = read_u32_le(packet, 8);
        if let Some(removed) = self.windows.remove(&window) {
            if removed.attached_wl_surface_id.is_some() && !removed.override_redirect {
                let sent = self
                    .bridge
                    .tx
                    .send(XwmToBridge::DestroySurface { x11_window: window });
                if !sent {
                    vm_log::log!("xwm bridge channel closed during DestroyNotify");
                }
            }
        }
    }

    fn handle_unmap_notify(&mut self, packet: &[u8]) {
        let window = read_u32_le(packet, 8);
        if let Some(win) = self.windows.get_mut(&window) {
            win.mapped = false;
            win.wl_surface_id = None;
            let was_attached = win.attached_wl_surface_id.take().is_some();
            if was_attached && !win.override_redirect {
                let sent = self
                    .bridge
                    .tx
                    .send(XwmToBridge::DestroySurface { x11_window: window });
                if !sent {
                    vm_log::log!("xwm bridge channel closed during UnmapNotify");
                }
            }
        }
    }

    fn handle_map_notify(&mut self, packet: &[u8]) {
        let window = read_u32_le(packet, 8);
        let override_redirect = packet[12] != 0;
        let win = self.windows.entry(window).or_default();
        win.mapped = true;
        win.override_redirect = override_redirect;
        self.try_attach_surface(window);
    }

    fn handle_map_request(&mut self, packet: &[u8]) -> Result<(), XwmError> {
        let window = read_u32_le(packet, 8);
        let win = self.windows.entry(window).or_default();
        win.mapped = true;

        self.send_map_window(window);
        let mut wm_state_bytes = [0u8; 8];
        wm_state_bytes[0..4].copy_from_slice(&WM_STATE_NORMAL.to_le_bytes());
        self.send_change_property(
            window,
            self.atoms.wm_state,
            self.atoms.wm_state,
            32,
            2,
            &wm_state_bytes,
        )?;
        self.send_get_property(window, self.atoms.net_wm_name, PropertyKind::NetWmName);
        self.send_get_property(window, self.atoms.wm_name, PropertyKind::WmName);
        self.send_get_property(window, self.atoms.wm_class, PropertyKind::WmClass);
        self.send_set_input_focus(window);

        self.try_attach_surface(window);
        Ok(())
    }

    fn handle_configure_request(&mut self, packet: &[u8]) {
        let stack_mode = packet[1];
        let window = read_u32_le(packet, 8);
        let sibling = read_u32_le(packet, 12);
        let x = read_i16_le(packet, 16);
        let y = read_i16_le(packet, 18);
        let width = read_u16_le(packet, 20);
        let height = read_u16_le(packet, 22);
        let border_width = read_u16_le(packet, 24);
        let requested_mask = read_u16_le(packet, 26)
            & (CONFIG_X
                | CONFIG_Y
                | CONFIG_WIDTH
                | CONFIG_HEIGHT
                | CONFIG_BORDER_WIDTH
                | CONFIG_SIBLING
                | CONFIG_STACK_MODE);

        let mut values = Vec::with_capacity(7);
        if requested_mask & CONFIG_X != 0 {
            values.push(u32::from(x.cast_unsigned()));
        }
        if requested_mask & CONFIG_Y != 0 {
            values.push(u32::from(y.cast_unsigned()));
        }
        if requested_mask & CONFIG_WIDTH != 0 {
            values.push(u32::from(width));
        }
        if requested_mask & CONFIG_HEIGHT != 0 {
            values.push(u32::from(height));
        }
        if requested_mask & CONFIG_BORDER_WIDTH != 0 {
            values.push(u32::from(border_width));
        }
        if requested_mask & CONFIG_SIBLING != 0 {
            values.push(sibling);
        }
        if requested_mask & CONFIG_STACK_MODE != 0 {
            values.push(u32::from(stack_mode));
        }

        self.send_configure_window(window, requested_mask, &values);

        let win = self.windows.entry(window).or_default();
        if requested_mask & CONFIG_X != 0 {
            win.x = x;
        }
        if requested_mask & CONFIG_Y != 0 {
            win.y = y;
        }
        if requested_mask & CONFIG_WIDTH != 0 {
            win.width = width;
        }
        if requested_mask & CONFIG_HEIGHT != 0 {
            win.height = height;
        }
    }

    fn handle_property_notify(&mut self, packet: &[u8]) {
        let window = read_u32_le(packet, 4);
        let atom = read_u32_le(packet, 8);
        if atom == self.atoms.net_wm_name {
            self.send_get_property(window, atom, PropertyKind::NetWmName);
        } else if atom == self.atoms.wm_name {
            self.send_get_property(window, atom, PropertyKind::WmName);
        } else if atom == self.atoms.wm_class {
            self.send_get_property(window, atom, PropertyKind::WmClass);
        }
    }

    fn handle_client_message(&mut self, packet: &[u8]) {
        let format = packet[1];
        let window = read_u32_le(packet, 4);
        let msg_type = read_u32_le(packet, 8);
        if msg_type == self.atoms.wl_surface_id && format == 32 {
            let wl_surface_id = read_u32_le(packet, 12);
            let win = self.windows.entry(window).or_default();
            win.wl_surface_id = (wl_surface_id != 0).then_some(wl_surface_id);
            self.try_attach_surface(window);
        }
    }

    fn try_attach_surface(&mut self, window: u32) {
        let attach_msg = {
            let Some(win) = self.windows.get_mut(&window) else {
                return;
            };
            let Some(wl_surface_id) = win.wl_surface_id else {
                return;
            };
            if wl_surface_id == 0 || win.attached_wl_surface_id == Some(wl_surface_id) {
                return;
            }
            win.attached_wl_surface_id = Some(wl_surface_id);
            if win.override_redirect {
                XwmToBridge::AttachSurface {
                    x11_window: window,
                    wl_surface_id,
                    title: String::new(),
                    app_id: String::new(),
                    override_redirect: true,
                }
            } else {
                XwmToBridge::AttachSurface {
                    x11_window: window,
                    wl_surface_id,
                    title: win.effective_title().to_owned(),
                    app_id: win.app_id.clone(),
                    override_redirect: false,
                }
            }
        };
        if !self.bridge.tx.send(attach_msg) {
            vm_log::log!("xwm bridge channel closed while attaching window {window}");
        }
    }

    fn buffered_bytes(&self) -> usize {
        self.read_buf.len().saturating_sub(self.read_pos)
    }

    fn consume_read(&mut self, len: usize) {
        self.read_pos += len;
        if self.read_pos == self.read_buf.len() {
            self.read_buf.clear();
            self.read_pos = 0;
        } else if self.read_pos >= COMPACT_THRESHOLD {
            let remaining = self.read_buf.len() - self.read_pos;
            self.read_buf.copy_within(self.read_pos.., 0);
            self.read_buf.truncate(remaining);
            self.read_pos = 0;
        }
    }

    fn try_pop_packet(&mut self) -> Result<Option<Vec<u8>>, XwmError> {
        if self.buffered_bytes() < PACKET_HEADER_LEN {
            if self.eof && self.buffered_bytes() > 0 {
                return Err(XwmError::UnexpectedEof);
            }
            return Ok(None);
        }

        let slice = &self.read_buf[self.read_pos..];
        let total_len = if slice[0] == 1 {
            let extra_words = usize::try_from(read_u32_le(slice, 4))
                .map_err(|_| XwmError::ReplyTooLarge(usize::MAX))?;
            let extra_bytes = extra_words
                .checked_mul(4)
                .ok_or(XwmError::ReplyTooLarge(usize::MAX))?;
            if extra_bytes > MAX_REPLY_ADDITIONAL_BYTES {
                return Err(XwmError::ReplyTooLarge(extra_bytes));
            }
            PACKET_HEADER_LEN + extra_bytes
        } else {
            PACKET_HEADER_LEN
        };

        if self.buffered_bytes() < total_len {
            if self.eof {
                return Err(XwmError::UnexpectedEof);
            }
            return Ok(None);
        }

        let packet = self.read_buf[self.read_pos..self.read_pos + total_len].to_vec();
        self.consume_read(total_len);
        Ok(Some(packet))
    }

    fn read_next_packet_blocking(&mut self) -> Result<Vec<u8>, XwmError> {
        loop {
            if let Some(packet) = self.try_pop_packet()? {
                return Ok(packet);
            }
            if self.eof {
                return Err(XwmError::UnexpectedEof);
            }
            self.wait_for_x11(PollFlags::IN)?;
            self.read_nonblocking()?;
        }
    }

    fn read_exact_blocking(&mut self, needed: usize) -> Result<(), XwmError> {
        while self.buffered_bytes() < needed {
            if self.eof {
                return Err(XwmError::UnexpectedEof);
            }
            self.wait_for_x11(PollFlags::IN)?;
            self.read_nonblocking()?;
        }
        Ok(())
    }

    fn flush_blocking(&mut self) -> Result<(), XwmError> {
        while !self.write_queue.is_empty() {
            self.flush_nonblocking()?;
            if !self.write_queue.is_empty() {
                self.wait_for_x11(PollFlags::OUT)?;
            }
        }
        Ok(())
    }

    fn wait_for_x11(&self, events: PollFlags) -> Result<(), XwmError> {
        loop {
            let mut poll_fds = [PollFd::new(&self.x11_fd, events)];
            match poll(&mut poll_fds, None) {
                Ok(_) => return Ok(()),
                Err(Errno::INTR) => {}
                Err(err) => return Err(XwmError::Io(err.into())),
            }
        }
    }

    fn read_nonblocking(&mut self) -> Result<(), XwmError> {
        let mut scratch = [0u8; READ_CHUNK_LEN];
        loop {
            match rustix::io::read(self.x11_fd.as_fd(), &mut scratch) {
                Ok(0) => {
                    self.eof = true;
                    return Ok(());
                }
                Ok(n) => {
                    self.read_buf.extend_from_slice(&scratch[..n]);
                }
                Err(Errno::INTR) => {}
                Err(err) if err == Errno::AGAIN || err == Errno::WOULDBLOCK => return Ok(()),
                Err(err) => return Err(XwmError::Io(err.into())),
            }
        }
    }

    fn flush_nonblocking(&mut self) -> Result<(), XwmError> {
        while let Some(front) = self.write_queue.front() {
            match rustix::io::write(self.x11_fd.as_fd(), &front[self.write_offset..]) {
                Ok(0) => {
                    return Err(XwmError::Io(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "X11 socket write returned zero bytes",
                    )));
                }
                Ok(sent) => {
                    self.write_offset += sent;
                    if self.write_offset == front.len() {
                        let finished = self.write_queue.pop_front();
                        debug_assert!(finished.is_some());
                        self.write_offset = 0;
                    }
                }
                Err(Errno::INTR) => {}
                Err(err) if err == Errno::AGAIN || err == Errno::WOULDBLOCK => return Ok(()),
                Err(err) => return Err(XwmError::Io(err.into())),
            }
        }
        Ok(())
    }
}

fn set_nonblocking(fd: BorrowedFd<'_>) -> io::Result<()> {
    let flags = fcntl_getfl(fd).map_err(io::Error::from)?;
    fcntl_setfl(fd, flags | OFlags::NONBLOCK).map_err(io::Error::from)
}

const fn round_up_4(len: usize) -> usize {
    (len + 3) & !3
}

fn read_u16_le(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn read_i16_le(bytes: &[u8], offset: usize) -> i16 {
    i16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn read_u32_le(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

fn sanitize_x11_string(bytes: &[u8]) -> String {
    let trimmed = bytes.split(|&b| b == 0).next().unwrap_or(&[]);
    String::from_utf8_lossy(trimmed).into_owned()
}

fn parse_wm_class(bytes: &[u8]) -> String {
    let mut parts = bytes.split(|&b| b == 0);
    let instance = parts.next().unwrap_or(&[]);
    let class = parts.next().unwrap_or(&[]);
    let chosen = if class.is_empty() { instance } else { class };
    String::from_utf8_lossy(chosen).into_owned()
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::error::Error;
    use std::io::{Read, Write};
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::thread;

    use super::{
        read_u16_le, read_u32_le, round_up_4, xwm_channel_pair, BridgeToXwm, Xwm, XwmToBridge,
        ATOM_NAMES, CONFIG_HEIGHT, CONFIG_WIDTH, CW_EVENT_MASK, EVENT_PROPERTY_CHANGE,
        EVENT_SUBSTRUCTURE_NOTIFY, EVENT_SUBSTRUCTURE_REDIRECT, EV_CLIENT_MESSAGE,
        EV_CREATE_NOTIFY, EV_MAP_NOTIFY, EV_MAP_REQUEST, OP_CHANGE_PROPERTY,
        OP_CHANGE_WINDOW_ATTRIBUTES,
        OP_CONFIGURE_WINDOW, OP_CREATE_WINDOW, OP_GET_PROPERTY, OP_INTERN_ATOM, OP_MAP_WINDOW,
        OP_SEND_EVENT, OP_SET_INPUT_FOCUS,
    };

    fn read_x11_request(stream: &mut UnixStream) -> Result<Vec<u8>, Box<dyn Error>> {
        let mut hdr = [0u8; 4];
        stream.read_exact(&mut hdr)?;
        let words = usize::from(read_u16_le(&hdr, 2));
        let mut req = vec![0u8; words * 4];
        req[0..4].copy_from_slice(&hdr);
        if req.len() > 4 {
            stream.read_exact(&mut req[4..])?;
        }
        Ok(req)
    }

    fn send_setup_success(stream: &mut UnixStream, root: u32) -> Result<(), Box<dyn Error>> {
        let mut body = vec![0u8; 32 + 4 + 40];
        body[0..4].copy_from_slice(&1u32.to_le_bytes()); // release
        body[4..8].copy_from_slice(&0x0020_0000u32.to_le_bytes()); // resource_id_base
        body[8..12].copy_from_slice(&0x001F_FFFFu32.to_le_bytes()); // resource_id_mask
        body[16..18].copy_from_slice(&4u16.to_le_bytes()); // vendor_len = 4
        body[20] = 1; // num_roots = 1
        body[21] = 0; // num_pixmap_formats = 0
        body[32..36].copy_from_slice(b"mock");
        body[36..40].copy_from_slice(&root.to_le_bytes());

        let words = u16::try_from(body.len() / 4)?;
        let mut hdr = [0u8; 8];
        hdr[0] = 1; // Success
        hdr[2..4].copy_from_slice(&11u16.to_le_bytes());
        hdr[6..8].copy_from_slice(&words.to_le_bytes());
        stream.write_all(&hdr)?;
        stream.write_all(&body)?;
        Ok(())
    }

    fn run_mock_x11_startup(
        server_sock: &mut UnixStream,
        root_win: u32,
    ) -> Result<(HashMap<String, u32>, u16), Box<dyn Error>> {
        let mut setup_req = [0u8; 12];
        server_sock.read_exact(&mut setup_req)?;
        assert_eq!(setup_req[0], b'l');
        assert_eq!(read_u16_le(&setup_req, 2), 11);
        assert_eq!(read_u16_le(&setup_req, 4), 0);

        send_setup_success(server_sock, root_win)?;

        let mut atoms: HashMap<String, u32> = HashMap::new();
        let mut seq = 0u16;
        for idx in 0..ATOM_NAMES.len() {
            let req = read_x11_request(server_sock)?;
            seq = seq.wrapping_add(1);
            assert_eq!(req[0], OP_INTERN_ATOM);
            let name_len = usize::from(read_u16_le(&req, 4));
            let name = std::str::from_utf8(&req[8..8 + name_len])?.to_owned();
            let atom_id = 100u32 + u32::try_from(idx)?;
            let prev = atoms.insert(name, atom_id);
            assert!(prev.is_none());

            let mut reply = [0u8; 32];
            reply[0] = 1;
            reply[2..4].copy_from_slice(&seq.to_le_bytes());
            reply[8..12].copy_from_slice(&atom_id.to_le_bytes());
            server_sock.write_all(&reply)?;
        }

        let cwa = read_x11_request(server_sock)?;
        seq = seq.wrapping_add(1);
        assert_eq!(cwa[0], OP_CHANGE_WINDOW_ATTRIBUTES);
        assert_eq!(read_u32_le(&cwa, 4), root_win);
        assert_eq!(read_u32_le(&cwa, 8), CW_EVENT_MASK);
        assert_eq!(
            read_u32_le(&cwa, 12),
            EVENT_SUBSTRUCTURE_REDIRECT | EVENT_SUBSTRUCTURE_NOTIFY | EVENT_PROPERTY_CHANGE
        );

        let create_win = read_x11_request(server_sock)?;
        seq = seq.wrapping_add(1);
        assert_eq!(create_win[0], OP_CREATE_WINDOW);
        for _ in 0..4 {
            let prop_req = read_x11_request(server_sock)?;
            seq = seq.wrapping_add(1);
            assert_eq!(prop_req[0], OP_CHANGE_PROPERTY);
        }
        Ok((atoms, seq))
    }

    fn send_create_and_map_window(
        server_sock: &mut UnixStream,
        root_win: u32,
        app_win: u32,
        atoms: &HashMap<String, u32>,
        mut seq: u16,
    ) -> Result<(), Box<dyn Error>> {
        let mut create_ev = [0u8; 32];
        create_ev[0] = EV_CREATE_NOTIFY;
        create_ev[4..8].copy_from_slice(&root_win.to_le_bytes());
        create_ev[8..12].copy_from_slice(&app_win.to_le_bytes());
        create_ev[16..18].copy_from_slice(&640u16.to_le_bytes());
        create_ev[18..20].copy_from_slice(&480u16.to_le_bytes());
        server_sock.write_all(&create_ev)?;

        let child_cwa = read_x11_request(server_sock)?;
        seq = seq.wrapping_add(1);
        assert_eq!(child_cwa[0], OP_CHANGE_WINDOW_ATTRIBUTES);
        assert_eq!(read_u32_le(&child_cwa, 4), app_win);

        let mut map_ev = [0u8; 32];
        map_ev[0] = EV_MAP_REQUEST;
        map_ev[4..8].copy_from_slice(&root_win.to_le_bytes());
        map_ev[8..12].copy_from_slice(&app_win.to_le_bytes());
        server_sock.write_all(&map_ev)?;

        let map_req = read_x11_request(server_sock)?;
        seq = seq.wrapping_add(1);
        assert_eq!(map_req[0], OP_MAP_WINDOW);
        assert_eq!(read_u32_le(&map_req, 4), app_win);

        let wm_state_req = read_x11_request(server_sock)?;
        seq = seq.wrapping_add(1);
        assert_eq!(wm_state_req[0], OP_CHANGE_PROPERTY);

        let mut get_prop_seqs = Vec::new();
        for _ in 0..3 {
            let gp = read_x11_request(server_sock)?;
            seq = seq.wrapping_add(1);
            assert_eq!(gp[0], OP_GET_PROPERTY);
            get_prop_seqs.push((seq, read_u32_le(&gp, 8)));
        }

        let focus_req = read_x11_request(server_sock)?;
        assert_eq!(focus_req[0], OP_SET_INPUT_FOCUS);
        assert_eq!(read_u32_le(&focus_req, 4), app_win);

        for (gp_seq, prop_atom) in get_prop_seqs {
            let value: &[u8] = if Some(&prop_atom) == atoms.get("_NET_WM_NAME") {
                b"Hello X11"
            } else if Some(&prop_atom) == atoms.get("WM_CLASS") {
                b"xterm\0XTerm\0"
            } else {
                b""
            };
            let padded = round_up_4(value.len());
            let mut reply = vec![0u8; 32 + padded];
            reply[0] = 1;
            reply[1] = 8;
            reply[2..4].copy_from_slice(&gp_seq.to_le_bytes());
            let extra_words = u32::try_from(padded / 4)?;
            reply[4..8].copy_from_slice(&extra_words.to_le_bytes());
            let val_len = u32::try_from(value.len())?;
            reply[16..20].copy_from_slice(&val_len.to_le_bytes());
            reply[32..32 + value.len()].copy_from_slice(value);
            server_sock.write_all(&reply)?;
        }
        Ok(())
    }

    #[test]
    fn xwm_handshake_atoms_map_attach_resize_and_close() -> Result<(), Box<dyn Error>> {
        let (xwm_sock, mut server_sock) = UnixStream::pair()?;
        let (bridge_ch, xwm_handle) = xwm_channel_pair()?;

        let xwm_thread = thread::spawn(move || -> Result<(), String> {
            let mut xwm =
                Xwm::connect(OwnedFd::from(xwm_sock), xwm_handle).map_err(|e| e.to_string())?;
            xwm.run().map_err(|e| e.to_string())
        });

        let root_win = 0x0000_00AAu32;
        let (atoms, seq) = run_mock_x11_startup(&mut server_sock, root_win)?;
        let app_win = 0x0040_0001u32;
        send_create_and_map_window(&mut server_sock, root_win, app_win, &atoms, seq)?;

        let wl_surface_atom = *atoms
            .get("WL_SURFACE_ID")
            .ok_or("missing WL_SURFACE_ID atom")?;
        let mut cm = [0u8; 32];
        cm[0] = EV_CLIENT_MESSAGE;
        cm[1] = 32;
        cm[4..8].copy_from_slice(&app_win.to_le_bytes());
        cm[8..12].copy_from_slice(&wl_surface_atom.to_le_bytes());
        cm[12..16].copy_from_slice(&42u32.to_le_bytes());
        server_sock.write_all(&cm)?;

        let mut attached = None;
        for _ in 0..50 {
            let (msgs, _) = bridge_ch.rx.drain();
            if let Some(first) = msgs.into_iter().next() {
                attached = Some(first);
                break;
            }
            thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(
            attached,
            Some(XwmToBridge::AttachSurface {
                x11_window: app_win,
                wl_surface_id: 42,
                title: String::from("Hello X11"),
                app_id: String::from("XTerm"),
                override_redirect: false,
            })
        );

        assert!(bridge_ch.tx.send(BridgeToXwm::Resize {
            x11_window: app_win,
            width: 1024,
            height: 768,
        }));
        let cfg_req = read_x11_request(&mut server_sock)?;
        assert_eq!(cfg_req[0], OP_CONFIGURE_WINDOW);
        assert_eq!(read_u32_le(&cfg_req, 4), app_win);
        assert_eq!(read_u16_le(&cfg_req, 8), CONFIG_WIDTH | CONFIG_HEIGHT);
        assert_eq!(read_u32_le(&cfg_req, 12), 1024);
        assert_eq!(read_u32_le(&cfg_req, 16), 768);

        assert!(bridge_ch.tx.send(BridgeToXwm::Close {
            x11_window: app_win,
        }));
        let close_req = read_x11_request(&mut server_sock)?;
        assert_eq!(close_req[0], OP_SEND_EVENT);
        assert_eq!(read_u32_le(&close_req, 4), app_win);
        assert_eq!(close_req[12], EV_CLIENT_MESSAGE);
        assert_eq!(close_req[13], 32);
        assert_eq!(
            Some(&read_u32_le(&close_req, 20)),
            atoms.get("WM_PROTOCOLS")
        );
        assert_eq!(
            Some(&read_u32_le(&close_req, 24)),
            atoms.get("WM_DELETE_WINDOW")
        );

        drop(server_sock);
        let thread_res = xwm_thread.join().map_err(|_| "xwm thread panicked")?;
        assert!(thread_res.is_ok(), "xwm error: {thread_res:?}");
        Ok(())
    }

    #[test]
    fn xwm_emits_deduplicated_override_redirect_attach_surface() -> Result<(), Box<dyn Error>> {
        let (xwm_sock, mut server_sock) = UnixStream::pair()?;
        let (bridge_ch, xwm_handle) = xwm_channel_pair()?;

        let xwm_thread = thread::spawn(move || -> Result<(), String> {
            let mut xwm =
                Xwm::connect(OwnedFd::from(xwm_sock), xwm_handle).map_err(|e| e.to_string())?;
            xwm.run().map_err(|e| e.to_string())
        });

        let root_win = 0x0000_00AAu32;
        let (atoms, seq) = run_mock_x11_startup(&mut server_sock, root_win)?;
        assert!(seq > 0);
        let wl_surface_atom = *atoms
            .get("WL_SURFACE_ID")
            .ok_or("missing WL_SURFACE_ID atom")?;

        // Window 1: CreateNotify(OR) -> MapNotify(OR) -> WL_SURFACE_ID -> duplicate WL_SURFACE_ID & MapNotify.
        let menu_win = 0x0040_0010u32;
        let mut create_ev = [0u8; 32];
        create_ev[0] = EV_CREATE_NOTIFY;
        create_ev[4..8].copy_from_slice(&root_win.to_le_bytes());
        create_ev[8..12].copy_from_slice(&menu_win.to_le_bytes());
        create_ev[16..18].copy_from_slice(&200u16.to_le_bytes());
        create_ev[18..20].copy_from_slice(&120u16.to_le_bytes());
        create_ev[22] = 1; // override_redirect = true
        server_sock.write_all(&create_ev)?;

        let mut map_ev = [0u8; 32];
        map_ev[0] = EV_MAP_NOTIFY;
        map_ev[4..8].copy_from_slice(&root_win.to_le_bytes());
        map_ev[8..12].copy_from_slice(&menu_win.to_le_bytes());
        map_ev[12] = 1; // override_redirect = true
        server_sock.write_all(&map_ev)?;

        let mut cm = [0u8; 32];
        cm[0] = EV_CLIENT_MESSAGE;
        cm[1] = 32;
        cm[4..8].copy_from_slice(&menu_win.to_le_bytes());
        cm[8..12].copy_from_slice(&wl_surface_atom.to_le_bytes());
        cm[12..16].copy_from_slice(&99u32.to_le_bytes());
        server_sock.write_all(&cm)?;
        // Repeat identical WL_SURFACE_ID and MapNotify; must be deduplicated.
        server_sock.write_all(&cm)?;
        server_sock.write_all(&map_ev)?;

        // Window 2: CreateNotify(OR) -> WL_SURFACE_ID -> MapNotify(OR) (reverse event ordering).
        let tooltip_win = 0x0040_0011u32;
        create_ev[8..12].copy_from_slice(&tooltip_win.to_le_bytes());
        server_sock.write_all(&create_ev)?;
        cm[4..8].copy_from_slice(&tooltip_win.to_le_bytes());
        cm[12..16].copy_from_slice(&100u32.to_le_bytes());
        server_sock.write_all(&cm)?;
        map_ev[8..12].copy_from_slice(&tooltip_win.to_le_bytes());
        server_sock.write_all(&map_ev)?;

        drop(server_sock);
        let thread_res = xwm_thread.join().map_err(|_| "xwm thread panicked")?;
        assert!(thread_res.is_ok(), "xwm error: {thread_res:?}");

        let (msgs, _) = bridge_ch.rx.drain();
        assert_eq!(
            msgs,
            vec![
                XwmToBridge::AttachSurface {
                    x11_window: menu_win,
                    wl_surface_id: 99,
                    title: String::new(),
                    app_id: String::new(),
                    override_redirect: true,
                },
                XwmToBridge::AttachSurface {
                    x11_window: tooltip_win,
                    wl_surface_id: 100,
                    title: String::new(),
                    app_id: String::new(),
                    override_redirect: true,
                },
            ]
        );
        Ok(())
    }
}
