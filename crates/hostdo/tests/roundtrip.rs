use hostdo::approval::{Decision, Inbox};
use hostdo::broker::{serve, Config, Live};
use hostdo::proto::{self, GuestFrame, HostFrame, Request};
use nix::sys::inotify::{AddWatchFlags, InitFlags, Inotify};
use serde_bytes::ByteBuf;
use std::io::Read;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};
use vm_channel::frame;

static NEXT: AtomicU32 = AtomicU32::new(0);

fn vm_dir() -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("vm-{}", NEXT.fetch_add(1, Ordering::Relaxed)));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create the test VM directory");
    dir
}

fn request(argv: &[&[u8]]) -> Request {
    Request {
        version: proto::VERSION,
        description: "Say something".into(),
        reason: "The test asks for it".into(),
        argv: argv.iter().map(|arg| ByteBuf::from(arg.to_vec())).collect(),
        cwd: ByteBuf::from(
            std::env::current_dir()
                .expect("a working directory")
                .into_os_string()
                .into_encoded_bytes(),
        ),
        term: None,
        pty: false,
        rows: 24,
        cols: 80,
        detach: false,
    }
}

fn answer_with(dir: PathBuf, decision: Decision) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let inbox = Inbox::open(&dir).expect("open the request directory");
        let watch = Inotify::init(InitFlags::IN_CLOEXEC).expect("watch the request directory");
        let _directory = watch
            .add_watch(
                inbox.dir(),
                AddWatchFlags::IN_MOVED_TO | AddWatchFlags::IN_CLOSE_WRITE,
            )
            .expect("watch the request directory");
        let pending = loop {
            if let Some(pending) = inbox.pending().into_iter().next() {
                break pending;
            }
            let _changes = watch.read_events().expect("wait for a request");
        };
        let decided = inbox
            .decide(&pending.id, &decision)
            .expect("answer the request");
        assert!(decided, "the request was answered before");
    })
}

struct Approver {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: thread::JoinHandle<()>,
}

impl Approver {
    fn stop(self) {
        self.stop.store(true, Ordering::Relaxed);
        self.thread.join().expect("the approver finished");
    }
}

fn approve_everything(dir: PathBuf) -> Approver {
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let watching = std::sync::Arc::clone(&stop);
    let thread = thread::spawn(move || {
        let inbox = Inbox::open(&dir).expect("open the request directory");
        while !watching.load(Ordering::Relaxed) {
            for pending in inbox.pending() {
                let _ = inbox.decide(&pending.id, &Decision::Approved);
            }
            thread::sleep(Duration::from_millis(10));
        }
    });
    Approver { stop, thread }
}

fn broker(dir: &Path, socket: UnixStream) -> thread::JoinHandle<()> {
    broker_as(dir, socket, "request")
}

fn broker_as(dir: &Path, socket: UnixStream, id: &'static str) -> thread::JoinHandle<()> {
    broker_with(dir, socket, id, std::sync::Arc::new(Live::default()))
}

fn broker_with(
    dir: &Path,
    socket: UnixStream,
    id: &'static str,
    live: std::sync::Arc<Live>,
) -> thread::JoinHandle<()> {
    serve_in_thread(config(dir, None), socket, id, live)
}

fn broker_asking(dir: &Path, socket: UnixStream, server: &Path) -> thread::JoinHandle<()> {
    let config = config(dir, Some(server.to_path_buf()));
    serve_in_thread(
        config,
        socket,
        "request",
        std::sync::Arc::new(Live::default()),
    )
}

fn config(dir: &Path, approval_socket: Option<PathBuf>) -> Config {
    Config {
        vm_dir: dir.to_path_buf(),
        vm_id: "test".into(),
        project: "test".into(),
        cid: 3,
        port: 0,
        askpass: PathBuf::from(env!("CARGO_BIN_EXE_hostdo-askpass")),
        approval_socket,
    }
}

fn serve_in_thread(
    config: Config,
    socket: UnixStream,
    id: &'static str,
    live: std::sync::Arc<Live>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let inbox = Inbox::open(&config.vm_dir).expect("open the request directory");
        let mut socket = socket;
        serve(&config, &inbox, &live, &mut socket, id).expect("serve the request");
    })
}

fn drain(socket: &mut UnixStream) -> (Vec<HostFrame>, Vec<u8>, i32) {
    let mut frames = Vec::new();
    let mut output = Vec::new();
    loop {
        match frame::read_frame::<_, HostFrame>(socket) {
            Ok(HostFrame::Stdout(data)) => output.extend_from_slice(&data),
            Ok(HostFrame::Exit(code)) => return (frames, output, code),
            Ok(HostFrame::Denied { reason }) => {
                frames.push(HostFrame::Denied { reason });
                return (frames, output, -1);
            }
            Ok(HostFrame::Failed(reason)) => {
                frames.push(HostFrame::Failed(reason));
                return (frames, output, -1);
            }
            Ok(frame) => frames.push(frame),
            Err(_) => return (frames, output, -1),
        }
    }
}

#[test]
fn an_approved_command_runs_and_reports_its_status() {
    let dir = vm_dir();
    let (mut guest, host) = UnixStream::pair().expect("a socket pair");
    let approver = answer_with(dir.clone(), Decision::Approved);
    let served = broker(&dir, host);

    frame::write_frame(
        &mut guest,
        &request(&[b"sh", b"-c", b"printf ready; exit 7"]),
    )
    .expect("send the request");
    let (_, output, code) = drain(&mut guest);

    assert_eq!(output, b"ready");
    assert_eq!(code, 7);
    approver.join().expect("the approver finished");
    served.join().expect("the broker finished");
}

#[test]
fn an_argument_that_is_not_text_survives_the_crossing() {
    let dir = vm_dir();
    let (mut guest, host) = UnixStream::pair().expect("a socket pair");
    let approver = answer_with(dir.clone(), Decision::Approved);
    let served = broker(&dir, host);

    let argument = b"caf\xff\xfe";
    frame::write_frame(&mut guest, &request(&[b"printf", b"%s", argument]))
        .expect("send the request");
    let (_, output, code) = drain(&mut guest);

    assert_eq!(output, argument);
    assert_eq!(code, 0);
    approver.join().expect("the approver finished");
    served.join().expect("the broker finished");
}

#[test]
fn a_denied_command_never_runs_and_its_reason_reaches_the_guest() {
    let dir = vm_dir();
    let (mut guest, host) = UnixStream::pair().expect("a socket pair");
    let reason = Some("push only after the review is done".to_owned());
    let approver = answer_with(
        dir.clone(),
        Decision::Denied {
            reason: reason.clone(),
        },
    );
    let served = broker(&dir, host);

    let witness = dir.join("ran");
    frame::write_frame(
        &mut guest,
        &request(&[
            b"sh",
            b"-c",
            format!("touch {}", witness.display()).as_bytes(),
        ]),
    )
    .expect("send the request");
    let (frames, _, _) = drain(&mut guest);

    assert!(matches!(frames.first(), Some(HostFrame::Denied { reason: sent }) if *sent == reason));
    assert!(!witness.exists(), "a denied command left a trace behind");
    approver.join().expect("the approver finished");
    served.join().expect("the broker finished");
}

#[test]
fn the_description_and_the_reason_reach_the_dialog() {
    let dir = vm_dir();
    let (mut guest, host) = UnixStream::pair().expect("a socket pair");
    let watching = dir.clone();
    let approver = thread::spawn(move || {
        let inbox = Inbox::open(&watching).expect("open the request directory");
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Some(pending) = inbox.pending().into_iter().next() {
                let _ = inbox.decide(&pending.id, &Decision::Approved);
                return pending;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("no request was ever published");
    });
    let served = broker(&dir, host);

    let mut asked = request(&[b"true"]);
    asked.description = "Check the host".into();
    asked.reason = "Two\nlines".into();
    frame::write_frame(&mut guest, &asked).expect("send the request");
    let (_, _, code) = drain(&mut guest);

    let shown = approver.join().expect("the approver finished");
    assert_eq!(shown.description, "Check the host");
    assert_eq!(shown.reason, r"Two\u{a}lines");
    assert_eq!(code, 0);
    served.join().expect("the broker finished");
}

#[test]
fn a_request_without_a_reason_is_never_shown() {
    let dir = vm_dir();
    let (mut guest, host) = UnixStream::pair().expect("a socket pair");
    let served = broker(&dir, host);

    let witness = dir.join("ran");
    let mut asked = request(&[
        b"sh",
        b"-c",
        format!("touch {}", witness.display()).as_bytes(),
    ]);
    asked.reason = "  ".into();
    frame::write_frame(&mut guest, &asked).expect("send the request");
    let (frames, _, _) = drain(&mut guest);
    served.join().expect("the broker finished");

    assert!(matches!(frames.first(), Some(HostFrame::Failed(_))));
    assert!(Inbox::open(&dir)
        .expect("open the request directory")
        .pending()
        .is_empty());
    assert!(!witness.exists(), "a refused command left a trace behind");
}

#[test]
fn a_signal_from_the_guest_reaches_the_command() {
    let dir = vm_dir();
    let (mut guest, host) = UnixStream::pair().expect("a socket pair");
    let approver = answer_with(dir.clone(), Decision::Approved);
    let served = broker(&dir, host);

    frame::write_frame(&mut guest, &request(&[b"sleep", b"60"])).expect("send the request");
    let started: HostFrame = frame::read_frame(&mut guest).expect("the command started");
    assert!(matches!(started, HostFrame::Started));
    frame::write_frame(&mut guest, &GuestFrame::Signal(libc_sigterm())).expect("send the signal");

    let (_, _, code) = drain(&mut guest);
    assert_eq!(
        code,
        128 + libc_sigterm(),
        "a signalled command reports 128+N"
    );
    approver.join().expect("the approver finished");
    served.join().expect("the broker finished");
}

#[test]
fn the_command_dies_with_the_guest_that_asked_for_it() {
    let dir = vm_dir();
    let (mut guest, host) = UnixStream::pair().expect("a socket pair");
    let approver = answer_with(dir.clone(), Decision::Approved);
    let served = broker(&dir, host);

    let pid_file = dir.join("pid");
    frame::write_frame(
        &mut guest,
        &request(&[
            b"sh",
            b"-c",
            format!("echo $$ > {}; exec sleep 120", pid_file.display()).as_bytes(),
        ]),
    )
    .expect("send the request");
    let started: HostFrame = frame::read_frame(&mut guest).expect("the command started");
    assert!(matches!(started, HostFrame::Started));

    let pid = wait_for_pid(&pid_file);
    drop(guest);

    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if !alive(pid) {
            approver.join().expect("the approver finished");
            served.join().expect("the broker finished");
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!("the host command outlived its guest");
}

fn wait_for_pid(path: &std::path::Path) -> i32 {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Ok(mut file) = std::fs::File::open(path) {
            let mut text = String::new();
            if file.read_to_string(&mut text).is_ok() {
                if let Ok(pid) = text.trim().parse() {
                    return pid;
                }
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("the command never reported its process id");
}

fn alive(pid: i32) -> bool {
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok()
}

fn libc_sigterm() -> i32 {
    nix::sys::signal::Signal::SIGTERM as i32
}

#[test]
fn two_commands_from_one_vm_overlap() {
    let dir = vm_dir();
    let approver = approve_everything(dir.clone());

    let (mut first_guest, first_host) = UnixStream::pair().expect("a socket pair");
    let (mut second_guest, second_host) = UnixStream::pair().expect("a socket pair");
    let first = broker_as(&dir, first_host, "first");
    let second = broker_as(&dir, second_host, "second");

    let done = dir.join("second-finished");
    frame::write_frame(
        &mut first_guest,
        &request(&[
            b"sh",
            b"-c",
            format!(
                "for _ in $(seq 1 200); do [ -e {} ] && exit 0; sleep 0.05; done; exit 1",
                done.display()
            )
            .as_bytes(),
        ]),
    )
    .expect("send the first request");

    let waiting = thread::spawn(move || drain(&mut first_guest));

    frame::write_frame(
        &mut second_guest,
        &request(&[b"touch", done.to_str().expect("a text path").as_bytes()]),
    )
    .expect("send the second request");
    let (_, _, second_code) = drain(&mut second_guest);
    assert_eq!(second_code, 0, "the second command failed");

    let (_, _, first_code) = waiting.join().expect("the first command finished");
    assert_eq!(
        first_code, 0,
        "the first command never saw the second finish"
    );

    first.join().expect("the first broker finished");
    second.join().expect("the second broker finished");
    approver.stop();
}

#[test]
fn a_detached_command_outlives_the_guest() {
    let dir = vm_dir();
    let (mut guest, host) = UnixStream::pair().expect("a socket pair");
    let approver = answer_with(dir.clone(), Decision::Approved);
    let served = broker(&dir, host);

    let pid_file = dir.join("pid");
    let mut asked = request(&[
        b"sh",
        b"-c",
        format!("echo $$ > {}; exec sleep 120", pid_file.display()).as_bytes(),
    ]);
    asked.detach = true;
    frame::write_frame(&mut guest, &asked).expect("send the request");

    let (_, _, code) = drain(&mut guest);
    assert_eq!(code, 0, "a detached command is reported as started");

    let pid = wait_for_pid(&pid_file);
    drop(guest);
    thread::sleep(Duration::from_millis(500));
    let survived = alive(pid);
    let _ = nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(pid),
        nix::sys::signal::Signal::SIGKILL,
    );
    assert!(survived, "a detached command was taken down with its guest");

    approver.join().expect("the approver finished");
    served.join().expect("the broker finished");
}

#[test]
fn stopping_the_broker_takes_every_command_down() {
    let dir = vm_dir();
    let (mut guest, host) = UnixStream::pair().expect("a socket pair");
    let approver = answer_with(dir.clone(), Decision::Approved);
    let live = std::sync::Arc::new(Live::default());
    let served = broker_with(&dir, host, "request", std::sync::Arc::clone(&live));

    let pid_file = dir.join("pid");
    frame::write_frame(
        &mut guest,
        &request(&[
            b"sh",
            b"-c",
            format!("echo $$ > {}; exec sleep 120", pid_file.display()).as_bytes(),
        ]),
    )
    .expect("send the request");
    let started: HostFrame = frame::read_frame(&mut guest).expect("the command started");
    assert!(matches!(started, HostFrame::Started));
    let pid = wait_for_pid(&pid_file);

    live.take_down();

    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if !alive(pid) {
            drop(guest);
            approver.join().expect("the approver finished");
            served.join().expect("the broker finished");
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!("a command survived the broker being stopped");
}

#[test]
fn a_command_starts_with_every_signal_deliverable() {
    let dir = vm_dir();
    let (mut guest, host) = UnixStream::pair().expect("a socket pair");
    let approver = answer_with(dir.clone(), Decision::Approved);

    let mut blocked = nix::sys::signal::SigSet::empty();
    blocked.add(nix::sys::signal::Signal::SIGTERM);
    blocked
        .thread_block()
        .expect("block a signal for this thread");
    let served = broker(&dir, host);

    let pid_file = dir.join("pid");
    frame::write_frame(
        &mut guest,
        &request(&[
            b"sh",
            b"-c",
            format!("echo $$ > {}; exec sleep 120", pid_file.display()).as_bytes(),
        ]),
    )
    .expect("send the request");
    let started: HostFrame = frame::read_frame(&mut guest).expect("the command started");
    assert!(matches!(started, HostFrame::Started));
    let pid = wait_for_pid(&pid_file);

    let status =
        std::fs::read_to_string(format!("/proc/{pid}/status")).expect("the command's status");
    let mask = status
        .lines()
        .find_map(|line| line.strip_prefix("SigBlk:"))
        .expect("a blocked-signal mask")
        .trim()
        .to_owned();
    let _ = nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(pid),
        nix::sys::signal::Signal::SIGKILL,
    );
    blocked
        .thread_unblock()
        .expect("restore this thread's mask");
    drop(guest);
    approver.join().expect("the approver finished");
    served.join().expect("the broker finished");

    assert_eq!(
        u64::from_str_radix(&mask, 16).expect("a mask in hex"),
        0,
        "the command inherited the broker's blocked signals"
    );
}

#[test]
fn askpass_answers_and_cancellation_stay_on_the_host() {
    for answer in [Some("yes"), Some(""), None] {
        let dir = vm_dir();
        let (mut guest, host) = UnixStream::pair().unwrap();
        guest
            .set_read_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        let answered_dir = dir.clone();
        let responder = thread::spawn(move || {
            let inbox = Inbox::open(&answered_dir).unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                assert!(Instant::now() < deadline, "no SSH prompt");
                for pending in inbox.pending() {
                    if let Some(prompt) = &pending.prompt {
                        assert!(prompt.text().contains("continue connecting"));
                        assert_eq!(pending.description, "Say something");
                        inbox.answer(&pending.id, answer).unwrap();
                        return;
                    }
                    inbox.decide(&pending.id, &Decision::Approved).unwrap();
                }
                thread::sleep(Duration::from_millis(10));
            }
        });
        let served = broker(&dir, host);
        frame::write_frame(&mut guest, &request(&[
            b"sh", b"-c",
            b"test \"$SSH_ASKPASS_REQUIRE\" = force || exit 99; \"$SSH_ASKPASS\" 'Are you sure you want to continue connecting (yes/no/[fingerprint])?'",
        ])).unwrap();
        let (_, output, code) = drain(&mut guest);
        assert_eq!(code, if answer.is_some() { 0 } else { 1 });
        assert_eq!(
            output,
            answer
                .map(|a| format!("{a}\n").into_bytes())
                .unwrap_or_default()
        );
        responder.join().unwrap();
        served.join().unwrap();
        assert!(!std::fs::read_dir(dir.join("hostdo"))
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().contains("askpass")));
    }
}

#[test]
#[ignore = "requires local OpenSSH client, ssh-keygen and sshd"]
fn openssh_host_key_confirmation_uses_the_host_dialog() {
    use std::process::{Child, Command, Stdio};
    struct Server(Child);
    impl Drop for Server {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let dir = vm_dir();
    let key = dir.join("host-key");
    assert!(Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&key)
        .status()
        .unwrap()
        .success());
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let config = dir.join("sshd_config");
    std::fs::write(&config, format!(
        "ListenAddress 127.0.0.1\nPort {port}\nHostKey {}\nPidFile {}\nUsePAM no\nPasswordAuthentication no\nKbdInteractiveAuthentication no\nPubkeyAuthentication no\n",
        key.display(), dir.join("sshd.pid").display(),
    )).unwrap();
    let sshd = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|p| p.join("sshd"))
        .find(|p| p.is_file())
        .expect("sshd on PATH");
    let mut server = Server(
        Command::new(sshd)
            .args(["-D", "-e", "-f"])
            .arg(&config)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    thread::sleep(Duration::from_millis(300));
    assert!(
        server.0.try_wait().unwrap().is_none(),
        "test sshd failed to start"
    );
    for answer in ["no", "yes"] {
        let known = dir.join(format!("known-{answer}"));
        let (mut guest, host) = UnixStream::pair().unwrap();
        guest
            .set_read_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        let responder_dir = dir.clone();
        let responder = thread::spawn(move || {
            let inbox = Inbox::open(&responder_dir).unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                assert!(
                    Instant::now() < deadline,
                    "SSH never asked for confirmation"
                );
                for pending in inbox.pending() {
                    if let Some(prompt) = &pending.prompt {
                        assert!(prompt.text().contains("SHA256:"));
                        assert!(prompt.text().contains("continue connecting"));
                        inbox.answer(&pending.id, Some(answer)).unwrap();
                        return;
                    }
                    inbox.decide(&pending.id, &Decision::Approved).unwrap();
                }
                thread::sleep(Duration::from_millis(10));
            }
        });
        let served = broker_as(&dir, host, answer);
        let args = [
            "ssh".to_owned(),
            "-F".into(),
            "/dev/null".into(),
            "-p".into(),
            port.to_string(),
            "-oStrictHostKeyChecking=ask".into(),
            format!("-oUserKnownHostsFile={}", known.display()),
            "-oGlobalKnownHostsFile=/dev/null".into(),
            "-oIdentityAgent=none".into(),
            "-oIdentityFile=none".into(),
            "-oPreferredAuthentications=none".into(),
            "-oConnectTimeout=5".into(),
            "127.0.0.1".into(),
            "true".into(),
        ];
        frame::write_frame(
            &mut guest,
            &request(&args.iter().map(|s| s.as_bytes()).collect::<Vec<_>>()),
        )
        .unwrap();
        let (_, _, code) = drain(&mut guest);
        assert_eq!(code, 255);
        responder.join().unwrap();
        served.join().unwrap();
        assert_eq!(known.exists(), answer == "yes");
    }
    drop(server);
    std::fs::remove_file(key).unwrap();
}

#[test]
fn disconnecting_with_an_unanswered_prompt_removes_it() {
    let dir = vm_dir();
    let (mut guest, host) = UnixStream::pair().unwrap();
    let approver = answer_with(dir.clone(), Decision::Approved);
    let served = broker(&dir, host);
    frame::write_frame(
        &mut guest,
        &request(&[b"sh", b"-c", b"exec \"$SSH_ASKPASS\" 'Password:'"]),
    )
    .unwrap();
    let inbox = Inbox::open(&dir).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !inbox.pending().iter().any(|p| p.prompt.is_some()) {
        assert!(Instant::now() < deadline, "no SSH prompt");
        thread::sleep(Duration::from_millis(10));
    }
    drop(guest);
    approver.join().unwrap();
    served.join().unwrap();
    assert!(!std::fs::read_dir(inbox.dir())
        .unwrap()
        .flatten()
        .any(|e| e.file_name().to_string_lossy().contains("askpass")));
}

#[test]
fn terminating_a_notification_removes_it_while_the_command_stays_alive() {
    use hostdo::approval::{Pending, Prompt};
    use hostdo::askpass::Context;
    use nix::{
        sys::signal::{kill, Signal},
        unistd::Pid,
    };
    for signal in [Signal::SIGTERM, Signal::SIGKILL] {
        let dir = vm_dir();
        let inbox = Inbox::open(&dir).unwrap();
        let parent = Pending {
            id: "notification".into(),
            vm_id: "test".into(),
            project: "test".into(),
            cwd: "/".into(),
            description: "test".into(),
            reason: "test".into(),
            command: "ssh test".into(),
            detached: false,
            prompt: None,
        };
        let context = Context::new(&inbox, &parent).unwrap();
        let watch = nix::sys::inotify::Inotify::init(
            nix::sys::inotify::InitFlags::IN_CLOEXEC | nix::sys::inotify::InitFlags::IN_NONBLOCK,
        )
        .unwrap();
        watch
            .add_watch(
                inbox.dir(),
                nix::sys::inotify::AddWatchFlags::IN_CLOSE_WRITE,
            )
            .unwrap();
        let bin = std::path::Path::new(env!("CARGO_BIN_EXE_hostdo-askpass"));
        let mut command = std::process::Command::new(bin);
        context.configure(&mut command, bin, None);
        let mut child = command
            .env("SSH_ASKPASS_PROMPT", "none")
            .arg("Touch the security key")
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let pending = loop {
            if let Some(pending) = inbox.pending().into_iter().next() {
                break pending;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("no notification");
            }
            thread::sleep(Duration::from_millis(10));
        };
        assert!(matches!(pending.prompt, Some(Prompt::Notification(_))));
        while matches!(watch.read_events(), Ok(events) if !events.is_empty()) {}
        kill(Pid::from_raw(child.id() as i32), signal).unwrap();
        loop {
            if child.try_wait().unwrap().is_some() {
                break;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("notification did not stop");
            }
            thread::sleep(Duration::from_millis(10));
        }
        if signal == Signal::SIGKILL {
            let name = std::ffi::OsString::from(format!("{}.lease", pending.id));
            assert!(watch
                .read_events()
                .unwrap()
                .iter()
                .any(|event| event.name.as_ref() == Some(&name)));
        }
        assert!(inbox.pending().is_empty());
        assert!(!inbox.answer(&pending.id, Some("synthetic")).unwrap());
        assert!(inbox.response(&pending.id).is_none());
        assert!(inbox.dir().join("notification-askpass-context").exists());
        drop(context);
    }
}

#[test]
fn answering_and_withdrawing_cannot_leave_a_response_behind() {
    use hostdo::approval::{Pending, Prompt};
    use std::sync::{Arc, Barrier};
    let dir = vm_dir();
    let inbox = Inbox::open(&dir).unwrap();
    let mut pending = Pending {
        id: "race".into(),
        vm_id: "test".into(),
        project: "test".into(),
        cwd: "/".into(),
        description: "test".into(),
        reason: "test".into(),
        command: "ssh test".into(),
        detached: false,
        prompt: Some(Prompt::Input("Password:".into())),
    };
    for index in 0..32 {
        pending.id = format!("race-{index}");
        let context = dir.join("context");
        std::fs::write(&context, "test").unwrap();
        let _live = inbox.publish_prompt(&pending, &context).unwrap();
        let barrier = Arc::new(Barrier::new(2));
        let answering = inbox.clone();
        let start = Arc::clone(&barrier);
        let id = pending.id.clone();
        let answered = thread::spawn(move || {
            start.wait();
            answering.answer(&id, Some("synthetic")).unwrap()
        });
        barrier.wait();
        inbox.withdraw(&pending.id);
        answered.join().unwrap();
        assert!(inbox.response(&pending.id).is_none());
        assert!(!inbox
            .answer(&pending.id, Some("late synthetic answer"))
            .unwrap());
        assert!(inbox.response(&pending.id).is_none());
    }
}

const INPUT_BYTES: usize = 1 << 20;

fn send_as_credited(guest: &mut UnixStream, input: &[u8]) -> (Vec<u8>, i32) {
    let mut unsent = input;
    let mut output = Vec::new();
    loop {
        match frame::read_frame::<_, HostFrame>(guest) {
            Ok(HostFrame::InputCredit(credit)) if !unsent.is_empty() => {
                let (chunk, rest) = unsent.split_at(credit.min(unsent.len()));
                unsent = rest;
                let _the_broker_may_have_left =
                    frame::write_frame(guest, &GuestFrame::Stdin(ByteBuf::from(chunk.to_vec())));
                if unsent.is_empty() {
                    let _the_broker_may_have_left =
                        frame::write_frame(guest, &GuestFrame::StdinEof);
                }
            }
            Ok(HostFrame::Stdout(data)) => output.extend_from_slice(&data),
            Ok(HostFrame::Exit(code)) => return (output, code),
            Ok(_) => {}
            Err(error) => panic!("the broker left before the command ended: {error}"),
        }
    }
}

#[test]
fn a_command_that_writes_more_than_it_reads_gets_all_of_its_input() {
    let dir = vm_dir();
    let (mut guest, host) = UnixStream::pair().expect("a socket pair");
    let approver = answer_with(dir.clone(), Decision::Approved);
    let served = broker(&dir, host);

    frame::write_frame(&mut guest, &request(&[b"od", b"-v", b"-An", b"-tx1"]))
        .expect("send the request");
    let (output, code) = send_as_credited(&mut guest, &vec![0x5a_u8; INPUT_BYTES]);

    assert_eq!(code, 0);
    let bytes_printed = output
        .split(u8::is_ascii_whitespace)
        .filter(|byte| !byte.is_empty())
        .count();
    assert_eq!(bytes_printed, INPUT_BYTES);
    approver.join().expect("the approver finished");
    served.join().expect("the broker finished");
}

#[test]
fn a_command_that_stops_reading_its_input_still_reports_its_status() {
    let dir = vm_dir();
    let (mut guest, host) = UnixStream::pair().expect("a socket pair");
    let approver = answer_with(dir.clone(), Decision::Approved);
    let served = broker(&dir, host);

    frame::write_frame(&mut guest, &request(&[b"head", b"-c", b"1"])).expect("send the request");
    let (output, code) = send_as_credited(&mut guest, &vec![0x5a_u8; INPUT_BYTES]);

    assert_eq!(code, 0);
    assert_eq!(output.len(), 1);
    approver.join().expect("the approver finished");
    served.join().expect("the broker finished");
}

fn more_than_a_pipe_holds() -> usize {
    let (pipe, _write_end) = nix::unistd::pipe().expect("a pipe");
    let capacity = nix::fcntl::fcntl(&pipe, nix::fcntl::FcntlArg::F_GETPIPE_SZ)
        .expect("the capacity of a pipe");
    usize::try_from(capacity).expect("a capacity in bytes") + 1
}

fn next_credit(guest: &mut UnixStream) -> usize {
    loop {
        match frame::read_frame::<_, HostFrame>(guest).expect("credit for more input") {
            HostFrame::InputCredit(credit) => return credit,
            HostFrame::Started => {}
            other => panic!("expected credit for input, got {other:?}"),
        }
    }
}

#[test]
fn a_signal_reaches_a_command_that_does_not_read_its_input() {
    let dir = vm_dir();
    let (mut guest, host) = UnixStream::pair().expect("a socket pair");
    guest
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("a limit on waiting for the broker");
    let approver = answer_with(dir.clone(), Decision::Approved);
    let served = broker(&dir, host);

    frame::write_frame(&mut guest, &request(&[b"sleep", b"60"])).expect("send the request");
    let mut unsent = more_than_a_pipe_holds();
    while unsent > 0 {
        let chunk = next_credit(&mut guest).min(unsent);
        frame::write_frame(
            &mut guest,
            &GuestFrame::Stdin(ByteBuf::from(vec![0; chunk])),
        )
        .expect("send input");
        unsent -= chunk;
    }
    frame::write_frame(&mut guest, &GuestFrame::Signal(libc_sigterm())).expect("send the signal");

    let (_, _, code) = drain(&mut guest);
    assert_eq!(code, 128 + libc_sigterm());
    approver.join().expect("the approver finished");
    served.join().expect("the broker finished");
}

#[test]
fn input_sent_without_credit_ends_the_command_and_is_reported() {
    let dir = vm_dir();
    let (mut guest, mut host) = UnixStream::pair().expect("a socket pair");
    let approver = answer_with(dir.clone(), Decision::Approved);
    let config = config(&dir, None);
    let inbox = Inbox::open(&dir).expect("open the request directory");
    let served =
        thread::spawn(move || serve(&config, &inbox, &Live::default(), &mut host, "request"));

    let pid_file = dir.join("pid");
    frame::write_frame(
        &mut guest,
        &request(&[
            b"sh",
            b"-c",
            format!("echo $$ > {}; exec sleep 120", pid_file.display()).as_bytes(),
        ]),
    )
    .expect("send the request");
    let credit = next_credit(&mut guest);
    let pid = wait_for_pid(&pid_file);
    frame::write_frame(
        &mut guest,
        &GuestFrame::Stdin(ByteBuf::from(vec![0; credit + 1])),
    )
    .expect("send input");

    let refused = served
        .join()
        .expect("the broker finished")
        .expect_err("input without credit was accepted");
    assert_eq!(refused.kind(), std::io::ErrorKind::InvalidData);
    assert!(
        !alive(pid),
        "the command outlived the connection that was refused"
    );
    approver.join().expect("the approver finished");
}

#[test]
fn a_frame_sent_before_the_answer_does_not_withdraw_the_request() {
    let dir = vm_dir();
    let (mut guest, host) = UnixStream::pair().expect("a socket pair");
    let served = broker(&dir, host);

    frame::write_frame(&mut guest, &request(&[b"true"])).expect("send the request");
    frame::write_frame(
        &mut guest,
        &GuestFrame::Winsize {
            rows: 40,
            cols: 120,
        },
    )
    .expect("send the window size");
    let approver = answer_with(dir.clone(), Decision::Approved);
    let (_, _, code) = drain(&mut guest);

    assert_eq!(code, 0);
    approver.join().expect("the approver finished");
    served.join().expect("the broker finished");
}

#[test]
fn a_starting_broker_withdraws_the_commands_an_earlier_broker_left() {
    use hostdo::approval::{Pending, Prompt};
    let dir = vm_dir();
    let inbox = Inbox::open(&dir).unwrap();
    let command = Pending {
        id: "left-behind".into(),
        vm_id: "test".into(),
        project: "test".into(),
        cwd: "/".into(),
        description: "test".into(),
        reason: "test".into(),
        command: "true".into(),
        detached: false,
        prompt: None,
    };
    inbox.publish(&command).unwrap();
    let prompt = Pending {
        id: "still-asked".into(),
        prompt: Some(Prompt::Input("Password:".into())),
        ..command
    };
    let context = dir.join("context");
    std::fs::write(&context, "test").unwrap();
    let _asking = inbox.publish_prompt(&prompt, &context).unwrap();

    inbox.withdraw_commands();

    let waiting: Vec<String> = inbox
        .pending()
        .into_iter()
        .map(|pending| pending.id)
        .collect();
    assert_eq!(waiting, [prompt.id]);
}

fn approval_server(dir: &Path) -> (std::os::unix::net::UnixListener, PathBuf) {
    let path = dir.join("approval.sock");
    let listener =
        std::os::unix::net::UnixListener::bind(&path).expect("listen on the approval socket");
    (listener, path)
}

fn next_request(
    listener: &std::os::unix::net::UnixListener,
) -> (UnixStream, hostdo::approval::Pending) {
    use std::io::BufRead;
    let (stream, _) = listener.accept().expect("accept a request");
    let mut line = String::new();
    std::io::BufReader::new(&stream)
        .read_line(&mut line)
        .expect("read the request line");
    let pending = serde_json::from_str(&line).expect("the request line is a pending request");
    (stream, pending)
}

fn reply(mut stream: UnixStream, line: &[u8]) {
    use std::io::Write;
    stream.write_all(line).expect("send the reply");
}

fn inbox_files(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir.join("hostdo"))
        .expect("list the request directory")
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".json") || name.contains("askpass"))
        .collect()
}

#[test]
fn an_approval_over_the_approval_socket_runs_the_command_without_an_inbox_request() {
    let dir = vm_dir();
    let (listener, server) = approval_server(&dir);
    let (mut guest, host) = UnixStream::pair().expect("a socket pair");
    let approver = thread::spawn(move || {
        let (stream, pending) = next_request(&listener);
        assert_eq!(pending.command, "sh -c 'printf ready; exit 7'");
        assert_eq!(pending.description, "Say something");
        assert!(pending.prompt.is_none());
        reply(stream, b"{\"approved\": true}\n");
    });
    let served = broker_asking(&dir, host, &server);

    frame::write_frame(
        &mut guest,
        &request(&[b"sh", b"-c", b"printf ready; exit 7"]),
    )
    .expect("send the request");
    let (_, output, code) = drain(&mut guest);

    assert_eq!(output, b"ready");
    assert_eq!(code, 7);
    approver.join().expect("the approver finished");
    served.join().expect("the broker finished");
    assert_eq!(inbox_files(&dir), Vec::<String>::new());
}

#[test]
fn status_lines_from_the_approval_server_reach_the_guest_before_the_start() {
    let dir = vm_dir();
    let (listener, server) = approval_server(&dir);
    let (mut guest, host) = UnixStream::pair().expect("a socket pair");
    let approver = thread::spawn(move || {
        let (stream, _) = next_request(&listener);
        reply(
            stream,
            b"{\"status\": \"queued\"}\n\
              {\"status\": \"delivered\", \"message\": \"Shown to the user\"}\n\
              {\"approved\": true}\n",
        );
    });
    let served = broker_asking(&dir, host, &server);

    frame::write_frame(&mut guest, &request(&[b"sh", b"-c", b"exit 4"])).expect("send the request");
    let (frames, _, code) = drain(&mut guest);

    assert!(
        matches!(
            frames.as_slice(),
            [HostFrame::Status(queued), HostFrame::Status(delivered), HostFrame::Started, ..]
                if queued == "queued" && delivered == "Shown to the user"
        ),
        "{frames:?}"
    );
    assert_eq!(code, 4);
    approver.join().expect("the approver finished");
    served.join().expect("the broker finished");
}

// Status lines carrying many times what the guest and approval sockets buffer together, so a broker
// that waits for the guest to read them stops reading the approval socket long before the end.
fn status_burst() -> Vec<u8> {
    use nix::sys::socket::{getsockopt, sockopt};
    let (probe, _peer) = UnixStream::pair().expect("a socket pair");
    let buffered = getsockopt(&probe, sockopt::SndBuf).expect("the send buffer size")
        + getsockopt(&probe, sockopt::RcvBuf).expect("the receive buffer size");
    let padding = "x".repeat(1024);
    let mut burst = Vec::new();
    for index in 0.. {
        if burst.len() > 8 * buffered {
            break;
        }
        burst.extend_from_slice(
            format!("{{\"status\": \"queued\", \"message\": \"update {index} {padding}\"}}\n")
                .as_bytes(),
        );
    }
    burst
}

fn update_number(message: &str) -> usize {
    message
        .strip_prefix("update ")
        .and_then(|rest| rest.split(' ').next())
        .and_then(|number| number.parse().ok())
        .unwrap_or_else(|| panic!("{message:?} is not a status from the burst"))
}

fn burst_to_a_stalled_guest(
    listener: std::os::unix::net::UnixListener,
    burst_sent: std::sync::mpsc::Sender<()>,
    after_burst: impl FnOnce(UnixStream) -> std::io::Result<usize> + Send + 'static,
) -> thread::JoinHandle<std::io::Result<usize>> {
    thread::spawn(move || {
        use std::io::Write;
        let (mut stream, _) = next_request(&listener);
        stream.write_all(&status_burst()).expect("send the burst");
        burst_sent.send(()).expect("report the burst");
        after_burst(stream)
    })
}

const BURST_DEADLINE: Duration = Duration::from_secs(60);

#[test]
fn a_guest_that_stops_reading_during_a_status_burst_gets_its_verdict_when_it_resumes() {
    let dir = vm_dir();
    let (listener, server) = approval_server(&dir);
    let (mut guest, host) = UnixStream::pair().expect("a socket pair");
    let (burst_sent, burst_arrived) = std::sync::mpsc::channel();
    let approver = burst_to_a_stalled_guest(listener, burst_sent, |stream| {
        reply(stream, b"{\"approved\": true}\n");
        Ok(0)
    });
    let served = broker_asking(&dir, host, &server);

    frame::write_frame(&mut guest, &request(&[b"sh", b"-c", b"exit 6"])).expect("send the request");
    burst_arrived
        .recv_timeout(BURST_DEADLINE)
        .expect("the broker kept reading the approval socket while the guest did not read");
    let (frames, _, code) = drain(&mut guest);

    let started = frames
        .iter()
        .position(|frame| matches!(frame, HostFrame::Started))
        .unwrap_or_else(|| panic!("the command never started: {frames:?}"));
    let updates: Vec<usize> = frames[..started]
        .iter()
        .map(|frame| match frame {
            HostFrame::Status(message) => update_number(message),
            other => panic!("expected a status before the start, got {other:?}"),
        })
        .collect();
    assert!(!updates.is_empty(), "no status reached the guest");
    assert!(
        updates.windows(2).all(|pair| pair[0] < pair[1]),
        "statuses arrived out of order: {updates:?}"
    );
    assert_eq!(code, 6);
    approver
        .join()
        .expect("the approver finished")
        .expect("the approver replied");
    served.join().expect("the broker finished");
}

#[test]
fn a_guest_that_closes_during_a_status_burst_cancels_its_request() {
    let dir = vm_dir();
    let (listener, server) = approval_server(&dir);
    let (mut guest, host) = UnixStream::pair().expect("a socket pair");
    let (burst_sent, burst_arrived) = std::sync::mpsc::channel();
    let approver = burst_to_a_stalled_guest(listener, burst_sent, |mut stream| {
        let mut byte = [0u8; 1];
        stream.read(&mut byte)
    });
    let served = broker_asking(&dir, host, &server);

    frame::write_frame(&mut guest, &request(&[b"true"])).expect("send the request");
    burst_arrived
        .recv_timeout(BURST_DEADLINE)
        .expect("the broker kept reading the approval socket while the guest did not read");
    drop(guest);

    // Closing with status lines still unread resets the connection instead of ending it.
    let closed = approver.join().expect("the approver finished");
    assert!(
        matches!(&closed, Ok(0))
            || matches!(&closed, Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset),
        "the broker kept the request open: {closed:?}"
    );
    served.join().expect("the broker finished");
}

#[test]
fn a_denial_over_the_approval_socket_reaches_the_guest() {
    let dir = vm_dir();
    let (listener, server) = approval_server(&dir);
    let (mut guest, host) = UnixStream::pair().expect("a socket pair");
    let approver = thread::spawn(move || {
        let (stream, _) = next_request(&listener);
        reply(
            stream,
            b"{\"approved\": false, \"reason\": \"review first\"}\n",
        );
    });
    let served = broker_asking(&dir, host, &server);

    let witness = dir.join("ran");
    frame::write_frame(
        &mut guest,
        &request(&[
            b"sh",
            b"-c",
            format!("touch {}", witness.display()).as_bytes(),
        ]),
    )
    .expect("send the request");
    let (frames, _, _) = drain(&mut guest);

    assert!(matches!(
        frames.first(),
        Some(HostFrame::Denied { reason: Some(reason) }) if reason == "review first"
    ));
    assert!(!witness.exists(), "a denied command left a trace behind");
    approver.join().expect("the approver finished");
    served.join().expect("the broker finished");
}

#[test]
fn an_unreachable_approval_server_fails_the_command_without_running_it() {
    let dir = vm_dir();
    let (mut guest, host) = UnixStream::pair().expect("a socket pair");
    let served = broker_asking(&dir, host, &dir.join("nobody-listens.sock"));

    let witness = dir.join("ran");
    frame::write_frame(
        &mut guest,
        &request(&[
            b"sh",
            b"-c",
            format!("touch {}", witness.display()).as_bytes(),
        ]),
    )
    .expect("send the request");
    let (frames, _, _) = drain(&mut guest);

    assert!(matches!(frames.first(), Some(HostFrame::Failed(_))));
    assert!(!witness.exists(), "an unapproved command ran");
    served.join().expect("the broker finished");
    assert_eq!(inbox_files(&dir), Vec::<String>::new());
}

#[test]
fn an_approval_server_that_hangs_up_fails_the_command_without_running_it() {
    let dir = vm_dir();
    let (listener, server) = approval_server(&dir);
    let (mut guest, host) = UnixStream::pair().expect("a socket pair");
    let approver = thread::spawn(move || drop(next_request(&listener)));
    let served = broker_asking(&dir, host, &server);

    let witness = dir.join("ran");
    frame::write_frame(
        &mut guest,
        &request(&[
            b"sh",
            b"-c",
            format!("touch {}", witness.display()).as_bytes(),
        ]),
    )
    .expect("send the request");
    let (frames, _, _) = drain(&mut guest);

    assert!(matches!(frames.first(), Some(HostFrame::Failed(_))));
    assert!(!witness.exists(), "an unapproved command ran");
    approver.join().expect("the approver finished");
    served.join().expect("the broker finished");
}

#[test]
fn a_guest_that_leaves_cancels_its_request_on_the_approval_socket() {
    let dir = vm_dir();
    let (listener, server) = approval_server(&dir);
    let (mut guest, host) = UnixStream::pair().expect("a socket pair");
    let (asked, request_arrived) = std::sync::mpsc::channel();
    let approver = thread::spawn(move || {
        let (mut stream, _) = next_request(&listener);
        asked.send(()).expect("report the request");
        let mut byte = [0u8; 1];
        stream
            .read(&mut byte)
            .expect("wait for the broker to leave")
    });
    let served = broker_asking(&dir, host, &server);

    frame::write_frame(&mut guest, &request(&[b"true"])).expect("send the request");
    request_arrived.recv().expect("the request arrived");
    drop(guest);

    assert_eq!(approver.join().expect("the approver finished"), 0);
    served.join().expect("the broker finished");
}

struct SocketPrompt {
    script: &'static [u8],
    text: &'static str,
    needs_answer: bool,
    reply: &'static [u8],
    output: &'static [u8],
    code: i32,
}

#[test]
fn askpass_prompts_go_over_the_approval_socket() {
    let prompts = [
        SocketPrompt {
            script: b"\"$SSH_ASKPASS\" 'Password:'",
            text: "Password:",
            needs_answer: true,
            reply: b"{\"answer\": \"yes\"}\n",
            output: b"yes\n",
            code: 0,
        },
        SocketPrompt {
            script: b"\"$SSH_ASKPASS\" 'Password:'",
            text: "Password:",
            needs_answer: true,
            reply:
                b"{\"status\": \"queued\"}\n{\"status\": \"delivered\"}\n{\"answer\": \"yes\"}\n",
            output: b"yes\n",
            code: 0,
        },
        SocketPrompt {
            script: b"\"$SSH_ASKPASS\" 'Password:'",
            text: "Password:",
            needs_answer: true,
            reply: b"{\"approved\": false}\n",
            output: b"",
            code: 1,
        },
        SocketPrompt {
            script: b"SSH_ASKPASS_PROMPT=none \"$SSH_ASKPASS\" 'Touch the security key'",
            text: "Touch the security key",
            needs_answer: false,
            reply: b"{\"acknowledged\": true}\n",
            output: b"",
            code: 0,
        },
    ];
    for prompt in prompts {
        let dir = vm_dir();
        let (listener, server) = approval_server(&dir);
        let (mut guest, host) = UnixStream::pair().expect("a socket pair");
        let approver = thread::spawn(move || {
            let (command, _) = next_request(&listener);
            reply(command, b"{\"approved\": true}\n");
            let (asked, pending) = next_request(&listener);
            assert_eq!(pending.description, "Say something");
            let shown = pending.prompt.expect("the helper sent its prompt");
            assert_eq!(shown.text(), prompt.text);
            assert_eq!(shown.needs_answer(), prompt.needs_answer);
            reply(asked, prompt.reply);
        });
        let served = broker_asking(&dir, host, &server);

        frame::write_frame(&mut guest, &request(&[b"sh", b"-c", prompt.script]))
            .expect("send the request");
        let (_, output, code) = drain(&mut guest);

        assert_eq!(output, prompt.output);
        assert_eq!(code, prompt.code);
        approver.join().expect("the approver finished");
        served.join().expect("the broker finished");
        assert_eq!(inbox_files(&dir), Vec::<String>::new());
    }
}

#[test]
fn a_guest_that_leaves_cancels_its_askpass_prompt_on_the_approval_socket() {
    let dir = vm_dir();
    let (listener, server) = approval_server(&dir);
    let (mut guest, host) = UnixStream::pair().expect("a socket pair");
    let (asked, prompt_arrived) = std::sync::mpsc::channel();
    let approver = thread::spawn(move || {
        let (command, _) = next_request(&listener);
        reply(command, b"{\"approved\": true}\n");
        let (mut prompt, _) = next_request(&listener);
        asked.send(()).expect("report the prompt");
        let mut byte = [0u8; 1];
        prompt
            .read(&mut byte)
            .expect("wait for the helper to leave")
    });
    let served = broker_asking(&dir, host, &server);

    frame::write_frame(
        &mut guest,
        &request(&[b"sh", b"-c", b"exec \"$SSH_ASKPASS\" 'Password:'"]),
    )
    .expect("send the request");
    prompt_arrived.recv().expect("the prompt arrived");
    drop(guest);

    assert_eq!(approver.join().expect("the approver finished"), 0);
    served.join().expect("the broker finished");
    assert_eq!(inbox_files(&dir), Vec::<String>::new());
}
