// SPDX-License-Identifier: MIT

//! Guest `/dev/ftlproxy-display` and Linux DRM syncobj ioctl bridge.
//!
//! All `unsafe` code in this crate is isolated to the minimal `ioctl(2)` wrapper
//! calls inside this module.

use std::error::Error;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::mem::{align_of, size_of};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::path::{Path, PathBuf};

use isolated_vm_display_wire::redeem::DisplayToken;
use rustix::fs::fstat;

/// Default device path for the `ftlproxy` display misc character device.
pub const DISPLAY_DEVICE_PATH: &str = "/dev/ftlproxy-display";

/// Default directory holding Linux DRM render nodes (`/dev/dri/renderD*`).
pub const DRM_DIR_PATH: &str = "/dev/dri";

/// Ioctl type (magic) byte for `/dev/ftlproxy-display`.
pub const DISPLAY_IOCTL_MAGIC: u8 = 0xFA;

/// Ioctl type (magic) byte for Linux DRM devices (`'d'`).
pub const DRM_IOCTL_MAGIC: u8 = b'd';

// Standard Linux `asm-generic/ioctl.h` bit-field positions and masks.
const IOC_NRSHIFT: u32 = 0;
const IOC_TYPESHIFT: u32 = 8;
const IOC_SIZESHIFT: u32 = 16;
const IOC_DIRSHIFT: u32 = 30;
const IOC_NRMASK: u32 = 0xFF;
const IOC_TYPEMASK: u32 = 0xFF;
const IOC_SIZEMASK: u32 = 0x3FFF;
const IOC_DIRMASK: u32 = 0x03;

/// Linux `_IOC_WRITE` direction bit.
pub const IOC_WRITE: u32 = 1;
/// Linux `_IOC_READ` direction bit.
pub const IOC_READ: u32 = 2;

/// Encodes a Linux ioctl command number identically to `_IOC(dir, ty, nr, size)`.
///
/// # Panics
///
/// Panics at compile time if any field exceeds its Linux `_IOC_*MASK` width.
#[must_use]
pub const fn ioc(dir: u32, ty: u8, nr: u8, size: usize) -> u32 {
    let ty_u32 = ty as u32;
    let nr_u32 = nr as u32;
    assert!(dir <= IOC_DIRMASK, "ioctl direction exceeds _IOC_DIRMASK");
    assert!(ty_u32 <= IOC_TYPEMASK, "ioctl type exceeds _IOC_TYPEMASK");
    assert!(nr_u32 <= IOC_NRMASK, "ioctl number exceeds _IOC_NRMASK");
    assert!(
        size <= IOC_SIZEMASK as usize,
        "ioctl argument size exceeds _IOC_SIZEMASK"
    );
    #[allow(clippy::cast_possible_truncation)]
    let size_u32 = size as u32;
    (dir << IOC_DIRSHIFT)
        | (ty_u32 << IOC_TYPESHIFT)
        | (nr_u32 << IOC_NRSHIFT)
        | (size_u32 << IOC_SIZESHIFT)
}

/// Encodes a write-only ioctl command (`_IOW(ty, nr, T)`).
#[must_use]
pub const fn iow<T>(ty: u8, nr: u8) -> u32 {
    ioc(IOC_WRITE, ty, nr, size_of::<T>())
}

/// Encodes a read-write ioctl command (`_IOWR(ty, nr, T)`).
#[must_use]
pub const fn iowr<T>(ty: u8, nr: u8) -> u32 {
    ioc(IOC_READ | IOC_WRITE, ty, nr, size_of::<T>())
}

/// Extracts the ioctl number field (`_IOC_NR`).
#[must_use]
pub const fn ioc_nr(cmd: u32) -> u32 {
    (cmd >> IOC_NRSHIFT) & IOC_NRMASK
}

/// Extracts the ioctl type/magic field (`_IOC_TYPE`).
#[must_use]
pub const fn ioc_type(cmd: u32) -> u32 {
    (cmd >> IOC_TYPESHIFT) & IOC_TYPEMASK
}

/// Extracts the ioctl argument size field (`_IOC_SIZE`).
#[must_use]
pub const fn ioc_size(cmd: u32) -> usize {
    ((cmd >> IOC_SIZESHIFT) & IOC_SIZEMASK) as usize
}

/// Extracts the ioctl direction field (`_IOC_DIR`).
#[must_use]
pub const fn ioc_dir(cmd: u32) -> u32 {
    (cmd >> IOC_DIRSHIFT) & IOC_DIRMASK
}

/// Argument of [`IOCTL_EXPORT_BUFFER`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct ExportBuffer {
    /// File descriptor of the guest `dma-buf` to export.
    pub dmabuf_fd: i32,
    /// Reserved flags; must be zero.
    pub flags: u32,
    /// Returned 128-bit display token naming the exported host buffer.
    pub token: [u8; DisplayToken::LEN],
    /// Returned size of the exported buffer in bytes.
    pub size: u64,
}

/// Argument of [`IOCTL_SYNC_BUFFER`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct SyncBuffer {
    /// 128-bit display token of the exported buffer to synchronize.
    pub token: [u8; DisplayToken::LEN],
}

/// Argument of [`IOCTL_EXPORT_TIMELINE`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct ExportTimeline {
    /// File descriptor of the guest DRM render node owning `syncobj_handle`.
    pub drm_fd: i32,
    /// Guest DRM syncobj handle to export as a display timeline.
    pub syncobj_handle: u32,
    /// Returned 128-bit display token naming the exported host timeline.
    pub token: [u8; DisplayToken::LEN],
}

/// Argument of [`IOCTL_SIGNAL_ACQUIRE`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct SignalAcquire {
    /// 128-bit display token of the exported timeline.
    pub token: [u8; DisplayToken::LEN],
    /// Timeline point to signal once guest rendering completes.
    pub point: u64,
}

/// Argument of [`IOCTL_WAIT_RELEASE`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct WaitRelease {
    /// 128-bit display token of the exported timeline.
    pub token: [u8; DisplayToken::LEN],
    /// Timeline point to watch for host compositor release.
    pub point: u64,
}

/// Argument of [`IOCTL_RELEASE`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct Release {
    /// 128-bit display token of the exported buffer or timeline to release.
    pub token: [u8; DisplayToken::LEN],
}

/// Linux `struct drm_syncobj_handle` for [`DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct DrmSyncobjHandle {
    /// Output DRM syncobj handle.
    pub handle: u32,
    /// Flags (must be 0 for plain timeline import).
    pub flags: u32,
    /// Input syncobj file descriptor.
    pub fd: i32,
    /// Explicit structure padding (must be 0).
    pub pad: u32,
    /// Timeline point (must be 0 when timeline flag is unset).
    pub point: u64,
}

/// Linux `struct drm_syncobj_destroy` for [`DRM_IOCTL_SYNCOBJ_DESTROY`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct DrmSyncobjDestroy {
    /// DRM syncobj handle to destroy.
    pub handle: u32,
    /// Explicit structure padding (must be 0).
    pub pad: u32,
}

/// Exports a guest `dma-buf` to the host display compositor.
pub const IOCTL_EXPORT_BUFFER: u32 = iowr::<ExportBuffer>(DISPLAY_IOCTL_MAGIC, 0x01);
/// Synchronizes guest CPU writes to an exported buffer before host presentation.
pub const IOCTL_SYNC_BUFFER: u32 = iow::<SyncBuffer>(DISPLAY_IOCTL_MAGIC, 0x02);
/// Exports a guest DRM syncobj timeline to the host display compositor.
pub const IOCTL_EXPORT_TIMELINE: u32 = iowr::<ExportTimeline>(DISPLAY_IOCTL_MAGIC, 0x03);
/// Signals an acquire point on an exported display timeline.
pub const IOCTL_SIGNAL_ACQUIRE: u32 = iow::<SignalAcquire>(DISPLAY_IOCTL_MAGIC, 0x04);
/// Arms a release watch on an exported display timeline point.
pub const IOCTL_WAIT_RELEASE: u32 = iow::<WaitRelease>(DISPLAY_IOCTL_MAGIC, 0x05);
/// Releases an exported display buffer or timeline token.
pub const IOCTL_RELEASE: u32 = iow::<Release>(DISPLAY_IOCTL_MAGIC, 0x06);

/// Imports a DRM syncobj file descriptor into a DRM render node handle.
pub const DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE: u32 = iowr::<DrmSyncobjHandle>(DRM_IOCTL_MAGIC, 0xC2);
/// Destroys a DRM syncobj handle on a DRM render node.
pub const DRM_IOCTL_SYNCOBJ_DESTROY: u32 = iowr::<DrmSyncobjDestroy>(DRM_IOCTL_MAGIC, 0xC0);

const _: () = {
    assert!(size_of::<ExportBuffer>() == 32);
    assert!(align_of::<ExportBuffer>() == 8);
    assert!(ioc_size(IOCTL_EXPORT_BUFFER) == 32);
    assert!(ioc_nr(IOCTL_EXPORT_BUFFER) == 0x01);

    assert!(size_of::<SyncBuffer>() == 16);
    assert!(align_of::<SyncBuffer>() == 1);
    assert!(ioc_size(IOCTL_SYNC_BUFFER) == 16);
    assert!(ioc_nr(IOCTL_SYNC_BUFFER) == 0x02);

    assert!(size_of::<ExportTimeline>() == 24);
    assert!(align_of::<ExportTimeline>() == 4);
    assert!(ioc_size(IOCTL_EXPORT_TIMELINE) == 24);
    assert!(ioc_nr(IOCTL_EXPORT_TIMELINE) == 0x03);

    assert!(size_of::<SignalAcquire>() == 24);
    assert!(align_of::<SignalAcquire>() == 8);
    assert!(ioc_size(IOCTL_SIGNAL_ACQUIRE) == 24);
    assert!(ioc_nr(IOCTL_SIGNAL_ACQUIRE) == 0x04);

    assert!(size_of::<WaitRelease>() == 24);
    assert!(align_of::<WaitRelease>() == 8);
    assert!(ioc_size(IOCTL_WAIT_RELEASE) == 24);
    assert!(ioc_nr(IOCTL_WAIT_RELEASE) == 0x05);

    assert!(size_of::<Release>() == 16);
    assert!(align_of::<Release>() == 1);
    assert!(ioc_size(IOCTL_RELEASE) == 16);
    assert!(ioc_nr(IOCTL_RELEASE) == 0x06);

    assert!(size_of::<DrmSyncobjHandle>() == 24);
    assert!(align_of::<DrmSyncobjHandle>() == 8);
    assert!(ioc_size(DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE) == 24);
    assert!(ioc_nr(DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE) == 0xC2);

    assert!(size_of::<DrmSyncobjDestroy>() == 8);
    assert!(align_of::<DrmSyncobjDestroy>() == 4);
    assert!(ioc_size(DRM_IOCTL_SYNCOBJ_DESTROY) == 8);
    assert!(ioc_nr(DRM_IOCTL_SYNCOBJ_DESTROY) == 0xC0);
};

/// Errors produced by `/dev/ftlproxy-display` or DRM syncobj export operations.
#[derive(Debug)]
pub enum ExportError {
    /// Failed to open `/dev/ftlproxy-display`.
    OpenDevice(io::Error),
    /// Failed to scan or open a `/dev/dri/renderD*` node.
    OpenRenderNode(io::Error),
    /// Failed to `fstat` the opened DRM render node.
    StatRenderNode(io::Error),
    /// A DRM syncobj operation was requested when no guest render node was available.
    NoRenderNode,
    /// Kernel returned the all-zero token, which never names a live export.
    ZeroToken,
    /// `IOCTL_EXPORT_BUFFER` failed.
    ExportBuffer(io::Error),
    /// `IOCTL_SYNC_BUFFER` failed.
    SyncBuffer(io::Error),
    /// `DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE` failed.
    ImportSyncobjHandle(io::Error),
    /// `IOCTL_EXPORT_TIMELINE` failed.
    ExportTimeline(io::Error),
    /// `IOCTL_SIGNAL_ACQUIRE` failed.
    SignalAcquire(io::Error),
    /// `IOCTL_WAIT_RELEASE` failed.
    WaitRelease(io::Error),
    /// `IOCTL_RELEASE` failed.
    ReleaseToken(io::Error),
    /// `DRM_IOCTL_SYNCOBJ_DESTROY` failed.
    DestroySyncobjHandle(io::Error),
}

impl fmt::Display for ExportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OpenDevice(_) => f.write_str("cannot open /dev/ftlproxy-display"),
            Self::OpenRenderNode(_) => f.write_str("cannot open guest DRM render node"),
            Self::StatRenderNode(_) => f.write_str("cannot stat guest DRM render node"),
            Self::NoRenderNode => {
                f.write_str("no guest /dev/dri/renderD* node available for syncobj export")
            }
            Self::ZeroToken => f.write_str("kernel display exporter returned all-zero token"),
            Self::ExportBuffer(_) => f.write_str("ftlproxy-display export buffer ioctl failed"),
            Self::SyncBuffer(_) => f.write_str("ftlproxy-display sync buffer ioctl failed"),
            Self::ImportSyncobjHandle(_) => {
                f.write_str("DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE ioctl failed")
            }
            Self::ExportTimeline(_) => f.write_str("ftlproxy-display export timeline ioctl failed"),
            Self::SignalAcquire(_) => f.write_str("ftlproxy-display signal acquire ioctl failed"),
            Self::WaitRelease(_) => f.write_str("ftlproxy-display wait release ioctl failed"),
            Self::ReleaseToken(_) => f.write_str("ftlproxy-display release ioctl failed"),
            Self::DestroySyncobjHandle(_) => {
                f.write_str("DRM_IOCTL_SYNCOBJ_DESTROY ioctl failed")
            }
        }
    }
}

impl Error for ExportError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::OpenDevice(err)
            | Self::OpenRenderNode(err)
            | Self::StatRenderNode(err)
            | Self::ExportBuffer(err)
            | Self::SyncBuffer(err)
            | Self::ImportSyncobjHandle(err)
            | Self::ExportTimeline(err)
            | Self::SignalAcquire(err)
            | Self::WaitRelease(err)
            | Self::ReleaseToken(err)
            | Self::DestroySyncobjHandle(err) => Some(err),
            Self::NoRenderNode | Self::ZeroToken => None,
        }
    }
}

/// Guest-side exporter bridging `dma-buf` and `drm_syncobj` file descriptors to host tokens.
pub trait DisplayExporter: Send {
    /// Returns the `st_rdev` of the guest `/dev/dri/renderD*` node, if present.
    fn render_node_rdev(&self) -> Option<u64>;

    /// Exports a guest `dma-buf` fd and returns `(token, byte_size)`.
    ///
    /// # Errors
    ///
    /// Fails if the export ioctl fails or returns an invalid token.
    fn export_dmabuf(&mut self, dmabuf_fd: BorrowedFd<'_>) -> Result<(DisplayToken, u64), ExportError>;

    /// Synchronizes guest writes to an exported buffer before host presentation.
    ///
    /// # Errors
    ///
    /// Fails if the sync ioctl fails.
    fn sync_buffer(&mut self, token: DisplayToken) -> Result<(), ExportError>;

    /// Imports a guest syncobj fd into a DRM handle and exports it as a host display timeline.
    ///
    /// # Errors
    ///
    /// Fails if no render node exists or either DRM/display ioctl fails.
    fn export_timeline_fd(
        &mut self,
        syncobj_fd: BorrowedFd<'_>,
    ) -> Result<(DisplayToken, u32), ExportError>;

    /// Signals an acquire point on an exported display timeline.
    ///
    /// # Errors
    ///
    /// Fails if the signal-acquire ioctl fails.
    fn signal_acquire(&mut self, token: DisplayToken, point: u64) -> Result<(), ExportError>;

    /// Arms a release watch on an exported display timeline point.
    ///
    /// # Errors
    ///
    /// Fails if the wait-release ioctl fails.
    fn wait_release(&mut self, token: DisplayToken, point: u64) -> Result<(), ExportError>;

    /// Releases an exported `dma-buf` token.
    ///
    /// # Errors
    ///
    /// Fails if the release ioctl fails.
    fn release_buffer(&mut self, token: DisplayToken) -> Result<(), ExportError>;

    /// Releases an exported timeline token and destroys its guest DRM syncobj handle.
    ///
    /// # Errors
    ///
    /// Fails if releasing the token or destroying the DRM handle fails.
    fn release_timeline(&mut self, token: DisplayToken, drm_handle: u32)
        -> Result<(), ExportError>;
}

struct RenderNode {
    fd: OwnedFd,
    rdev: u64,
}

/// Live per-session exporter backed by `/dev/ftlproxy-display` and a guest DRM render node.
///
/// Each Wayland client session MUST open its own `KernelDisplayExporter` so that dropping it
/// closes its `/dev/ftlproxy-display` file description and immediately reclaims every export
/// slot and byte accounting entry in `ftlproxy-relay`.
pub struct KernelDisplayExporter {
    device_fd: OwnedFd,
    render_node: Option<RenderNode>,
}

impl KernelDisplayExporter {
    /// Opens a fresh `/dev/ftlproxy-display` session and the first `/dev/dri/renderD*` node.
    ///
    /// Returns `Ok(None)` when `/dev/ftlproxy-display` is absent (for example, a VM booted
    /// without GPU passthrough), allowing the caller to fall back cleanly to `wl_shm` mode.
    ///
    /// # Errors
    ///
    /// Fails if `/dev/ftlproxy-display` exists but cannot be opened, or if an existing render
    /// node fails to open or `fstat`.
    pub fn open_session() -> Result<Option<Self>, ExportError> {
        Self::open_session_at(Path::new(DISPLAY_DEVICE_PATH), Path::new(DRM_DIR_PATH))
    }

    /// Opens a session using explicit device and DRM directory paths.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::open_session`].
    pub fn open_session_at(
        device_path: &Path,
        drm_dir: &Path,
    ) -> Result<Option<Self>, ExportError> {
        let device_file = match OpenOptions::new().read(true).write(true).open(device_path) {
            Ok(file) => file,
            Err(err) if is_missing_device_error(&err) => return Ok(None),
            Err(err) => return Err(ExportError::OpenDevice(err)),
        };

        let render_node = open_first_render_node(drm_dir)?;
        Ok(Some(Self {
            device_fd: OwnedFd::from(device_file),
            render_node,
        }))
    }
}

impl DisplayExporter for KernelDisplayExporter {
    fn render_node_rdev(&self) -> Option<u64> {
        self.render_node.as_ref().map(|node| node.rdev)
    }

    fn export_dmabuf(
        &mut self,
        dmabuf_fd: BorrowedFd<'_>,
    ) -> Result<(DisplayToken, u64), ExportError> {
        let mut req = ExportBuffer {
            dmabuf_fd: dmabuf_fd.as_raw_fd(),
            flags: 0,
            token: [0; DisplayToken::LEN],
            size: 0,
        };
        ioctl_mut(self.device_fd.as_fd(), IOCTL_EXPORT_BUFFER, &mut req)
            .map_err(ExportError::ExportBuffer)?;
        let token = DisplayToken(req.token);
        if token.is_zero() {
            return Err(ExportError::ZeroToken);
        }
        Ok((token, req.size))
    }

    fn sync_buffer(&mut self, token: DisplayToken) -> Result<(), ExportError> {
        let req = SyncBuffer { token: token.0 };
        ioctl_const(self.device_fd.as_fd(), IOCTL_SYNC_BUFFER, &req)
            .map_err(ExportError::SyncBuffer)
    }

    fn export_timeline_fd(
        &mut self,
        syncobj_fd: BorrowedFd<'_>,
    ) -> Result<(DisplayToken, u32), ExportError> {
        let drm_fd = self
            .render_node
            .as_ref()
            .ok_or(ExportError::NoRenderNode)?
            .fd
            .as_fd();

        let mut import_req = DrmSyncobjHandle {
            handle: 0,
            flags: 0,
            fd: syncobj_fd.as_raw_fd(),
            pad: 0,
            point: 0,
        };
        ioctl_mut(drm_fd, DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE, &mut import_req)
            .map_err(ExportError::ImportSyncobjHandle)?;

        let drm_handle = import_req.handle;
        let mut export_req = ExportTimeline {
            drm_fd: drm_fd.as_raw_fd(),
            syncobj_handle: drm_handle,
            token: [0; DisplayToken::LEN],
        };
        if let Err(err) = ioctl_mut(self.device_fd.as_fd(), IOCTL_EXPORT_TIMELINE, &mut export_req)
        {
            let mut destroy_req = DrmSyncobjDestroy {
                handle: drm_handle,
                pad: 0,
            };
            if let Err(cleanup_err) =
                ioctl_mut(drm_fd, DRM_IOCTL_SYNCOBJ_DESTROY, &mut destroy_req)
            {
                vm_log::log!(
                    "failed to destroy DRM syncobj handle {drm_handle} after export failure: {cleanup_err}"
                );
            }
            return Err(ExportError::ExportTimeline(err));
        }

        let token = DisplayToken(export_req.token);
        if token.is_zero() {
            let mut destroy_req = DrmSyncobjDestroy {
                handle: drm_handle,
                pad: 0,
            };
            if let Err(cleanup_err) =
                ioctl_mut(drm_fd, DRM_IOCTL_SYNCOBJ_DESTROY, &mut destroy_req)
            {
                vm_log::log!(
                    "failed to destroy DRM syncobj handle {drm_handle} after zero token: {cleanup_err}"
                );
            }
            return Err(ExportError::ZeroToken);
        }

        Ok((token, drm_handle))
    }

    fn signal_acquire(&mut self, token: DisplayToken, point: u64) -> Result<(), ExportError> {
        let req = SignalAcquire {
            token: token.0,
            point,
        };
        ioctl_const(self.device_fd.as_fd(), IOCTL_SIGNAL_ACQUIRE, &req)
            .map_err(ExportError::SignalAcquire)
    }

    fn wait_release(&mut self, token: DisplayToken, point: u64) -> Result<(), ExportError> {
        let req = WaitRelease {
            token: token.0,
            point,
        };
        ioctl_const(self.device_fd.as_fd(), IOCTL_WAIT_RELEASE, &req)
            .map_err(ExportError::WaitRelease)
    }

    fn release_buffer(&mut self, token: DisplayToken) -> Result<(), ExportError> {
        let req = Release { token: token.0 };
        ioctl_const(self.device_fd.as_fd(), IOCTL_RELEASE, &req)
            .map_err(ExportError::ReleaseToken)
    }

    fn release_timeline(
        &mut self,
        token: DisplayToken,
        drm_handle: u32,
    ) -> Result<(), ExportError> {
        let req = Release { token: token.0 };
        let token_res = ioctl_const(self.device_fd.as_fd(), IOCTL_RELEASE, &req)
            .map_err(ExportError::ReleaseToken);

        let handle_res = if let Some(node) = &self.render_node {
            let mut destroy_req = DrmSyncobjDestroy {
                handle: drm_handle,
                pad: 0,
            };
            ioctl_mut(node.fd.as_fd(), DRM_IOCTL_SYNCOBJ_DESTROY, &mut destroy_req)
                .map_err(ExportError::DestroySyncobjHandle)
        } else {
            Ok(())
        };

        token_res?;
        handle_res
    }
}

fn is_missing_device_error(err: &io::Error) -> bool {
    matches!(err.kind(), io::ErrorKind::NotFound)
        || matches!(err.raw_os_error(), Some(libc::ENODEV | libc::ENXIO))
}

fn open_first_render_node(drm_dir: &Path) -> Result<Option<RenderNode>, ExportError> {
    let entries = match fs::read_dir(drm_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(ExportError::OpenRenderNode(err)),
    };

    let mut candidates: Vec<PathBuf> = Vec::new();
    for entry_res in entries {
        let entry = entry_res.map_err(ExportError::OpenRenderNode)?;
        let file_name = entry.file_name();
        if let Some(name) = file_name.to_str() {
            if name.starts_with("renderD") {
                candidates.push(entry.path());
            }
        }
    }
    candidates.sort();

    let Some(path) = candidates.into_iter().next() else {
        return Ok(None);
    };
    let file: File = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .map_err(ExportError::OpenRenderNode)?;
    let fd = OwnedFd::from(file);
    let st = fstat(fd.as_fd()).map_err(|err| ExportError::StatRenderNode(err.into()))?;
    Ok(Some(RenderNode {
        fd,
        rdev: st.st_rdev,
    }))
}

#[cfg(target_env = "musl")]
fn to_libc_ioctl(cmd: u32) -> libc::Ioctl {
    #[allow(clippy::cast_possible_wrap)]
    {
        cmd as libc::Ioctl
    }
}

#[cfg(not(target_env = "musl"))]
fn to_libc_ioctl(cmd: u32) -> libc::Ioctl {
    libc::Ioctl::from(cmd)
}

fn ioctl_mut<T>(fd: BorrowedFd<'_>, cmd: u32, arg: &mut T) -> io::Result<()> {
    let raw_fd = fd.as_raw_fd();
    let request = to_libc_ioctl(cmd);
    let ptr: *mut T = std::ptr::from_mut(arg);
    loop {
        // SAFETY: `ioctl(2)` is an OS syscall with no safe Rust wrapper for custom
        // `/dev/ftlproxy-display` and DRM syncobj command numbers (verified against
        // `rustix` and `std`). `raw_fd` is a valid open file descriptor borrowed for
        // the duration of the call, `cmd` encodes the exact `#[repr(C)]` size of `T`
        // (verified by compile-time assertions), and `ptr` points to valid, aligned,
        // uniquely borrowed memory of type `T`.
        let rc = unsafe { libc::ioctl(raw_fd, request, ptr) };
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

fn ioctl_const<T>(fd: BorrowedFd<'_>, cmd: u32, arg: &T) -> io::Result<()> {
    let raw_fd = fd.as_raw_fd();
    let request = to_libc_ioctl(cmd);
    let ptr: *const T = std::ptr::from_ref(arg);
    loop {
        // SAFETY: `ioctl(2)` is an OS syscall with no safe Rust wrapper for custom
        // `/dev/ftlproxy-display` write-only command numbers (verified against `rustix`
        // and `std`). `raw_fd` is a valid open file descriptor borrowed for the
        // duration of the call, `cmd` encodes `_IOC_WRITE` and the exact `#[repr(C)]`
        // size of `T` (verified by compile-time assertions), and `ptr` points to valid,
        // initialized, aligned memory of type `T` that the kernel only reads.
        let rc = unsafe { libc::ioctl(raw_fd, request, ptr) };
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::path::Path;

    use super::{
        ioc_dir, ioc_nr, ioc_size, ioc_type, DrmSyncobjDestroy, DrmSyncobjHandle, ExportBuffer,
        ExportTimeline, KernelDisplayExporter, Release, SignalAcquire, SyncBuffer, WaitRelease,
        DISPLAY_IOCTL_MAGIC, DRM_IOCTL_MAGIC, DRM_IOCTL_SYNCOBJ_DESTROY,
        DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE, IOCTL_EXPORT_BUFFER, IOCTL_EXPORT_TIMELINE, IOCTL_RELEASE,
        IOCTL_SIGNAL_ACQUIRE, IOCTL_SYNC_BUFFER, IOCTL_WAIT_RELEASE, IOC_READ, IOC_WRITE,
    };

    #[test]
    fn ioctl_bit_patterns_match_ftlproxy_and_drm_uapi() {
        let ftlproxy_cases = [
            (
                IOCTL_EXPORT_BUFFER,
                0xC020_FA01u32,
                IOC_READ | IOC_WRITE,
                0x01,
                size_of::<ExportBuffer>(),
            ),
            (
                IOCTL_SYNC_BUFFER,
                0x4010_FA02u32,
                IOC_WRITE,
                0x02,
                size_of::<SyncBuffer>(),
            ),
            (
                IOCTL_EXPORT_TIMELINE,
                0xC018_FA03u32,
                IOC_READ | IOC_WRITE,
                0x03,
                size_of::<ExportTimeline>(),
            ),
            (
                IOCTL_SIGNAL_ACQUIRE,
                0x4018_FA04u32,
                IOC_WRITE,
                0x04,
                size_of::<SignalAcquire>(),
            ),
            (
                IOCTL_WAIT_RELEASE,
                0x4018_FA05u32,
                IOC_WRITE,
                0x05,
                size_of::<WaitRelease>(),
            ),
            (
                IOCTL_RELEASE,
                0x4010_FA06u32,
                IOC_WRITE,
                0x06,
                size_of::<Release>(),
            ),
        ];

        for (cmd, expected_raw, expected_dir, expected_nr, expected_size) in ftlproxy_cases {
            assert_eq!(cmd, expected_raw);
            assert_eq!(ioc_dir(cmd), expected_dir);
            assert_eq!(ioc_type(cmd), u32::from(DISPLAY_IOCTL_MAGIC));
            assert_eq!(ioc_nr(cmd), expected_nr);
            assert_eq!(ioc_size(cmd), expected_size);
        }

        // Linux DRM syncobj uAPI bit-patterns on x86_64/aarch64.
        assert_eq!(DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE, 0xC018_64C2);
        assert_eq!(ioc_dir(DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE), IOC_READ | IOC_WRITE);
        assert_eq!(
            ioc_type(DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE),
            u32::from(DRM_IOCTL_MAGIC)
        );
        assert_eq!(ioc_nr(DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE), 0xC2);
        assert_eq!(
            ioc_size(DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE),
            size_of::<DrmSyncobjHandle>()
        );

        assert_eq!(DRM_IOCTL_SYNCOBJ_DESTROY, 0xC008_64C0);
        assert_eq!(ioc_dir(DRM_IOCTL_SYNCOBJ_DESTROY), IOC_READ | IOC_WRITE);
        assert_eq!(
            ioc_type(DRM_IOCTL_SYNCOBJ_DESTROY),
            u32::from(DRM_IOCTL_MAGIC)
        );
        assert_eq!(ioc_nr(DRM_IOCTL_SYNCOBJ_DESTROY), 0xC0);
        assert_eq!(
            ioc_size(DRM_IOCTL_SYNCOBJ_DESTROY),
            size_of::<DrmSyncobjDestroy>()
        );
    }

    #[test]
    fn missing_display_device_falls_back_to_none() -> Result<(), Box<dyn Error>> {
        let session = KernelDisplayExporter::open_session_at(
            Path::new("/nonexistent/ftlproxy-display"),
            Path::new("/nonexistent/dri"),
        )?;
        assert!(session.is_none());
        Ok(())
    }
}
