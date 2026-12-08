use serde::{Deserialize, Serialize};
use serde_bytes::ByteBuf;

pub const VERSION: u32 = 5;

#[derive(Debug, Serialize, Deserialize)]
pub struct Request {
    pub version: u32,
    pub description: String,
    pub reason: String,
    pub argv: Vec<ByteBuf>,
    pub cwd: ByteBuf,
    pub term: Option<ByteBuf>,
    pub pty: bool,
    pub rows: u16,
    pub cols: u16,
    pub detach: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum GuestFrame {
    Stdin(ByteBuf),
    StdinEof,
    Signal(i32),
    Winsize { rows: u16, cols: u16 },
}

#[derive(Debug, Serialize, Deserialize)]
pub enum HostFrame {
    Denied { reason: Option<String> },
    Failed(String),
    Status(String),
    Started,
    Stdout(ByteBuf),
    Stderr(ByteBuf),
    InputCredit(usize),
    Exit(i32),
}
