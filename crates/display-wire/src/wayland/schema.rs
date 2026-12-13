// SPDX-License-Identifier: MIT

//! Allowlisted Wayland protocol schema and message validator.
//!
//! Covers every interface from the 12 allowlisted Wayland protocols (`wayland`,
//! `xdg-shell`, `linux-dmabuf-v1`, `presentation-time`, `viewporter`,
//! `fractional-scale-v1`, `linux-drm-syncobj-v1`, `tearing-control-v1`,
//! `pointer-constraints-unstable-v1`, `relative-pointer-unstable-v1`,
//! `xdg-decoration-unstable-v1`, and `xdg-output-unstable-v1`), excluding
//! clipboard/DnD (`wl_data_*`) and deprecated `wl_shell*`.

use std::error::Error;
use std::fmt;

use super::wire::{ArgReader, WireError};

/// Constants for `wp_security_context_manager_v1` / `wp_security_context_v1`
/// used exclusively by the host proxy when opening sandboxed connections to the
/// host compositor.
///
/// Explicitly NOT present in [`Interface`] or [`allowed_global`], so guest clients
/// can never see or bind security-context globals.
pub mod security_context {
    /// Global interface name for the security context manager.
    pub const MANAGER_INTERFACE: &str = "wp_security_context_manager_v1";
    /// Protocol version of `wp_security_context_manager_v1`.
    pub const MANAGER_VERSION: u32 = 1;
    /// Interface name for a single security context object.
    pub const CONTEXT_INTERFACE: &str = "wp_security_context_v1";

    /// Opcode of `wp_security_context_manager_v1.destroy` (destructor).
    pub const MANAGER_REQ_DESTROY: u16 = 0;
    /// Opcode of `wp_security_context_manager_v1.create_listener(id, listen_fd, close_fd)`.
    pub const MANAGER_REQ_CREATE_LISTENER: u16 = 1;

    /// Opcode of `wp_security_context_v1.destroy` (destructor).
    pub const CONTEXT_REQ_DESTROY: u16 = 0;
    /// Opcode of `wp_security_context_v1.set_sandbox_engine(name)`.
    pub const CONTEXT_REQ_SET_SANDBOX_ENGINE: u16 = 1;
    /// Opcode of `wp_security_context_v1.set_app_id(app_id)`.
    pub const CONTEXT_REQ_SET_APP_ID: u16 = 2;
    /// Opcode of `wp_security_context_v1.set_instance_id(instance_id)`.
    pub const CONTEXT_REQ_SET_INSTANCE_ID: u16 = 3;
    /// Opcode of `wp_security_context_v1.commit()`.
    pub const CONTEXT_REQ_COMMIT: u16 = 4;
}

/// Direction of a Wayland protocol message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Direction {
    /// Client-to-server request.
    Request,
    /// Server-to-client event.
    Event,
}

/// Every Wayland interface permitted on a guest display connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Interface {
    // Core `wayland.xml` (excluding `wl_data_*`, `wl_shell*`, `wl_fixes`)
    WlDisplay,
    WlRegistry,
    WlCallback,
    WlCompositor,
    WlShmPool,
    WlShm,
    WlBuffer,
    WlSurface,
    WlSeat,
    WlPointer,
    WlKeyboard,
    WlTouch,
    WlOutput,
    WlRegion,
    WlSubcompositor,
    WlSubsurface,
    // `xdg-shell.xml`
    XdgWmBase,
    XdgPositioner,
    XdgSurface,
    XdgToplevel,
    XdgPopup,
    // `linux-dmabuf-v1.xml`
    ZwpLinuxDmabufV1,
    ZwpLinuxBufferParamsV1,
    ZwpLinuxDmabufFeedbackV1,
    // `presentation-time.xml`
    WpPresentation,
    WpPresentationFeedback,
    // `viewporter.xml`
    WpViewporter,
    WpViewport,
    // `fractional-scale-v1.xml`
    WpFractionalScaleManagerV1,
    WpFractionalScaleV1,
    // `linux-drm-syncobj-v1.xml`
    WpLinuxDrmSyncobjManagerV1,
    WpLinuxDrmSyncobjTimelineV1,
    WpLinuxDrmSyncobjSurfaceV1,
    // `tearing-control-v1.xml`
    WpTearingControlManagerV1,
    WpTearingControlV1,
    // `pointer-constraints-unstable-v1.xml`
    ZwpPointerConstraintsV1,
    ZwpLockedPointerV1,
    ZwpConfinedPointerV1,
    // `relative-pointer-unstable-v1.xml`
    ZwpRelativePointerManagerV1,
    ZwpRelativePointerV1,
    // `xdg-decoration-unstable-v1.xml`
    ZxdgDecorationManagerV1,
    ZxdgToplevelDecorationV1,
    // `xdg-output-unstable-v1.xml`
    ZxdgOutputManagerV1,
    ZxdgOutputV1,
}

impl Interface {
    /// Returns the official Wayland protocol interface name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::WlDisplay => "wl_display",
            Self::WlRegistry => "wl_registry",
            Self::WlCallback => "wl_callback",
            Self::WlCompositor => "wl_compositor",
            Self::WlShmPool => "wl_shm_pool",
            Self::WlShm => "wl_shm",
            Self::WlBuffer => "wl_buffer",
            Self::WlSurface => "wl_surface",
            Self::WlSeat => "wl_seat",
            Self::WlPointer => "wl_pointer",
            Self::WlKeyboard => "wl_keyboard",
            Self::WlTouch => "wl_touch",
            Self::WlOutput => "wl_output",
            Self::WlRegion => "wl_region",
            Self::WlSubcompositor => "wl_subcompositor",
            Self::WlSubsurface => "wl_subsurface",
            Self::XdgWmBase => "xdg_wm_base",
            Self::XdgPositioner => "xdg_positioner",
            Self::XdgSurface => "xdg_surface",
            Self::XdgToplevel => "xdg_toplevel",
            Self::XdgPopup => "xdg_popup",
            Self::ZwpLinuxDmabufV1 => "zwp_linux_dmabuf_v1",
            Self::ZwpLinuxBufferParamsV1 => "zwp_linux_buffer_params_v1",
            Self::ZwpLinuxDmabufFeedbackV1 => "zwp_linux_dmabuf_feedback_v1",
            Self::WpPresentation => "wp_presentation",
            Self::WpPresentationFeedback => "wp_presentation_feedback",
            Self::WpViewporter => "wp_viewporter",
            Self::WpViewport => "wp_viewport",
            Self::WpFractionalScaleManagerV1 => "wp_fractional_scale_manager_v1",
            Self::WpFractionalScaleV1 => "wp_fractional_scale_v1",
            Self::WpLinuxDrmSyncobjManagerV1 => "wp_linux_drm_syncobj_manager_v1",
            Self::WpLinuxDrmSyncobjTimelineV1 => "wp_linux_drm_syncobj_timeline_v1",
            Self::WpLinuxDrmSyncobjSurfaceV1 => "wp_linux_drm_syncobj_surface_v1",
            Self::WpTearingControlManagerV1 => "wp_tearing_control_manager_v1",
            Self::WpTearingControlV1 => "wp_tearing_control_v1",
            Self::ZwpPointerConstraintsV1 => "zwp_pointer_constraints_v1",
            Self::ZwpLockedPointerV1 => "zwp_locked_pointer_v1",
            Self::ZwpConfinedPointerV1 => "zwp_confined_pointer_v1",
            Self::ZwpRelativePointerManagerV1 => "zwp_relative_pointer_manager_v1",
            Self::ZwpRelativePointerV1 => "zwp_relative_pointer_v1",
            Self::ZxdgDecorationManagerV1 => "zxdg_decoration_manager_v1",
            Self::ZxdgToplevelDecorationV1 => "zxdg_toplevel_decoration_v1",
            Self::ZxdgOutputManagerV1 => "zxdg_output_manager_v1",
            Self::ZxdgOutputV1 => "zxdg_output_v1",
        }
    }
}

impl fmt::Display for Interface {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Returns `(Interface, max_version)` if `interface_name` is an allowlisted global
/// that guest clients are permitted to see and bind via `wl_registry.bind`.
///
/// Fails closed (`None`) for every unlisted interface, including clipboard/DnD,
/// `wl_shell`, and `wp_security_context_manager_v1`.
#[must_use]
pub fn allowed_global(interface_name: &str) -> Option<(Interface, u32)> {
    match interface_name {
        "wl_compositor" => Some((Interface::WlCompositor, 7)),
        "wl_subcompositor" => Some((Interface::WlSubcompositor, 1)),
        "wl_shm" => Some((Interface::WlShm, 3)),
        "wl_seat" => Some((Interface::WlSeat, 11)),
        "wl_output" => Some((Interface::WlOutput, 4)),
        "xdg_wm_base" => Some((Interface::XdgWmBase, 7)),
        "zwp_linux_dmabuf_v1" => Some((Interface::ZwpLinuxDmabufV1, 6)),
        "wp_linux_drm_syncobj_manager_v1" => Some((Interface::WpLinuxDrmSyncobjManagerV1, 1)),
        "wp_viewporter" => Some((Interface::WpViewporter, 1)),
        "wp_fractional_scale_manager_v1" => Some((Interface::WpFractionalScaleManagerV1, 1)),
        "wp_tearing_control_manager_v1" => Some((Interface::WpTearingControlManagerV1, 1)),
        "wp_presentation" => Some((Interface::WpPresentation, 3)),
        "zwp_relative_pointer_manager_v1" => Some((Interface::ZwpRelativePointerManagerV1, 1)),
        "zwp_pointer_constraints_v1" => Some((Interface::ZwpPointerConstraintsV1, 1)),
        "zxdg_decoration_manager_v1" => Some((Interface::ZxdgDecorationManagerV1, 2)),
        "zxdg_output_manager_v1" => Some((Interface::ZxdgOutputManagerV1, 3)),
        _ => None,
    }
}

/// Wire type of a single Wayland request or event argument.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArgKind {
    /// Signed 32-bit integer (`int`).
    Int,
    /// Unsigned 32-bit integer (`uint`).
    Uint,
    /// 24.8 signed fixed-point integer (`fixed`).
    Fixed,
    /// NUL-terminated UTF-8 string (`string`).
    String {
        /// Whether length `0` (NULL) is permitted.
        allow_null: bool,
    },
    /// Existing Wayland object reference (`object`).
    Object {
        /// Expected interface of the referenced object, or `None` if untyped (e.g. `wl_display.error`).
        interface: Option<Interface>,
        /// Whether object ID `0` (NULL) is permitted.
        allow_null: bool,
    },
    /// Newly created Wayland object ID with a statically known interface (`new_id`).
    NewId(Interface),
    /// Newly created Wayland object ID whose interface and version are sent inline (`wl_registry.bind`).
    NewIdUntyped,
    /// Arbitrary byte array (`array`).
    Array,
    /// File descriptor transferred via `SCM_RIGHTS` (`fd`).
    Fd,
}

/// Static specification of a single Wayland request or event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MessageSpec {
    /// Official XML message name.
    pub name: &'static str,
    /// Ordered argument specifications.
    pub args: &'static [ArgKind],
    /// Whether this message destroys the target object (`type="destructor"`).
    pub is_destructor: bool,
}

impl MessageSpec {
    /// Returns the number of `SCM_RIGHTS` file descriptors required by this message.
    #[must_use]
    pub fn expected_fds(&self) -> usize {
        self.args
            .iter()
            .filter(|kind| matches!(kind, ArgKind::Fd))
            .count()
    }
}

/// Result of validating a Wayland wire message against [`spec`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InspectedMessage {
    /// Matched static message specification.
    pub spec: &'static MessageSpec,
    /// Number of `SCM_RIGHTS` file descriptors expected for this message.
    pub expected_fds: usize,
    /// Whether this message destroys the target object.
    pub is_destructor: bool,
    /// New objects created by this message: `(object_id, interface)`.
    pub new_objects: Vec<(u32, Interface)>,
    /// Version negotiated when binding a global via `wl_registry.bind`.
    pub bound_version: Option<u32>,
    /// Non-null object IDs referenced by `object` arguments: `(object_id, expected_interface)`.
    pub object_refs: Vec<(u32, Option<Interface>)>,
}

/// Errors returned by [`inspect_message`].
#[derive(Debug)]
pub enum SchemaError {
    /// No request/event exists for `(interface, direction, opcode)`.
    UnknownOpcode {
        /// Target interface.
        interface: Interface,
        /// Message direction.
        direction: Direction,
        /// Unrecognized opcode.
        opcode: u16,
    },
    /// Wire argument decoding failed (truncation, UTF-8, trailing bytes, etc.).
    Wire(WireError),
    /// A non-nullable `object` argument was `0`.
    NullObject {
        /// Message name.
        message: &'static str,
    },
    /// A `new_id` argument was `0`.
    ZeroNewId {
        /// Message name.
        message: &'static str,
    },
    /// `wl_registry.bind` attempted to bind an interface not in [`allowed_global`].
    DisallowedGlobal,
    /// `wl_registry.bind` requested version `0` or a version higher than `max_version`.
    InvalidGlobalVersion {
        /// Allowed interface being bound.
        interface: Interface,
        /// Requested version.
        requested: u32,
        /// Maximum permitted version.
        max_version: u32,
    },
}

impl fmt::Display for SchemaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownOpcode {
                interface,
                direction,
                opcode,
            } => write!(
                f,
                "unknown Wayland {direction:?} opcode {opcode} on interface {interface}"
            ),
            Self::Wire(_) => f.write_str("malformed Wayland message payload"),
            Self::NullObject { message } => {
                write!(f, "non-nullable object argument was null in {message}")
            }
            Self::ZeroNewId { message } => {
                write!(f, "new_id argument was zero in {message}")
            }
            Self::DisallowedGlobal => {
                f.write_str("attempted to bind disallowed Wayland global interface")
            }
            Self::InvalidGlobalVersion {
                interface,
                requested,
                max_version,
            } => write!(
                f,
                "invalid version {requested} for Wayland global {interface} (max {max_version})"
            ),
        }
    }
}

impl Error for SchemaError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Wire(err) => Some(err),
            Self::UnknownOpcode { .. }
            | Self::NullObject { .. }
            | Self::ZeroNewId { .. }
            | Self::DisallowedGlobal
            | Self::InvalidGlobalVersion { .. } => None,
        }
    }
}

const fn msg(name: &'static str, args: &'static [ArgKind], is_destructor: bool) -> MessageSpec {
    MessageSpec {
        name,
        args,
        is_destructor,
    }
}

const fn obj(interface: Interface) -> ArgKind {
    ArgKind::Object {
        interface: Some(interface),
        allow_null: false,
    }
}

const fn obj_null(interface: Interface) -> ArgKind {
    ArgKind::Object {
        interface: Some(interface),
        allow_null: true,
    }
}

const STR: ArgKind = ArgKind::String { allow_null: false };

// --- Core wayland.xml ---

static WL_DISPLAY_REQUESTS: &[MessageSpec] = &[
    msg("sync", &[ArgKind::NewId(Interface::WlCallback)], false),
    msg(
        "get_registry",
        &[ArgKind::NewId(Interface::WlRegistry)],
        false,
    ),
];
static WL_DISPLAY_EVENTS: &[MessageSpec] = &[
    msg(
        "error",
        &[
            ArgKind::Object {
                interface: None,
                allow_null: false,
            },
            ArgKind::Uint,
            STR,
        ],
        false,
    ),
    msg("delete_id", &[ArgKind::Uint], false),
];

static WL_REGISTRY_REQUESTS: &[MessageSpec] =
    &[msg("bind", &[ArgKind::Uint, ArgKind::NewIdUntyped], false)];
static WL_REGISTRY_EVENTS: &[MessageSpec] = &[
    msg("global", &[ArgKind::Uint, STR, ArgKind::Uint], false),
    msg("global_remove", &[ArgKind::Uint], false),
];

static WL_CALLBACK_EVENTS: &[MessageSpec] = &[msg("done", &[ArgKind::Uint], true)];

static WL_COMPOSITOR_REQUESTS: &[MessageSpec] = &[
    msg(
        "create_surface",
        &[ArgKind::NewId(Interface::WlSurface)],
        false,
    ),
    msg(
        "create_region",
        &[ArgKind::NewId(Interface::WlRegion)],
        false,
    ),
    msg("release", &[], true),
];

static WL_SHM_POOL_REQUESTS: &[MessageSpec] = &[
    msg(
        "create_buffer",
        &[
            ArgKind::NewId(Interface::WlBuffer),
            ArgKind::Int,
            ArgKind::Int,
            ArgKind::Int,
            ArgKind::Int,
            ArgKind::Uint,
        ],
        false,
    ),
    msg("destroy", &[], true),
    msg("resize", &[ArgKind::Int], false),
];

static WL_SHM_REQUESTS: &[MessageSpec] = &[
    msg(
        "create_pool",
        &[ArgKind::NewId(Interface::WlShmPool), ArgKind::Fd, ArgKind::Int],
        false,
    ),
    msg("release", &[], true),
];
static WL_SHM_EVENTS: &[MessageSpec] = &[msg("format", &[ArgKind::Uint], false)];

static WL_BUFFER_REQUESTS: &[MessageSpec] = &[msg("destroy", &[], true)];
static WL_BUFFER_EVENTS: &[MessageSpec] = &[msg("release", &[], false)];

static WL_SURFACE_REQUESTS: &[MessageSpec] = &[
    msg("destroy", &[], true),
    msg(
        "attach",
        &[obj_null(Interface::WlBuffer), ArgKind::Int, ArgKind::Int],
        false,
    ),
    msg(
        "damage",
        &[ArgKind::Int, ArgKind::Int, ArgKind::Int, ArgKind::Int],
        false,
    ),
    msg("frame", &[ArgKind::NewId(Interface::WlCallback)], false),
    msg("set_opaque_region", &[obj_null(Interface::WlRegion)], false),
    msg("set_input_region", &[obj_null(Interface::WlRegion)], false),
    msg("commit", &[], false),
    msg("set_buffer_transform", &[ArgKind::Int], false),
    msg("set_buffer_scale", &[ArgKind::Int], false),
    msg(
        "damage_buffer",
        &[ArgKind::Int, ArgKind::Int, ArgKind::Int, ArgKind::Int],
        false,
    ),
    msg("offset", &[ArgKind::Int, ArgKind::Int], false),
    msg(
        "get_release",
        &[ArgKind::NewId(Interface::WlCallback)],
        false,
    ),
];
static WL_SURFACE_EVENTS: &[MessageSpec] = &[
    msg("enter", &[obj(Interface::WlOutput)], false),
    msg("leave", &[obj(Interface::WlOutput)], false),
    msg("preferred_buffer_scale", &[ArgKind::Int], false),
    msg("preferred_buffer_transform", &[ArgKind::Uint], false),
];

static WL_SEAT_REQUESTS: &[MessageSpec] = &[
    msg(
        "get_pointer",
        &[ArgKind::NewId(Interface::WlPointer)],
        false,
    ),
    msg(
        "get_keyboard",
        &[ArgKind::NewId(Interface::WlKeyboard)],
        false,
    ),
    msg("get_touch", &[ArgKind::NewId(Interface::WlTouch)], false),
    msg("release", &[], true),
];
static WL_SEAT_EVENTS: &[MessageSpec] = &[
    msg("capabilities", &[ArgKind::Uint], false),
    msg("name", &[STR], false),
];

static WL_POINTER_REQUESTS: &[MessageSpec] = &[
    msg(
        "set_cursor",
        &[
            ArgKind::Uint,
            obj_null(Interface::WlSurface),
            ArgKind::Int,
            ArgKind::Int,
        ],
        false,
    ),
    msg("release", &[], true),
];
static WL_POINTER_EVENTS: &[MessageSpec] = &[
    msg(
        "enter",
        &[
            ArgKind::Uint,
            obj(Interface::WlSurface),
            ArgKind::Fixed,
            ArgKind::Fixed,
        ],
        false,
    ),
    msg("leave", &[ArgKind::Uint, obj(Interface::WlSurface)], false),
    msg(
        "motion",
        &[ArgKind::Uint, ArgKind::Fixed, ArgKind::Fixed],
        false,
    ),
    msg(
        "button",
        &[ArgKind::Uint, ArgKind::Uint, ArgKind::Uint, ArgKind::Uint],
        false,
    ),
    msg("axis", &[ArgKind::Uint, ArgKind::Uint, ArgKind::Fixed], false),
    msg("frame", &[], false),
    msg("axis_source", &[ArgKind::Uint], false),
    msg("axis_stop", &[ArgKind::Uint, ArgKind::Uint], false),
    msg("axis_discrete", &[ArgKind::Uint, ArgKind::Int], false),
    msg("axis_value120", &[ArgKind::Uint, ArgKind::Int], false),
    msg(
        "axis_relative_direction",
        &[ArgKind::Uint, ArgKind::Uint],
        false,
    ),
    msg("warp", &[ArgKind::Fixed, ArgKind::Fixed], false),
];

static WL_KEYBOARD_REQUESTS: &[MessageSpec] = &[msg("release", &[], true)];
static WL_KEYBOARD_EVENTS: &[MessageSpec] = &[
    msg("keymap", &[ArgKind::Uint, ArgKind::Fd, ArgKind::Uint], false),
    msg(
        "enter",
        &[ArgKind::Uint, obj(Interface::WlSurface), ArgKind::Array],
        false,
    ),
    msg("leave", &[ArgKind::Uint, obj(Interface::WlSurface)], false),
    msg(
        "key",
        &[ArgKind::Uint, ArgKind::Uint, ArgKind::Uint, ArgKind::Uint],
        false,
    ),
    msg(
        "modifiers",
        &[
            ArgKind::Uint,
            ArgKind::Uint,
            ArgKind::Uint,
            ArgKind::Uint,
            ArgKind::Uint,
        ],
        false,
    ),
    msg("repeat_info", &[ArgKind::Int, ArgKind::Int], false),
];

static WL_TOUCH_REQUESTS: &[MessageSpec] = &[msg("release", &[], true)];
static WL_TOUCH_EVENTS: &[MessageSpec] = &[
    msg(
        "down",
        &[
            ArgKind::Uint,
            ArgKind::Uint,
            obj(Interface::WlSurface),
            ArgKind::Int,
            ArgKind::Fixed,
            ArgKind::Fixed,
        ],
        false,
    ),
    msg("up", &[ArgKind::Uint, ArgKind::Uint, ArgKind::Int], false),
    msg(
        "motion",
        &[ArgKind::Uint, ArgKind::Int, ArgKind::Fixed, ArgKind::Fixed],
        false,
    ),
    msg("frame", &[], false),
    msg("cancel", &[], false),
    msg(
        "shape",
        &[ArgKind::Int, ArgKind::Fixed, ArgKind::Fixed],
        false,
    ),
    msg("orientation", &[ArgKind::Int, ArgKind::Fixed], false),
];

static WL_OUTPUT_REQUESTS: &[MessageSpec] = &[msg("release", &[], true)];
static WL_OUTPUT_EVENTS: &[MessageSpec] = &[
    msg(
        "geometry",
        &[
            ArgKind::Int,
            ArgKind::Int,
            ArgKind::Int,
            ArgKind::Int,
            ArgKind::Int,
            STR,
            STR,
            ArgKind::Int,
        ],
        false,
    ),
    msg(
        "mode",
        &[ArgKind::Uint, ArgKind::Int, ArgKind::Int, ArgKind::Int],
        false,
    ),
    msg("done", &[], false),
    msg("scale", &[ArgKind::Int], false),
    msg("name", &[STR], false),
    msg("description", &[STR], false),
];

static WL_REGION_REQUESTS: &[MessageSpec] = &[
    msg("destroy", &[], true),
    msg(
        "add",
        &[ArgKind::Int, ArgKind::Int, ArgKind::Int, ArgKind::Int],
        false,
    ),
    msg(
        "subtract",
        &[ArgKind::Int, ArgKind::Int, ArgKind::Int, ArgKind::Int],
        false,
    ),
];

static WL_SUBCOMPOSITOR_REQUESTS: &[MessageSpec] = &[
    msg("destroy", &[], true),
    msg(
        "get_subsurface",
        &[
            ArgKind::NewId(Interface::WlSubsurface),
            obj(Interface::WlSurface),
            obj(Interface::WlSurface),
        ],
        false,
    ),
];

static WL_SUBSURFACE_REQUESTS: &[MessageSpec] = &[
    msg("destroy", &[], true),
    msg("set_position", &[ArgKind::Int, ArgKind::Int], false),
    msg("place_above", &[obj(Interface::WlSurface)], false),
    msg("place_below", &[obj(Interface::WlSurface)], false),
    msg("set_sync", &[], false),
    msg("set_desync", &[], false),
];

// --- xdg-shell.xml ---

static XDG_WM_BASE_REQUESTS: &[MessageSpec] = &[
    msg("destroy", &[], true),
    msg(
        "create_positioner",
        &[ArgKind::NewId(Interface::XdgPositioner)],
        false,
    ),
    msg(
        "get_xdg_surface",
        &[
            ArgKind::NewId(Interface::XdgSurface),
            obj(Interface::WlSurface),
        ],
        false,
    ),
    msg("pong", &[ArgKind::Uint], false),
];
static XDG_WM_BASE_EVENTS: &[MessageSpec] = &[msg("ping", &[ArgKind::Uint], false)];

static XDG_POSITIONER_REQUESTS: &[MessageSpec] = &[
    msg("destroy", &[], true),
    msg("set_size", &[ArgKind::Int, ArgKind::Int], false),
    msg(
        "set_anchor_rect",
        &[ArgKind::Int, ArgKind::Int, ArgKind::Int, ArgKind::Int],
        false,
    ),
    msg("set_anchor", &[ArgKind::Uint], false),
    msg("set_gravity", &[ArgKind::Uint], false),
    msg("set_constraint_adjustment", &[ArgKind::Uint], false),
    msg("set_offset", &[ArgKind::Int, ArgKind::Int], false),
    msg("set_reactive", &[], false),
    msg("set_parent_size", &[ArgKind::Int, ArgKind::Int], false),
    msg("set_parent_configure", &[ArgKind::Uint], false),
];

static XDG_SURFACE_REQUESTS: &[MessageSpec] = &[
    msg("destroy", &[], true),
    msg(
        "get_toplevel",
        &[ArgKind::NewId(Interface::XdgToplevel)],
        false,
    ),
    msg(
        "get_popup",
        &[
            ArgKind::NewId(Interface::XdgPopup),
            obj_null(Interface::XdgSurface),
            obj(Interface::XdgPositioner),
        ],
        false,
    ),
    msg(
        "set_window_geometry",
        &[ArgKind::Int, ArgKind::Int, ArgKind::Int, ArgKind::Int],
        false,
    ),
    msg("ack_configure", &[ArgKind::Uint], false),
];
static XDG_SURFACE_EVENTS: &[MessageSpec] = &[msg("configure", &[ArgKind::Uint], false)];

static XDG_TOPLEVEL_REQUESTS: &[MessageSpec] = &[
    msg("destroy", &[], true),
    msg("set_parent", &[obj_null(Interface::XdgToplevel)], false),
    msg("set_title", &[STR], false),
    msg("set_app_id", &[STR], false),
    msg(
        "show_window_menu",
        &[
            obj(Interface::WlSeat),
            ArgKind::Uint,
            ArgKind::Int,
            ArgKind::Int,
        ],
        false,
    ),
    msg("move", &[obj(Interface::WlSeat), ArgKind::Uint], false),
    msg(
        "resize",
        &[obj(Interface::WlSeat), ArgKind::Uint, ArgKind::Uint],
        false,
    ),
    msg("set_max_size", &[ArgKind::Int, ArgKind::Int], false),
    msg("set_min_size", &[ArgKind::Int, ArgKind::Int], false),
    msg("set_maximized", &[], false),
    msg("unset_maximized", &[], false),
    msg("set_fullscreen", &[obj_null(Interface::WlOutput)], false),
    msg("unset_fullscreen", &[], false),
    msg("set_minimized", &[], false),
];
static XDG_TOPLEVEL_EVENTS: &[MessageSpec] = &[
    msg(
        "configure",
        &[ArgKind::Int, ArgKind::Int, ArgKind::Array],
        false,
    ),
    msg("close", &[], false),
    msg("configure_bounds", &[ArgKind::Int, ArgKind::Int], false),
    msg("wm_capabilities", &[ArgKind::Array], false),
];

static XDG_POPUP_REQUESTS: &[MessageSpec] = &[
    msg("destroy", &[], true),
    msg("grab", &[obj(Interface::WlSeat), ArgKind::Uint], false),
    msg(
        "reposition",
        &[obj(Interface::XdgPositioner), ArgKind::Uint],
        false,
    ),
];
static XDG_POPUP_EVENTS: &[MessageSpec] = &[
    msg(
        "configure",
        &[ArgKind::Int, ArgKind::Int, ArgKind::Int, ArgKind::Int],
        false,
    ),
    msg("popup_done", &[], false),
    msg("repositioned", &[ArgKind::Uint], false),
];

// --- linux-dmabuf-v1.xml ---

static ZWP_LINUX_DMABUF_V1_REQUESTS: &[MessageSpec] = &[
    msg("destroy", &[], true),
    msg(
        "create_params",
        &[ArgKind::NewId(Interface::ZwpLinuxBufferParamsV1)],
        false,
    ),
    msg(
        "get_default_feedback",
        &[ArgKind::NewId(Interface::ZwpLinuxDmabufFeedbackV1)],
        false,
    ),
    msg(
        "get_surface_feedback",
        &[
            ArgKind::NewId(Interface::ZwpLinuxDmabufFeedbackV1),
            obj(Interface::WlSurface),
        ],
        false,
    ),
];
static ZWP_LINUX_DMABUF_V1_EVENTS: &[MessageSpec] = &[
    msg("format", &[ArgKind::Uint], false),
    msg(
        "modifier",
        &[ArgKind::Uint, ArgKind::Uint, ArgKind::Uint],
        false,
    ),
];

static ZWP_LINUX_BUFFER_PARAMS_V1_REQUESTS: &[MessageSpec] = &[
    msg("destroy", &[], true),
    msg(
        "add",
        &[
            ArgKind::Fd,
            ArgKind::Uint,
            ArgKind::Uint,
            ArgKind::Uint,
            ArgKind::Uint,
            ArgKind::Uint,
        ],
        false,
    ),
    msg(
        "create",
        &[ArgKind::Int, ArgKind::Int, ArgKind::Uint, ArgKind::Uint],
        false,
    ),
    msg(
        "create_immed",
        &[
            ArgKind::NewId(Interface::WlBuffer),
            ArgKind::Int,
            ArgKind::Int,
            ArgKind::Uint,
            ArgKind::Uint,
        ],
        false,
    ),
    msg("set_sampling_device", &[ArgKind::Array], false),
];
static ZWP_LINUX_BUFFER_PARAMS_V1_EVENTS: &[MessageSpec] = &[
    msg("created", &[ArgKind::NewId(Interface::WlBuffer)], false),
    msg("failed", &[], false),
];

static ZWP_LINUX_DMABUF_FEEDBACK_V1_REQUESTS: &[MessageSpec] = &[msg("destroy", &[], true)];
static ZWP_LINUX_DMABUF_FEEDBACK_V1_EVENTS: &[MessageSpec] = &[
    msg("done", &[], false),
    msg("format_table", &[ArgKind::Fd, ArgKind::Uint], false),
    msg("main_device", &[ArgKind::Array], false),
    msg("tranche_done", &[], false),
    msg("tranche_target_device", &[ArgKind::Array], false),
    msg("tranche_formats", &[ArgKind::Array], false),
    msg("tranche_flags", &[ArgKind::Uint], false),
];

// --- presentation-time.xml ---

static WP_PRESENTATION_REQUESTS: &[MessageSpec] = &[
    msg("destroy", &[], true),
    msg(
        "feedback",
        &[
            obj(Interface::WlSurface),
            ArgKind::NewId(Interface::WpPresentationFeedback),
        ],
        false,
    ),
];
static WP_PRESENTATION_EVENTS: &[MessageSpec] = &[msg("clock_id", &[ArgKind::Uint], false)];

static WP_PRESENTATION_FEEDBACK_EVENTS: &[MessageSpec] = &[
    msg("sync_output", &[obj(Interface::WlOutput)], false),
    msg(
        "presented",
        &[
            ArgKind::Uint,
            ArgKind::Uint,
            ArgKind::Uint,
            ArgKind::Uint,
            ArgKind::Uint,
            ArgKind::Uint,
            ArgKind::Uint,
        ],
        true,
    ),
    msg("discarded", &[], true),
];

// --- viewporter.xml ---

static WP_VIEWPORTER_REQUESTS: &[MessageSpec] = &[
    msg("destroy", &[], true),
    msg(
        "get_viewport",
        &[
            ArgKind::NewId(Interface::WpViewport),
            obj(Interface::WlSurface),
        ],
        false,
    ),
];

static WP_VIEWPORT_REQUESTS: &[MessageSpec] = &[
    msg("destroy", &[], true),
    msg(
        "set_source",
        &[
            ArgKind::Fixed,
            ArgKind::Fixed,
            ArgKind::Fixed,
            ArgKind::Fixed,
        ],
        false,
    ),
    msg("set_destination", &[ArgKind::Int, ArgKind::Int], false),
];

// --- fractional-scale-v1.xml ---

static WP_FRACTIONAL_SCALE_MANAGER_V1_REQUESTS: &[MessageSpec] = &[
    msg("destroy", &[], true),
    msg(
        "get_fractional_scale",
        &[
            ArgKind::NewId(Interface::WpFractionalScaleV1),
            obj(Interface::WlSurface),
        ],
        false,
    ),
];

static WP_FRACTIONAL_SCALE_V1_REQUESTS: &[MessageSpec] = &[msg("destroy", &[], true)];
static WP_FRACTIONAL_SCALE_V1_EVENTS: &[MessageSpec] =
    &[msg("preferred_scale", &[ArgKind::Uint], false)];

// --- linux-drm-syncobj-v1.xml ---

static WP_LINUX_DRM_SYNCOBJ_MANAGER_V1_REQUESTS: &[MessageSpec] = &[
    msg("destroy", &[], true),
    msg(
        "get_surface",
        &[
            ArgKind::NewId(Interface::WpLinuxDrmSyncobjSurfaceV1),
            obj(Interface::WlSurface),
        ],
        false,
    ),
    msg(
        "import_timeline",
        &[
            ArgKind::NewId(Interface::WpLinuxDrmSyncobjTimelineV1),
            ArgKind::Fd,
        ],
        false,
    ),
];

static WP_LINUX_DRM_SYNCOBJ_TIMELINE_V1_REQUESTS: &[MessageSpec] = &[msg("destroy", &[], true)];

static WP_LINUX_DRM_SYNCOBJ_SURFACE_V1_REQUESTS: &[MessageSpec] = &[
    msg("destroy", &[], true),
    msg(
        "set_acquire_point",
        &[
            obj(Interface::WpLinuxDrmSyncobjTimelineV1),
            ArgKind::Uint,
            ArgKind::Uint,
        ],
        false,
    ),
    msg(
        "set_release_point",
        &[
            obj(Interface::WpLinuxDrmSyncobjTimelineV1),
            ArgKind::Uint,
            ArgKind::Uint,
        ],
        false,
    ),
];

// --- tearing-control-v1.xml ---

static WP_TEARING_CONTROL_MANAGER_V1_REQUESTS: &[MessageSpec] = &[
    msg("destroy", &[], true),
    msg(
        "get_tearing_control",
        &[
            ArgKind::NewId(Interface::WpTearingControlV1),
            obj(Interface::WlSurface),
        ],
        false,
    ),
];

static WP_TEARING_CONTROL_V1_REQUESTS: &[MessageSpec] = &[
    msg("set_presentation_hint", &[ArgKind::Uint], false),
    msg("destroy", &[], true),
];

// --- pointer-constraints-unstable-v1.xml ---

static ZWP_POINTER_CONSTRAINTS_V1_REQUESTS: &[MessageSpec] = &[
    msg("destroy", &[], true),
    msg(
        "lock_pointer",
        &[
            ArgKind::NewId(Interface::ZwpLockedPointerV1),
            obj(Interface::WlSurface),
            obj(Interface::WlPointer),
            obj_null(Interface::WlRegion),
            ArgKind::Uint,
        ],
        false,
    ),
    msg(
        "confine_pointer",
        &[
            ArgKind::NewId(Interface::ZwpConfinedPointerV1),
            obj(Interface::WlSurface),
            obj(Interface::WlPointer),
            obj_null(Interface::WlRegion),
            ArgKind::Uint,
        ],
        false,
    ),
];

static ZWP_LOCKED_POINTER_V1_REQUESTS: &[MessageSpec] = &[
    msg("destroy", &[], true),
    msg(
        "set_cursor_position_hint",
        &[ArgKind::Fixed, ArgKind::Fixed],
        false,
    ),
    msg("set_region", &[obj_null(Interface::WlRegion)], false),
];
static ZWP_LOCKED_POINTER_V1_EVENTS: &[MessageSpec] =
    &[msg("locked", &[], false), msg("unlocked", &[], false)];

static ZWP_CONFINED_POINTER_V1_REQUESTS: &[MessageSpec] = &[
    msg("destroy", &[], true),
    msg("set_region", &[obj_null(Interface::WlRegion)], false),
];
static ZWP_CONFINED_POINTER_V1_EVENTS: &[MessageSpec] =
    &[msg("confined", &[], false), msg("unconfined", &[], false)];

// --- relative-pointer-unstable-v1.xml ---

static ZWP_RELATIVE_POINTER_MANAGER_V1_REQUESTS: &[MessageSpec] = &[
    msg("destroy", &[], true),
    msg(
        "get_relative_pointer",
        &[
            ArgKind::NewId(Interface::ZwpRelativePointerV1),
            obj(Interface::WlPointer),
        ],
        false,
    ),
];

static ZWP_RELATIVE_POINTER_V1_REQUESTS: &[MessageSpec] = &[msg("destroy", &[], true)];
static ZWP_RELATIVE_POINTER_V1_EVENTS: &[MessageSpec] = &[msg(
    "relative_motion",
    &[
        ArgKind::Uint,
        ArgKind::Uint,
        ArgKind::Fixed,
        ArgKind::Fixed,
        ArgKind::Fixed,
        ArgKind::Fixed,
    ],
    false,
)];

// --- xdg-decoration-unstable-v1.xml ---

static ZXDG_DECORATION_MANAGER_V1_REQUESTS: &[MessageSpec] = &[
    msg("destroy", &[], true),
    msg(
        "get_toplevel_decoration",
        &[
            ArgKind::NewId(Interface::ZxdgToplevelDecorationV1),
            obj(Interface::XdgToplevel),
        ],
        false,
    ),
];

static ZXDG_TOPLEVEL_DECORATION_V1_REQUESTS: &[MessageSpec] = &[
    msg("destroy", &[], true),
    msg("set_mode", &[ArgKind::Uint], false),
    msg("unset_mode", &[], false),
];
static ZXDG_TOPLEVEL_DECORATION_V1_EVENTS: &[MessageSpec] =
    &[msg("configure", &[ArgKind::Uint], false)];

// --- xdg-output-unstable-v1.xml ---

static ZXDG_OUTPUT_MANAGER_V1_REQUESTS: &[MessageSpec] = &[
    msg("destroy", &[], true),
    msg(
        "get_xdg_output",
        &[
            ArgKind::NewId(Interface::ZxdgOutputV1),
            obj(Interface::WlOutput),
        ],
        false,
    ),
];

static ZXDG_OUTPUT_V1_REQUESTS: &[MessageSpec] = &[msg("destroy", &[], true)];
static ZXDG_OUTPUT_V1_EVENTS: &[MessageSpec] = &[
    msg("logical_position", &[ArgKind::Int, ArgKind::Int], false),
    msg("logical_size", &[ArgKind::Int, ArgKind::Int], false),
    msg("done", &[], false),
    msg("name", &[STR], false),
    msg("description", &[STR], false),
];

fn requests_for(interface: Interface) -> &'static [MessageSpec] {
    match interface {
        Interface::WlDisplay => WL_DISPLAY_REQUESTS,
        Interface::WlRegistry => WL_REGISTRY_REQUESTS,
        Interface::WlCompositor => WL_COMPOSITOR_REQUESTS,
        Interface::WlShmPool => WL_SHM_POOL_REQUESTS,
        Interface::WlShm => WL_SHM_REQUESTS,
        Interface::WlBuffer => WL_BUFFER_REQUESTS,
        Interface::WlSurface => WL_SURFACE_REQUESTS,
        Interface::WlSeat => WL_SEAT_REQUESTS,
        Interface::WlPointer => WL_POINTER_REQUESTS,
        Interface::WlKeyboard => WL_KEYBOARD_REQUESTS,
        Interface::WlTouch => WL_TOUCH_REQUESTS,
        Interface::WlOutput => WL_OUTPUT_REQUESTS,
        Interface::WlRegion => WL_REGION_REQUESTS,
        Interface::WlSubcompositor => WL_SUBCOMPOSITOR_REQUESTS,
        Interface::WlSubsurface => WL_SUBSURFACE_REQUESTS,
        Interface::XdgWmBase => XDG_WM_BASE_REQUESTS,
        Interface::XdgPositioner => XDG_POSITIONER_REQUESTS,
        Interface::XdgSurface => XDG_SURFACE_REQUESTS,
        Interface::XdgToplevel => XDG_TOPLEVEL_REQUESTS,
        Interface::XdgPopup => XDG_POPUP_REQUESTS,
        Interface::ZwpLinuxDmabufV1 => ZWP_LINUX_DMABUF_V1_REQUESTS,
        Interface::ZwpLinuxBufferParamsV1 => ZWP_LINUX_BUFFER_PARAMS_V1_REQUESTS,
        Interface::ZwpLinuxDmabufFeedbackV1 => ZWP_LINUX_DMABUF_FEEDBACK_V1_REQUESTS,
        Interface::WpPresentation => WP_PRESENTATION_REQUESTS,
        Interface::WpViewporter => WP_VIEWPORTER_REQUESTS,
        Interface::WpViewport => WP_VIEWPORT_REQUESTS,
        Interface::WpFractionalScaleManagerV1 => WP_FRACTIONAL_SCALE_MANAGER_V1_REQUESTS,
        Interface::WpFractionalScaleV1 => WP_FRACTIONAL_SCALE_V1_REQUESTS,
        Interface::WpLinuxDrmSyncobjManagerV1 => WP_LINUX_DRM_SYNCOBJ_MANAGER_V1_REQUESTS,
        Interface::WpLinuxDrmSyncobjTimelineV1 => WP_LINUX_DRM_SYNCOBJ_TIMELINE_V1_REQUESTS,
        Interface::WpLinuxDrmSyncobjSurfaceV1 => WP_LINUX_DRM_SYNCOBJ_SURFACE_V1_REQUESTS,
        Interface::WpTearingControlManagerV1 => WP_TEARING_CONTROL_MANAGER_V1_REQUESTS,
        Interface::WpTearingControlV1 => WP_TEARING_CONTROL_V1_REQUESTS,
        Interface::ZwpPointerConstraintsV1 => ZWP_POINTER_CONSTRAINTS_V1_REQUESTS,
        Interface::ZwpLockedPointerV1 => ZWP_LOCKED_POINTER_V1_REQUESTS,
        Interface::ZwpConfinedPointerV1 => ZWP_CONFINED_POINTER_V1_REQUESTS,
        Interface::ZwpRelativePointerManagerV1 => ZWP_RELATIVE_POINTER_MANAGER_V1_REQUESTS,
        Interface::ZwpRelativePointerV1 => ZWP_RELATIVE_POINTER_V1_REQUESTS,
        Interface::ZxdgDecorationManagerV1 => ZXDG_DECORATION_MANAGER_V1_REQUESTS,
        Interface::ZxdgToplevelDecorationV1 => ZXDG_TOPLEVEL_DECORATION_V1_REQUESTS,
        Interface::ZxdgOutputManagerV1 => ZXDG_OUTPUT_MANAGER_V1_REQUESTS,
        Interface::ZxdgOutputV1 => ZXDG_OUTPUT_V1_REQUESTS,
        Interface::WlCallback | Interface::WpPresentationFeedback => &[],
    }
}

fn events_for(interface: Interface) -> &'static [MessageSpec] {
    match interface {
        Interface::WlDisplay => WL_DISPLAY_EVENTS,
        Interface::WlRegistry => WL_REGISTRY_EVENTS,
        Interface::WlCallback => WL_CALLBACK_EVENTS,
        Interface::WlShm => WL_SHM_EVENTS,
        Interface::WlBuffer => WL_BUFFER_EVENTS,
        Interface::WlSurface => WL_SURFACE_EVENTS,
        Interface::WlSeat => WL_SEAT_EVENTS,
        Interface::WlPointer => WL_POINTER_EVENTS,
        Interface::WlKeyboard => WL_KEYBOARD_EVENTS,
        Interface::WlTouch => WL_TOUCH_EVENTS,
        Interface::WlOutput => WL_OUTPUT_EVENTS,
        Interface::XdgWmBase => XDG_WM_BASE_EVENTS,
        Interface::XdgSurface => XDG_SURFACE_EVENTS,
        Interface::XdgToplevel => XDG_TOPLEVEL_EVENTS,
        Interface::XdgPopup => XDG_POPUP_EVENTS,
        Interface::ZwpLinuxDmabufV1 => ZWP_LINUX_DMABUF_V1_EVENTS,
        Interface::ZwpLinuxBufferParamsV1 => ZWP_LINUX_BUFFER_PARAMS_V1_EVENTS,
        Interface::ZwpLinuxDmabufFeedbackV1 => ZWP_LINUX_DMABUF_FEEDBACK_V1_EVENTS,
        Interface::WpPresentation => WP_PRESENTATION_EVENTS,
        Interface::WpPresentationFeedback => WP_PRESENTATION_FEEDBACK_EVENTS,
        Interface::WpFractionalScaleV1 => WP_FRACTIONAL_SCALE_V1_EVENTS,
        Interface::ZwpLockedPointerV1 => ZWP_LOCKED_POINTER_V1_EVENTS,
        Interface::ZwpConfinedPointerV1 => ZWP_CONFINED_POINTER_V1_EVENTS,
        Interface::ZwpRelativePointerV1 => ZWP_RELATIVE_POINTER_V1_EVENTS,
        Interface::ZxdgToplevelDecorationV1 => ZXDG_TOPLEVEL_DECORATION_V1_EVENTS,
        Interface::ZxdgOutputV1 => ZXDG_OUTPUT_V1_EVENTS,
        Interface::WlCompositor
        | Interface::WlShmPool
        | Interface::WlRegion
        | Interface::WlSubcompositor
        | Interface::WlSubsurface
        | Interface::XdgPositioner
        | Interface::WpViewporter
        | Interface::WpViewport
        | Interface::WpFractionalScaleManagerV1
        | Interface::WpLinuxDrmSyncobjManagerV1
        | Interface::WpLinuxDrmSyncobjTimelineV1
        | Interface::WpLinuxDrmSyncobjSurfaceV1
        | Interface::WpTearingControlManagerV1
        | Interface::WpTearingControlV1
        | Interface::ZwpPointerConstraintsV1
        | Interface::ZwpRelativePointerManagerV1
        | Interface::ZxdgDecorationManagerV1
        | Interface::ZxdgOutputManagerV1 => &[],
    }
}

/// Looks up the static [`MessageSpec`] for `(interface, dir, opcode)`.
#[must_use]
pub fn spec(interface: Interface, dir: Direction, opcode: u16) -> Option<&'static MessageSpec> {
    let table = match dir {
        Direction::Request => requests_for(interface),
        Direction::Event => events_for(interface),
    };
    table.get(usize::from(opcode))
}

/// Validates a Wayland message payload against its [`MessageSpec`].
///
/// Checks every argument against the schema, verifies exact payload consumption with no
/// trailing bytes, counts required `SCM_RIGHTS` file descriptors, extracts newly created
/// objects, and enforces [`allowed_global`] + `1..=max_version` on `wl_registry.bind`.
///
/// # Errors
///
/// Fails if the opcode is unknown, any wire argument is malformed or truncated, trailing
/// bytes remain, a non-nullable object is 0, a `new_id` is 0, or `wl_registry.bind` targets
/// a disallowed global or invalid version.
pub fn inspect_message(
    interface: Interface,
    dir: Direction,
    opcode: u16,
    payload: &[u8],
) -> Result<InspectedMessage, SchemaError> {
    let msg_spec = spec(interface, dir, opcode).ok_or(SchemaError::UnknownOpcode {
        interface,
        direction: dir,
        opcode,
    })?;

    let mut reader = ArgReader::new(payload);
    let mut expected_fds = 0usize;
    let mut new_objects = Vec::new();
    let mut bound_version = None;
    let mut object_refs = Vec::new();

    for &arg in msg_spec.args {
        match arg {
            ArgKind::Int | ArgKind::Uint | ArgKind::Fixed => {
                reader.skip_word().map_err(SchemaError::Wire)?;
            }
            ArgKind::String { allow_null } => {
                if allow_null {
                    reader.skip_optional_string().map_err(SchemaError::Wire)?;
                } else {
                    reader.skip_string().map_err(SchemaError::Wire)?;
                }
            }
            ArgKind::Object {
                interface: expected_iface,
                allow_null,
            } => {
                let id = reader.read_u32().map_err(SchemaError::Wire)?;
                if id == 0 {
                    if !allow_null {
                        return Err(SchemaError::NullObject {
                            message: msg_spec.name,
                        });
                    }
                } else {
                    object_refs.push((id, expected_iface));
                }
            }
            ArgKind::NewId(new_iface) => {
                let id = reader.read_u32().map_err(SchemaError::Wire)?;
                if id == 0 {
                    return Err(SchemaError::ZeroNewId {
                        message: msg_spec.name,
                    });
                }
                new_objects.push((id, new_iface));
            }
            ArgKind::NewIdUntyped => {
                let (global_name, version, id) =
                    reader.read_new_id_untyped().map_err(SchemaError::Wire)?;
                let (bound_iface, max_version) =
                    allowed_global(global_name).ok_or(SchemaError::DisallowedGlobal)?;
                if version == 0 || version > max_version {
                    return Err(SchemaError::InvalidGlobalVersion {
                        interface: bound_iface,
                        requested: version,
                        max_version,
                    });
                }
                if id == 0 {
                    return Err(SchemaError::ZeroNewId {
                        message: msg_spec.name,
                    });
                }
                bound_version = Some(version);
                new_objects.push((id, bound_iface));
            }
            ArgKind::Array => {
                reader.skip_array().map_err(SchemaError::Wire)?;
            }
            ArgKind::Fd => {
                expected_fds += 1;
            }
        }
    }

    reader.finish().map_err(SchemaError::Wire)?;

    Ok(InspectedMessage {
        spec: msg_spec,
        expected_fds,
        is_destructor: msg_spec.is_destructor,
        new_objects,
        bound_version,
        object_refs,
    })
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use super::{
        allowed_global, inspect_message, security_context, spec, Direction, Interface, SchemaError,
    };
    use crate::wayland::wire::ArgWriter;

    #[test]
    fn allowed_global_allowlist_and_denials() {
        let allowed = [
            ("wl_compositor", Interface::WlCompositor, 7),
            ("wl_subcompositor", Interface::WlSubcompositor, 1),
            ("wl_shm", Interface::WlShm, 3),
            ("wl_seat", Interface::WlSeat, 11),
            ("wl_output", Interface::WlOutput, 4),
            ("xdg_wm_base", Interface::XdgWmBase, 7),
            ("zwp_linux_dmabuf_v1", Interface::ZwpLinuxDmabufV1, 6),
            (
                "wp_linux_drm_syncobj_manager_v1",
                Interface::WpLinuxDrmSyncobjManagerV1,
                1,
            ),
            ("wp_viewporter", Interface::WpViewporter, 1),
            (
                "wp_fractional_scale_manager_v1",
                Interface::WpFractionalScaleManagerV1,
                1,
            ),
            (
                "wp_tearing_control_manager_v1",
                Interface::WpTearingControlManagerV1,
                1,
            ),
            ("wp_presentation", Interface::WpPresentation, 3),
            (
                "zwp_relative_pointer_manager_v1",
                Interface::ZwpRelativePointerManagerV1,
                1,
            ),
            (
                "zwp_pointer_constraints_v1",
                Interface::ZwpPointerConstraintsV1,
                1,
            ),
            (
                "zxdg_decoration_manager_v1",
                Interface::ZxdgDecorationManagerV1,
                2,
            ),
            (
                "zxdg_output_manager_v1",
                Interface::ZxdgOutputManagerV1,
                3,
            ),
        ];
        for (name, iface, max_ver) in allowed {
            assert_eq!(allowed_global(name), Some((iface, max_ver)));
            assert_eq!(iface.name(), name);
        }

        // Explicitly denied globals (clipboard/DnD, legacy shell, security-context, screencopy, etc.)
        let denied = [
            "wl_data_device_manager",
            "wl_data_device",
            "wl_data_offer",
            "wl_data_source",
            "wl_shell",
            "wl_shell_surface",
            security_context::MANAGER_INTERFACE,
            security_context::CONTEXT_INTERFACE,
            "zwlr_screencopy_manager_v1",
            "zwlr_data_control_manager_v1",
            "ext_data_control_manager_v1",
            "wl_display",
            "wl_registry",
            "wl_fixes",
            "",
        ];
        for name in denied {
            assert_eq!(allowed_global(name), None, "must deny global {name}");
        }
    }

    #[test]
    fn inspect_registry_bind_validates_global_and_version() -> Result<(), Box<dyn Error>> {
        let mut ok_bind = ArgWriter::new();
        ok_bind.write_u32(1);
        ok_bind.write_new_id_untyped("xdg_wm_base", 6, 10)?;

        let inspected = inspect_message(
            Interface::WlRegistry,
            Direction::Request,
            0,
            ok_bind.as_bytes(),
        )?;
        assert_eq!(inspected.expected_fds, 0);
        assert!(!inspected.is_destructor);
        assert_eq!(inspected.new_objects, vec![(10, Interface::XdgWmBase)]);
        assert_eq!(inspected.bound_version, Some(6));

        // Disallowed global rejected.
        let mut bad_global = ArgWriter::new();
        bad_global.write_u32(2);
        bad_global.write_new_id_untyped("wl_data_device_manager", 3, 11)?;
        assert!(matches!(
            inspect_message(
                Interface::WlRegistry,
                Direction::Request,
                0,
                bad_global.as_bytes()
            ),
            Err(SchemaError::DisallowedGlobal)
        ));

        // Security context manager rejected.
        let mut bad_sec = ArgWriter::new();
        bad_sec.write_u32(3);
        bad_sec.write_new_id_untyped(security_context::MANAGER_INTERFACE, 1, 12)?;
        assert!(matches!(
            inspect_message(
                Interface::WlRegistry,
                Direction::Request,
                0,
                bad_sec.as_bytes()
            ),
            Err(SchemaError::DisallowedGlobal)
        ));

        // Version too high rejected.
        let mut too_high = ArgWriter::new();
        too_high.write_u32(1);
        too_high.write_new_id_untyped("xdg_wm_base", 8, 13)?;
        assert!(matches!(
            inspect_message(
                Interface::WlRegistry,
                Direction::Request,
                0,
                too_high.as_bytes()
            ),
            Err(SchemaError::InvalidGlobalVersion {
                interface: Interface::XdgWmBase,
                requested: 8,
                max_version: 7
            })
        ));

        // Version 0 rejected.
        let mut zero_ver = ArgWriter::new();
        zero_ver.write_u32(1);
        zero_ver.write_new_id_untyped("wl_compositor", 0, 14)?;
        assert!(matches!(
            inspect_message(
                Interface::WlRegistry,
                Direction::Request,
                0,
                zero_ver.as_bytes()
            ),
            Err(SchemaError::InvalidGlobalVersion {
                interface: Interface::WlCompositor,
                requested: 0,
                max_version: 7
            })
        ));
        Ok(())
    }

    #[test]
    fn inspect_fd_bearing_messages() -> Result<(), Box<dyn Error>> {
        // wl_shm.create_pool (opcode 0) -> 1 fd, creates WlShmPool.
        let mut shm_pool = ArgWriter::new();
        shm_pool.write_u32(20);
        shm_pool.write_i32(65536);
        let inspected = inspect_message(
            Interface::WlShm,
            Direction::Request,
            0,
            shm_pool.as_bytes(),
        )?;
        assert_eq!(inspected.expected_fds, 1);
        assert_eq!(inspected.new_objects, vec![(20, Interface::WlShmPool)]);

        // zwp_linux_buffer_params_v1.add (opcode 1) -> 1 fd.
        let mut dmabuf_add = ArgWriter::new();
        dmabuf_add.write_u32(0);
        dmabuf_add.write_u32(0);
        dmabuf_add.write_u32(4096);
        dmabuf_add.write_u32(0);
        dmabuf_add.write_u32(0);
        let inspected = inspect_message(
            Interface::ZwpLinuxBufferParamsV1,
            Direction::Request,
            1,
            dmabuf_add.as_bytes(),
        )?;
        assert_eq!(inspected.expected_fds, 1);

        // wp_linux_drm_syncobj_manager_v1.import_timeline (opcode 2) -> 1 fd.
        let mut syncobj = ArgWriter::new();
        syncobj.write_u32(30);
        let inspected = inspect_message(
            Interface::WpLinuxDrmSyncobjManagerV1,
            Direction::Request,
            2,
            syncobj.as_bytes(),
        )?;
        assert_eq!(inspected.expected_fds, 1);
        assert_eq!(
            inspected.new_objects,
            vec![(30, Interface::WpLinuxDrmSyncobjTimelineV1)]
        );

        // wl_keyboard.keymap (event opcode 0) -> 1 fd.
        let mut keymap = ArgWriter::new();
        keymap.write_u32(1);
        keymap.write_u32(4096);
        let inspected = inspect_message(
            Interface::WlKeyboard,
            Direction::Event,
            0,
            keymap.as_bytes(),
        )?;
        assert_eq!(inspected.expected_fds, 1);

        // zwp_linux_dmabuf_feedback_v1.format_table (event opcode 1) -> 1 fd.
        let mut ft = ArgWriter::new();
        ft.write_u32(1024);
        let inspected = inspect_message(
            Interface::ZwpLinuxDmabufFeedbackV1,
            Direction::Event,
            1,
            ft.as_bytes(),
        )?;
        assert_eq!(inspected.expected_fds, 1);
        Ok(())
    }

    #[test]
    fn inspect_destructors_high_versions_and_errors() -> Result<(), Box<dyn Error>> {
        // wp_tearing_control_v1: opcode 0 is set_presentation_hint, opcode 1 is destroy!
        let s0 = spec(Interface::WpTearingControlV1, Direction::Request, 0);
        let s1 = spec(Interface::WpTearingControlV1, Direction::Request, 1);
        assert_eq!(
            s0.map(|s| (s.name, s.is_destructor)),
            Some(("set_presentation_hint", false))
        );
        assert_eq!(
            s1.map(|s| (s.name, s.is_destructor)),
            Some(("destroy", true))
        );

        // wl_callback.done and wp_presentation_feedback.{presented,discarded} are destructor events.
        assert_eq!(
            spec(Interface::WlCallback, Direction::Event, 0).map(|s| s.is_destructor),
            Some(true)
        );
        assert_eq!(
            spec(Interface::WpPresentationFeedback, Direction::Event, 1).map(|s| s.is_destructor),
            Some(true)
        );
        assert_eq!(
            spec(Interface::WpPresentationFeedback, Direction::Event, 2).map(|s| s.is_destructor),
            Some(true)
        );

        // wl_pointer v11 warp event (opcode 11) and wl_surface v7 get_release (opcode 11).
        let mut warp = ArgWriter::new();
        warp.write_fixed(100);
        warp.write_fixed(200);
        let inspected = inspect_message(Interface::WlPointer, Direction::Event, 11, warp.as_bytes())?;
        assert_eq!(inspected.spec.name, "warp");

        let mut get_rel = ArgWriter::new();
        get_rel.write_u32(55);
        let inspected = inspect_message(
            Interface::WlSurface,
            Direction::Request,
            11,
            get_rel.as_bytes(),
        )?;
        assert_eq!(inspected.spec.name, "get_release");
        assert_eq!(inspected.new_objects, vec![(55, Interface::WlCallback)]);

        // Trailing bytes rejected.
        let mut bad_commit = ArgWriter::new();
        bad_commit.write_u32(0);
        assert!(matches!(
            inspect_message(
                Interface::WlSurface,
                Direction::Request,
                6,
                bad_commit.as_bytes()
            ),
            Err(SchemaError::Wire(_))
        ));

        // Null non-nullable object rejected.
        let mut bad_sub = ArgWriter::new();
        bad_sub.write_u32(77);
        bad_sub.write_u32(0);
        bad_sub.write_u32(5);
        assert!(matches!(
            inspect_message(
                Interface::WlSubcompositor,
                Direction::Request,
                1,
                bad_sub.as_bytes()
            ),
            Err(SchemaError::NullObject {
                message: "get_subsurface"
            })
        ));

        // Nullable object allowed in wl_surface.attach.
        let mut null_attach = ArgWriter::new();
        null_attach.write_u32(0);
        null_attach.write_i32(0);
        null_attach.write_i32(0);
        let inspected = inspect_message(
            Interface::WlSurface,
            Direction::Request,
            1,
            null_attach.as_bytes(),
        )?;
        assert_eq!(inspected.object_refs, Vec::new());

        // Unknown opcode rejected.
        assert!(matches!(
            inspect_message(Interface::WlDisplay, Direction::Request, 99, &[]),
            Err(SchemaError::UnknownOpcode {
                interface: Interface::WlDisplay,
                direction: Direction::Request,
                opcode: 99
            })
        ));
        Ok(())
    }

    #[test]
    fn inspect_xdg_output_manager_and_output() -> Result<(), Box<dyn Error>> {
        assert_eq!(
            allowed_global("zxdg_output_manager_v1"),
            Some((Interface::ZxdgOutputManagerV1, 3))
        );
        assert_eq!(allowed_global("zxdg_output_v1"), None);
        assert_eq!(Interface::ZxdgOutputV1.name(), "zxdg_output_v1");

        // zxdg_output_manager_v1: destroy (0) and get_xdg_output (1), no events.
        let destroy_mgr = inspect_message(Interface::ZxdgOutputManagerV1, Direction::Request, 0, &[])?;
        assert!(destroy_mgr.is_destructor);
        assert_eq!(destroy_mgr.expected_fds, 0);
        assert!(spec(Interface::ZxdgOutputManagerV1, Direction::Event, 0).is_none());

        let mut get_out = ArgWriter::new();
        get_out.write_u32(15);
        get_out.write_u32(9);
        let inspected = inspect_message(
            Interface::ZxdgOutputManagerV1,
            Direction::Request,
            1,
            get_out.as_bytes(),
        )?;
        assert_eq!(inspected.spec.name, "get_xdg_output");
        assert!(!inspected.is_destructor);
        assert_eq!(inspected.expected_fds, 0);
        assert_eq!(inspected.new_objects, vec![(15, Interface::ZxdgOutputV1)]);
        assert_eq!(inspected.object_refs, vec![(9, Some(Interface::WlOutput))]);

        // zxdg_output_v1: destroy (0) request.
        let destroy_out = inspect_message(Interface::ZxdgOutputV1, Direction::Request, 0, &[])?;
        assert!(destroy_out.is_destructor);

        // zxdg_output_v1 events: logical_position (0), logical_size (1), done (2), name (3), description (4).
        let mut pos = ArgWriter::new();
        pos.write_i32(1920);
        pos.write_i32(0);
        let ev0 = inspect_message(Interface::ZxdgOutputV1, Direction::Event, 0, pos.as_bytes())?;
        assert_eq!(ev0.spec.name, "logical_position");

        let mut size = ArgWriter::new();
        size.write_i32(2560);
        size.write_i32(1440);
        let ev1 = inspect_message(Interface::ZxdgOutputV1, Direction::Event, 1, size.as_bytes())?;
        assert_eq!(ev1.spec.name, "logical_size");

        let ev2 = inspect_message(Interface::ZxdgOutputV1, Direction::Event, 2, &[])?;
        assert_eq!(ev2.spec.name, "done");

        let mut name = ArgWriter::new();
        name.write_string("DP-1")?;
        let ev3 = inspect_message(Interface::ZxdgOutputV1, Direction::Event, 3, name.as_bytes())?;
        assert_eq!(ev3.spec.name, "name");

        let mut desc = ArgWriter::new();
        desc.write_string("LG Electronics 27GN950")?;
        let ev4 = inspect_message(Interface::ZxdgOutputV1, Direction::Event, 4, desc.as_bytes())?;
        assert_eq!(ev4.spec.name, "description");

        assert!(spec(Interface::ZxdgOutputV1, Direction::Event, 5).is_none());
        Ok(())
    }
}
