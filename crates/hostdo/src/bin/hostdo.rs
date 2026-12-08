use clap::Parser;
use hostdo::proto::{self, GuestFrame, HostFrame, Request};
use hostdo::tty::{self, RawMode};
use nix::libc;
use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
use nix::sys::signal::{self, SaFlags, SigAction, SigHandler, SigSet, Signal};
use nix::unistd::pipe;
use serde_bytes::ByteBuf;
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};
use vm_channel::{frame, vsock};

static SIGNAL_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

const FORWARDED: [Signal; 5] = [
    Signal::SIGINT,
    Signal::SIGTERM,
    Signal::SIGQUIT,
    Signal::SIGHUP,
    Signal::SIGWINCH,
];

extern "C" fn note_signal(number: i32) {
    let fd = SIGNAL_WRITE_FD.load(Ordering::Relaxed);
    if fd >= 0 {
        let byte = [number as u8];
        // SAFETY: write is async-signal-safe and the descriptor stays open for
        // the life of the process.
        unsafe { libc::write(fd, byte.as_ptr().cast(), 1) };
    }
}

fn fail(message: &str, code: i32) -> ! {
    eprintln!("hostdo: {message}");
    std::process::exit(code)
}

#[derive(Debug, Parser)]
#[command(name = "hostdo")]
struct Arguments {
    #[arg(long, value_parser = stated)]
    description: String,

    #[arg(long, value_parser = stated)]
    reason: String,

    #[arg(short = 'd')]
    detach: bool,

    #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
    command: Vec<OsString>,
}

fn stated(text: &str) -> Result<String, String> {
    if text.trim().is_empty() {
        return Err("must say something".into());
    }
    Ok(text.to_owned())
}

fn main() {
    let Arguments {
        description,
        reason,
        detach,
        command,
    } = Arguments::parse();
    let argv: Vec<ByteBuf> = command
        .iter()
        .map(|arg| ByteBuf::from(arg.as_bytes().to_vec()))
        .collect();

    let limit = nix::unistd::sysconf(nix::unistd::SysconfVar::ARG_MAX)
        .ok()
        .flatten()
        .unwrap_or(128 * 1024) as usize;
    let total: usize = argv.iter().map(|arg| arg.len() + 1).sum();
    if total > limit {
        fail("the command is longer than the host argument limit", 2);
    }

    let port = match hostdo::broker_port() {
        Some(port) => port,
        None => fail("no host is reachable from here", 1),
    };

    let stdin = io::stdin();
    let interactive = tty::is_terminal(stdin.as_fd());
    let (rows, cols) = tty::window_size(stdin.as_fd()).unwrap_or((24, 80));

    let request = Request {
        version: proto::VERSION,
        description,
        reason,
        argv,
        cwd: ByteBuf::from(
            std::env::current_dir()
                .map(|path| path.as_os_str().as_bytes().to_vec())
                .unwrap_or_default(),
        ),
        term: std::env::var_os("TERM").map(|term| ByteBuf::from(term.as_bytes().to_vec())),
        pty: interactive && !detach,
        rows,
        cols,
        detach,
    };

    let mut socket = match vsock::Stream::connect(vsock::CID_HOST, port) {
        Ok(socket) => socket,
        Err(error) => fail(&format!("the host is not answering: {error}"), 1),
    };
    if let Err(error) = frame::write_frame(&mut socket, &request) {
        fail(&format!("the request could not be sent: {error}"), 1);
    }
    let asked_at = Instant::now();

    if detach {
        eprintln!("hostdo: waiting for approval to start this on the host and leave it running.");
    } else {
        eprintln!("hostdo: waiting for approval on the host.");
    }

    let ended = watch_signals().and_then(|signals| {
        run(
            &mut socket,
            &stdin,
            &signals,
            interactive && !detach,
            asked_at,
        )
    });
    match ended {
        Ok(code) => std::process::exit(code),
        Err(error) => fail(&format!("the connection to the host failed: {error}"), 1),
    }
}

fn waited(since: Instant) -> String {
    let elapsed = since.elapsed();
    if elapsed < Duration::from_secs(60) {
        return format!("{:.1}s", elapsed.as_secs_f64());
    }
    format!("{}m {:02}s", elapsed.as_secs() / 60, elapsed.as_secs() % 60)
}

fn watch_signals() -> io::Result<OwnedFd> {
    let (signal_read, signal_write) = pipe()?;
    SIGNAL_WRITE_FD.store(signal_write.as_raw_fd(), Ordering::Relaxed);
    std::mem::forget(signal_write);
    install_handlers();
    Ok(signal_read)
}

fn run<S: Read + Write + AsFd>(
    socket: &mut S,
    input: &impl AsFd,
    signals: &impl AsFd,
    interactive: bool,
    asked_at: Instant,
) -> io::Result<i32> {
    let mut _terminal: Option<RawMode> = None;

    let mut stdin_open = true;
    let mut started = false;
    let mut input_credit = 0usize;
    let mut buffer = [0u8; 16 * 1024];

    loop {
        let mut sources: Vec<Source> = vec![Source::Socket, Source::Signal];
        if stdin_open && started && input_credit > 0 {
            sources.push(Source::Stdin);
        }
        let ready: Vec<PollFlags> = {
            let mut fds: Vec<PollFd> = sources
                .iter()
                .map(|source| match source {
                    Source::Socket => socket.as_fd(),
                    Source::Signal => signals.as_fd(),
                    Source::Stdin => input.as_fd(),
                })
                .map(|fd| PollFd::new(fd, PollFlags::POLLIN))
                .collect();
            match poll(&mut fds, PollTimeout::NONE) {
                Ok(_) | Err(nix::errno::Errno::EINTR) => {}
                Err(error) => return Err(error.into()),
            }
            fds.iter()
                .map(|fd| fd.revents().unwrap_or(PollFlags::empty()))
                .collect()
        };

        for (index, source) in sources.iter().enumerate() {
            let events = ready[index];
            if events.is_empty() {
                continue;
            }
            match source {
                Source::Socket => {
                    if events.contains(PollFlags::POLLIN) {
                        match frame::read_frame::<_, HostFrame>(socket)? {
                            HostFrame::Started => {
                                eprintln!(
                                    "hostdo: the user approved this request after {}.",
                                    waited(asked_at)
                                );
                                started = true;
                                if interactive {
                                    _terminal = Some(RawMode::enable(input.as_fd())?);
                                }
                            }
                            HostFrame::Denied { reason } => {
                                eprintln!(
                                    "hostdo: the user denied this request after {}.",
                                    waited(asked_at)
                                );
                                if let Some(reason) = reason {
                                    eprintln!("hostdo: reason: {reason}");
                                }
                                return Ok(1);
                            }
                            HostFrame::Failed(reason) => {
                                eprintln!("hostdo: {reason}");
                                return Ok(1);
                            }
                            HostFrame::Status(message) => {
                                if !started {
                                    eprintln!("hostdo: {}", hostdo::approval::plain(&message));
                                }
                            }
                            HostFrame::Stdout(data) => write_out(libc::STDOUT_FILENO, &data)?,
                            HostFrame::Stderr(data) => write_out(libc::STDERR_FILENO, &data)?,
                            HostFrame::InputCredit(bytes) => {
                                input_credit = input_credit.saturating_add(bytes);
                            }
                            HostFrame::Exit(code) => return Ok(code),
                        }
                    } else {
                        return Err(io::Error::new(
                            io::ErrorKind::ConnectionReset,
                            "the host closed the connection",
                        ));
                    }
                }
                Source::Signal => {
                    let mut numbers = [0u8; 64];
                    let read = nix::unistd::read(signals.as_fd(), &mut numbers)?;
                    for number in &numbers[..read] {
                        let number = i32::from(*number);
                        if !started && number != libc::SIGWINCH {
                            return Ok(128 + number);
                        }
                        forward_signal(socket, input, number)?;
                    }
                }
                Source::Stdin => {
                    let wanted = input_credit.min(buffer.len());
                    let read = nix::unistd::read(input.as_fd(), &mut buffer[..wanted])?;
                    input_credit -= read;
                    if read == 0 {
                        stdin_open = false;
                        frame::write_frame(socket, &GuestFrame::StdinEof)?;
                    } else {
                        frame::write_frame(
                            socket,
                            &GuestFrame::Stdin(ByteBuf::from(buffer[..read].to_vec())),
                        )?;
                    }
                }
            }
        }
    }
}

enum Source {
    Socket,
    Signal,
    Stdin,
}

fn write_out(fd: i32, mut data: &[u8]) -> io::Result<()> {
    // SAFETY: the descriptor is one of this process's own standard streams.
    let fd = unsafe { BorrowedFd::borrow_raw(fd) };
    while !data.is_empty() {
        match nix::unistd::write(fd, data) {
            Ok(0) => return Ok(()),
            Ok(written) => data = &data[written..],
            Err(nix::errno::Errno::EINTR) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn forward_signal(socket: &mut impl Write, input: &impl AsFd, number: i32) -> io::Result<()> {
    if number == libc::SIGWINCH {
        let (rows, cols) = tty::window_size(input.as_fd()).unwrap_or((24, 80));
        return frame::write_frame(socket, &GuestFrame::Winsize { rows, cols });
    }
    frame::write_frame(socket, &GuestFrame::Signal(number))
}

fn install_handlers() {
    let action = SigAction::new(
        SigHandler::Handler(note_signal),
        SaFlags::SA_RESTART,
        SigSet::empty(),
    );
    for number in FORWARDED {
        // SAFETY: the handler only writes one byte to a pipe this process owns.
        unsafe {
            let _ = signal::sigaction(number, &action);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;
    use std::thread;

    #[test]
    fn a_signal_is_forwarded_while_input_waits_for_credit() {
        let (mut broker, mut guest) = UnixStream::pair().expect("a socket pair");
        let (input, typed) = pipe().expect("a pipe for input");
        let (signals, caught) = pipe().expect("a pipe for signals");
        let credit = 16;
        nix::unistd::write(&typed, &[0x5a; 64]).expect("more input than credit");
        let client =
            thread::spawn(move || run(&mut guest, &input, &signals, false, Instant::now()));

        frame::write_frame(&mut broker, &HostFrame::Started).expect("start the command");
        frame::write_frame(&mut broker, &HostFrame::InputCredit(credit)).expect("grant credit");
        match frame::read_frame(&mut broker).expect("the credited input") {
            GuestFrame::Stdin(sent) => assert_eq!(sent.len(), credit),
            other => panic!("expected input, got {other:?}"),
        }
        nix::unistd::write(&caught, &[libc::SIGINT as u8]).expect("catch a signal");
        match frame::read_frame(&mut broker).expect("the forwarded signal") {
            GuestFrame::Signal(number) => assert_eq!(number, libc::SIGINT),
            other => panic!("expected the signal, got {other:?}"),
        }

        frame::write_frame(&mut broker, &HostFrame::Exit(3)).expect("end the command");
        let status = client.join().expect("the client finished");
        assert_eq!(status.expect("the client ended without an error"), 3);
    }

    #[test]
    fn status_updates_before_the_start_leave_the_command_running() {
        let (mut broker, mut guest) = UnixStream::pair().expect("a socket pair");
        let (input, typed) = pipe().expect("a pipe for input");
        let (signals, caught) = pipe().expect("a pipe for signals");
        let typed_input = b"typed";
        nix::unistd::write(&typed, typed_input).expect("input for the command");
        let client =
            thread::spawn(move || run(&mut guest, &input, &signals, false, Instant::now()));

        for status in ["queued", "Waiting for the user"] {
            frame::write_frame(&mut broker, &HostFrame::Status(status.into()))
                .expect("report the approval status");
        }
        frame::write_frame(&mut broker, &HostFrame::Started).expect("start the command");
        frame::write_frame(&mut broker, &HostFrame::InputCredit(typed_input.len()))
            .expect("grant credit");
        match frame::read_frame(&mut broker).expect("the credited input") {
            GuestFrame::Stdin(sent) => assert_eq!(sent.as_slice(), typed_input),
            other => panic!("expected input, got {other:?}"),
        }

        frame::write_frame(&mut broker, &HostFrame::Exit(5)).expect("end the command");
        let status = client.join().expect("the client finished");
        assert_eq!(status.expect("the client ended without an error"), 5);
        drop(caught);
    }

    fn parse(line: &[&str]) -> Result<Arguments, clap::Error> {
        Arguments::try_parse_from(std::iter::once("hostdo").chain(line.iter().copied()))
    }

    fn command(arguments: &Arguments) -> Vec<&str> {
        arguments
            .command
            .iter()
            .map(|arg| arg.to_str().expect("text"))
            .collect()
    }

    #[test]
    fn the_options_come_in_either_order() {
        for line in [
            &["--description", "what", "--reason", "why", "git", "push"][..],
            &["--reason", "why", "--description", "what", "git", "push"][..],
            &["--reason=why", "-d", "--description=what", "git", "push"][..],
        ] {
            let arguments = parse(line).expect("a valid line");
            assert_eq!(arguments.description, "what");
            assert_eq!(arguments.reason, "why");
            assert_eq!(command(&arguments), ["git", "push"]);
        }
    }

    #[test]
    fn both_options_are_required() {
        assert!(parse(&["--description", "what", "git"]).is_err());
        assert!(parse(&["--reason", "why", "git"]).is_err());
        assert!(parse(&["git", "push"]).is_err());
    }

    #[test]
    fn an_empty_description_or_reason_is_refused() {
        assert!(parse(&["--description", "", "--reason", "why", "git"]).is_err());
        assert!(parse(&["--description", "what", "--reason", "  ", "git"]).is_err());
    }

    #[test]
    fn a_command_is_required() {
        assert!(parse(&["--description", "what", "--reason", "why"]).is_err());
    }

    #[test]
    fn everything_after_the_command_belongs_to_it() {
        let arguments = parse(&[
            "--description",
            "what",
            "--reason",
            "why",
            "git",
            "--version",
            "-d",
            "--reason",
            "x",
        ])
        .expect("a valid line");
        assert!(!arguments.detach);
        assert_eq!(arguments.reason, "why");
        assert_eq!(
            command(&arguments),
            ["git", "--version", "-d", "--reason", "x"]
        );
    }

    #[test]
    fn a_double_dash_starts_a_command_named_like_an_option() {
        let arguments =
            parse(&["--description", "what", "--reason", "why", "--", "-d"]).expect("a valid line");
        assert!(!arguments.detach);
        assert_eq!(command(&arguments), ["-d"]);
    }
}
