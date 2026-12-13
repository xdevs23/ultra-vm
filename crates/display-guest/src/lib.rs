// SPDX-License-Identifier: MIT

//! Guest Wayland display proxy, `/dev/ftlproxy-display` exporter, and rootless
//! Xwayland window manager for `isolated-vm`.

pub mod bridge;
pub mod ioctl;
pub mod xwayland;
pub mod xwm;
