// SPDX-License-Identifier: MIT

//! Host-side Wayland translating proxy and policy/approval broker for `isolated-vm`.

#![forbid(unsafe_code)]

pub mod broker;
pub mod proxy;
pub mod sanitize;
pub mod secctx;
pub mod seqpacket;
