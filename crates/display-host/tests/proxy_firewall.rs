// SPDX-License-Identifier: MIT

//! Integration tests for the per-client `Proxy` Wayland firewall, GPU redeem, shm, ask, and hide flows.

#![forbid(unsafe_code)]

use std::error::Error;
use std::io::{self, IoSlice, IoSliceMut, Read, Write};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::thread;
use std::time::{Duration, Instant};

use isolated_vm_display_host::proxy::{Proxy, ProxyConfig, ProxyError};
use isolated_vm_display_wire::broker_control::{
    decode_line, encode_line, BrokerToHost, HostToBroker,
};
use isolated_vm_display_wire::policy::DisplayPolicy;
use isolated_vm_display_wire::redeem::{DisplayToken, RedeemClient, PROTOCOL_VERSION as REDEEM_VER};
use isolated_vm_display_wire::vsock_proto::{
    encode_frame, FrameReader, GuestToHost, HostToGuest, PROTOCOL_VERSION,
};
use isolated_vm_display_wire::wayland::schema::{security_context, Interface};
use isolated_vm_display_wire::wayland::wire::{
    ArgReader, ArgWriter, WireMessage, WireReader, WireWriter,
};
use isolated_vm_display_wire::{FlushStatus, ReadStatus};
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use rustix::fs::{ftruncate, memfd_create, MemfdFlags};
use rustix::io::{pread, pwrite, Errno};
use rustix::net::{
    recvmsg, sendmsg, socketpair, AddressFamily, RecvAncillaryBuffer, RecvFlags,
    SendAncillaryBuffer, SendAncillaryMessage, SendFlags, SocketFlags, SocketType,
};

const TEST_IO_TIMEOUT: Duration = Duration::from_secs(5);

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

struct TestHarness {
    guest: UnixStream,
    compositor: Option<UnixStream>,
    broker: UnixStream,
    guest_reader: FrameReader,
    comp_reader: WireReader,
    comp_writer: WireWriter,
    handle: Option<thread::JoinHandle<Result<(), ProxyError>>>,
}

impl TestHarness {
    fn start(
        policy: DisplayPolicy,
        vm_label: &str,
        redeem: Option<RedeemClient>,
    ) -> Result<Self, Box<dyn Error>> {
        let (guest, proxy_vsock) = UnixStream::pair()?;
        let (compositor, proxy_wayland) = UnixStream::pair()?;
        let (broker, proxy_control) = UnixStream::pair()?;

        compositor.set_nonblocking(true)?;
        guest.set_read_timeout(Some(TEST_IO_TIMEOUT))?;
        guest.set_write_timeout(Some(TEST_IO_TIMEOUT))?;
        broker.set_read_timeout(Some(TEST_IO_TIMEOUT))?;
        broker.set_write_timeout(Some(TEST_IO_TIMEOUT))?;

        let config = ProxyConfig {
            vm_label: vm_label.to_owned(),
            initial_policy: policy,
        };
        let mut proxy = Proxy::new(
            OwnedFd::from(proxy_vsock),
            OwnedFd::from(proxy_wayland),
            OwnedFd::from(proxy_control),
            redeem,
            config,
        )?;
        let handle = thread::spawn(move || proxy.run());

        Ok(Self {
            guest,
            compositor: Some(compositor),
            broker,
            guest_reader: FrameReader::new(),
            comp_reader: WireReader::new(),
            comp_writer: WireWriter::new(),
            handle: Some(handle),
        })
    }

    fn guest_send(&mut self, msg: &GuestToHost) -> Result<(), Box<dyn Error>> {
        let bytes = encode_frame(msg)?;
        self.guest.write_all(&bytes)?;
        Ok(())
    }

    fn guest_recv(&mut self) -> Result<HostToGuest, Box<dyn Error>> {
        loop {
            if let Some(msg) = self.guest_reader.next_message::<HostToGuest>()? {
                return Ok(msg);
            }
            let mut buf = [0u8; 4096];
            let n = self.guest.read(&mut buf)?;
            if n == 0 {
                return Err("guest stream hit unexpected EOF".into());
            }
            self.guest_reader.push_bytes(&buf[..n]);
        }
    }

    fn handshake(&mut self) -> Result<(), Box<dyn Error>> {
        self.guest_send(&GuestToHost::Hello {
            protocol_version: PROTOCOL_VERSION,
        })?;
        let ack = self.guest_recv()?;
        assert_eq!(
            ack,
            HostToGuest::HelloAck {
                protocol_version: PROTOCOL_VERSION,
            }
        );
        Ok(())
    }

    fn comp_send(&mut self, msg: WireMessage) -> Result<(), Box<dyn Error>> {
        let compositor = self
            .compositor
            .as_ref()
            .ok_or("compositor socket already closed")?;
        self.comp_writer.enqueue(msg)?;
        let deadline = Instant::now() + TEST_IO_TIMEOUT;
        loop {
            match self.comp_writer.flush(compositor.as_fd())? {
                FlushStatus::Drained => return Ok(()),
                FlushStatus::WouldBlock => {
                    poll_with_timeout(
                        compositor.as_fd(),
                        PollFlags::OUT,
                        deadline,
                        "compositor socket writable",
                    )?;
                }
            }
        }
    }

    fn close_compositor(&mut self) {
        if let Some(compositor) = self.compositor.take() {
            drop(compositor);
        }
    }

    fn comp_recv(&mut self, expected_fds: usize) -> Result<WireMessage, Box<dyn Error>> {
        let compositor = self
            .compositor
            .as_ref()
            .ok_or("compositor socket already closed")?;
        let deadline = Instant::now() + TEST_IO_TIMEOUT;
        loop {
            if let Some(msg) = self.comp_reader.pop_message(expected_fds)? {
                return Ok(msg);
            }
            match self.comp_reader.read_from(compositor.as_fd())? {
                ReadStatus::Progress(_) => {}
                ReadStatus::WouldBlock => {
                    poll_with_timeout(
                        compositor.as_fd(),
                        PollFlags::IN,
                        deadline,
                        "compositor Wayland message",
                    )?;
                }
                ReadStatus::Eof => {
                    if let Some(msg) = self.comp_reader.pop_message(expected_fds)? {
                        return Ok(msg);
                    }
                    return Err("compositor stream hit unexpected EOF".into());
                }
            }
        }
    }

    fn broker_send(&mut self, msg: BrokerToHost) -> Result<(), Box<dyn Error>> {
        let line = encode_line(&msg)?;
        self.broker.write_all(&line)?;
        Ok(())
    }

    fn broker_recv(&mut self) -> Result<HostToBroker, Box<dyn Error>> {
        let mut buf = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            let n = self.broker.read(&mut byte)?;
            if n == 0 {
                return Err("broker control stream hit EOF".into());
            }
            buf.push(byte[0]);
            if byte[0] == b'\n' {
                return Ok(decode_line(&buf)?);
            }
        }
    }

    fn join_proxy_handle(
        handle: Option<thread::JoinHandle<Result<(), ProxyError>>>,
    ) -> Result<(), ProxyError> {
        match handle {
            Some(handle) => match handle.join() {
                Ok(res) => res,
                Err(_) => Err(ProxyError::Io(io::Error::other("proxy thread panicked"))),
            },
            None => Ok(()),
        }
    }

    fn finish(mut self) -> Result<(), ProxyError> {
        let handle = self.handle.take();
        drop(self.guest);
        drop(self.compositor);
        drop(self.broker);
        Self::join_proxy_handle(handle)
    }

    fn finish_expecting_error(mut self) -> Result<(), ProxyError> {
        let res = Self::join_proxy_handle(self.handle.take());
        drop(self.guest);
        drop(self.compositor);
        drop(self.broker);
        res
    }
}

fn wl_req_get_registry(registry_id: u32) -> GuestToHost {
    let mut args = ArgWriter::new();
    args.write_u32(registry_id);
    GuestToHost::WlMessage {
        object_id: 1,
        opcode: 1,
        payload: args.into_bytes(),
    }
}

fn wl_evt_global(registry_id: u32, name: u32, iface: &str, version: u32) -> Result<WireMessage, Box<dyn Error>> {
    let mut args = ArgWriter::new();
    args.write_u32(name);
    args.write_string(iface)?;
    args.write_u32(version);
    Ok(WireMessage {
        object_id: registry_id,
        opcode: 0,
        payload: args.into_bytes(),
        fds: Vec::new(),
    })
}

fn wl_evt_global_remove(registry_id: u32, name: u32) -> WireMessage {
    let mut args = ArgWriter::new();
    args.write_u32(name);
    WireMessage {
        object_id: registry_id,
        opcode: 1,
        payload: args.into_bytes(),
        fds: Vec::new(),
    }
}

fn wl_req_bind(registry_id: u32, name: u32, iface: &str, version: u32, new_id: u32) -> Result<GuestToHost, Box<dyn Error>> {
    let mut args = ArgWriter::new();
    args.write_u32(name);
    args.write_new_id_untyped(iface, version, new_id)?;
    Ok(GuestToHost::WlMessage {
        object_id: registry_id,
        opcode: 0,
        payload: args.into_bytes(),
    })
}

fn make_memfd_with(data: &[u8]) -> Result<OwnedFd, Box<dyn Error>> {
    let fd = memfd_create(c"test-memfd", MemfdFlags::CLOEXEC)?;
    ftruncate(&fd, u64::try_from(data.len())?)?;
    let written = pwrite(&fd, data, 0)?;
    assert_eq!(written, data.len());
    Ok(fd)
}

fn seqpacket_pair() -> Result<(OwnedFd, OwnedFd), Box<dyn Error>> {
    Ok(socketpair(
        AddressFamily::UNIX,
        SocketType::SEQPACKET,
        SocketFlags::CLOEXEC,
        None,
    )?)
}

fn send_redeem_reply(
    server: BorrowedFd<'_>,
    status: u32,
    size: u64,
    fd: Option<BorrowedFd<'_>>,
) -> Result<(), Box<dyn Error>> {
    let mut reply = [0u8; 16];
    reply[0..4].copy_from_slice(&status.to_le_bytes());
    reply[8..16].copy_from_slice(&size.to_le_bytes());
    let iov = [IoSlice::new(&reply)];
    if let Some(attached) = fd {
        let fds = [attached];
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut ctrl = SendAncillaryBuffer::new(&mut space);
        let pushed = ctrl.push(SendAncillaryMessage::ScmRights(&fds));
        assert!(pushed);
        let sent = sendmsg(server, &iov, &mut ctrl, SendFlags::NOSIGNAL)?;
        assert_eq!(sent, reply.len());
    } else {
        let mut ctrl = SendAncillaryBuffer::default();
        let sent = sendmsg(server, &iov, &mut ctrl, SendFlags::NOSIGNAL)?;
        assert_eq!(sent, reply.len());
    }
    Ok(())
}

fn recv_redeem_req(server: BorrowedFd<'_>) -> Result<[u8; 20], Box<dyn Error>> {
    let mut buf = [0u8; 20];
    let mut iov = [IoSliceMut::new(&mut buf)];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut ctrl = RecvAncillaryBuffer::new(&mut space);
    let recvd = recvmsg(server, &mut iov, &mut ctrl, RecvFlags::CMSG_CLOEXEC)?;
    assert_eq!(recvd.bytes, 20);
    Ok(buf)
}

#[test]
fn global_allowlist_clamping_and_gpu_filtering() -> Result<(), Box<dyn Error>> {
    let mut h = TestHarness::start(DisplayPolicy::On, "vm-1", None)?;
    h.handshake()?;

    h.guest_send(&wl_req_get_registry(2))?;
    let get_reg = h.comp_recv(0)?;
    assert_eq!((get_reg.object_id, get_reg.opcode), (1, 1));

    // Host advertises allowed (some with version > max), disallowed, and GPU globals (which must
    // be filtered when redeem == None).
    h.comp_send(wl_evt_global(2, 10, "wl_compositor", 99)?)?;
    h.comp_send(wl_evt_global(2, 11, "wl_data_device_manager", 3)?)?;
    h.comp_send(wl_evt_global(2, 12, "zwlr_screencopy_manager_v1", 3)?)?;
    h.comp_send(wl_evt_global(2, 13, security_context::MANAGER_INTERFACE, 1)?)?;
    h.comp_send(wl_evt_global(2, 14, "zwp_linux_dmabuf_v1", 5)?)?;
    h.comp_send(wl_evt_global(2, 15, "wp_linux_drm_syncobj_manager_v1", 1)?)?;
    h.comp_send(wl_evt_global(2, 16, "xdg_wm_base", 5)?)?;
    h.comp_send(wl_evt_global_remove(2, 11))?; // disallowed -> dropped
    h.comp_send(wl_evt_global_remove(2, 16))?; // allowed -> forwarded

    // Expect only wl_compositor (clamped to 7), xdg_wm_base (5), and global_remove(16).
    let g1 = h.guest_recv()?;
    let HostToGuest::WlMessage {
        object_id: 2,
        opcode: 0,
        payload,
    } = g1
    else {
        return Err(format!("expected wl_registry.global, got {g1:?}").into());
    };
    let mut args = ArgReader::new(&payload);
    assert_eq!(args.read_u32()?, 10);
    assert_eq!(args.read_string()?, "wl_compositor");
    assert_eq!(args.read_u32()?, 7);

    let g2 = h.guest_recv()?;
    let HostToGuest::WlMessage {
        object_id: 2,
        opcode: 0,
        payload,
    } = g2
    else {
        return Err(format!("expected xdg_wm_base global, got {g2:?}").into());
    };
    let mut args = ArgReader::new(&payload);
    assert_eq!(args.read_u32()?, 16);
    assert_eq!(args.read_string()?, "xdg_wm_base");
    assert_eq!(args.read_u32()?, 5);

    let rem = h.guest_recv()?;
    let HostToGuest::WlMessage {
        object_id: 2,
        opcode: 1,
        payload,
    } = rem
    else {
        return Err(format!("expected global_remove, got {rem:?}").into());
    };
    let mut args = ArgReader::new(&payload);
    assert_eq!(args.read_u32()?, 16);

    h.finish()?;
    Ok(())
}

#[test]
fn rejects_disallowed_global_bind_and_version_escalation() -> Result<(), Box<dyn Error>> {
    // 1. Disallowed global (unadvertised name).
    let mut h = TestHarness::start(DisplayPolicy::On, "vm-1", None)?;
    h.handshake()?;
    h.guest_send(&wl_req_get_registry(2))?;
    let _reg = h.comp_recv(0)?;
    h.comp_send(wl_evt_global(2, 1, "wl_data_device_manager", 3)?)?;
    h.comp_send(wl_evt_global(2, 2, "wl_compositor", 4)?)?;
    let _comp = h.guest_recv()?;

    // Guest tries to bind filtered global 1 directly.
    h.guest_send(&wl_req_bind(2, 1, "wl_data_device_manager", 3, 3)?)?;
    let err = h.finish_expecting_error();
    assert!(matches!(err, Err(ProxyError::Schema(_))));

    // 2. Guest tries to bind allowed global with version > advertised version.
    let mut h2 = TestHarness::start(DisplayPolicy::On, "vm-1", None)?;
    h2.handshake()?;
    h2.guest_send(&wl_req_get_registry(2))?;
    let _reg = h2.comp_recv(0)?;
    h2.comp_send(wl_evt_global(2, 2, "wl_compositor", 4)?)?;
    let _comp = h2.guest_recv()?;
    h2.guest_send(&wl_req_bind(2, 2, "wl_compositor", 5, 3)?)?;
    let err2 = h2.finish_expecting_error();
    assert!(matches!(
        err2,
        Err(ProxyError::GlobalVersionExceeded {
            name: 2,
            requested: 5,
            advertised: 4
        })
    ));
    Ok(())
}

#[test]
fn dmabuf_redeem_success_and_bounds_rejection() -> Result<(), Box<dyn Error>> {
    let (client_fd, server_fd) = seqpacket_pair()?;
    let redeem_thread = thread::spawn(move || -> Result<(), String> {
        // First request: valid 8192-byte buffer.
        let req1 = recv_redeem_req(server_fd.as_fd()).map_err(|e| e.to_string())?;
        assert_eq!(req1[0], REDEEM_VER);
        assert_eq!(req1[1], 1);
        let fd1 = make_memfd_with(b"dmabuf-plane-ok").map_err(|e| e.to_string())?;
        send_redeem_reply(server_fd.as_fd(), 0, 8192, Some(fd1.as_fd()))
            .map_err(|e| e.to_string())?;

        // Second request: tiny 100-byte buffer -> stride 4096 will fail bounds check.
        let req2 = recv_redeem_req(server_fd.as_fd()).map_err(|e| e.to_string())?;
        assert_eq!(req2[1], 1);
        let fd2 = make_memfd_with(b"small").map_err(|e| e.to_string())?;
        send_redeem_reply(server_fd.as_fd(), 0, 100, Some(fd2.as_fd()))
            .map_err(|e| e.to_string())?;
        Ok(())
    });

    let mut h = TestHarness::start(DisplayPolicy::On, "gpu-vm", Some(RedeemClient::from_fd(client_fd)))?;
    h.handshake()?;
    h.guest_send(&wl_req_get_registry(2))?;
    let _reg = h.comp_recv(0)?;
    h.comp_send(wl_evt_global(2, 1, "zwp_linux_dmabuf_v1", 4)?)?;
    let _g = h.guest_recv()?;

    h.guest_send(&wl_req_bind(2, 1, "zwp_linux_dmabuf_v1", 4, 3)?)?;
    let _bind = h.comp_recv(0)?;

    // create_params(params_id = 4)
    let mut cp = ArgWriter::new();
    cp.write_u32(4);
    h.guest_send(&GuestToHost::WlMessage {
        object_id: 3,
        opcode: 1,
        payload: cp.into_bytes(),
    })?;
    let _cp = h.comp_recv(0)?;

    // Valid DmabufAdd (offset 0, stride 4096 <= 8192)
    h.guest_send(&GuestToHost::DmabufAdd {
        params_id: 4,
        token: DisplayToken([0x11; 16]),
        plane_idx: 0,
        offset: 0,
        stride: 4096,
        modifier_hi: 0x0102_0304,
        modifier_lo: 0x0506_0708,
    })?;
    let add_msg = h.comp_recv(1)?;
    assert_eq!((add_msg.object_id, add_msg.opcode), (4, 1));
    assert_eq!(add_msg.fds.len(), 1);
    let mut read_back = [0u8; 15];
    let n = pread(&add_msg.fds[0], &mut read_back, 0)?;
    assert_eq!(&read_back[..n], b"dmabuf-plane-ok");

    // create_immed(buffer_id=5, width=64, height=64, format=XR24, flags=0)
    let mut ci = ArgWriter::new();
    ci.write_u32(5);
    ci.write_i32(64);
    ci.write_i32(64);
    ci.write_u32(0x3432_5258);
    ci.write_u32(0);
    h.guest_send(&GuestToHost::WlMessage {
        object_id: 4,
        opcode: 3,
        payload: ci.into_bytes(),
    })?;
    let ci_msg = h.comp_recv(0)?;
    assert_eq!((ci_msg.object_id, ci_msg.opcode), (4, 3));

    // Out-of-bounds DmabufAdd (offset 0, stride 4096 > host_size 100) must fail closed!
    h.guest_send(&GuestToHost::DmabufAdd {
        params_id: 4,
        token: DisplayToken([0x22; 16]),
        plane_idx: 1,
        offset: 0,
        stride: 4096,
        modifier_hi: 0,
        modifier_lo: 0,
    })?;
    let res = h.finish_expecting_error();
    assert!(matches!(res, Err(ProxyError::InvalidDmabufPlaneBounds)));
    match redeem_thread.join() {
        Ok(Ok(())) => Ok(()),
        Ok(Err(msg)) => Err(msg.into()),
        Err(_) => Err("redeem thread panicked".into()),
    }
}

#[test]
fn syncobj_redeem_forwards_scm_rights_fd() -> Result<(), Box<dyn Error>> {
    let (client_fd, server_fd) = seqpacket_pair()?;
    let redeem_thread = thread::spawn(move || -> Result<(), String> {
        let req = recv_redeem_req(server_fd.as_fd()).map_err(|e| e.to_string())?;
        assert_eq!(req[0], REDEEM_VER);
        assert_eq!(req[1], 2);
        let fd = make_memfd_with(b"syncobj-fd").map_err(|e| e.to_string())?;
        send_redeem_reply(server_fd.as_fd(), 0, 0, Some(fd.as_fd())).map_err(|e| e.to_string())?;
        Ok(())
    });

    let mut h = TestHarness::start(DisplayPolicy::On, "gpu-vm", Some(RedeemClient::from_fd(client_fd)))?;
    h.handshake()?;
    h.guest_send(&wl_req_get_registry(2))?;
    let _reg = h.comp_recv(0)?;
    h.comp_send(wl_evt_global(2, 1, "wp_linux_drm_syncobj_manager_v1", 1)?)?;
    let _g = h.guest_recv()?;

    h.guest_send(&wl_req_bind(2, 1, "wp_linux_drm_syncobj_manager_v1", 1, 3)?)?;
    let _bind = h.comp_recv(0)?;

    h.guest_send(&GuestToHost::SyncobjImportTimeline {
        manager_id: 3,
        timeline_id: 4,
        token: DisplayToken([0xAB; 16]),
    })?;
    let import_msg = h.comp_recv(1)?;
    assert_eq!((import_msg.object_id, import_msg.opcode), (3, 2));
    assert_eq!(import_msg.fds.len(), 1);
    let mut args = ArgReader::new(&import_msg.payload);
    assert_eq!(args.read_u32()?, 4);

    // Destroying the newly registered timeline proves it was tracked in the object table.
    h.guest_send(&GuestToHost::WlMessage {
        object_id: 4,
        opcode: 0,
        payload: Vec::new(),
    })?;
    let destroy_msg = h.comp_recv(0)?;
    assert_eq!((destroy_msg.object_id, destroy_msg.opcode), (4, 0));

    h.finish()?;
    match redeem_thread.join() {
        Ok(Ok(())) => Ok(()),
        Ok(Err(msg)) => Err(msg.into()),
        Err(_) => Err("redeem thread panicked".into()),
    }
}

#[test]
fn shm_pool_create_write_resize_and_buffer_bounds() -> Result<(), Box<dyn Error>> {
    let mut h = TestHarness::start(DisplayPolicy::On, "shm-vm", None)?;
    h.handshake()?;
    h.guest_send(&wl_req_get_registry(2))?;
    let _reg = h.comp_recv(0)?;
    h.comp_send(wl_evt_global(2, 1, "wl_shm", 2)?)?;
    let _g = h.guest_recv()?;
    h.guest_send(&wl_req_bind(2, 1, "wl_shm", 2, 3)?)?;
    let _bind = h.comp_recv(0)?;

    // Create 64-byte pool id=4.
    h.guest_send(&GuestToHost::ShmCreatePool {
        shm_id: 3,
        pool_id: 4,
        size: 64,
    })?;
    let pool_msg = h.comp_recv(1)?;
    assert_eq!((pool_msg.object_id, pool_msg.opcode), (3, 0));
    let pool_fd = pool_msg
        .fds
        .into_iter()
        .next()
        .ok_or("expected memfd from create_pool")?;

    // Resize pool to 128 bytes.
    let mut resize_args = ArgWriter::new();
    resize_args.write_i32(128);
    h.guest_send(&GuestToHost::WlMessage {
        object_id: 4,
        opcode: 2,
        payload: resize_args.into_bytes(),
    })?;
    let resize_msg = h.comp_recv(0)?;
    assert_eq!((resize_msg.object_id, resize_msg.opcode), (4, 2));

    let mut cb = ArgWriter::new();
    for val in [5i32, 0, 4, 4, 16, 0] {
        cb.write_i32(val);
    }
    h.guest_send(&GuestToHost::WlMessage {
        object_id: 4,
        opcode: 0,
        payload: cb.into_bytes(),
    })?;
    let cb_msg = h.comp_recv(0)?;
    assert_eq!((cb_msg.object_id, cb_msg.opcode), (4, 0));

    // Destroy wl_shm_pool (id=4) and delete its ID, then write via live wl_buffer (id=5).
    h.guest_send(&GuestToHost::WlMessage {
        object_id: 4,
        opcode: 1,
        payload: Vec::new(),
    })?;
    let destroy_pool_msg = h.comp_recv(0)?;
    assert_eq!((destroy_pool_msg.object_id, destroy_pool_msg.opcode), (4, 1));
    h.comp_send(WireMessage {
        object_id: 1,
        opcode: 1,
        payload: 4u32.to_ne_bytes().to_vec(),
        fds: Vec::new(),
    })?;
    assert_eq!(
        h.guest_recv()?,
        HostToGuest::WlMessage {
            object_id: 1,
            opcode: 1,
            payload: 4u32.to_ne_bytes().to_vec(),
        }
    );

    h.guest_send(&GuestToHost::ShmBufferWrite {
        buffer_id: 5,
        offset: 8,
        bytes: vec![0xDE, 0xAD, 0xBE, 0xEF],
    })?;
    h.guest_send(&GuestToHost::WlMessage {
        object_id: 1,
        opcode: 0,
        payload: 4u32.to_ne_bytes().to_vec(),
    })?;
    let sync_msg = h.comp_recv(0)?;
    assert_eq!((sync_msg.object_id, sync_msg.opcode), (1, 0));

    let mut buf = [0u8; 4];
    assert_eq!(pread(&pool_fd, &mut buf, 8)?, 4);
    assert_eq!(buf, [0xDE, 0xAD, 0xBE, 0xEF]);

    h.guest_send(&GuestToHost::ShmCreatePool {
        shm_id: 3,
        pool_id: 6,
        size: 128,
    })?;
    let second_pool_msg = h.comp_recv(1)?;
    assert_eq!((second_pool_msg.object_id, second_pool_msg.opcode), (3, 0));

    let mut bad_cb = ArgWriter::new();
    for val in [7i32, 64, 4, 8, 16, 0] {
        bad_cb.write_i32(val);
    }
    h.guest_send(&GuestToHost::WlMessage {
        object_id: 6,
        opcode: 0,
        payload: bad_cb.into_bytes(),
    })?;
    let res = h.finish_expecting_error();
    assert!(matches!(res, Err(ProxyError::InvalidShmBufferBounds)));
    Ok(())
}

#[test]
fn keyboard_keymap_and_dmabuf_format_table_fd_to_bytes() -> Result<(), Box<dyn Error>> {
    let (client_fd, _server_fd) = seqpacket_pair()?;
    let mut h = TestHarness::start(DisplayPolicy::On, "kbd-vm", Some(RedeemClient::from_fd(client_fd)))?;
    h.handshake()?;
    h.guest_send(&wl_req_get_registry(2))?;
    let _reg = h.comp_recv(0)?;

    h.comp_send(wl_evt_global(2, 1, "wl_seat", 7)?)?;
    h.comp_send(wl_evt_global(2, 2, "zwp_linux_dmabuf_v1", 4)?)?;
    let _g1 = h.guest_recv()?;
    let _g2 = h.guest_recv()?;

    // Bind seat (3) and get_keyboard (4).
    h.guest_send(&wl_req_bind(2, 1, "wl_seat", 7, 3)?)?;
    let _b1 = h.comp_recv(0)?;
    let mut gk = ArgWriter::new();
    gk.write_u32(4);
    h.guest_send(&GuestToHost::WlMessage {
        object_id: 3,
        opcode: 1,
        payload: gk.into_bytes(),
    })?;
    let _gk = h.comp_recv(0)?;

    // Bind dmabuf (5) and get_default_feedback (6).
    h.guest_send(&wl_req_bind(2, 2, "zwp_linux_dmabuf_v1", 4, 5)?)?;
    let _b2 = h.comp_recv(0)?;
    let mut gdf = ArgWriter::new();
    gdf.write_u32(6);
    h.guest_send(&GuestToHost::WlMessage {
        object_id: 5,
        opcode: 2,
        payload: gdf.into_bytes(),
    })?;
    let _gdf = h.comp_recv(0)?;

    // Host sends wl_keyboard.keymap with memfd.
    let keymap_data = b"xkb_keymap { test };\0";
    let keymap_fd = make_memfd_with(keymap_data)?;
    let mut km_args = ArgWriter::new();
    km_args.write_u32(1); // xkb_v1
    km_args.write_u32(u32::try_from(keymap_data.len())?);
    h.comp_send(WireMessage {
        object_id: 4,
        opcode: 0,
        payload: km_args.into_bytes(),
        fds: vec![keymap_fd],
    })?;

    let km_evt = h.guest_recv()?;
    assert_eq!(
        km_evt,
        HostToGuest::KeyboardKeymap {
            keyboard_id: 4,
            format: 1,
            size: u32::try_from(keymap_data.len())?,
            bytes: keymap_data.to_vec(),
        }
    );

    // Host sends zwp_linux_dmabuf_feedback_v1.format_table with memfd.
    let table_data = vec![0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
    let table_fd = make_memfd_with(&table_data)?;
    let mut ft_args = ArgWriter::new();
    ft_args.write_u32(u32::try_from(table_data.len())?);
    h.comp_send(WireMessage {
        object_id: 6,
        opcode: 1,
        payload: ft_args.into_bytes(),
        fds: vec![table_fd],
    })?;

    let ft_evt = h.guest_recv()?;
    assert_eq!(
        ft_evt,
        HostToGuest::DmabufFeedbackFormatTable {
            feedback_id: 6,
            size: u32::try_from(table_data.len())?,
            bytes: table_data,
        }
    );

    h.finish()?;
    Ok(())
}

/// Helper that binds `wl_compositor` (3), `xdg_wm_base` (4), `wl_shm` (5), creates surface (6),
/// `xdg_surface` (7), `xdg_toplevel` (8), `shm_pool` (9), and `wl_buffer` (10).
fn setup_toplevel_and_buffer(h: &mut TestHarness) -> Result<(), Box<dyn Error>> {
    h.handshake()?;
    h.guest_send(&wl_req_get_registry(2))?;
    let _reg = h.comp_recv(0)?;

    h.comp_send(wl_evt_global(2, 1, "wl_compositor", 5)?)?;
    h.comp_send(wl_evt_global(2, 2, "xdg_wm_base", 5)?)?;
    h.comp_send(wl_evt_global(2, 3, "wl_shm", 2)?)?;
    let _g1 = h.guest_recv()?;
    let _g2 = h.guest_recv()?;
    let _g3 = h.guest_recv()?;

    h.guest_send(&wl_req_bind(2, 1, "wl_compositor", 5, 3)?)?;
    let _b1 = h.comp_recv(0)?;
    h.guest_send(&wl_req_bind(2, 2, "xdg_wm_base", 5, 4)?)?;
    let _b2 = h.comp_recv(0)?;
    h.guest_send(&wl_req_bind(2, 3, "wl_shm", 2, 5)?)?;
    let _b3 = h.comp_recv(0)?;

    // wl_compositor.create_surface(6)
    let mut cs = ArgWriter::new();
    cs.write_u32(6);
    h.guest_send(&GuestToHost::WlMessage {
        object_id: 3,
        opcode: 0,
        payload: cs.into_bytes(),
    })?;
    let _cs = h.comp_recv(0)?;

    // xdg_wm_base.get_xdg_surface(7, 6)
    let mut gxs = ArgWriter::new();
    gxs.write_u32(7);
    gxs.write_u32(6);
    h.guest_send(&GuestToHost::WlMessage {
        object_id: 4,
        opcode: 2,
        payload: gxs.into_bytes(),
    })?;
    let _gxs = h.comp_recv(0)?;

    // xdg_surface.get_toplevel(8)
    let mut gt = ArgWriter::new();
    gt.write_u32(8);
    h.guest_send(&GuestToHost::WlMessage {
        object_id: 7,
        opcode: 1,
        payload: gt.into_bytes(),
    })?;
    let _gt = h.comp_recv(0)?;

    // ShmCreatePool(5, 9, 256) + create_buffer(10)
    h.guest_send(&GuestToHost::ShmCreatePool {
        shm_id: 5,
        pool_id: 9,
        size: 256,
    })?;
    let _pool = h.comp_recv(1)?;

    let mut cb = ArgWriter::new();
    cb.write_u32(10);
    cb.write_i32(0);
    cb.write_i32(4);
    cb.write_i32(4);
    cb.write_i32(16);
    cb.write_u32(0);
    h.guest_send(&GuestToHost::WlMessage {
        object_id: 9,
        opcode: 0,
        payload: cb.into_bytes(),
    })?;
    let _cb = h.comp_recv(0)?;
    Ok(())
}

#[test]
fn xdg_toplevel_title_prefixing_bidi_stripping_and_auto_title() -> Result<(), Box<dyn Error>> {
    let mut h = TestHarness::start(DisplayPolicy::On, "vm-42", None)?;
    setup_toplevel_and_buffer(&mut h)?;

    // Explicit set_title with BiDi override and control chars.
    let mut title_args = ArgWriter::new();
    title_args.write_string("My\x1bApp \u{202E}evil")?;
    h.guest_send(&GuestToHost::WlMessage {
        object_id: 8,
        opcode: 2,
        payload: title_args.into_bytes(),
    })?;
    let title_msg = h.comp_recv(0)?;
    assert_eq!((title_msg.object_id, title_msg.opcode), (8, 2));
    let mut r = ArgReader::new(&title_msg.payload);
    assert_eq!(r.read_string()?, "[vm:vm-42] MyApp evil");

    // set_app_id strips BiDi/control chars too.
    let mut app_args = ArgWriter::new();
    app_args.write_string("org.\u{2066}example\n.App")?;
    h.guest_send(&GuestToHost::WlMessage {
        object_id: 8,
        opcode: 3,
        payload: app_args.into_bytes(),
    })?;
    let app_msg = h.comp_recv(0)?;
    assert_eq!((app_msg.object_id, app_msg.opcode), (8, 3));
    let mut r = ArgReader::new(&app_msg.payload);
    assert_eq!(r.read_string()?, "org.example.App");

    // Second toplevel (surface 11 -> xdg_surface 12 -> xdg_toplevel 13) never calls set_title.
    let mut cs2 = ArgWriter::new();
    cs2.write_u32(11);
    h.guest_send(&GuestToHost::WlMessage {
        object_id: 3,
        opcode: 0,
        payload: cs2.into_bytes(),
    })?;
    let _cs2 = h.comp_recv(0)?;
    let mut gxs2 = ArgWriter::new();
    gxs2.write_u32(12);
    gxs2.write_u32(11);
    h.guest_send(&GuestToHost::WlMessage {
        object_id: 4,
        opcode: 2,
        payload: gxs2.into_bytes(),
    })?;
    let _gxs2 = h.comp_recv(0)?;
    let mut gt2 = ArgWriter::new();
    gt2.write_u32(13);
    h.guest_send(&GuestToHost::WlMessage {
        object_id: 12,
        opcode: 1,
        payload: gt2.into_bytes(),
    })?;
    let _gt2 = h.comp_recv(0)?;

    // Commit surface 11 -> proxy must auto-inject xdg_toplevel.set_title("[vm:vm-42]") before commit!
    h.guest_send(&GuestToHost::WlMessage {
        object_id: 11,
        opcode: 6,
        payload: Vec::new(),
    })?;
    let auto_title = h.comp_recv(0)?;
    assert_eq!((auto_title.object_id, auto_title.opcode), (13, 2));
    let mut r = ArgReader::new(&auto_title.payload);
    assert_eq!(r.read_string()?, "[vm:vm-42]");

    let commit = h.comp_recv(0)?;
    assert_eq!((commit.object_id, commit.opcode), (11, 6));

    h.finish()?;
    Ok(())
}

#[test]
fn ask_policy_holds_until_approved_and_handles_denial() -> Result<(), Box<dyn Error>> {
    // Part A: Approved flow.
    let mut h = TestHarness::start(DisplayPolicy::Ask, "ask-vm", None)?;
    setup_toplevel_and_buffer(&mut h)?;

    let mut t = ArgWriter::new();
    t.write_string("Secret Window")?;
    h.guest_send(&GuestToHost::WlMessage {
        object_id: 8,
        opcode: 2,
        payload: t.into_bytes(),
    })?;
    let _title = h.comp_recv(0)?;

    let mut a = ArgWriter::new();
    a.write_string("com.demo.App")?;
    h.guest_send(&GuestToHost::WlMessage {
        object_id: 8,
        opcode: 3,
        payload: a.into_bytes(),
    })?;
    let _app = h.comp_recv(0)?;

    // Attach buffer 10 and commit surface 6 -> triggers RequestApproval on broker control channel!
    let mut att = ArgWriter::new();
    att.write_u32(10);
    att.write_i32(0);
    att.write_i32(0);
    h.guest_send(&GuestToHost::WlMessage {
        object_id: 6,
        opcode: 1,
        payload: att.into_bytes(),
    })?;
    let _att = h.comp_recv(0)?;

    h.guest_send(&GuestToHost::WlMessage {
        object_id: 6,
        opcode: 6,
        payload: Vec::new(),
    })?;

    let req = h.broker_recv()?;
    assert_eq!(
        req,
        HostToBroker::RequestApproval {
            app_id: String::from("com.demo.App"),
            title: String::from("Secret Window"),
        }
    );

    // Approve -> held commit is released to host compositor.
    h.broker_send(BrokerToHost::ApprovalResult { approved: true })?;
    let commit = h.comp_recv(0)?;
    assert_eq!((commit.object_id, commit.opcode), (6, 6));
    h.finish()?;

    // Part B: Denied flow.
    let mut h2 = TestHarness::start(DisplayPolicy::Ask, "ask-vm", None)?;
    setup_toplevel_and_buffer(&mut h2)?;
    let mut att2 = ArgWriter::new();
    att2.write_u32(10);
    att2.write_i32(0);
    att2.write_i32(0);
    h2.guest_send(&GuestToHost::WlMessage {
        object_id: 6,
        opcode: 1,
        payload: att2.into_bytes(),
    })?;
    let _att2 = h2.comp_recv(0)?;
    h2.guest_send(&GuestToHost::WlMessage {
        object_id: 6,
        opcode: 6,
        payload: Vec::new(),
    })?;

    let req2 = h2.broker_recv()?;
    assert!(matches!(req2, HostToBroker::RequestApproval { .. }));
    h2.broker_send(BrokerToHost::ApprovalResult { approved: false })?;

    let rejected = h2.guest_recv()?;
    assert!(matches!(rejected, HostToGuest::Rejected { .. }));
    h2.finish()?;
    Ok(())
}

#[test]
fn hide_and_show_unmaps_remaps_and_suppresses_frame_callbacks() -> Result<(), Box<dyn Error>> {
    let mut h = TestHarness::start(DisplayPolicy::On, "vis-vm", None)?;
    setup_toplevel_and_buffer(&mut h)?;

    // Attach buffer 10 + request frame callback 11 + commit.
    let mut att = ArgWriter::new();
    att.write_u32(10);
    att.write_i32(0);
    att.write_i32(0);
    h.guest_send(&GuestToHost::WlMessage {
        object_id: 6,
        opcode: 1,
        payload: att.into_bytes(),
    })?;
    let _att = h.comp_recv(0)?;

    let mut frame_req = ArgWriter::new();
    frame_req.write_u32(11);
    h.guest_send(&GuestToHost::WlMessage {
        object_id: 6,
        opcode: 3,
        payload: frame_req.into_bytes(),
    })?;
    let _fr = h.comp_recv(0)?;

    h.guest_send(&GuestToHost::WlMessage {
        object_id: 6,
        opcode: 6,
        payload: Vec::new(),
    })?;
    let _auto_title = h.comp_recv(0)?;
    let _commit = h.comp_recv(0)?;

    // Hide: broker sends SetVisibility(true) -> proxy sends attach(0, 0, 0) + commit.
    h.broker_send(BrokerToHost::SetVisibility { hidden: true })?;
    let unmap_attach = h.comp_recv(0)?;
    assert_eq!((unmap_attach.object_id, unmap_attach.opcode), (6, 1));
    let mut r = ArgReader::new(&unmap_attach.payload);
    assert_eq!(r.read_u32()?, 0);
    let unmap_commit = h.comp_recv(0)?;
    assert_eq!((unmap_commit.object_id, unmap_commit.opcode), (6, 6));

    // Host sends wl_callback.done(11) + delete_id(11) while hidden -> proxy holds both!
    let mut done_args = ArgWriter::new();
    done_args.write_u32(12345);
    h.comp_send(WireMessage {
        object_id: 11,
        opcode: 0,
        payload: done_args.into_bytes(),
        fds: Vec::new(),
    })?;
    let mut del_args = ArgWriter::new();
    del_args.write_u32(11);
    h.comp_send(WireMessage {
        object_id: 1,
        opcode: 1,
        payload: del_args.into_bytes(),
        fds: Vec::new(),
    })?;

    // Send a non-frame event (xdg_wm_base.ping) to prove frame callback was suppressed ahead of it!
    let mut ping_args = ArgWriter::new();
    ping_args.write_u32(77);
    h.comp_send(WireMessage {
        object_id: 4,
        opcode: 0,
        payload: ping_args.into_bytes(),
        fds: Vec::new(),
    })?;
    let first_evt = h.guest_recv()?;
    assert!(matches!(
        first_evt,
        HostToGuest::WlMessage {
            object_id: 4,
            opcode: 0,
            ..
        }
    ));

    // Show: broker sends SetVisibility(false) -> proxy sends attach(10) + damage_buffer + commit
    // and flushes the held wl_callback.done(11) + delete_id(11)!
    h.broker_send(BrokerToHost::SetVisibility { hidden: false })?;
    let remap_attach = h.comp_recv(0)?;
    assert_eq!((remap_attach.object_id, remap_attach.opcode), (6, 1));
    let mut r = ArgReader::new(&remap_attach.payload);
    assert_eq!(r.read_u32()?, 10);

    let remap_damage = h.comp_recv(0)?;
    assert_eq!((remap_damage.object_id, remap_damage.opcode), (6, 9));
    let remap_commit = h.comp_recv(0)?;
    assert_eq!((remap_commit.object_id, remap_commit.opcode), (6, 6));

    let released_done = h.guest_recv()?;
    assert!(matches!(
        released_done,
        HostToGuest::WlMessage {
            object_id: 11,
            opcode: 0,
            ..
        }
    ));
    let released_del = h.guest_recv()?;
    assert!(matches!(
        released_del,
        HostToGuest::WlMessage {
            object_id: 1,
            opcode: 1,
            ..
        }
    ));

    h.finish()?;
    Ok(())
}

#[test]
fn rejects_out_of_range_and_skipped_client_new_ids_and_allows_recycled_ids(
) -> Result<(), Box<dyn Error>> {
    // 1. Out-of-range synthetic ID (0xF000_0001) rejected.
    let mut h1 = TestHarness::start(DisplayPolicy::On, "id-vm", None)?;
    h1.handshake()?;
    h1.guest_send(&wl_req_get_registry(2))?;
    let reg1 = h1.comp_recv(0)?;
    assert_eq!((reg1.object_id, reg1.opcode), (1, 1));
    h1.comp_send(wl_evt_global(2, 1, "wl_compositor", 5)?)?;
    assert!(matches!(
        h1.guest_recv()?,
        HostToGuest::WlMessage {
            object_id: 2,
            opcode: 0,
            ..
        }
    ));
    h1.guest_send(&wl_req_bind(2, 1, "wl_compositor", 5, 0xF000_0001)?)?;
    assert!(matches!(
        h1.finish_expecting_error(),
        Err(ProxyError::InvalidNewObjectId { id: 0xF000_0001 })
    ));

    // 2. Skipped sequential ID (next expected is 3, guest sends 5) rejected.
    let mut h2 = TestHarness::start(DisplayPolicy::On, "id-vm", None)?;
    h2.handshake()?;
    h2.guest_send(&wl_req_get_registry(2))?;
    let reg2 = h2.comp_recv(0)?;
    assert_eq!((reg2.object_id, reg2.opcode), (1, 1));
    h2.comp_send(wl_evt_global(2, 1, "wl_compositor", 5)?)?;
    assert!(matches!(
        h2.guest_recv()?,
        HostToGuest::WlMessage {
            object_id: 2,
            opcode: 0,
            ..
        }
    ));
    h2.guest_send(&wl_req_bind(2, 1, "wl_compositor", 5, 5)?)?;
    assert!(matches!(
        h2.finish_expecting_error(),
        Err(ProxyError::InvalidNewObjectId { id: 5 })
    ));

    // 3. Recycled ID after wl_display.delete_id is accepted.
    let mut h3 = TestHarness::start(DisplayPolicy::On, "id-vm", None)?;
    h3.handshake()?;
    h3.guest_send(&wl_req_get_registry(2))?;
    let reg3 = h3.comp_recv(0)?;
    assert_eq!((reg3.object_id, reg3.opcode), (1, 1));
    let mut sync_args = ArgWriter::new();
    sync_args.write_u32(3);
    h3.guest_send(&GuestToHost::WlMessage {
        object_id: 1,
        opcode: 0,
        payload: sync_args.into_bytes(),
    })?;
    let sync = h3.comp_recv(0)?;
    assert_eq!((sync.object_id, sync.opcode), (1, 0));

    let mut del_args = ArgWriter::new();
    del_args.write_u32(3);
    h3.comp_send(WireMessage {
        object_id: 1,
        opcode: 1,
        payload: del_args.into_bytes(),
        fds: Vec::new(),
    })?;
    assert_eq!(
        h3.guest_recv()?,
        HostToGuest::WlMessage {
            object_id: 1,
            opcode: 1,
            payload: 3u32.to_ne_bytes().to_vec(),
        }
    );

    // Reusing freed ID 3 succeeds.
    let mut sync2_args = ArgWriter::new();
    sync2_args.write_u32(3);
    h3.guest_send(&GuestToHost::WlMessage {
        object_id: 1,
        opcode: 0,
        payload: sync2_args.into_bytes(),
    })?;
    let sync2 = h3.comp_recv(0)?;
    assert_eq!((sync2.object_id, sync2.opcode), (1, 0));
    h3.finish()?;
    Ok(())
}

#[test]
fn surfaces_wl_display_error_as_compositor_error() -> Result<(), Box<dyn Error>> {
    let mut h = TestHarness::start(DisplayPolicy::On, "err-vm", None)?;
    setup_toplevel_and_buffer(&mut h)?;

    // Host compositor sends wl_display.error on xdg_surface#7 (code 3: unconfigured_buffer).
    let mut err_args = ArgWriter::new();
    err_args.write_u32(7);
    err_args.write_u32(3);
    err_args.write_string("xdg_surface has never been configured")?;
    h.comp_send(WireMessage {
        object_id: 1,
        opcode: 0,
        payload: err_args.into_bytes(),
        fds: Vec::new(),
    })?;

    // Guest receives the forwarded wl_display.error event before proxy exits.
    let guest_evt = h.guest_recv()?;
    assert!(matches!(
        guest_evt,
        HostToGuest::WlMessage {
            object_id: 1,
            opcode: 0,
            ..
        }
    ));

    let proxy_res = h.finish_expecting_error();
    match proxy_res {
        Err(ProxyError::CompositorError {
            object_id: 7,
            interface: Some(Interface::XdgSurface),
            code: 3,
            message,
        }) => assert_eq!(message, "xdg_surface has never been configured"),
        other => return Err(format!("expected CompositorError, got {other:?}").into()),
    }

    let (client_fd, server_fd) = seqpacket_pair()?;
    let mut h2 = TestHarness::start(
        DisplayPolicy::On,
        "err-close-vm",
        Some(RedeemClient::from_fd(client_fd)),
    )?;
    h2.handshake()?;
    h2.guest_send(&wl_req_get_registry(2))?;
    let reg = h2.comp_recv(0)?;
    assert_eq!((reg.object_id, reg.opcode), (1, 1));
    h2.comp_send(wl_evt_global(2, 1, "wp_linux_drm_syncobj_manager_v1", 1)?)?;
    let global = h2.guest_recv()?;
    assert!(matches!(
        global,
        HostToGuest::WlMessage {
            object_id: 2,
            opcode: 0,
            ..
        }
    ));
    h2.guest_send(&wl_req_bind(2, 1, "wp_linux_drm_syncobj_manager_v1", 1, 3)?)?;
    let bind = h2.comp_recv(0)?;
    assert_eq!((bind.object_id, bind.opcode), (2, 0));

    h2.guest_send(&GuestToHost::SyncobjImportTimeline {
        manager_id: 3,
        timeline_id: 4,
        token: DisplayToken([0xCC; 16]),
    })?;
    let redeem_req = recv_redeem_req(server_fd.as_fd())?;
    assert_eq!(redeem_req[0], REDEEM_VER);
    assert_eq!(redeem_req[1], 2);

    let mut err2 = ArgWriter::new();
    err2.write_u32(3);
    err2.write_u32(1);
    err2.write_string("syncobj manager failed")?;
    h2.comp_send(WireMessage {
        object_id: 1,
        opcode: 0,
        payload: err2.into_bytes(),
        fds: Vec::new(),
    })?;
    h2.close_compositor();

    let syncobj_fd = make_memfd_with(b"syncobj-fd")?;
    send_redeem_reply(server_fd.as_fd(), 0, 0, Some(syncobj_fd.as_fd()))?;

    let guest_evt2 = h2.guest_recv()?;
    assert!(matches!(
        guest_evt2,
        HostToGuest::WlMessage {
            object_id: 1,
            opcode: 0,
            ..
        }
    ));

    let proxy_res2 = h2.finish_expecting_error();
    match proxy_res2 {
        Err(ProxyError::CompositorError {
            object_id: 3,
            interface: Some(Interface::WpLinuxDrmSyncobjManagerV1),
            code: 1,
            message,
        }) => assert_eq!(message, "syncobj manager failed"),
        other => return Err(format!("expected CompositorError after close, got {other:?}").into()),
    }
    Ok(())
}

fn setup_shm_pool_and_offset_buffer(h: &mut TestHarness) -> Result<(), Box<dyn Error>> {
    h.handshake()?;
    h.guest_send(&wl_req_get_registry(2))?;
    let reg = h.comp_recv(0)?;
    assert_eq!((reg.object_id, reg.opcode), (1, 1));
    h.comp_send(wl_evt_global(2, 1, "wl_shm", 2)?)?;
    assert!(matches!(
        h.guest_recv()?,
        HostToGuest::WlMessage {
            object_id: 2,
            opcode: 0,
            ..
        }
    ));
    h.guest_send(&wl_req_bind(2, 1, "wl_shm", 2, 3)?)?;
    let bind = h.comp_recv(0)?;
    assert_eq!((bind.object_id, bind.opcode), (2, 0));

    // Create 128-byte pool (id=4) and buffer (id=5) spanning [32, 96) inside the pool.
    h.guest_send(&GuestToHost::ShmCreatePool {
        shm_id: 3,
        pool_id: 4,
        size: 128,
    })?;
    let pool_msg = h.comp_recv(1)?;
    assert_eq!((pool_msg.object_id, pool_msg.opcode), (3, 0));

    let mut cb = ArgWriter::new();
    for val in [5i32, 32, 4, 4, 16, 0] {
        cb.write_i32(val);
    }
    h.guest_send(&GuestToHost::WlMessage {
        object_id: 4,
        opcode: 0,
        payload: cb.into_bytes(),
    })?;
    let cb_msg = h.comp_recv(0)?;
    assert_eq!((cb_msg.object_id, cb_msg.opcode), (4, 0));
    Ok(())
}

#[test]
fn rejects_shm_buffer_write_outside_buffer_slice_within_pool() -> Result<(), Box<dyn Error>> {
    // (a) Write starting before buffer.offset (16 < 32), even though [16, 32) is inside pool [0, 128).
    let mut h_before = TestHarness::start(DisplayPolicy::On, "shm-oob-before", None)?;
    setup_shm_pool_and_offset_buffer(&mut h_before)?;
    h_before.guest_send(&GuestToHost::ShmBufferWrite {
        buffer_id: 5,
        offset: 16,
        bytes: vec![0xAA; 16],
    })?;
    assert!(matches!(
        h_before.finish_expecting_error(),
        Err(ProxyError::ShmWriteOutOfBounds)
    ));

    // (b) Write extending past buffer.offset + byte_len (80 + 32 = 112 > 96), even though [80, 112) is inside pool [0, 128).
    let mut h_after = TestHarness::start(DisplayPolicy::On, "shm-oob-after", None)?;
    setup_shm_pool_and_offset_buffer(&mut h_after)?;
    h_after.guest_send(&GuestToHost::ShmBufferWrite {
        buffer_id: 5,
        offset: 80,
        bytes: vec![0xBB; 32],
    })?;
    assert!(matches!(
        h_after.finish_expecting_error(),
        Err(ProxyError::ShmWriteOutOfBounds)
    ));
    Ok(())
}
