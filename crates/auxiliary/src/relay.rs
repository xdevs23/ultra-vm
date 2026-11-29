use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::thread;

pub fn relay(mut from: impl Read, mut to: impl Write) -> io::Result<()> {
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = match from.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        to.write_all(&buffer[..read])?;
        to.flush()?;
    }
}

pub fn splice(left: TcpStream, right: TcpStream) -> io::Result<()> {
    left.set_nodelay(true)?;
    right.set_nodelay(true)?;
    thread::scope(|directions| {
        directions.spawn(|| forward(&left, &right));
        forward(&right, &left);
    });
    Ok(())
}

fn forward(from: &TcpStream, to: &TcpStream) {
    let _ = relay(from, to);
    let _ = to.shutdown(Shutdown::Write);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    #[test]
    fn each_read_is_forwarded_before_the_next_arrives() {
        let (mut writer, reader) = UnixStream::pair().unwrap();
        let (sink, mut out) = UnixStream::pair().unwrap();
        std::thread::spawn(move || relay(reader, sink));
        writer.write_all(b"first").unwrap();
        let mut got = [0u8; 5];
        out.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"first");
    }

    fn connected() -> (TcpStream, TcpStream) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let near = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (far, _) = listener.accept().unwrap();
        (near, far)
    }

    #[test]
    fn a_spliced_socket_sends_without_nagle() {
        let ((left, mut sender), (right, mut receiver)) = (connected(), connected());
        let (left_seen, right_seen) = (left.try_clone().unwrap(), right.try_clone().unwrap());
        std::thread::spawn(move || splice(left, right));
        sender.write_all(b"x").unwrap();
        let mut got = [0u8; 1];
        receiver.read_exact(&mut got).unwrap();
        assert!(left_seen.nodelay().unwrap());
        assert!(right_seen.nodelay().unwrap());
    }

    #[test]
    fn one_direction_ends_while_the_other_still_carries() {
        let ((left, mut asker), (right, mut answerer)) = (connected(), connected());
        std::thread::spawn(move || splice(left, right));
        asker.write_all(b"question").unwrap();
        asker.shutdown(Shutdown::Write).unwrap();
        let mut asked = Vec::new();
        answerer.read_to_end(&mut asked).unwrap();
        assert_eq!(asked, b"question");

        answerer.write_all(b"answer").unwrap();
        answerer.shutdown(Shutdown::Write).unwrap();
        let mut answered = Vec::new();
        asker.read_to_end(&mut answered).unwrap();
        assert_eq!(answered, b"answer");
    }
}
