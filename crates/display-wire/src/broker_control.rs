// SPDX-License-Identifier: MIT

//! JSON-line control protocol between the host display proxy and the approval broker.

use std::error::Error;
use std::fmt;
use std::io;
use std::os::fd::BorrowedFd;

use rustix::io::Errno;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::ReadStatus;

/// Maximum length of a single JSON line (including its terminating newline),
/// matching `hostdo::approval_socket`.
pub const MAX_LINE_LEN: usize = 64 * 1024;

/// Messages sent from the host display proxy to the broker.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum HostToBroker {
    /// Ask the user whether a VM window should be allowed to appear on the host display.
    RequestApproval {
        /// Wayland `xdg_toplevel.set_app_id` identifier, if provided.
        app_id: String,
        /// Wayland `xdg_toplevel.set_title` window title, if provided.
        title: String,
    },
}

/// Messages sent from the broker to the host display proxy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", from = "BrokerToHostWire")]
pub enum BrokerToHost {
    /// Result of an interactive approval prompt.
    ApprovalResult {
        /// Whether the user approved displaying the VM's windows.
        approved: bool,
    },
    /// Toggle whether active VM windows are hidden from the host display.
    SetVisibility {
        /// When `true`, hide VM windows; when `false`, show them again.
        hidden: bool,
    },
    /// Ask the host display proxy to shut down cleanly.
    Shutdown,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum BrokerToHostWire {
    ApprovalResult { approved: bool },
    SetVisibility { hidden: bool },
    // Empty struct variant ensures serde enforces `deny_unknown_fields` on `shutdown`.
    Shutdown {},
}

impl From<BrokerToHostWire> for BrokerToHost {
    fn from(wire: BrokerToHostWire) -> Self {
        match wire {
            BrokerToHostWire::ApprovalResult { approved } => Self::ApprovalResult { approved },
            BrokerToHostWire::SetVisibility { hidden } => Self::SetVisibility { hidden },
            BrokerToHostWire::Shutdown {} => Self::Shutdown,
        }
    }
}

/// Errors produced while encoding, reading, or decoding JSON-line broker messages.
#[derive(Debug)]
pub enum BrokerControlError {
    /// Serializing a message to JSON failed.
    Encode(serde_json::Error),
    /// Deserializing a JSON line failed.
    Decode(serde_json::Error),
    /// Reading from the control socket failed.
    Io(io::Error),
    /// A line exceeded the configured byte limit.
    LineTooLong {
        /// Maximum permitted line length in bytes.
        limit: usize,
    },
    /// The peer closed the connection in the middle of an unterminated line.
    UnexpectedEof,
}

impl fmt::Display for BrokerControlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Encode(_) => f.write_str("failed to encode broker control message"),
            Self::Decode(_) => f.write_str("failed to decode broker control message"),
            Self::Io(_) => f.write_str("broker control socket I/O error"),
            Self::LineTooLong { limit } => {
                write!(f, "broker control line exceeded {limit} byte limit")
            }
            Self::UnexpectedEof => {
                f.write_str("broker control peer closed connection with unterminated line")
            }
        }
    }
}

impl Error for BrokerControlError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Encode(err) | Self::Decode(err) => Some(err),
            Self::Io(err) => Some(err),
            Self::LineTooLong { .. } | Self::UnexpectedEof => None,
        }
    }
}

/// Encodes `message` as a single newline-terminated JSON line.
///
/// # Errors
///
/// Fails if JSON serialization fails or the resulting line exceeds [`MAX_LINE_LEN`].
pub fn encode_line<T: Serialize>(message: &T) -> Result<Vec<u8>, BrokerControlError> {
    let mut bytes = serde_json::to_vec(message).map_err(BrokerControlError::Encode)?;
    if bytes.len() >= MAX_LINE_LEN {
        return Err(BrokerControlError::LineTooLong {
            limit: MAX_LINE_LEN,
        });
    }
    bytes.push(b'\n');
    Ok(bytes)
}

/// Decodes a single JSON line (with or without a trailing `\n`).
///
/// # Errors
///
/// Fails if `line` exceeds [`MAX_LINE_LEN`] or is not valid JSON for `T`.
pub fn decode_line<T: DeserializeOwned>(line: &[u8]) -> Result<T, BrokerControlError> {
    if line.len() > MAX_LINE_LEN {
        return Err(BrokerControlError::LineTooLong {
            limit: MAX_LINE_LEN,
        });
    }
    let trimmed = line.strip_suffix(b"\n").unwrap_or(line);
    serde_json::from_slice(trimmed).map_err(BrokerControlError::Decode)
}

/// Incremental, bounded, non-blocking JSON-line reader.
#[derive(Debug)]
pub struct LineReader {
    buf: Vec<u8>,
    limit: usize,
    eof: bool,
}

impl LineReader {
    /// Creates a new reader with the default [`MAX_LINE_LEN`] (64 KiB) line limit.
    #[must_use]
    pub fn new() -> Self {
        Self::with_limit(MAX_LINE_LEN)
    }

    /// Creates a new reader with a custom maximum line length (including `\n`).
    #[must_use]
    pub fn with_limit(limit: usize) -> Self {
        Self {
            buf: Vec::new(),
            limit,
            eof: false,
        }
    }

    /// Returns whether the peer has closed its write half.
    #[must_use]
    pub const fn is_eof(&self) -> bool {
        self.eof
    }

    /// Appends raw bytes into the internal buffer and checks the line limit.
    ///
    /// # Errors
    ///
    /// Returns [`BrokerControlError::LineTooLong`] if the next line exceeds the limit.
    pub fn push_bytes(&mut self, bytes: &[u8]) -> Result<(), BrokerControlError> {
        self.buf.extend_from_slice(bytes);
        self.check_limit()
    }

    /// Reads available bytes from a non-blocking `fd` into the internal buffer.
    ///
    /// Stops once at least one complete line is buffered, the descriptor would block,
    /// or EOF is reached.
    ///
    /// # Errors
    ///
    /// Returns an I/O error or [`BrokerControlError::LineTooLong`].
    pub fn read_from(&mut self, fd: BorrowedFd<'_>) -> Result<ReadStatus, BrokerControlError> {
        let mut total_read = 0usize;
        let mut scratch = [0u8; 4096];

        loop {
            self.check_limit()?;
            if self.buf.contains(&b'\n') {
                return Ok(if total_read > 0 {
                    ReadStatus::Progress(total_read)
                } else {
                    ReadStatus::WouldBlock
                });
            }

            match rustix::io::read(fd, &mut scratch) {
                Ok(0) => {
                    self.eof = true;
                    return Ok(if total_read > 0 {
                        ReadStatus::Progress(total_read)
                    } else {
                        ReadStatus::Eof
                    });
                }
                Ok(n) => {
                    self.buf.extend_from_slice(&scratch[..n]);
                    total_read = total_read.saturating_add(n);
                    self.check_limit()?;
                }
                Err(Errno::INTR) => {}
                Err(err) if err == Errno::AGAIN || err == Errno::WOULDBLOCK => {
                    return Ok(if total_read > 0 {
                        ReadStatus::Progress(total_read)
                    } else {
                        ReadStatus::WouldBlock
                    });
                }
                Err(err) => return Err(BrokerControlError::Io(err.into())),
            }
        }
    }

    /// Removes and returns the next complete newline-delimited line (without the `\n`).
    ///
    /// # Errors
    ///
    /// Returns [`BrokerControlError::LineTooLong`] if the line exceeds the limit, or
    /// [`BrokerControlError::UnexpectedEof`] if EOF was reached with partial bytes buffered.
    pub fn next_line(&mut self) -> Result<Option<Vec<u8>>, BrokerControlError> {
        self.check_limit()?;
        if let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
            let mut line = self.buf.split_off(pos + 1);
            std::mem::swap(&mut self.buf, &mut line);
            // `line` now contains `..=pos`; strip the trailing newline.
            line.truncate(pos);
            return Ok(Some(line));
        }
        if self.eof && !self.buf.is_empty() {
            return Err(BrokerControlError::UnexpectedEof);
        }
        Ok(None)
    }

    /// Removes and decodes the next complete JSON message from the buffer.
    ///
    /// # Errors
    ///
    /// Fails on line-limit overflow, unexpected EOF, or JSON decoding failure.
    pub fn next_message<T: DeserializeOwned>(&mut self) -> Result<Option<T>, BrokerControlError> {
        match self.next_line()? {
            Some(line) => decode_line(&line).map(Some),
            None => Ok(None),
        }
    }

    fn check_limit(&self) -> Result<(), BrokerControlError> {
        match self.buf.iter().position(|&b| b == b'\n') {
            Some(pos) if pos + 1 > self.limit => {
                Err(BrokerControlError::LineTooLong { limit: self.limit })
            }
            None if self.buf.len() > self.limit => {
                Err(BrokerControlError::LineTooLong { limit: self.limit })
            }
            _ => Ok(()),
        }
    }
}

impl Default for LineReader {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::io::Write;
    use std::os::fd::AsFd;
    use std::os::unix::net::UnixStream;

    use super::{
        decode_line, encode_line, BrokerControlError, BrokerToHost, HostToBroker, LineReader,
        MAX_LINE_LEN,
    };
    use crate::ReadStatus;

    #[test]
    fn broker_messages_round_trip() -> Result<(), Box<dyn Error>> {
        let req = HostToBroker::RequestApproval {
            app_id: String::from("org.example.App"),
            title: String::from("Main Window"),
        };
        let encoded = encode_line(&req)?;
        assert!(encoded.ends_with(b"\n"));
        let decoded: HostToBroker = decode_line(&encoded)?;
        assert_eq!(decoded, req);

        let replies = [
            BrokerToHost::ApprovalResult { approved: true },
            BrokerToHost::ApprovalResult { approved: false },
            BrokerToHost::SetVisibility { hidden: true },
            BrokerToHost::SetVisibility { hidden: false },
            BrokerToHost::Shutdown,
        ];
        for reply in replies {
            let line = encode_line(&reply)?;
            let back: BrokerToHost = decode_line(&line)?;
            assert_eq!(back, reply);
        }

        let rogue: Result<BrokerToHost, _> =
            decode_line(br#"{"kind":"shutdown","unexpected":true}"#);
        assert!(matches!(rogue, Err(BrokerControlError::Decode(_))));
        Ok(())
    }

    #[test]
    fn line_reader_handles_partial_reads_would_block_and_eof() -> Result<(), Box<dyn Error>> {
        let (mut writer, reader_sock) = UnixStream::pair()?;
        reader_sock.set_nonblocking(true)?;

        let mut reader = LineReader::new();
        assert_eq!(reader.read_from(reader_sock.as_fd())?, ReadStatus::WouldBlock);
        assert_eq!(reader.next_message::<BrokerToHost>()?, None);

        let msg1 = encode_line(&BrokerToHost::ApprovalResult { approved: true })?;
        let msg2 = encode_line(&BrokerToHost::SetVisibility { hidden: true })?;

        let split = msg1.len() / 2;
        writer.write_all(&msg1[..split])?;
        assert!(matches!(
            reader.read_from(reader_sock.as_fd())?,
            ReadStatus::Progress(_)
        ));
        assert_eq!(reader.next_message::<BrokerToHost>()?, None);

        writer.write_all(&msg1[split..])?;
        writer.write_all(&msg2)?;
        assert!(matches!(
            reader.read_from(reader_sock.as_fd())?,
            ReadStatus::Progress(_)
        ));

        assert_eq!(
            reader.next_message::<BrokerToHost>()?,
            Some(BrokerToHost::ApprovalResult { approved: true })
        );
        assert_eq!(
            reader.next_message::<BrokerToHost>()?,
            Some(BrokerToHost::SetVisibility { hidden: true })
        );
        assert_eq!(reader.next_message::<BrokerToHost>()?, None);

        drop(writer);
        assert_eq!(reader.read_from(reader_sock.as_fd())?, ReadStatus::Eof);
        assert!(reader.is_eof());
        assert_eq!(reader.next_message::<BrokerToHost>()?, None);
        Ok(())
    }

    #[test]
    fn line_reader_rejects_oversized_line_and_unterminated_eof() -> Result<(), Box<dyn Error>> {
        let mut reader = LineReader::with_limit(16);
        let too_long = reader.push_bytes(&[b'a'; 17]);
        assert!(matches!(
            too_long,
            Err(BrokerControlError::LineTooLong { limit: 16 })
        ));

        let (mut writer, reader_sock) = UnixStream::pair()?;
        reader_sock.set_nonblocking(true)?;
        writer.write_all(b"{\"kind\":\"shutdown\"")?;
        drop(writer);

        let mut reader = LineReader::new();
        assert!(matches!(
            reader.read_from(reader_sock.as_fd())?,
            ReadStatus::Progress(_)
        ));
        assert_eq!(reader.read_from(reader_sock.as_fd())?, ReadStatus::Eof);
        assert!(matches!(
            reader.next_message::<BrokerToHost>(),
            Err(BrokerControlError::UnexpectedEof)
        ));

        let huge_req = HostToBroker::RequestApproval {
            app_id: "a".repeat(MAX_LINE_LEN),
            title: String::new(),
        };
        assert!(matches!(
            encode_line(&huge_req),
            Err(BrokerControlError::LineTooLong {
                limit: MAX_LINE_LEN
            })
        ));
        Ok(())
    }
}
