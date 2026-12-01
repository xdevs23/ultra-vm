pub mod clipboard;
pub mod guest;
mod mode_tracker;
pub mod modes;
pub mod outbox;
#[cfg(test)]
mod stalled_host;

use serde::{Deserialize, Serialize};
use serde_bytes::ByteBuf;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

pub const PORT: u32 = 1025;

pub const SOCKET_VARIABLE: &str = "ISOLATED_VM_SESSION_SOCKET";

pub const VERSION: u32 = 1;

pub const CLIPBOARD_LIMIT: usize = 64 << 20;

pub const CLIPBOARD_TIMEOUT: Duration = Duration::from_secs(5);

pub const STALL_LIMIT: Duration = Duration::from_secs(30);

pub const TO_GUEST_LIMIT: u64 = CLIPBOARD_LIMIT as u64 + vm_channel::frame::MAX_FRAME;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Size {
    pub rows: u16,
    pub cols: u16,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Hello {
    pub version: u32,
    pub token: ByteBuf,
    pub size: Size,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum ToGuest {
    Input(ByteBuf),
    Resize(Size),
    Redraw(Size),
    Clipboard { id: u64, exit: i32, stdout: ByteBuf },
}

#[derive(Debug, Serialize, Deserialize)]
pub enum ToHost {
    Refused(String),
    Output(ByteBuf),
    Clipboard { id: u64, argv: Vec<String> },
}

fn lock<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
