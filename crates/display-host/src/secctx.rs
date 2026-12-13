// SPDX-License-Identifier: MIT

//! Host Wayland `wp_security_context_manager_v1` setup.

use std::error::Error;
use std::fmt;
use std::fs;
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use isolated_vm_display_wire::wayland::schema::security_context;
use isolated_vm_display_wire::wayland::wire::{
    ArgReader, ArgWriter, WireError, WireMessage, WireReader, WireWriter,
};
use isolated_vm_display_wire::{FlushStatus, ReadStatus};
use rustix::event::{poll, PollFd, PollFlags};
use rustix::fs::{fchmod, Mode};
use rustix::io::Errno;
use rustix::net::{
    bind, listen, socket_with, AddressFamily, SocketAddrUnix, SocketFlags, SocketType,
};
use rustix::pipe::{pipe_with, PipeFlags};
use vm_log::log;

use crate::seqpacket::{remove_stale_socket, SeqpacketError};
use crate::shutdown_unix_stream_cleanly;

const WL_DISPLAY_ID: u32 = 1;
const WL_REGISTRY_ID: u32 = 2;
const INITIAL_SYNC_ID: u32 = 3;
const SECCTX_MANAGER_ID: u32 = 4;
const SECCTX_ID: u32 = 5;
const COMMIT_SYNC_ID: u32 = 6;

const WL_DISPLAY_REQ_SYNC: u16 = 0;
const WL_DISPLAY_REQ_GET_REGISTRY: u16 = 1;
const WL_DISPLAY_EVT_ERROR: u16 = 0;

const WL_REGISTRY_REQ_BIND: u16 = 0;
const WL_REGISTRY_EVT_GLOBAL: u16 = 0;

const WL_CALLBACK_EVT_DONE: u16 = 0;

/// Active Wayland security context listener.
///
/// Dropping this value closes the `close_fd` pipe (telling the compositor to close the
/// security context listener) and unlinks the Unix socket path.
#[derive(Debug)]
pub struct SecurityContext {
    listener_path: PathBuf,
    close_tx: Option<OwnedFd>,
}

impl SecurityContext {
    /// Path to the compositor-managed security-context Wayland socket.
    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.listener_path
    }
}

impl Drop for SecurityContext {
    fn drop(&mut self) {
        if let Some(close_tx) = self.close_tx.take() {
            drop(close_tx);
        }
        let remove_res = fs::remove_file(&self.listener_path);
        drop(remove_res);
    }
}

/// Errors produced while probing or establishing `wp_security_context_v1`.
#[derive(Debug)]
pub enum SecurityContextError {
    /// Connecting to the host Wayland compositor failed.
    Connect(io::Error),
    /// Setting up the local security-context listener socket or close pipe failed.
    SocketSetup(io::Error),
    /// Existing path at the listener location was not a socket or could not be removed.
    StalePath(SeqpacketError),
    /// Wayland wire framing or argument error.
    Wire(WireError),
    /// Polling the Wayland socket failed.
    Poll(io::Error),
    /// The host compositor closed the connection during setup.
    Disconnected,
    /// The host compositor sent `wl_display.error`.
    CompositorError {
        /// Offending object ID.
        object_id: u32,
        /// Interface-specific error code.
        code: u32,
        /// Compositor diagnostic message.
        message: String,
    },
}

impl fmt::Display for SecurityContextError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connect(_) => f.write_str("failed to connect to host Wayland compositor"),
            Self::SocketSetup(_) => {
                f.write_str("failed to prepare Wayland security-context listener socket")
            }
            Self::StalePath(_) => {
                f.write_str("failed to clear stale Wayland security-context listener path")
            }
            Self::Wire(_) => f.write_str("Wayland wire error during security-context setup"),
            Self::Poll(_) => f.write_str("poll failed during security-context setup"),
            Self::Disconnected => {
                f.write_str("host Wayland compositor disconnected during security-context setup")
            }
            Self::CompositorError {
                object_id,
                code,
                message,
            } => write!(
                f,
                "host Wayland compositor error on object {object_id} (code {code}): {message}"
            ),
        }
    }
}

impl Error for SecurityContextError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Connect(err) | Self::SocketSetup(err) | Self::Poll(err) => Some(err),
            Self::StalePath(err) => Some(err),
            Self::Wire(err) => Some(err),
            Self::Disconnected | Self::CompositorError { .. } => None,
        }
    }
}

/// Probes `wayland_socket` for `wp_security_context_manager_v1` and, if supported, creates
/// a sandboxed listener at `listener_path` tagged with `vm_id`.
///
/// Returns `Ok(None)` if the host compositor does not advertise `wp_security_context_manager_v1`.
///
/// # Errors
///
/// Fails if connecting to the compositor, binding the listener socket, or completing the
/// Wayland roundtrip fails.
pub fn establish(
    wayland_socket: &Path,
    listener_path: &Path,
    vm_id: &str,
) -> Result<Option<SecurityContext>, SecurityContextError> {
    let stream = UnixStream::connect(wayland_socket).map_err(SecurityContextError::Connect)?;
    stream
        .set_nonblocking(true)
        .map_err(SecurityContextError::Connect)?;

    let mut reader = WireReader::new();
    let mut writer = WireWriter::new();

    // Step 1: wl_display.get_registry(2) + wl_display.sync(3)
    let mut reg_args = ArgWriter::new();
    reg_args.write_u32(WL_REGISTRY_ID);
    writer
        .enqueue(WireMessage {
            object_id: WL_DISPLAY_ID,
            opcode: WL_DISPLAY_REQ_GET_REGISTRY,
            payload: reg_args.into_bytes(),
            fds: Vec::new(),
        })
        .map_err(SecurityContextError::Wire)?;

    let mut sync_args = ArgWriter::new();
    sync_args.write_u32(INITIAL_SYNC_ID);
    writer
        .enqueue(WireMessage {
            object_id: WL_DISPLAY_ID,
            opcode: WL_DISPLAY_REQ_SYNC,
            payload: sync_args.into_bytes(),
            fds: Vec::new(),
        })
        .map_err(SecurityContextError::Wire)?;

    let mut manager_global: Option<(u32, u32)> = None;
    roundtrip(&stream, &mut reader, &mut writer, INITIAL_SYNC_ID, |msg| {
        if msg.object_id == WL_REGISTRY_ID && msg.opcode == WL_REGISTRY_EVT_GLOBAL {
            let mut args = ArgReader::new(&msg.payload);
            let name = args.read_u32().map_err(SecurityContextError::Wire)?;
            let interface = args.read_string().map_err(SecurityContextError::Wire)?;
            let version = args.read_u32().map_err(SecurityContextError::Wire)?;
            args.finish().map_err(SecurityContextError::Wire)?;
            if interface == security_context::MANAGER_INTERFACE && version >= 1 {
                manager_global = Some((name, version.min(security_context::MANAGER_VERSION)));
            }
        }
        Ok(())
    })?;

    let Some((global_name, bind_version)) = manager_global else {
        shutdown_unix_stream_cleanly(stream.as_fd());
        return Ok(None);
    };

    // Step 2: Create 0600 listener socket and close pipe, then commit the security context.
    remove_stale_socket(listener_path).map_err(SecurityContextError::StalePath)?;
    let addr = SocketAddrUnix::new(listener_path)
        .map_err(|err| SecurityContextError::SocketSetup(err.into()))?;
    let listen_fd = socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC,
        None,
    )
    .map_err(|err| SecurityContextError::SocketSetup(err.into()))?;
    fchmod(&listen_fd, Mode::RUSR | Mode::WUSR)
        .map_err(|err| SecurityContextError::SocketSetup(err.into()))?;
    bind(&listen_fd, &addr).map_err(|err| SecurityContextError::SocketSetup(err.into()))?;
    listen(&listen_fd, 64).map_err(|err| SecurityContextError::SocketSetup(err.into()))?;

    let (close_rx, close_tx) = pipe_with(PipeFlags::CLOEXEC)
        .map_err(|err| SecurityContextError::SocketSetup(err.into()))?;

    let setup_result = send_and_commit_context(
        &stream,
        &mut reader,
        &mut writer,
        ContextSetup {
            global_name,
            bind_version,
            listen_fd,
            close_rx,
            vm_id,
        },
    );
    if let Err(err) = setup_result {
        shutdown_unix_stream_cleanly(stream.as_fd());
        if let Err(remove_err) = fs::remove_file(listener_path) {
            if remove_err.kind() != io::ErrorKind::NotFound {
                log!(
                    "display-host: failed to remove security-context listener {}: {remove_err}",
                    listener_path.display()
                );
            }
        }
        return Err(err);
    }

    shutdown_unix_stream_cleanly(stream.as_fd());
    Ok(Some(SecurityContext {
        listener_path: listener_path.to_path_buf(),
        close_tx: Some(close_tx),
    }))
}

struct ContextSetup<'a> {
    global_name: u32,
    bind_version: u32,
    listen_fd: OwnedFd,
    close_rx: OwnedFd,
    vm_id: &'a str,
}

fn send_and_commit_context(
    stream: &UnixStream,
    reader: &mut WireReader,
    writer: &mut WireWriter,
    setup: ContextSetup<'_>,
) -> Result<(), SecurityContextError> {
    let ContextSetup {
        global_name,
        bind_version,
        listen_fd,
        close_rx,
        vm_id,
    } = setup;
    // wl_registry.bind(name, "wp_security_context_manager_v1", ver, 4)
    let mut bind_args = ArgWriter::new();
    bind_args.write_u32(global_name);
    bind_args
        .write_new_id_untyped(
            security_context::MANAGER_INTERFACE,
            bind_version,
            SECCTX_MANAGER_ID,
        )
        .map_err(SecurityContextError::Wire)?;
    writer
        .enqueue(WireMessage {
            object_id: WL_REGISTRY_ID,
            opcode: WL_REGISTRY_REQ_BIND,
            payload: bind_args.into_bytes(),
            fds: Vec::new(),
        })
        .map_err(SecurityContextError::Wire)?;

    // wp_security_context_manager_v1.create_listener(5, listen_fd, close_rx)
    let mut create_args = ArgWriter::new();
    create_args.write_u32(SECCTX_ID);
    writer
        .enqueue(WireMessage {
            object_id: SECCTX_MANAGER_ID,
            opcode: security_context::MANAGER_REQ_CREATE_LISTENER,
            payload: create_args.into_bytes(),
            fds: vec![listen_fd, close_rx],
        })
        .map_err(SecurityContextError::Wire)?;

    // set_sandbox_engine("ultra-vm")
    enqueue_string_req(
        writer,
        SECCTX_ID,
        security_context::CONTEXT_REQ_SET_SANDBOX_ENGINE,
        "ultra-vm",
    )?;
    // set_app_id("ultra-vm.<vm_id>")
    enqueue_string_req(
        writer,
        SECCTX_ID,
        security_context::CONTEXT_REQ_SET_APP_ID,
        &format!("ultra-vm.{vm_id}"),
    )?;
    // set_instance_id(vm_id)
    enqueue_string_req(
        writer,
        SECCTX_ID,
        security_context::CONTEXT_REQ_SET_INSTANCE_ID,
        vm_id,
    )?;

    // commit(), destroy context + manager
    enqueue_empty_req(writer, SECCTX_ID, security_context::CONTEXT_REQ_COMMIT)?;
    enqueue_empty_req(writer, SECCTX_ID, security_context::CONTEXT_REQ_DESTROY)?;
    enqueue_empty_req(
        writer,
        SECCTX_MANAGER_ID,
        security_context::MANAGER_REQ_DESTROY,
    )?;

    // wl_display.sync(6)
    let mut sync_args = ArgWriter::new();
    sync_args.write_u32(COMMIT_SYNC_ID);
    writer
        .enqueue(WireMessage {
            object_id: WL_DISPLAY_ID,
            opcode: WL_DISPLAY_REQ_SYNC,
            payload: sync_args.into_bytes(),
            fds: Vec::new(),
        })
        .map_err(SecurityContextError::Wire)?;

    roundtrip(stream, reader, writer, COMMIT_SYNC_ID, |_| Ok(()))
}

fn enqueue_string_req(
    writer: &mut WireWriter,
    object_id: u32,
    opcode: u16,
    value: &str,
) -> Result<(), SecurityContextError> {
    let mut args = ArgWriter::new();
    args.write_string(value)
        .map_err(SecurityContextError::Wire)?;
    writer
        .enqueue(WireMessage {
            object_id,
            opcode,
            payload: args.into_bytes(),
            fds: Vec::new(),
        })
        .map_err(SecurityContextError::Wire)
}

fn enqueue_empty_req(
    writer: &mut WireWriter,
    object_id: u32,
    opcode: u16,
) -> Result<(), SecurityContextError> {
    writer
        .enqueue(WireMessage {
            object_id,
            opcode,
            payload: Vec::new(),
            fds: Vec::new(),
        })
        .map_err(SecurityContextError::Wire)
}

fn roundtrip<F>(
    stream: &UnixStream,
    reader: &mut WireReader,
    writer: &mut WireWriter,
    sync_callback_id: u32,
    mut on_event: F,
) -> Result<(), SecurityContextError>
where
    F: FnMut(&WireMessage) -> Result<(), SecurityContextError>,
{
    loop {
        if writer.has_pending() {
            match writer
                .flush(stream.as_fd())
                .map_err(SecurityContextError::Wire)?
            {
                FlushStatus::Drained | FlushStatus::WouldBlock => {}
            }
        }

        while let Some(msg) = reader.pop_message(0).map_err(SecurityContextError::Wire)? {
            if msg.object_id == WL_DISPLAY_ID && msg.opcode == WL_DISPLAY_EVT_ERROR {
                let mut args = ArgReader::new(&msg.payload);
                let object_id = args.read_u32().map_err(SecurityContextError::Wire)?;
                let code = args.read_u32().map_err(SecurityContextError::Wire)?;
                let message = args
                    .read_string()
                    .map_err(SecurityContextError::Wire)?
                    .to_owned();
                args.finish().map_err(SecurityContextError::Wire)?;
                return Err(SecurityContextError::CompositorError {
                    object_id,
                    code,
                    message,
                });
            }
            if msg.object_id == sync_callback_id && msg.opcode == WL_CALLBACK_EVT_DONE {
                return Ok(());
            }
            on_event(&msg)?;
        }

        let mut events = PollFlags::IN;
        if writer.has_pending() {
            events |= PollFlags::OUT;
        }
        let mut fds = [PollFd::new(&stream, events)];
        match poll(&mut fds, None) {
            Ok(_) => {}
            Err(Errno::INTR) => continue,
            Err(err) => return Err(SecurityContextError::Poll(err.into())),
        }

        if writer.has_pending() {
            match writer
                .flush(stream.as_fd())
                .map_err(SecurityContextError::Wire)?
            {
                FlushStatus::Drained | FlushStatus::WouldBlock => {}
            }
        }

        match reader
            .read_from(stream.as_fd())
            .map_err(SecurityContextError::Wire)?
        {
            ReadStatus::Progress(_) | ReadStatus::WouldBlock => {}
            ReadStatus::Eof => return Err(SecurityContextError::Disconnected),
        }
    }
}
