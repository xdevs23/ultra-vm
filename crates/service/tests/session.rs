use isolated_vm_service::dtach;
use isolated_vm_service::session::clipboard::Pasted;
use isolated_vm_service::session::guest::Session;
use isolated_vm_service::session::{Hello, Size, ToGuest, ToHost, VERSION};
use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
use serde_bytes::ByteBuf;
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use vm_channel::frame;

const TOKEN: &str = "5f0d9b8e41c7a2f3d6e9b0c1a4f7e2d8";

static NEXT: AtomicU32 = AtomicU32::new(0);

fn write_executable(path: &Path, text: &str) {
    let status = Command::new("sh")
        .args(["-c", r#"printf '%s' "$1" > "$0" && chmod 755 "$0""#])
        .arg(path)
        .arg(text)
        .status()
        .unwrap();
    assert!(status.success(), "writing {} failed", path.display());
}

struct Fixture {
    dir: PathBuf,
    session: Arc<Session>,
}

impl Fixture {
    fn new(program: &str) -> Self {
        Self::with_stall_limit(program, None)
    }

    fn with_stall_limit(program: &str, stall_limit: Option<Duration>) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "session-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("session.dtach");
        let start = dir.join("start");
        let token = dir.join("token");
        let dtach = std::env::var("DTACH").unwrap_or_else(|_| "dtach".into());
        write_executable(
            &start,
            &format!(
                "#!/bin/sh\nexec {dtach} -n {} -r winch sh -c '{program}'\n",
                socket.display()
            ),
        );
        fs::write(&token, format!("{TOKEN}\n")).unwrap();
        let mut session = Session::new(socket, start, token);
        if let Some(stall_limit) = stall_limit {
            session.stall_limit = stall_limit;
        }
        Self {
            dir,
            session: Arc::new(session),
        }
    }

    fn serve(&self, token: &str, size: Size) -> (UnixStream, JoinHandle<io::Result<()>>) {
        let (mut host, guest) = UnixStream::pair().unwrap();
        let session = Arc::clone(&self.session);
        let served = thread::spawn(move || session.serve(guest));
        let hello = Hello {
            version: VERSION,
            token: ByteBuf::from(token.as_bytes().to_vec()),
            size,
        };
        frame::write_frame(&mut host, &hello).unwrap();
        host.set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        (host, served)
    }

    fn attach(&self, token: &str, size: Size) -> UnixStream {
        self.serve(token, size).0
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Ok(mut client) = dtach::Client::connect(&self.session.socket) {
            let _ = client.redraw(SIZE);
            let _ = client.push(b"\x03\x04");
            client.leave();
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.session.socket.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn send(host: &mut UnixStream, message: ToGuest) {
    frame::write_frame(host, &message).unwrap();
}

fn typed(host: &mut UnixStream, text: &str) {
    send(
        host,
        ToGuest::Input(ByteBuf::from(text.as_bytes().to_vec())),
    );
}

fn wait_for(host: &mut UnixStream, wanted: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut seen = String::new();
    while Instant::now() < deadline {
        match frame::read_frame::<_, ToHost>(host) {
            Ok(ToHost::Output(bytes)) => {
                seen.push_str(&String::from_utf8_lossy(&bytes));
                if seen.contains(wanted) {
                    return seen;
                }
            }
            Ok(ToHost::Clipboard { .. }) => {}
            Ok(ToHost::Refused(reason)) => panic!("refused: {reason}"),
            Err(error) => {
                panic!("no {wanted:?} before the connection failed ({error}); saw {seen:?}")
            }
        }
    }
    panic!("no {wanted:?} within the deadline; saw {seen:?}");
}

const SIZE: Size = Size {
    rows: 40,
    cols: 120,
};

#[test]
fn the_session_starts_at_the_size_the_terminal_has() {
    let fixture = Fixture::new("while read line; do stty size; done");
    let mut host = fixture.attach(TOKEN, SIZE);
    typed(&mut host, "size\r");
    wait_for(&mut host, "40 120");
}

#[test]
fn a_resize_reaches_the_session() {
    let fixture = Fixture::new("while read line; do stty size; done");
    let mut host = fixture.attach(TOKEN, SIZE);
    typed(&mut host, "size\r");
    wait_for(&mut host, "40 120");
    send(
        &mut host,
        ToGuest::Resize(Size {
            rows: 50,
            cols: 100,
        }),
    );
    typed(&mut host, "size\r");
    wait_for(&mut host, "50 100");
}

#[test]
fn input_longer_than_one_packet_arrives_whole() {
    let fixture = Fixture::new("while read line; do echo \"got <$line>\"; done");
    let mut host = fixture.attach(TOKEN, SIZE);
    typed(&mut host, "a line well past eight bytes\r");
    wait_for(&mut host, "got <a line well past eight bytes>");
}

#[test]
fn a_wrong_token_is_refused_and_starts_nothing() {
    let fixture = Fixture::new("cat");
    let mut host = fixture.attach("not-the-token", SIZE);
    match frame::read_frame::<_, ToHost>(&mut host) {
        Ok(ToHost::Refused(_)) => {}
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert!(
        !fixture.session.socket.exists(),
        "a refused caller started the session"
    );
}

#[test]
fn a_host_that_hangs_up_ends_the_connection_without_an_error() {
    let fixture = Fixture::new("while read line; do echo \"got <$line>\"; done");
    let (mut host, served) = fixture.serve(TOKEN, SIZE);
    typed(&mut host, "one\r");
    wait_for(&mut host, "got <one>");
    drop(host);
    assert!(served.join().unwrap().is_ok());
}

#[test]
fn bytes_that_are_no_message_end_the_connection_with_an_error() {
    let fixture = Fixture::new("while read line; do echo \"got <$line>\"; done");
    let (mut host, served) = fixture.serve(TOKEN, SIZE);
    typed(&mut host, "one\r");
    wait_for(&mut host, "got <one>");
    frame::write_frame(&mut host, &"not a message for the guest").unwrap();
    let ended = served.join().unwrap().unwrap_err();
    assert_eq!(ended.kind(), io::ErrorKind::InvalidData);
}

#[test]
fn a_second_attach_joins_the_running_session() {
    let fixture = Fixture::new("n=0; while read line; do n=$((n+1)); echo \"count $n\"; done");
    let mut first = fixture.attach(TOKEN, SIZE);
    typed(&mut first, "one\r");
    wait_for(&mut first, "count 1");
    drop(first);

    let mut second = fixture.attach(TOKEN, SIZE);
    typed(&mut second, "two\r");
    wait_for(&mut second, "count 2");
}

#[test]
fn the_connection_ends_with_the_session() {
    let fixture = Fixture::new("read line; exit 0");
    let mut host = fixture.attach(TOKEN, SIZE);
    typed(&mut host, "bye\r");
    let asked = Instant::now();
    while frame::read_frame::<_, ToHost>(&mut host).is_ok() {}
    assert!(
        asked.elapsed() < Duration::from_secs(5),
        "the connection outlived the session until the read timed out"
    );
}

fn next_clipboard_call(host: &mut UnixStream) -> (u64, Vec<String>) {
    loop {
        match frame::read_frame::<_, ToHost>(host).expect("a clipboard call") {
            ToHost::Clipboard { id, argv } => return (id, argv),
            ToHost::Output(_) => continue,
            ToHost::Refused(reason) => panic!("refused: {reason}"),
        }
    }
}

fn attached(fixture: &Fixture) -> UnixStream {
    let mut host = fixture.attach(TOKEN, SIZE);
    typed(&mut host, "ping\r");
    wait_for(&mut host, "pong");
    host
}

const ECHO: &str = "while read line; do echo pong; done";

#[test]
fn a_clipboard_call_is_answered_by_the_attached_host() {
    let fixture = Fixture::new(ECHO);
    let mut host = attached(&fixture);
    let session = Arc::clone(&fixture.session);
    let call = thread::spawn(move || session.clipboard.call(vec!["-l".into()]));
    let (id, argv) = next_clipboard_call(&mut host);
    assert_eq!(argv, ["-l"]);
    send(
        &mut host,
        ToGuest::Clipboard {
            id,
            exit: 0,
            stdout: ByteBuf::from(b"image/png\n".to_vec()),
        },
    );
    let pasted = call.join().unwrap();
    assert_eq!(
        pasted,
        Pasted {
            exit: 0,
            stdout: b"image/png\n".to_vec()
        }
    );
}

#[test]
fn with_no_terminal_attached_the_clipboard_is_empty() {
    let fixture = Fixture::new(ECHO);
    assert_eq!(
        fixture.session.clipboard.call(vec!["-l".into()]),
        Pasted::nothing()
    );
}

#[test]
fn after_the_host_leaves_a_call_is_empty_at_once() {
    let fixture = Fixture::new(ECHO);
    let host = attached(&fixture);
    drop(host);
    let deadline = Instant::now() + Duration::from_secs(5);
    let started = Instant::now();
    loop {
        let pasted = fixture.session.clipboard.call(vec!["-l".into()]);
        if started.elapsed() < Duration::from_secs(2) && pasted == Pasted::nothing() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the call waited for a host that left"
        );
    }
}

#[test]
fn the_stand_in_reads_exactly_the_bytes_the_host_sent() {
    let fixture = Fixture::new(ECHO);
    let mut host = attached(&fixture);
    let image = b"\x89PNG\r\n\x1a\n\x00{\"exit\": 1}\n".to_vec();

    let (mut shim, served) = UnixStream::pair().unwrap();
    let session = Arc::clone(&fixture.session);
    thread::spawn(move || session.clipboard.serve_shim(served));
    shim.write_all(b"{\"argv\": [\"--type\", \"image/png\"]}\n")
        .unwrap();
    shim.shutdown(std::net::Shutdown::Write).unwrap();

    let (id, argv) = next_clipboard_call(&mut host);
    assert_eq!(argv, ["--type", "image/png"]);
    send(
        &mut host,
        ToGuest::Clipboard {
            id,
            exit: 0,
            stdout: ByteBuf::from(image.clone()),
        },
    );

    let mut reply = Vec::new();
    shim.read_to_end(&mut reply).unwrap();
    let split = reply.iter().position(|&byte| byte == b'\n').unwrap();
    let header: serde_json::Value = serde_json::from_slice(&reply[..split]).unwrap();
    assert_eq!(header["exit"], 0);
    assert_eq!(header["len"], image.len());
    assert_eq!(&reply[split + 1..], image.as_slice());
}

#[test]
fn a_clipboard_answer_larger_than_a_frame_arrives_whole() {
    let fixture = Fixture::new(ECHO);
    let mut host = attached(&fixture);
    let image = vec![0x89u8; frame::MAX_FRAME as usize + (1 << 20)];

    let session = Arc::clone(&fixture.session);
    let call = thread::spawn(move || {
        session
            .clipboard
            .call(vec!["--type".into(), "image/png".into()])
    });
    let (id, _) = next_clipboard_call(&mut host);
    send(
        &mut host,
        ToGuest::Clipboard {
            id,
            exit: 0,
            stdout: ByteBuf::from(image.clone()),
        },
    );
    assert_eq!(
        call.join().unwrap(),
        Pasted {
            exit: 0,
            stdout: image
        }
    );
    typed(&mut host, "still there\r");
    wait_for(&mut host, "pong");
}

#[test]
fn when_the_later_terminal_leaves_the_earlier_one_answers_again() {
    let fixture = Fixture::new(ECHO);
    let mut first = attached(&fixture);
    let second = attached(&fixture);
    drop(second);

    first
        .set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(
            Instant::now() < deadline,
            "the earlier terminal never got a call"
        );
        let session = Arc::clone(&fixture.session);
        let call = thread::spawn(move || session.clipboard.call(vec!["-l".into()]));
        let answered = loop {
            match frame::read_frame::<_, ToHost>(&mut first) {
                Ok(ToHost::Clipboard { id, .. }) => break Some(id),
                Ok(_) => continue,
                Err(_) => break None,
            }
        };
        let Some(id) = answered else {
            call.join().unwrap();
            continue;
        };
        send(
            &mut first,
            ToGuest::Clipboard {
                id,
                exit: 0,
                stdout: ByteBuf::from(b"image/png\n".to_vec()),
            },
        );
        assert_eq!(call.join().unwrap().stdout, b"image/png\n");
        return;
    }
}

#[test]
fn a_call_goes_to_the_terminal_that_was_typed_in_last() {
    let fixture = Fixture::new(ECHO);
    let mut first = attached(&fixture);
    let _later = attached(&fixture);
    typed(&mut first, "ping\r");
    wait_for(&mut first, "pong");

    let session = Arc::clone(&fixture.session);
    let call = thread::spawn(move || session.clipboard.call(vec!["-l".into()]));
    let (id, _) = next_clipboard_call(&mut first);
    send(
        &mut first,
        ToGuest::Clipboard {
            id,
            exit: 0,
            stdout: ByteBuf::from(b"image/png\n".to_vec()),
        },
    );
    assert_eq!(call.join().unwrap().stdout, b"image/png\n");
}

const FLOOD_BYTES: usize = 400_000;

fn flooding_program() -> String {
    format!(
        "while read line; do case $line in flood) yes | head -c {FLOOD_BYTES};; *) echo pong;; esac; done"
    )
}

#[test]
fn a_terminal_that_stopped_reading_is_left_and_the_session_goes_on() {
    let fixture = Fixture::with_stall_limit(&flooding_program(), Some(Duration::from_millis(300)));
    let mut stopped = attached(&fixture);
    typed(&mut stopped, "flood\r");

    let mut hung_up = [PollFd::new(stopped.as_fd(), PollFlags::empty())];
    poll(&mut hung_up, PollTimeout::NONE).unwrap();

    let mut taken = 0;
    while let Ok(message) = frame::read_frame::<_, ToHost>(&mut stopped) {
        if let ToHost::Output(bytes) = message {
            taken += bytes.len();
        }
    }
    assert!(taken < FLOOD_BYTES, "the whole flood was kept for it");

    let mut next = attached(&fixture);
    typed(&mut next, "ping\r");
    wait_for(&mut next, "pong");
}

fn drain(host: &mut UnixStream, quiet: Duration) {
    host.set_read_timeout(Some(quiet)).unwrap();
    while frame::read_frame::<_, ToHost>(host).is_ok() {}
    host.set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
}

#[test]
fn a_redraw_at_an_unchanged_size_still_signals_a_window_change() {
    let fixture = Fixture::new(
        "trap \"echo resized\" WINCH; head -c 1 >/dev/null; echo ready; while :; do sleep 0.05; done",
    );
    let mut host = fixture.attach(TOKEN, SIZE);
    typed(&mut host, "go\r");
    wait_for(&mut host, "ready");
    drain(&mut host, Duration::from_millis(500));
    send(&mut host, ToGuest::Redraw(SIZE));
    wait_for(&mut host, "resized");
}

#[test]
fn a_redraw_injects_no_ctrl_l_into_a_guest_reading_raw_input() {
    let fixture = Fixture::new(
        "read line; stty raw -echo min 1; echo ready; until [ \"$byte\" = 78 ]; do byte=$(dd bs=1 count=1 2>/dev/null | od -An -tx1 | tr -d \" \"); printf \"[%s]\" $byte; done",
    );
    let mut host = fixture.attach(TOKEN, SIZE);
    typed(&mut host, "go\r");
    wait_for(&mut host, "ready");
    send(&mut host, ToGuest::Redraw(SIZE));
    typed(&mut host, "x");
    let seen = wait_for(&mut host, "[78]");
    assert!(
        !seen.contains("[0c]"),
        "the redraw typed a Ctrl+L into the guest; saw {seen:?}"
    );
}

#[test]
fn a_redraw_lets_the_guest_see_the_narrower_size_before_it_is_restored() {
    let fixture = Fixture::new(
        "trap \"stty size\" WINCH; head -c 1 >/dev/null; exec 3<&0; cat <&3 >/dev/null & echo ready; until wait $!; do :; done",
    );
    let mut host = fixture.attach(TOKEN, SIZE);
    typed(&mut host, "go\r");
    wait_for(&mut host, "ready");
    send(&mut host, ToGuest::Redraw(SIZE));
    let seen = wait_for(&mut host, "40 120");
    assert!(
        seen.contains("40 119"),
        "the narrower size was coalesced away before the guest read it; saw {seen:?}"
    );
}

const MODE_SETTING_PROGRAM: &str = "trap \"echo repainted\" WINCH; exec 3<&0; while read line <&3; do case $line in modes) printf \"\\033[?1049h\\033[?1000h\\033[?1006h\\033[?2026h\\033]0;mode test\\007\"; echo emitted;; ping) echo pong;; bye) exit;; esac; done & until wait $!; do :; done";

const RESTORED: [&str; 4] = [
    "\x1b[?1049h",
    "\x1b[?1000h",
    "\x1b[?1006h",
    "\x1b]0;mode test\x07",
];

fn before_the_repaint(host: &mut UnixStream) -> String {
    let mut seen = wait_for(host, "repainted");
    seen.truncate(seen.find("repainted").unwrap());
    seen
}

fn assert_restored_before_the_repaint(host: &mut UnixStream) {
    let seen = before_the_repaint(host);
    for expected in RESTORED {
        assert!(
            seen.contains(expected),
            "{expected:?} did not arrive before the repaint; saw {seen:?}"
        );
    }
    assert!(
        !seen.contains("\x1b[?2026h"),
        "synchronized output was restarted; saw {seen:?}"
    );
}

fn read_session_until(output: &mut UnixStream, wanted: &str) {
    let mut seen = Vec::new();
    let mut buffer = [0u8; 4096];
    while !String::from_utf8_lossy(&seen).contains(wanted) {
        let read = output.read(&mut buffer).unwrap();
        assert!(read > 0, "the session ended before {wanted:?}");
        seen.extend_from_slice(&buffer[..read]);
    }
}

fn hang_up(mut host: UnixStream, served: JoinHandle<io::Result<()>>) {
    host.shutdown(std::net::Shutdown::Write).unwrap();
    while frame::read_frame::<_, ToHost>(&mut host).is_ok() {}
    served.join().unwrap().unwrap();
}

fn set_modes_with_no_terminal_attached(fixture: &Fixture) {
    let mut beside = dtach::Client::connect(&fixture.session.socket).unwrap();
    let mut output = beside.output().unwrap();
    output
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    beside.push(b"modes\r").unwrap();
    read_session_until(&mut output, "emitted");
    beside.leave();
}

#[test]
fn a_terminal_attaching_later_gets_the_modes_before_the_repaint() {
    let fixture = Fixture::new(MODE_SETTING_PROGRAM);
    let (mut first, served) = fixture.serve(TOKEN, SIZE);
    typed(&mut first, "modes\r");
    wait_for(&mut first, "emitted");
    hang_up(first, served);

    let mut later = fixture.attach(TOKEN, SIZE);
    assert_restored_before_the_repaint(&mut later);
}

#[test]
fn modes_set_while_no_terminal_is_attached_are_restored() {
    let fixture = Fixture::new(MODE_SETTING_PROGRAM);
    let (first, served) = fixture.serve(TOKEN, SIZE);
    hang_up(first, served);

    set_modes_with_no_terminal_attached(&fixture);

    let mut later = fixture.attach(TOKEN, SIZE);
    assert_restored_before_the_repaint(&mut later);
}

#[test]
fn a_session_started_before_any_terminal_attached_is_tracked_from_its_start() {
    let fixture = Fixture::new(MODE_SETTING_PROGRAM);
    let (tracked, tracking) = mpsc::channel();
    {
        let session = Arc::clone(&fixture.session);
        thread::spawn(move || {
            for outcome in session.track_modes_of_each_start().unwrap() {
                if tracked.send(outcome).is_err() {
                    return;
                }
            }
        });
    }
    assert!(Command::new(&fixture.session.start)
        .status()
        .unwrap()
        .success());
    tracking.recv().unwrap().unwrap();

    set_modes_with_no_terminal_attached(&fixture);

    let mut first = fixture.attach(TOKEN, SIZE);
    assert_restored_before_the_repaint(&mut first);
}

#[test]
fn a_restarted_session_gets_none_of_the_modes_of_the_one_that_ended() {
    let fixture = Fixture::new(MODE_SETTING_PROGRAM);
    let (mut first, served) = fixture.serve(TOKEN, SIZE);
    typed(&mut first, "modes\r");
    wait_for(&mut first, "emitted");
    typed(&mut first, "bye\r");
    while frame::read_frame::<_, ToHost>(&mut first).is_ok() {}
    served.join().unwrap().unwrap();

    let mut restarted = fixture.attach(TOKEN, SIZE);
    typed(&mut restarted, "ping\r");
    let mut seen = wait_for(&mut restarted, "pong");
    send(&mut restarted, ToGuest::Redraw(SIZE));
    seen.push_str(&before_the_repaint(&mut restarted));
    for stale in RESTORED {
        assert!(
            !seen.contains(stale),
            "{stale:?} of the ended session was restored; saw {seen:?}"
        );
    }
}
