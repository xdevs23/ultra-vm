use rmp_serde::decode;
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::error::Error;
use std::fmt;
use std::io::{self, Read, Write};

pub const MAX_FRAME: u64 = 1 << 22;

#[derive(Debug)]
pub enum ReadError {
    Closed,
    TooLong { limit: u64 },
    Io(io::Error),
    Malformed(decode::Error),
}

impl ReadError {
    pub fn timed_out(&self) -> bool {
        matches!(
            self,
            Self::Io(error)
                if matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut)
        )
    }

    fn kind(&self) -> io::ErrorKind {
        match self {
            Self::Closed => io::ErrorKind::UnexpectedEof,
            Self::TooLong { .. } | Self::Malformed(_) => io::ErrorKind::InvalidData,
            Self::Io(error) => error.kind(),
        }
    }
}

impl fmt::Display for ReadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Closed => write!(formatter, "the other end closed the connection"),
            Self::TooLong { limit } => write!(formatter, "a frame is longer than {limit} bytes"),
            Self::Io(error) => write!(formatter, "reading a frame failed: {error}"),
            Self::Malformed(error) => write!(formatter, "a frame is malformed: {error}"),
        }
    }
}

impl Error for ReadError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Closed | Self::TooLong { .. } => None,
            Self::Io(error) => Some(error),
            Self::Malformed(error) => Some(error),
        }
    }
}

impl From<ReadError> for io::Error {
    fn from(error: ReadError) -> Self {
        io::Error::new(error.kind(), error)
    }
}

pub fn write_frame<W: Write, T: Serialize>(writer: &mut W, value: &T) -> io::Result<()> {
    let encoded = rmp_serde::to_vec(value).map_err(io::Error::other)?;
    writer.write_all(&encoded)?;
    writer.flush()
}

pub fn read_frame<R: Read, T: DeserializeOwned>(reader: &mut R) -> Result<T, ReadError> {
    read_frame_within(reader, MAX_FRAME)
}

pub fn read_frame_within<R: Read, T: DeserializeOwned>(
    reader: &mut R,
    limit: u64,
) -> Result<T, ReadError> {
    let mut limited = reader.take(limit);
    rmp_serde::from_read(&mut limited).map_err(|error| match error {
        decode::Error::InvalidMarkerRead(error) | decode::Error::InvalidDataRead(error) => {
            match (error.kind(), limited.limit()) {
                (io::ErrorKind::UnexpectedEof, 0) => ReadError::TooLong { limit },
                (io::ErrorKind::UnexpectedEof, unread) if unread == limit => ReadError::Closed,
                _ => ReadError::Io(error),
            }
        }
        malformed => ReadError::Malformed(malformed),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    type Sample = (u32, String);

    struct Silent;

    impl Read for Silent {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::ErrorKind::WouldBlock.into())
        }
    }

    fn encoded(value: &Sample) -> Vec<u8> {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, value).unwrap();
        bytes
    }

    fn read(bytes: &[u8]) -> Result<Sample, ReadError> {
        read_frame(&mut &bytes[..])
    }

    fn not_a_sample() -> Vec<u8> {
        rmp_serde::to_vec("text").unwrap()
    }

    #[test]
    fn a_frame_comes_back_as_it_was_written() {
        let sent = (7, "seven".to_owned());
        assert_eq!(read(&encoded(&sent)).unwrap(), sent);
    }

    #[test]
    fn frames_written_one_after_another_are_read_one_at_a_time() {
        let (first, second) = ((1, "one".to_owned()), (2, "two".to_owned()));
        let bytes = [encoded(&first), encoded(&second)].concat();
        let mut stream = &bytes[..];
        assert_eq!(read_frame::<_, Sample>(&mut stream).unwrap(), first);
        assert_eq!(read_frame::<_, Sample>(&mut stream).unwrap(), second);
        assert!(matches!(
            read_frame::<_, Sample>(&mut stream),
            Err(ReadError::Closed)
        ));
    }

    #[test]
    fn an_end_inside_a_frame_is_not_a_closed_connection() {
        let bytes = encoded(&(7, "seven".to_owned()));
        let cut = read(&bytes[..bytes.len() - 1]).unwrap_err();
        assert!(
            matches!(&cut, ReadError::Io(error) if error.kind() == io::ErrorKind::UnexpectedEof)
        );
    }

    #[test]
    fn bytes_of_another_shape_are_malformed() {
        assert!(matches!(
            read(&not_a_sample()),
            Err(ReadError::Malformed(_))
        ));
    }

    #[test]
    fn a_frame_past_the_limit_is_too_long() {
        let bytes = encoded(&(7, "seven".repeat(100)));
        let limit = bytes.len() as u64 - 1;
        let read = read_frame_within::<_, Sample>(&mut &bytes[..], limit);
        assert!(matches!(read, Err(ReadError::TooLong { limit: reported }) if reported == limit));
    }

    #[test]
    fn a_silent_peer_is_a_timeout_and_nothing_else_is() {
        let silent = read_frame::<_, Sample>(&mut Silent).unwrap_err();
        assert!(silent.timed_out());
        assert!(!ReadError::Closed.timed_out());
        assert!(!read(&not_a_sample()).unwrap_err().timed_out());
    }

    #[test]
    fn the_kind_survives_the_conversion_to_an_io_error() {
        let kind = |error: ReadError| io::Error::from(error).kind();
        assert_eq!(
            kind(read_frame::<_, Sample>(&mut Silent).unwrap_err()),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(kind(ReadError::Closed), io::ErrorKind::UnexpectedEof);
        assert_eq!(
            kind(read(&not_a_sample()).unwrap_err()),
            io::ErrorKind::InvalidData
        );
    }
}
