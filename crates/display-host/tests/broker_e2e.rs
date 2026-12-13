// SPDX-License-Identifier: MIT

//! End-to-end tests for `isolated-vm-display-broker`, `wp_security_context_v1`,
//! `bind-seqpacket`, and the real `isolated-vm-display-host` binary.

#![forbid(unsafe_code)]

use std::error::Error;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use hostdo::approval::Pending;
use isolated_vm_display_host::broker::{Broker, BrokerConfig};
use isolated_vm_display_wire::broker_control::{decode_line, encode_line};
use isolated_vm_display_wire::policy::{ControlReply, ControlRequest, ControlStatus, DisplayPolicy};
use isolated_vm_display_wire::vsock_proto::{
    encode_frame, FrameReader, GuestToHost, HostToGuest, PROTOCOL_VERSION,
};
use isolated_vm_display_wire::wayland::schema::security_context;
use isolated_vm_display_wire::wayland::wire::{
    ArgReader, ArgWriter, WireMessage, WireReader, WireWriter,
};
use isolated_vm_display_wire::{FlushStatus, ReadStatus};
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use rustix::io::Errno;
use rustix::net::{
    connect, sockopt, socket_with, AddressFamily, SocketAddrUnix, SocketFlags, SocketType,
};

const TEST_IO_TIMEOUT: Duration = Duration::from_secs(5);

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Result<Self, Box<dyn Error>> {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "ivm-display-host-{tag}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let res = fs::remove_dir_all(&self.path);
        drop(res);
    }
}

fn poll_with_timeout(
    fd: BorrowedFd<'_>,
    events: PollFlags,
    deadline: Instant,
    what: &str,
) -> Result<(), Box<dyn Error>> {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(format!("timed out waiting for {what}").into());
        }
        let timeout = Timespec {
            tv_sec: i64::try_from(remaining.as_secs())?,
            tv_nsec: i64::from(remaining.subsec_nanos()),
        };
        let mut fds = [PollFd::new(&fd, events)];
        match poll(&mut fds, Some(&timeout)) {
            Ok(0) => return Err(format!("timed out waiting for {what}").into()),
            Ok(_) => return Ok(()),
            Err(Errno::INTR) => {}
            Err(err) => return Err(io::Error::from(err).into()),
        }
    }
}

fn send_control(sock: &Path, req: ControlRequest) -> Result<ControlReply, Box<dyn Error>> {
    let mut stream = UnixStream::connect(sock)?;
    stream.set_read_timeout(Some(TEST_IO_TIMEOUT))?;
    stream.set_write_timeout(Some(TEST_IO_TIMEOUT))?;
    let line = encode_line(&req)?;
    stream.write_all(&line)?;
    let mut reply_line = String::new();
    let mut reader = BufReader::new(stream);
    let n = reader.read_line(&mut reply_line)?;
    assert!(n > 0, "control socket returned empty reply");
    Ok(decode_line(reply_line.as_bytes())?)
}

fn flush_wire(writer: &mut WireWriter, stream: &UnixStream) -> Result<(), Box<dyn Error>> {
    let deadline = Instant::now() + TEST_IO_TIMEOUT;
    loop {
        match writer.flush(stream.as_fd())? {
            FlushStatus::Drained => return Ok(()),
            FlushStatus::WouldBlock => {
                poll_with_timeout(
                    stream.as_fd(),
                    PollFlags::OUT,
                    deadline,
                    "mock compositor socket writable",
                )?;
            }
        }
    }
}

fn read_wire_msg(
    reader: &mut WireReader,
    stream: &UnixStream,
    expected_fds: usize,
) -> Result<WireMessage, Box<dyn Error>> {
    let deadline = Instant::now() + TEST_IO_TIMEOUT;
    loop {
        if let Some(msg) = reader.pop_message(expected_fds)? {
            return Ok(msg);
        }
        match reader.read_from(stream.as_fd())? {
            ReadStatus::Progress(_) => {}
            ReadStatus::WouldBlock => {
                poll_with_timeout(
                    stream.as_fd(),
                    PollFlags::IN,
                    deadline,
                    "mock compositor Wayland message",
                )?;
            }
            ReadStatus::Eof => {
                if let Some(msg) = reader.pop_message(expected_fds)? {
                    return Ok(msg);
                }
                return Err("mock compositor read EOF".into());
            }
        }
    }
}

fn expect_wire_eof(reader: &mut WireReader, stream: &UnixStream) -> Result<(), Box<dyn Error>> {
    if reader.buffered_bytes() > 0 {
        return Err(format!(
            "denied client must not forward commit, found {} buffered bytes",
            reader.buffered_bytes()
        )
        .into());
    }
    let deadline = Instant::now() + TEST_IO_TIMEOUT;
    loop {
        match reader.read_from(stream.as_fd())? {
            ReadStatus::Eof => return Ok(()),
            ReadStatus::Progress(n) => {
                return Err(format!(
                    "denied client must not forward commit, received {n} unexpected bytes"
                )
                .into());
            }
            ReadStatus::WouldBlock => {
                poll_with_timeout(
                    stream.as_fd(),
                    PollFlags::IN,
                    deadline,
                    "denied client disconnect",
                )?;
            }
        }
    }
}

/// Spawns a minimal mock Wayland compositor that handles `wl_display.get_registry`,
/// `wl_display.sync`, and optionally `wp_security_context_manager_v1`.
fn spawn_secctx_probe_compositor(
    wayland_path: &Path,
    advertise_secctx: bool,
) -> Result<thread::JoinHandle<Result<(), String>>, Box<dyn Error>> {
    let listener = UnixListener::bind(wayland_path)?;
    let handle = thread::spawn(move || -> Result<(), String> {
        let (stream, _) = listener.accept().map_err(|e| e.to_string())?;
        stream.set_nonblocking(true).map_err(|e| e.to_string())?;
        let mut reader = WireReader::new();
        let mut writer = WireWriter::new();

        // get_registry(2)
        let reg = read_wire_msg(&mut reader, &stream, 0).map_err(|e| e.to_string())?;
        assert_eq!((reg.object_id, reg.opcode), (1, 1));
        // sync(3)
        let sync1 = read_wire_msg(&mut reader, &stream, 0).map_err(|e| e.to_string())?;
        assert_eq!((sync1.object_id, sync1.opcode), (1, 0));

        if advertise_secctx {
            let mut g = ArgWriter::new();
            g.write_u32(1);
            g.write_string(security_context::MANAGER_INTERFACE)
                .map_err(|e| e.to_string())?;
            g.write_u32(1);
            writer
                .enqueue(WireMessage {
                    object_id: 2,
                    opcode: 0,
                    payload: g.into_bytes(),
                    fds: Vec::new(),
                })
                .map_err(|e| e.to_string())?;
        }
        let mut done1 = ArgWriter::new();
        done1.write_u32(1);
        writer
            .enqueue(WireMessage {
                object_id: 3,
                opcode: 0,
                payload: done1.into_bytes(),
                fds: Vec::new(),
            })
            .map_err(|e| e.to_string())?;
        flush_wire(&mut writer, &stream).map_err(|e| e.to_string())?;

        if !advertise_secctx {
            return Ok(());
        }

        // Expect bind(1, wp_security_context_manager_v1, 1, 4)
        let bind_msg = read_wire_msg(&mut reader, &stream, 0).map_err(|e| e.to_string())?;
        assert_eq!((bind_msg.object_id, bind_msg.opcode), (2, 0));

        // create_listener(5, listen_fd, close_rx)
        let cl = read_wire_msg(&mut reader, &stream, 2).map_err(|e| e.to_string())?;
        assert_eq!(
            (cl.object_id, cl.opcode),
            (4, security_context::MANAGER_REQ_CREATE_LISTENER)
        );
        assert_eq!(cl.fds.len(), 2);

        // set_sandbox_engine, set_app_id, set_instance_id, commit, destroy(ctx), destroy(mgr), sync(6)
        for _ in 0..6 {
            let _msg = read_wire_msg(&mut reader, &stream, 0).map_err(|e| e.to_string())?;
        }
        let sync2 = read_wire_msg(&mut reader, &stream, 0).map_err(|e| e.to_string())?;
        assert_eq!((sync2.object_id, sync2.opcode), (1, 0));

        let mut done2 = ArgWriter::new();
        done2.write_u32(2);
        writer
            .enqueue(WireMessage {
                object_id: 6,
                opcode: 0,
                payload: done2.into_bytes(),
                fds: Vec::new(),
            })
            .map_err(|e| e.to_string())?;
        flush_wire(&mut writer, &stream).map_err(|e| e.to_string())?;
        Ok(())
    });
    Ok(handle)
}

#[test]
fn bind_seqpacket_creates_0600_seqpacket_and_passes_fd() -> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("seqpacket")?;
    let sock_path = dir.path().join("redeem.sock");
    let broker_bin = env!("CARGO_BIN_EXE_isolated-vm-display-broker");

    // Launch `bind-seqpacket` wrapping a child that prints the substituted fd number and stays
    // alive briefly while we verify permissions and SOCK_SEQPACKET connectivity.
    let mut child = Command::new(broker_bin)
        .arg("bind-seqpacket")
        .arg(&sock_path)
        .arg("--")
        .arg("sh")
        .arg("-c")
        .arg("echo FD=$1; sleep 1")
        .arg("probe")
        .arg("{FD}")
        .stdout(std::process::Stdio::piped())
        .spawn()?;

    let mut stdout = child
        .stdout
        .take()
        .ok_or("child stdout should be piped")?;
    let mut line = String::new();
    let mut reader = BufReader::new(&mut stdout);
    let n = reader.read_line(&mut line)?;
    assert!(n > 0);
    let fd_str = line
        .trim()
        .strip_prefix("FD=")
        .ok_or("expected FD=<num> output")?;
    let fd_num: i32 = fd_str.parse()?;
    assert!(fd_num >= 3, "expected inherited fd >= 3, got {fd_num}");

    // Verify filesystem mode is strictly 0600.
    let mode = fs::symlink_metadata(&sock_path)?.permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "seqpacket socket must be mode 0600");

    // Verify connecting as AF_UNIX SOCK_SEQPACKET succeeds and socket type matches.
    let client = socket_with(
        AddressFamily::UNIX,
        SocketType::SEQPACKET,
        SocketFlags::CLOEXEC,
        None,
    )?;
    let addr = SocketAddrUnix::new(&sock_path)?;
    connect(&client, &addr)?;
    assert_eq!(sockopt::socket_type(&client)?, SocketType::SEQPACKET);

    let kill_res = child.kill();
    drop(kill_res);
    let status = child.wait()?;
    let _code = status.code();
    Ok(())
}

fn assert_status(
    ctrl_path: &Path,
    req: ControlRequest,
    policy: DisplayPolicy,
    active_clients: usize,
    security_context: bool,
) -> Result<(), Box<dyn Error>> {
    let reply = send_control(ctrl_path, req)?;
    assert_eq!(
        reply,
        ControlReply::Status(ControlStatus {
            policy,
            active_clients,
            has_gpu_redeem: false,
            security_context,
        })
    );
    Ok(())
}

#[test]
fn broker_control_socket_status_and_policy_transitions() -> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("broker-ctrl")?;
    let vm_dir = dir.path().join("vm");
    let wayland_path = dir.path().join("wayland-0");
    let vsock_unix = dir.path().join("vsock.sock");

    let comp_handle = spawn_secctx_probe_compositor(&wayland_path, true)?;

    let config = BrokerConfig {
        vm_dir: vm_dir.clone(),
        vm_id: String::from("vm-ctrl"),
        project: String::from("/srv/project"),
        cid: 42,
        port: 7000,
        initial_policy: DisplayPolicy::Off,
        display_host_bin: PathBuf::from(env!("CARGO_BIN_EXE_isolated-vm-display-host")),
        bwrap_bin: None,
        wayland_socket: Some(wayland_path),
        redeem_socket: None,
        vsock_unix_socket: Some(vsock_unix.clone()),
        approval_socket: None,
    };

    let (mut broker, shutdown) = Broker::new(config)?;
    let ctrl_path = broker.control_socket_path().to_path_buf();

    // Control socket must have mode 0600.
    let ctrl_mode = fs::symlink_metadata(&ctrl_path)?.permissions().mode() & 0o777;
    assert_eq!(ctrl_mode, 0o600);

    let broker_thread = thread::spawn(move || broker.run());

    assert_status(&ctrl_path, ControlRequest::Status, DisplayPolicy::Off, 0, false)?;
    assert!(!vsock_unix.exists(), "off policy must not bind guest listener");

    // Off -> Ask binds guest listener and establishes wp_security_context_v1!
    assert_status(
        &ctrl_path,
        ControlRequest::Set {
            policy: DisplayPolicy::Ask,
        },
        DisplayPolicy::Ask,
        0,
        true,
    )?;
    assert!(vsock_unix.exists());
    assert!(vm_dir.join("wayland-secctx.sock").exists());

    // Ask -> Hide -> On -> Off.
    assert_status(
        &ctrl_path,
        ControlRequest::Set {
            policy: DisplayPolicy::Hide,
        },
        DisplayPolicy::Hide,
        0,
        true,
    )?;
    assert_status(
        &ctrl_path,
        ControlRequest::Set {
            policy: DisplayPolicy::On,
        },
        DisplayPolicy::On,
        0,
        true,
    )?;
    assert_status(
        &ctrl_path,
        ControlRequest::Set {
            policy: DisplayPolicy::Off,
        },
        DisplayPolicy::Off,
        0,
        false,
    )?;
    assert!(!vsock_unix.exists());
    assert!(!vm_dir.join("wayland-secctx.sock").exists());

    shutdown.trigger();
    match broker_thread.join() {
        Ok(Ok(())) => {}
        Ok(Err(err)) => return Err(err.into()),
        Err(_) => return Err("broker thread panicked".into()),
    }
    match comp_handle.join() {
        Ok(Ok(())) => Ok(()),
        Ok(Err(msg)) => Err(msg.into()),
        Err(_) => Err("mock compositor thread panicked".into()),
    }
}

fn guest_write(stream: &mut UnixStream, msg: &GuestToHost) -> Result<(), Box<dyn Error>> {
    let bytes = encode_frame(msg)?;
    stream.write_all(&bytes)?;
    Ok(())
}

fn guest_read(stream: &mut UnixStream, reader: &mut FrameReader) -> Result<HostToGuest, Box<dyn Error>> {
    loop {
        if let Some(msg) = reader.next_message::<HostToGuest>()? {
            return Ok(msg);
        }
        let mut buf = [0u8; 4096];
        let n = stream.read(&mut buf)?;
        if n == 0 {
            return Err("guest e2e stream hit EOF".into());
        }
        reader.push_bytes(&buf[..n]);
    }
}

type WorkerHandle<T = ()> = thread::JoinHandle<Result<T, String>>;

fn spawn_e2e_compositor(
    wayland_path: &Path,
) -> Result<(mpsc::Receiver<String>, WorkerHandle), Box<dyn Error>> {
    let wayland_listener = UnixListener::bind(wayland_path)?;
    let (commit_tx, commit_rx) = mpsc::channel::<String>();
    let handle = thread::spawn(move || -> Result<(), String> {
        // Connection 0: broker's secctx probe (advertises no security context).
        {
            let (stream, _) = wayland_listener.accept().map_err(|e| e.to_string())?;
            stream.set_nonblocking(true).map_err(|e| e.to_string())?;
            let mut r = WireReader::new();
            let mut w = WireWriter::new();
            let _reg = read_wire_msg(&mut r, &stream, 0).map_err(|e| e.to_string())?;
            let _sync = read_wire_msg(&mut r, &stream, 0).map_err(|e| e.to_string())?;
            let mut done = ArgWriter::new();
            done.write_u32(1);
            w.enqueue(WireMessage {
                object_id: 3,
                opcode: 0,
                payload: done.into_bytes(),
                fds: Vec::new(),
            })
            .map_err(|e| e.to_string())?;
            flush_wire(&mut w, &stream).map_err(|e| e.to_string())?;
        }

        // Handle 2 display-host client connections (client 1 approved, client 2 denied).
        // Keep client 1's compositor connection open until policy transitions to Off so the
        // broker still observes client 1 as active while client 2 is denied and exits.
        let mut approved_conn: Option<(UnixStream, WireReader)> = None;
        for client_idx in 0..2 {
            let (stream, _) = wayland_listener.accept().map_err(|e| e.to_string())?;
            stream.set_nonblocking(true).map_err(|e| e.to_string())?;
            let mut r = WireReader::new();
            let mut w = WireWriter::new();

            let _reg = read_wire_msg(&mut r, &stream, 0).map_err(|e| e.to_string())?;
            for (name, iface, ver) in [
                (1u32, "wl_compositor", 5u32),
                (2, "xdg_wm_base", 5),
                (3, "wl_shm", 2),
            ] {
                let mut g = ArgWriter::new();
                g.write_u32(name);
                g.write_string(iface).map_err(|e| e.to_string())?;
                g.write_u32(ver);
                w.enqueue(WireMessage {
                    object_id: 2,
                    opcode: 0,
                    payload: g.into_bytes(),
                    fds: Vec::new(),
                })
                .map_err(|e| e.to_string())?;
            }
            flush_wire(&mut w, &stream).map_err(|e| e.to_string())?;

            // Expect: 3 binds, create_surface, get_xdg_surface, get_toplevel, set_title,
            // create_pool (1 fd), create_buffer, attach
            let mut last_title = String::new();
            for step in 0..10 {
                let fds = usize::from(step == 7);
                let msg = read_wire_msg(&mut r, &stream, fds).map_err(|e| e.to_string())?;
                if msg.object_id == 8 && msg.opcode == 2 {
                    let mut args = ArgReader::new(&msg.payload);
                    args.read_string()
                        .map_err(|e| e.to_string())?
                        .clone_into(&mut last_title);
                }
            }

            if client_idx == 0 {
                let commit = read_wire_msg(&mut r, &stream, 0).map_err(|e| e.to_string())?;
                assert_eq!((commit.object_id, commit.opcode), (6, 6));
                commit_tx.send(last_title).map_err(|e| e.to_string())?;
                approved_conn = Some((stream, r));
            } else {
                expect_wire_eof(&mut r, &stream).map_err(|e| e.to_string())?;
            }
        }
        if let Some((stream, mut r)) = approved_conn {
            expect_wire_eof(&mut r, &stream).map_err(|e| e.to_string())?;
        }
        Ok(())
    });
    Ok((commit_rx, handle))
}

fn spawn_mock_approval_server(
    approval_sock: &Path,
) -> Result<WorkerHandle<Vec<Pending>>, Box<dyn Error>> {
    let approval_listener = UnixListener::bind(approval_sock)?;
    let handle = thread::spawn(move || -> Result<Vec<Pending>, String> {
        let mut seen = Vec::new();
        for approve in [true, false] {
            let (mut stream, _) = approval_listener.accept().map_err(|e| e.to_string())?;
            stream
                .set_read_timeout(Some(TEST_IO_TIMEOUT))
                .map_err(|e| e.to_string())?;
            stream
                .set_write_timeout(Some(TEST_IO_TIMEOUT))
                .map_err(|e| e.to_string())?;
            let mut line = String::new();
            let mut reader = BufReader::new(&stream);
            let n = reader.read_line(&mut line).map_err(|e| e.to_string())?;
            assert!(n > 0);
            let pending: Pending = serde_json::from_str(&line).map_err(|e| e.to_string())?;
            seen.push(pending);
            if approve {
                stream
                    .write_all(b"{\"approved\": true}\n")
                    .map_err(|e| e.to_string())?;
            } else {
                stream
                    .write_all(b"{\"approved\": false, \"reason\": \"nope\"}\n")
                    .map_err(|e| e.to_string())?;
            }
        }
        Ok(seen)
    });
    Ok(handle)
}

fn guest_send_wl(
    g: &mut UnixStream,
    object_id: u32,
    opcode: u16,
    payload: Vec<u8>,
) -> Result<(), Box<dyn Error>> {
    guest_write(
        g,
        &GuestToHost::WlMessage {
            object_id,
            opcode,
            payload,
        },
    )
}

fn drive_guest_present(
    vsock_unix: &Path,
    title: &str,
) -> Result<(UnixStream, FrameReader), Box<dyn Error>> {
    let mut g = UnixStream::connect(vsock_unix)?;
    g.set_read_timeout(Some(TEST_IO_TIMEOUT))?;
    g.set_write_timeout(Some(TEST_IO_TIMEOUT))?;
    let mut gr = FrameReader::new();
    guest_write(
        &mut g,
        &GuestToHost::Hello {
            protocol_version: PROTOCOL_VERSION,
        },
    )?;
    assert_eq!(
        guest_read(&mut g, &mut gr)?,
        HostToGuest::HelloAck {
            protocol_version: PROTOCOL_VERSION,
        }
    );

    let mut reg = ArgWriter::new();
    reg.write_u32(2);
    guest_send_wl(&mut g, 1, 1, reg.into_bytes())?;
    for _ in 0..3 {
        let _glob = guest_read(&mut g, &mut gr)?;
    }

    for (name, iface, ver, new_id) in [
        (1u32, "wl_compositor", 5u32, 3u32),
        (2, "xdg_wm_base", 5, 4),
        (3, "wl_shm", 2, 5),
    ] {
        let mut b = ArgWriter::new();
        b.write_u32(name);
        b.write_new_id_untyped(iface, ver, new_id)?;
        guest_send_wl(&mut g, 2, 0, b.into_bytes())?;
    }

    let mut cs = ArgWriter::new();
    cs.write_u32(6);
    guest_send_wl(&mut g, 3, 0, cs.into_bytes())?;

    let mut gxs = ArgWriter::new();
    gxs.write_u32(7);
    gxs.write_u32(6);
    guest_send_wl(&mut g, 4, 2, gxs.into_bytes())?;

    let mut gt = ArgWriter::new();
    gt.write_u32(8);
    guest_send_wl(&mut g, 7, 1, gt.into_bytes())?;

    let mut st = ArgWriter::new();
    st.write_string(title)?;
    guest_send_wl(&mut g, 8, 2, st.into_bytes())?;

    guest_write(
        &mut g,
        &GuestToHost::ShmCreatePool {
            shm_id: 5,
            pool_id: 9,
            size: 64,
        },
    )?;

    let mut cb = ArgWriter::new();
    cb.write_u32(10);
    cb.write_i32(0);
    cb.write_i32(4);
    cb.write_i32(4);
    cb.write_i32(16);
    cb.write_u32(0);
    guest_send_wl(&mut g, 9, 0, cb.into_bytes())?;

    let mut att = ArgWriter::new();
    att.write_u32(10);
    att.write_i32(0);
    att.write_i32(0);
    guest_send_wl(&mut g, 6, 1, att.into_bytes())?;
    guest_send_wl(&mut g, 6, 6, Vec::new())?;
    Ok((g, gr))
}

#[test]
fn broker_end_to_end_ask_approve_and_deny_via_approval_socket() -> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("broker-e2e")?;
    let vm_dir = dir.path().join("vm");
    let wayland_path = dir.path().join("wayland-0");
    let vsock_unix = dir.path().join("vsock.sock");
    let approval_sock = dir.path().join("approval.sock");

    let (commit_rx, comp_thread) = spawn_e2e_compositor(&wayland_path)?;
    let approval_thread = spawn_mock_approval_server(&approval_sock)?;

    let config = BrokerConfig {
        vm_dir,
        vm_id: String::from("e2e-vm"),
        project: String::from("/srv/e2e"),
        cid: 10,
        port: 7001,
        initial_policy: DisplayPolicy::Ask,
        display_host_bin: PathBuf::from(env!("CARGO_BIN_EXE_isolated-vm-display-host")),
        bwrap_bin: None,
        wayland_socket: Some(wayland_path),
        redeem_socket: None,
        vsock_unix_socket: Some(vsock_unix.clone()),
        approval_socket: Some(approval_sock),
    };
    let (mut broker, shutdown) = Broker::new(config)?;
    let ctrl_path = broker.control_socket_path().to_path_buf();
    let broker_thread = thread::spawn(move || broker.run());

    // 1. Approved client presents window -> host compositor receives prefixed title + commit.
    let (client1, _gr1) = drive_guest_present(&vsock_unix, "Browser")?;
    let received_title = commit_rx.recv_timeout(Duration::from_secs(5))?;
    assert_eq!(received_title, "[vm:e2e-vm] Browser");

    // 2. Denied client receives Rejected frame and compositor sees no commit.
    let (mut client2, mut gr2) = drive_guest_present(&vsock_unix, "DeniedApp")?;
    let denied_frame = guest_read(&mut client2, &mut gr2)?;
    assert!(matches!(denied_frame, HostToGuest::Rejected { .. }));
    drop(client2);

    // Wait briefly for client2 process to exit, then verify client1 is still active and
    // switching policy to Off terminates it cleanly.
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let reply = send_control(&ctrl_path, ControlRequest::Status)?;
        if let ControlReply::Status(st) = reply {
            if st.active_clients == 1 {
                break;
            }
        }
        assert!(Instant::now() < deadline, "timed out waiting for active_clients == 1");
        thread::sleep(Duration::from_millis(25));
    }

    assert_status(
        &ctrl_path,
        ControlRequest::Set {
            policy: DisplayPolicy::Off,
        },
        DisplayPolicy::Off,
        0,
        false,
    )?;
    drop(client1);

    shutdown.trigger();
    match broker_thread.join() {
        Ok(Ok(())) => {}
        Ok(Err(err)) => return Err(err.into()),
        Err(_) => return Err("broker thread panicked".into()),
    }
    match comp_thread.join() {
        Ok(Ok(())) => {}
        Ok(Err(msg)) => return Err(msg.into()),
        Err(_) => return Err("mock compositor thread panicked".into()),
    }
    let approvals = match approval_thread.join() {
        Ok(Ok(list)) => list,
        Ok(Err(msg)) => return Err(msg.into()),
        Err(_) => return Err("approval server thread panicked".into()),
    };
    assert_eq!(approvals.len(), 2);
    assert!(approvals[0].description.contains("Browser"));
    assert!(approvals[1].description.contains("DeniedApp"));
    Ok(())
}
