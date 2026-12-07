use crate::processes::{JobSummary, Resident};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::io;
use std::time::Duration;

const LONGEST_LINE: usize = 1 << 20;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Hello {
    pub vm_id: String,
    pub service_version: u32,
    pub protocol_version: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PeerOp {
    Inspect,
    Reclaim,
    StopJob,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum PeerResult {
    Inspected {
        largest_job: Option<JobSummary>,
        vm_resident: i64,
    },
    Reclaimed {
        started: bool,
    },
    Stopped {
        stopped: Vec<Resident>,
        total_resident: u64,
    },
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Message {
    Hello(Hello),
    Request {
        id: u64,
        op: PeerOp,
        within: Duration,
    },
    Response {
        id: u64,
        result: PeerResult,
    },
}

pub fn encode(message: &Message) -> io::Result<Vec<u8>> {
    let mut line = serde_json::to_vec(message).map_err(io::Error::other)?;
    line.push(b'\n');
    Ok(line)
}

#[derive(Debug)]
pub enum LineError {
    TooLong,
    Malformed(serde_json::Error),
}

impl fmt::Display for LineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LineError::TooLong => write!(f, "a line is longer than {LONGEST_LINE} bytes"),
            LineError::Malformed(error) => write!(f, "a line is no peer message: {error}"),
        }
    }
}

impl std::error::Error for LineError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            LineError::TooLong => None,
            LineError::Malformed(error) => Some(error),
        }
    }
}

#[derive(Default)]
pub struct Lines {
    partial: Vec<u8>,
}

impl Lines {
    pub fn take(&mut self, received: &[u8]) -> Result<Vec<Message>, LineError> {
        self.partial.extend_from_slice(received);
        let Some(end) = self.partial.iter().rposition(|&byte| byte == b'\n') else {
            if self.partial.len() > LONGEST_LINE {
                return Err(LineError::TooLong);
            }
            return Ok(Vec::new());
        };
        let rest = self.partial.split_off(end + 1);
        let complete = std::mem::replace(&mut self.partial, rest);
        complete
            .split(|&byte| byte == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| serde_json::from_slice(line).map_err(LineError::Malformed))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn messages() -> Vec<Message> {
        vec![
            Message::Hello(Hello {
                vm_id: "0123abcd".into(),
                service_version: 2,
                protocol_version: 1,
            }),
            Message::Request {
                id: 7,
                op: PeerOp::StopJob,
                within: Duration::from_millis(2500),
            },
            Message::Response {
                id: 7,
                result: PeerResult::Stopped {
                    stopped: vec![Resident {
                        pid: 42,
                        binary: None,
                        name: Some("cc".into()),
                        resident: 1 << 30,
                    }],
                    total_resident: 1 << 30,
                },
            },
            Message::Response {
                id: 8,
                result: PeerResult::Error("the guest is unreachable".into()),
            },
        ]
    }

    #[test]
    fn messages_cross_a_byte_stream_cut_anywhere() {
        let sent = messages();
        let bytes: Vec<u8> = sent
            .iter()
            .flat_map(|message| encode(message).unwrap())
            .collect();
        for cut in 0..bytes.len() {
            let mut lines = Lines::default();
            let mut received = lines.take(&bytes[..cut]).unwrap();
            received.extend(lines.take(&bytes[cut..]).unwrap());
            assert_eq!(received, sent, "cut at {cut}");
        }
    }

    #[test]
    fn a_line_without_an_end_beyond_the_limit_is_refused() {
        let mut lines = Lines::default();
        assert!(matches!(
            lines.take(&vec![b'x'; LONGEST_LINE + 1]),
            Err(LineError::TooLong)
        ));
    }

    #[test]
    fn a_line_that_is_no_message_is_refused() {
        let mut lines = Lines::default();
        assert!(matches!(
            lines.take(b"{\"bye\":1}\n"),
            Err(LineError::Malformed(_))
        ));
    }
}
