use serde_json::{json, Value};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(2);

pub struct Qmp {
    writer: UnixStream,
    reader: BufReader<UnixStream>,
    broken: bool,
}

impl Qmp {
    pub fn connect(path: &str) -> io::Result<Self> {
        let stream = UnixStream::connect(path)?;
        stream.set_read_timeout(Some(TIMEOUT))?;
        stream.set_write_timeout(Some(TIMEOUT))?;
        let mut qmp = Qmp {
            reader: BufReader::new(stream.try_clone()?),
            writer: stream,
            broken: false,
        };
        qmp.read_value()?;
        qmp.execute("qmp_capabilities", json!({}))?;
        Ok(qmp)
    }

    pub fn execute(&mut self, command: &str, arguments: Value) -> io::Result<Value> {
        self.synchronized()?;
        self.send(command, arguments)?;
        self.returned(command)
    }

    pub fn quit(&mut self) -> io::Result<()> {
        self.synchronized()?;
        self.send("quit", json!({}))?;
        match self.returned("quit") {
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::UnexpectedEof
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::BrokenPipe
                ) =>
            {
                Ok(())
            }
            returned => returned.map(drop),
        }
    }

    fn synchronized(&self) -> io::Result<()> {
        if self.broken {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "QMP connection is out of sync after an earlier I/O error",
            ));
        }
        Ok(())
    }

    fn send(&mut self, command: &str, arguments: Value) -> io::Result<()> {
        let request = json!({ "execute": command, "arguments": arguments });
        let sent = writeln!(self.writer, "{request}");
        self.broken |= sent.is_err();
        sent
    }

    fn returned(&mut self, command: &str) -> io::Result<Value> {
        loop {
            let mut reply = self.read_value()?;
            if let Some(value) = reply.get_mut("return") {
                return Ok(value.take());
            }
            if let Some(error) = reply.get("error") {
                return Err(io::Error::other(format!("{command}: {error}")));
            }
        }
    }

    fn read_value(&mut self) -> io::Result<Value> {
        let read = Self::next_value(&mut self.reader);
        self.broken |= read.is_err();
        read
    }

    fn next_value(reader: &mut BufReader<UnixStream>) -> io::Result<Value> {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
        }
        serde_json::from_str(&line).map_err(io::Error::other)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Lines;
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::mpsc;
    use std::thread;

    type Requests = Lines<BufReader<UnixStream>>;

    fn next(requests: &mut Requests) -> Value {
        serde_json::from_str(&requests.next().unwrap().unwrap()).unwrap()
    }

    struct Monitor {
        path: PathBuf,
        serving: thread::JoinHandle<()>,
    }

    impl Monitor {
        fn serving(
            after_capabilities: impl FnOnce(UnixStream, Requests) + Send + 'static,
        ) -> Monitor {
            static MONITORS: AtomicU32 = AtomicU32::new(0);
            let path = std::env::temp_dir().join(format!(
                "qmp-test-{}-{}.sock",
                std::process::id(),
                MONITORS.fetch_add(1, Ordering::Relaxed)
            ));
            if let Err(error) = fs::remove_file(&path) {
                assert_eq!(error.kind(), io::ErrorKind::NotFound);
            }
            let listener = UnixListener::bind(&path).unwrap();
            let serving = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut requests = BufReader::new(stream.try_clone().unwrap()).lines();
                writeln!(stream, "{}", json!({ "QMP": {} })).unwrap();
                assert_eq!(next(&mut requests)["execute"], "qmp_capabilities");
                writeln!(stream, "{}", json!({ "return": {} })).unwrap();
                after_capabilities(stream, requests);
            });
            Monitor { path, serving }
        }

        fn answering_quit_with(answer: Option<Value>) -> Monitor {
            Monitor::serving(move |mut stream, mut requests| {
                assert_eq!(next(&mut requests)["execute"], "quit");
                if let Some(answer) = answer {
                    writeln!(stream, "{answer}").unwrap();
                }
            })
        }

        fn connect(&self) -> io::Result<Qmp> {
            Qmp::connect(self.path.to_str().unwrap())
        }

        fn finish(self) {
            self.serving.join().unwrap();
            fs::remove_file(&self.path).unwrap();
        }

        fn quit(self) -> io::Result<()> {
            let quit = self.connect().and_then(|mut qmp| qmp.quit());
            self.finish();
            quit
        }
    }

    #[test]
    fn a_qemu_that_closes_the_monitor_on_quit_has_quit() {
        Monitor::answering_quit_with(None).quit().unwrap();
    }

    #[test]
    fn a_qemu_that_confirms_quit_has_quit() {
        Monitor::answering_quit_with(Some(json!({ "return": {} })))
            .quit()
            .unwrap();
    }

    #[test]
    fn a_qemu_that_refuses_quit_has_not_quit() {
        let refused = Monitor::answering_quit_with(Some(json!({ "error": { "desc": "busy" } })))
            .quit()
            .unwrap_err();
        assert_eq!(refused.to_string(), r#"quit: {"desc":"busy"}"#);
    }

    #[test]
    fn a_late_reply_to_a_timed_out_command_is_not_taken_for_quit() {
        let (timed_out, stale_requested) = mpsc::channel();
        let (stale_written, stale_awaited) = mpsc::channel();
        let monitor = Monitor::serving(move |mut stream, mut requests| {
            assert_eq!(next(&mut requests)["execute"], "query-status");
            stale_requested.recv().unwrap();
            writeln!(stream, "{}", json!({ "return": { "running": true } })).unwrap();
            stale_written.send(()).unwrap();
            match requests.next() {
                None => {}
                Some(Err(closed)) => assert_eq!(closed.kind(), io::ErrorKind::ConnectionReset),
                Some(Ok(request)) => panic!("unexpected request after the timeout: {request}"),
            }
        });
        let mut qmp = monitor.connect().unwrap();
        qmp.writer
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();

        let status = qmp.execute("query-status", json!({})).unwrap_err();
        assert!(matches!(
            status.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        ));
        timed_out.send(()).unwrap();
        stale_awaited.recv().unwrap();

        let quit = qmp.quit().unwrap_err();
        assert_eq!(quit.kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(
            quit.to_string(),
            "QMP connection is out of sync after an earlier I/O error"
        );
        drop(qmp);
        monitor.finish();
    }
}
