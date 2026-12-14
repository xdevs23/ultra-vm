#!/usr/bin/env python3
import json
import os
import select
import shutil
import signal
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

if __package__:
    from .vm_logs import resolve_vm_logs
else:
    from vm_logs import resolve_vm_logs

ROOT = Path(__file__).resolve().parent.parent
SUPERVISOR = ROOT / "host" / "supervise.sh"
VOIDPORT_SOCKET = "keeper-test.sock"
VOIDPORT_TAG = "voidport-test"
VOIDPORT_QUEUES = "3"
VOIDPORT_DAX_WINDOW = str(64 * 1024 * 1024)


class SuperviseTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.vm_logs = resolve_vm_logs()

    def setUp(self):
        self.base = Path(tempfile.mkdtemp(prefix="supervise-"))
        self.addCleanup(shutil.rmtree, self.base, True)
        self.vm = self.base / "vms" / "vm"
        (self.vm / "data").mkdir(parents=True)
        self.registry = self.base / "registry.json"
        self.registry.write_text("{}")
        self.bash = shutil.which("bash")
        self.never_written = self.fifo("never-written")
        self.starts = self.fifo("starts")
        self.vm_may_end = self.fifo("vm-may-end")
        self.render_node = "/dev/dri/renderD128"
        self.keeper_args = self.base / "keeper-args"
        self.keeper_pid = self.base / "keeper-pid"
        self.qemu_saw = self.base / "qemu-saw"

    def fifo(self, name):
        path = self.base / name
        os.mkfifo(path)
        return path

    def stand_in(self, name, body):
        program = self.base / name
        program.write_text(f"#!{self.bash}\n{body}\n")
        program.chmod(0o755)
        return program

    def blocking_broker(self):
        return self.stand_in("hostdo-broker", f"""
mkdir -p "$1/hostdo" && touch "$1/hostdo/ready"
read -r _ < {self.never_written}""")

    def exited(self, pid):
        try:
            descriptor = os.pidfd_open(pid)
        except ProcessLookupError:
            return True
        try:
            ready, _, _ = select.select([descriptor], [], [], 30)
            return bool(ready)
        finally:
            os.close(descriptor)

    def running(self, pid):
        return Path(f"/proc/{pid}").exists()

    def file_server(self, keep, leave="true"):
        return self.stand_in("file-server", f"""
case "$1" in
  join) echo 1024 ;;
  socket) echo /nonexistent ;;
  vhost-user-socket) echo /run/voidport/vhost-user.sock ;;
  keep) {keep} ;;
  leave) {leave} ;;
esac""")

    def voidport_keeper(self, after_binding=None):
        after_binding = after_binding or f"read -r _ < {self.never_written}"
        return self.stand_in("voidport-keeper", f"""
printf '%s\\n' "$PWD" "$@" > {self.keeper_args}
echo "$$" > {self.keeper_pid}
{sys.executable} -c 'import socket, sys; socket.socket(socket.AF_UNIX).bind(sys.argv[1])' "$2"
{after_binding}""")

    def blocking_file_server(self):
        return self.file_server(keep=f"read -r _ < {self.never_written}")

    def socket_binder(self, body='shift 2\nexec "$@"'):
        return self.stand_in("socket-binder", body)

    def default_display_broker(self):
        return self.stand_in("display-broker", f"""
case "$1" in
  bind-seqpacket)
    shift 3
    exec "$@"
    ;;
  serve)
    read -r _ < {self.never_written}
    ;;
esac""")

    def supervise(self, hostdo_broker, file_server, host_service="true", gpu_relay=None,
                  socket_binder=None, voidport_keeper=None, stderr=subprocess.DEVNULL,
                  qemu_launch="exec", display_broker=None, display_host="/bin/display-host",
                  bwrap="/bin/bwrap", display_port="", display_policy="off",
                  qemu_pre_command="", vm_logs=None):
        qemu = self.base / "qemu-system-x86"
        qemu.symlink_to(self.bash)
        runner = self.base / "runner" / "bin"
        runner.mkdir(parents=True)
        microvm = runner / "microvm-run"
        microvm.write_text(
            f"#!{self.bash}\n"
            f"if [ -S {VOIDPORT_SOCKET} ]; then echo bound; else echo unbound; fi > {self.qemu_saw}\n"
            f"{qemu_pre_command}\n"
            f"{qemu_launch} {qemu} -c 'read -r _ < {self.vm_may_end}'\n"
        )
        microvm.chmod(0o755)
        share_broker = self.stand_in("share-broker", f"read -r _ < {self.never_written}")
        script = SUPERVISOR.read_text()
        for placeholder, command in (
            ("@fileServer@", str(file_server)),
            ("@voidportKeeper@", str(voidport_keeper or self.voidport_keeper())),
            ("@voidportSocket@", VOIDPORT_SOCKET),
            ("@voidportTag@", VOIDPORT_TAG),
            ("@voidportQueues@", VOIDPORT_QUEUES),
            ("@voidportDaxWindow@", VOIDPORT_DAX_WINDOW),
            ("@setpriv@", "setpriv"),
            ("@hostdoBroker@", str(hostdo_broker)),
            ("@shareBroker@", str(share_broker)),
            ("@hostService@", str(host_service)),
            ("@displayBroker@", str(display_broker or self.default_display_broker())),
            ("@displayHost@", str(display_host)),
            ("@bwrap@", str(bwrap)),
            ("@displayRedeemSocket@", "ftlproxy-display.sock"),
            ("@vmLogs@", str(vm_logs or self.vm_logs)),
        ):
            script = script.replace(placeholder, command)
        if gpu_relay is not None:
            (self.vm / "gpu-render-node").write_text(f"{self.render_node}\n")
            for placeholder, command in (
                ("@socketBinder@", str(socket_binder)),
                ("@gpuRelay@", str(gpu_relay)),
                ("@gpuSocket@", "ftlproxy.sock"),
            ):
                script = script.replace(placeholder, command)
        supervisor_script = self.base / "supervise.sh"
        supervisor_script.write_text(script)
        supervisor = subprocess.Popen(
            [self.bash, str(supervisor_script), str(self.vm), str(self.vm / "data"),
             str(runner.parent), str(self.registry), "vm", str(self.base), "42", "49194",
             "namespace", "store-namespace", "project", "49195", "127.0.0.1:0",
             str(display_port), str(display_policy)],
            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=stderr,
        )
        if supervisor.stderr is not None:
            self.addCleanup(supervisor.stderr.close)
        self.addCleanup(supervisor.wait)
        self.addCleanup(supervisor.terminate)
        return supervisor

    def test_a_broker_that_ends_while_the_vm_runs_is_started_again(self):
        ended_once = self.base / "ended-once"
        broker = self.stand_in("hostdo-broker", f"""
mkdir -p "$1/hostdo" && touch "$1/hostdo/ready"
echo started > {self.starts}
[ -e {ended_once} ] && read -r _ < {self.never_written}
touch {ended_once}
exit 1""")
        supervisor = self.supervise(broker, self.blocking_file_server())
        exited = os.pidfd_open(supervisor.pid)
        self.addCleanup(os.close, exited)
        with open(self.starts, "r+b", buffering=0) as starts, \
                open(self.vm_may_end, "r+b", buffering=0) as vm_may_end:
            for _ in range(2):
                ready, _, _ = select.select([starts, exited], [], [])
                self.assertIn(starts, ready, "the supervisor exited before the broker started")
                self.assertEqual(starts.readline(), b"started\n")
            (self.vm / "handed-off").touch()
            vm_may_end.write(b"\n")
            self.assertEqual(supervisor.wait(), 0)
        self.assertFalse(self.vm.exists())

    def test_a_host_service_that_ends_while_the_vm_runs_is_started_again(self):
        (self.vm / "qemu-args").write_text("-m\n512M\n")
        ended_once = self.base / "ended-once"
        service = self.stand_in("host-service", f"""
echo started > {self.starts}
[ -e {ended_once} ] && read -r _ < {self.never_written}
touch {ended_once}
exit 1""")
        supervisor = self.supervise(self.blocking_broker(), self.blocking_file_server(), service)
        exited = os.pidfd_open(supervisor.pid)
        self.addCleanup(os.close, exited)
        with open(self.starts, "r+b", buffering=0) as starts, \
                open(self.vm_may_end, "r+b", buffering=0) as vm_may_end:
            for _ in range(2):
                ready, _, _ = select.select([starts, exited], [], [])
                self.assertIn(starts, ready, "the supervisor exited before the service started")
                self.assertEqual(starts.readline(), b"started\n")
            vm_may_end.write(b"\n")
            self.assertEqual(supervisor.wait(), 0)

    def test_a_file_server_keeper_that_ends_while_the_vm_runs_is_started_again(self):
        ended_once = self.base / "ended-once"
        keeper = self.file_server(keep=f"""
shift
echo "$*" > {self.starts}
[ -e {ended_once} ] && read -r _ < {self.never_written}
touch {ended_once}
exit 1""")
        supervisor = self.supervise(self.blocking_broker(), keeper)
        exited = os.pidfd_open(supervisor.pid)
        self.addCleanup(os.close, exited)
        kept = (f"namespace {self.vm / 'namespace-rules'} 1024"
                f" store-namespace {self.vm / 'store-rules'}\n").encode()
        with open(self.starts, "r+b", buffering=0) as starts, \
                open(self.vm_may_end, "r+b", buffering=0) as vm_may_end:
            for _ in range(2):
                ready, _, _ = select.select([starts, exited], [], [])
                self.assertIn(starts, ready, "the supervisor exited before the keeper started")
                self.assertEqual(starts.readline(), kept)
            vm_may_end.write(b"\n")
            self.assertEqual(supervisor.wait(), 0)

    def test_a_killed_supervisor_takes_the_vm_and_its_service_down(self):
        (self.vm / "qemu-args").write_text("-m\n512M\n")
        service_pid = self.base / "service-pid"
        service = self.stand_in("host-service", f"""
echo "$$" > {service_pid}
echo started > {self.starts}
read -r _ < {self.never_written}""")
        supervisor = self.supervise(self.blocking_broker(), self.blocking_file_server(), service)
        with open(self.starts, "r+b", buffering=0) as starts, \
                open(self.vm_may_end, "r+b", buffering=0):
            self.assertEqual(starts.readline(), b"started\n")
            qemu = int((self.vm / "qemu.pid").read_text())
            service = int(service_pid.read_text())
            self.assertTrue(self.running(qemu))
            supervisor.kill()
            supervisor.wait()
            self.assertTrue(self.exited(qemu), "qemu outlived its supervisor")
            self.assertTrue(self.exited(service), "the host service outlived its supervisor")

    def test_a_terminated_supervisor_takes_down_a_qemu_its_runner_forked(self):
        (self.vm / "qemu-args").write_text("-m\n512M\n")
        service = self.stand_in("host-service", f"""
echo started > {self.starts}
read -r _ < {self.never_written}""")
        supervisor = self.supervise(self.blocking_broker(), self.blocking_file_server(), service,
                                    qemu_launch="")
        with open(self.starts, "r+b", buffering=0) as starts:
            self.assertEqual(starts.readline(), b"started\n")
            qemu = int((self.vm / "qemu.pid").read_text())
            self.assertTrue(self.running(qemu))
            supervisor.terminate()
            supervisor.wait()
            self.assertTrue(self.exited(qemu), "a forked qemu outlived its supervisor")

    def test_a_handed_off_vm_leaves_the_registry_before_the_file_server(self):
        leave_saw = self.base / "leave-saw"
        file_server = self.file_server(
            keep=f"read -r _ < {self.never_written}",
            leave=f"if [ -e {self.registry} ]; then echo listed; else echo unlisted; fi > {leave_saw}",
        )
        (self.vm / "handed-off").touch()
        supervisor = self.supervise(self.blocking_broker(), file_server)
        with open(self.vm_may_end, "r+b", buffering=0) as vm_may_end:
            vm_may_end.write(b"\n")
            self.assertEqual(supervisor.wait(), 0)
        self.assertEqual(leave_saw.read_text(), "unlisted\n")
        self.assertFalse(self.registry.exists())
        self.assertFalse(self.vm.exists())

    def test_a_gpu_relay_serves_its_render_node_until_the_vm_ends(self):
        relay_pid = self.base / "relay-pid"
        relay = self.stand_in("gpu-relay", f"""
echo "$$" > {relay_pid}
echo "$1" > {self.starts}
read -r _ < {self.never_written}""")
        supervisor = self.supervise(self.blocking_broker(), self.blocking_file_server(),
                                    gpu_relay=relay, socket_binder=self.socket_binder())
        with open(self.starts, "r+b", buffering=0) as starts, \
                open(self.vm_may_end, "r+b", buffering=0) as vm_may_end:
            self.assertEqual(starts.readline(), f"{self.render_node}\n".encode())
            relay = int(relay_pid.read_text())
            vm_may_end.write(b"\n")
            self.assertEqual(supervisor.wait(), 0)
            self.assertTrue(self.exited(relay), "the GPU relay outlived its VM")

    def test_a_gpu_relay_whose_socket_does_not_come_up_stops_the_launch_before_the_vm(self):
        relay = self.stand_in("gpu-relay", f"read -r _ < {self.never_written}")
        supervisor = self.supervise(self.blocking_broker(), self.blocking_file_server(),
                                    gpu_relay=relay, socket_binder=self.socket_binder("exit 111"))
        self.assertEqual(supervisor.wait(), 1)
        self.assertFalse((self.vm / "qemu.pid").exists())
        self.assertTrue(self.vm.exists())

    def test_a_gpu_relay_that_fails_while_the_vm_runs_leaves_the_vm_running(self):
        (self.vm / "qemu-args").write_text("-m\n512M\n")
        relay = self.stand_in("gpu-relay", "echo relay-failure >&2\nexit 1")
        supervisor = self.supervise(self.blocking_broker(), self.blocking_file_server(),
                                    gpu_relay=relay, socket_binder=self.socket_binder(),
                                    stderr=subprocess.PIPE)
        with open(self.vm_may_end, "r+b", buffering=0) as vm_may_end:
            reported = next(line for line in supervisor.stderr if b"GPU relay" in line)
            self.assertIn(b"the GPU relay exited with status 1", reported)
            self.assertEqual(supervisor.stderr.readline(), b"relay-failure\n")
            vm_may_end.write(b"\n")
            self.assertEqual(supervisor.wait(), 0)


    def test_the_voidport_keeper_binds_its_socket_before_the_vm_starts(self):
        supervisor = self.supervise(self.blocking_broker(), self.blocking_file_server())
        with open(self.vm_may_end, "r+b", buffering=0) as vm_may_end:
            vm_may_end.write(b"\n")
            self.assertEqual(supervisor.wait(), 0)
        self.assertEqual(self.qemu_saw.read_text(), "bound\n")
        self.assertEqual(self.keeper_args.read_text().splitlines(), [
            str(self.vm),
            "--vm", VOIDPORT_SOCKET,
            "--server", "/run/voidport/vhost-user.sock",
            "--tag", VOIDPORT_TAG,
            "--queues", VOIDPORT_QUEUES,
            "--dax-window", VOIDPORT_DAX_WINDOW,
        ])

    def test_the_voidport_keeper_ends_with_the_vm(self):
        supervisor = self.supervise(self.blocking_broker(), self.blocking_file_server())
        with open(self.vm_may_end, "r+b", buffering=0) as vm_may_end:
            vm_may_end.write(b"\n")
            self.assertEqual(supervisor.wait(), 0)
        keeper = int(self.keeper_pid.read_text())
        self.assertTrue(self.exited(keeper), "the voidport keeper outlived its VM")

    def test_a_voidport_keeper_that_binds_no_socket_stops_the_launch_before_the_vm(self):
        keeper = self.stand_in("voidport-keeper", "echo keeper-failure >&2\nexit 1")
        supervisor = self.supervise(self.blocking_broker(), self.blocking_file_server(),
                                    voidport_keeper=keeper, stderr=subprocess.PIPE)
        self.assertEqual(supervisor.wait(), 1)
        reported = supervisor.stderr.read()
        self.assertIn(b"the voidport keeper did not come up", reported)
        self.assertIn(b"keeper-failure", reported)
        self.assertFalse(self.qemu_saw.exists())
        self.assertTrue(self.vm.exists())

    def test_a_voidport_keeper_that_fails_while_the_vm_runs_stops_the_vm(self):
        (self.vm / "qemu-args").write_text("-m\n512M\n")
        keeper_may_fail = self.fifo("keeper-may-fail")
        keeper_starts = self.base / "keeper-starts"
        keeper = self.voidport_keeper(after_binding=f"""
echo started >> {keeper_starts}
read -r _ < {keeper_may_fail}
echo keeper-failure >&2
exit 3""")
        service = self.stand_in("host-service", f"""
echo started > {self.starts}
read -r _ < {self.never_written}""")
        supervisor = self.supervise(self.blocking_broker(), self.blocking_file_server(), service,
                                    voidport_keeper=keeper, stderr=subprocess.PIPE)
        with open(self.starts, "r+b", buffering=0) as starts, \
                open(self.vm_may_end, "r+b", buffering=0), \
                open(keeper_may_fail, "r+b", buffering=0) as fail_keeper:
            self.assertEqual(starts.readline(), b"started\n")
            qemu = int((self.vm / "qemu.pid").read_text())
            fail_keeper.write(b"\n")
            self.assertTrue(self.exited(supervisor.pid),
                            "the VM kept running without its voidport keeper")
            self.assertEqual(supervisor.wait(), 3)
        reported = supervisor.stderr.read()
        self.assertIn(b"the voidport keeper exited with status 3", reported)
        self.assertIn(b"keeper-failure", reported)
        self.assertTrue(self.exited(qemu), "qemu outlived its failed voidport keeper")
        self.assertEqual(keeper_starts.read_text(), "started\n",
                         "the voidport keeper was started again")

    def test_qemu_is_killed_before_the_processes_that_serve_it(self):
        (self.vm / "qemu-args").write_text("-m\n512M\n")
        service_pid = self.base / "service-pid"
        service = self.stand_in("host-service", f"""
echo "$$" > {service_pid}
echo started > {self.starts}
read -r _ < {self.never_written}""")
        supervisor = self.supervise(self.blocking_broker(), self.blocking_file_server(), service)
        with open(self.starts, "r+b", buffering=0) as starts, \
                open(self.vm_may_end, "r+b", buffering=0) as vm_may_end:
            self.assertEqual(starts.readline(), b"started\n")
            inherited = self.oom_score_adj("self")
            self.assertEqual(self.oom_score_adj(supervisor.pid), inherited)
            self.assertEqual(self.oom_score_adj(int((self.vm / "qemu.pid").read_text())), 500)
            self.assertEqual(self.oom_score_adj(int(self.keeper_pid.read_text())), inherited)
            self.assertEqual(self.oom_score_adj(int(service_pid.read_text())), inherited)
            vm_may_end.write(b"\n")
            self.assertEqual(supervisor.wait(), 0)

    def oom_score_adj(self, pid):
        return int(Path(f"/proc/{pid}/oom_score_adj").read_text())

    def test_a_voidport_keeper_that_ends_cleanly_reports_no_failure(self):
        keeper = self.voidport_keeper(after_binding=f"""
echo started > {self.starts}
echo keeper-disconnected >&2
exit 0""")
        supervisor = self.supervise(self.blocking_broker(), self.blocking_file_server(),
                                    voidport_keeper=keeper, stderr=subprocess.PIPE)
        with open(self.starts, "r+b", buffering=0) as starts, \
                open(self.vm_may_end, "r+b", buffering=0) as vm_may_end:
            self.assertEqual(starts.readline(), b"started\n")
            self.assertTrue(self.exited(int(self.keeper_pid.read_text())),
                            "the voidport keeper did not end")
            vm_may_end.write(b"\n")
            self.assertEqual(supervisor.wait(), 0)
        reported = supervisor.stderr.read()
        self.assertNotIn(b"voidport keeper", reported)
        self.assertNotIn(b"keeper-disconnected", reported)

    def test_gpu_relay_is_wrapped_with_bind_seqpacket_and_fd_placeholder(self):
        broker_args = self.base / "bind-seqpacket-args"
        relay_args = self.base / "relay-args"
        display_broker = self.stand_in("display-broker", f"""
if [ "$1" = bind-seqpacket ]; then
  printf '%s\\n' "$@" > {broker_args}
  shift 3
  exec "$@"
fi
read -r _ < {self.never_written}""")
        relay = self.stand_in("gpu-relay", f"""
printf '%s\\n' "$@" > {relay_args}
echo started > {self.starts}
read -r _ < {self.never_written}""")
        supervisor = self.supervise(
            self.blocking_broker(),
            self.blocking_file_server(),
            gpu_relay=relay,
            socket_binder=self.socket_binder(),
            display_broker=display_broker,
        )
        with open(self.starts, "r+b", buffering=0) as starts, \
                open(self.vm_may_end, "r+b", buffering=0) as vm_may_end:
            self.assertEqual(starts.readline(), b"started\n")
            vm_may_end.write(b"\n")
            self.assertEqual(supervisor.wait(), 0)
        self.assertEqual(
            broker_args.read_text().splitlines(),
            [
                "bind-seqpacket",
                str(self.vm / "ftlproxy-display.sock"),
                "--",
                str(relay),
                self.render_node,
                "{FD}",
            ],
        )
        self.assertEqual(relay_args.read_text().splitlines(), [self.render_node, "{FD}"])

    def test_display_broker_starts_restarts_on_crash_and_exits_with_vm(self):
        ended_once = self.base / "display-ended-once"
        broker_args = self.base / "display-broker-args"
        broker_pid = self.base / "display-broker-pid"
        display_broker = self.stand_in("display-broker", f"""
if [ "$1" = bind-seqpacket ]; then
  shift 3
  exec "$@"
fi
printf '%s\\n' "$@" > {broker_args}
echo "$$" > {broker_pid}
echo started > {self.starts}
[ -e {ended_once} ] && read -r _ < {self.never_written}
touch {ended_once}
exit 1""")
        relay = self.stand_in("gpu-relay", f"read -r _ < {self.never_written}")
        supervisor = self.supervise(
            self.blocking_broker(),
            self.blocking_file_server(),
            gpu_relay=relay,
            socket_binder=self.socket_binder(),
            display_broker=display_broker,
            display_host="/bin/custom-display-host",
            bwrap="/bin/custom-bwrap",
            display_port="51242",
            display_policy="ask",
        )
        exited = os.pidfd_open(supervisor.pid)
        self.addCleanup(os.close, exited)
        with open(self.starts, "r+b", buffering=0) as starts, \
                open(self.vm_may_end, "r+b", buffering=0) as vm_may_end:
            for _ in range(2):
                ready, _, _ = select.select([starts, exited], [], [])
                self.assertIn(starts, ready, "the supervisor exited before the display broker started")
                self.assertEqual(starts.readline(), b"started\n")
            pid = int(broker_pid.read_text())
            self.assertTrue(self.running(pid))
            vm_may_end.write(b"\n")
            self.assertEqual(supervisor.wait(), 0)
            self.assertTrue(self.exited(pid), "the display broker outlived its VM")
        self.assertEqual(
            broker_args.read_text().splitlines(),
            [
                "serve",
                "--vm-dir", str(self.vm),
                "--vm-id", "vm",
                "--project", str(self.base),
                "--cid", "42",
                "--port", "51242",
                "--policy", "ask",
                "--display-host", "/bin/custom-display-host",
                "--bwrap", "/bin/custom-bwrap",
                "--redeem-socket", str(self.vm / "ftlproxy-display.sock"),
            ],
        )

    def test_a_handed_off_vm_retains_non_empty_logs_frees_artifacts_and_prunes_expired(self):
        outside_target = self.base / "gc-target"
        outside_target.write_text("store closure")
        (self.vm / "gc-root").symlink_to(outside_target)
        (self.vm / "store-rw.img").write_text("disk")
        (self.vm / "qemu-args").write_text("-m\n512M\n")
        (self.vm / "handed-off").touch()

        vms_dir = self.base / "vms"
        expired = vms_dir / "expired-vm"
        expired.mkdir()
        (expired / "serial.log").write_text("old boot log\n")
        (expired / "exited.json").write_text(
            json.dumps({"exited_at_epoch": 1_000_000_000})
        )
        fresh = vms_dir / "fresh-vm"
        fresh.mkdir()
        (fresh / "serial.log").write_text("recent boot log\n")
        (fresh / "exited.json").write_text(
            json.dumps({"exited_at_epoch": 4_000_000_000})
        )

        supervisor = self.supervise(
            self.blocking_broker(),
            self.blocking_file_server(),
            qemu_pre_command="echo guest-serial-output",
        )
        with open(self.vm_may_end, "r+b", buffering=0) as vm_may_end:
            vm_may_end.write(b"\n")
            self.assertEqual(supervisor.wait(), 0)

        self.assertTrue(self.vm.exists())
        self.assertEqual((self.vm / "serial.log").read_text(), "guest-serial-output\n")
        self.assertEqual((self.vm / "qemu-args").read_text(), "-m\n512M\n")
        record = json.loads((self.vm / "exited.json").read_text())
        self.assertEqual(record["vm_id"], "vm")
        self.assertEqual(record["project"], str(self.base))
        self.assertEqual(record["role"], "project")
        self.assertEqual(record["exit_status"], 0)
        self.assertEqual(record["reason"], "qemu-exit")
        self.assertIsInstance(record["exited_at_epoch"], int)
        self.assertTrue(record["exited_at"].endswith("Z"))

        for removed in (
            "gc-root",
            "store-rw.img",
            "data",
            "hostdo",
            "supervisor.pid",
            "qemu.pid",
            "handed-off",
            VOIDPORT_SOCKET,
            "hostdo.log",
            "share-broker.log",
        ):
            self.assertFalse(
                (self.vm / removed).exists() or (self.vm / removed).is_symlink(),
                f"{removed} should have been removed",
            )
        self.assertFalse(self.registry.exists())
        self.assertTrue(outside_target.exists())
        self.assertFalse(expired.exists())
        self.assertTrue(fresh.exists())

    def test_a_terminated_handed_off_vm_retains_logs_with_terminated_reason(self):
        (self.vm / "qemu-args").write_text("-m\n512M\n")
        (self.vm / "handed-off").touch()
        service = self.stand_in("host-service", f"""
echo started > {self.starts}
read -r _ < {self.never_written}""")
        supervisor = self.supervise(
            self.blocking_broker(),
            self.blocking_file_server(),
            service,
            qemu_pre_command="echo boot-before-term",
        )
        with open(self.starts, "r+b", buffering=0) as starts:
            self.assertEqual(starts.readline(), b"started\n")
            supervisor.terminate()
            self.assertEqual(supervisor.wait(), 143)
        self.assertTrue((self.vm / "serial.log").exists())
        record = json.loads((self.vm / "exited.json").read_text())
        self.assertEqual(record["reason"], "terminated")
        self.assertEqual(record["exit_status"], 143)
        self.assertFalse((self.vm / "supervisor.pid").exists())
        self.assertFalse((self.vm / "qemu.pid").exists())
        self.assertFalse((self.vm / "data").exists())

    def test_voidport_keeper_failure_retains_keeper_log_and_reason(self):
        (self.vm / "qemu-args").write_text("-m\n512M\n")
        (self.vm / "handed-off").touch()
        keeper_may_fail = self.fifo("keeper-may-fail-retain")
        keeper = self.voidport_keeper(after_binding=f"""
read -r _ < {keeper_may_fail}
echo keeper-fatal-error >&2
exit 3""")
        service = self.stand_in("host-service", f"""
echo started > {self.starts}
read -r _ < {self.never_written}""")
        supervisor = self.supervise(
            self.blocking_broker(),
            self.blocking_file_server(),
            service,
            voidport_keeper=keeper,
        )
        with open(self.starts, "r+b", buffering=0) as starts, \
                open(keeper_may_fail, "r+b", buffering=0) as fail_keeper:
            self.assertEqual(starts.readline(), b"started\n")
            fail_keeper.write(b"\n")
            self.assertEqual(supervisor.wait(), 3)
        self.assertIn("keeper-fatal-error", (self.vm / "voidport-keeper.log").read_text())
        record = json.loads((self.vm / "exited.json").read_text())
        self.assertEqual(record["reason"], "voidport-keeper-exit")
        self.assertEqual(record["exit_status"], 3)
        self.assertFalse((self.vm / "data").exists())

    def test_signal_during_reap_does_not_abort_gc_root_removal_or_log_retention(self):
        outside_target = self.base / "gc-target-signal"
        outside_target.write_text("store closure")
        (self.vm / "gc-root").symlink_to(outside_target)
        (self.vm / "handed-off").touch()

        leave_entered = self.fifo("leave-entered")
        leave_may_finish = self.fifo("leave-may-finish")
        file_server = self.file_server(
            keep=f"read -r _ < {self.never_written}",
            leave=f"echo entered > {leave_entered}\nread -r _ < {leave_may_finish}",
        )
        supervisor = self.supervise(
            self.blocking_broker(),
            file_server,
            qemu_pre_command="echo serial-before-signal",
        )
        with open(self.vm_may_end, "r+b", buffering=0) as vm_may_end, \
                open(leave_entered, "r+b", buffering=0) as entered, \
                open(leave_may_finish, "r+b", buffering=0) as finish:
            vm_may_end.write(b"\n")
            self.assertEqual(entered.readline(), b"entered\n")
            supervisor.send_signal(signal.SIGINT)
            supervisor.send_signal(signal.SIGTERM)
            finish.write(b"\n")
            self.assertEqual(supervisor.wait(), 0)

        self.assertFalse((self.vm / "gc-root").exists() or (self.vm / "gc-root").is_symlink())
        self.assertTrue(outside_target.exists())
        self.assertEqual((self.vm / "serial.log").read_text(), "serial-before-signal\n")
        record = json.loads((self.vm / "exited.json").read_text())
        self.assertEqual(record["reason"], "qemu-exit")
        self.assertEqual(record["exit_status"], 0)

    def test_failing_vm_logs_still_releases_gc_root_and_preserves_logs(self):
        outside_target = self.base / "gc-target-fallback"
        outside_target.write_text("store closure")
        (self.vm / "gc-root").symlink_to(outside_target)
        (self.vm / "handed-off").touch()

        failing_vm_logs = self.stand_in(
            "failing-vm-logs",
            "echo retain-boom >&2\nexit 1",
        )
        supervisor = self.supervise(
            self.blocking_broker(),
            self.blocking_file_server(),
            stderr=subprocess.PIPE,
            qemu_pre_command="echo some-serial-log",
            vm_logs=failing_vm_logs,
        )
        with open(self.vm_may_end, "r+b", buffering=0) as vm_may_end:
            vm_may_end.write(b"\n")
            self.assertEqual(supervisor.wait(), 0)

        reported = supervisor.stderr.read()
        self.assertIn(b"retain-boom", reported)
        self.assertTrue(self.vm.exists())
        self.assertEqual((self.vm / "serial.log").read_text(), "some-serial-log\n")
        self.assertFalse((self.vm / "gc-root").exists() or (self.vm / "gc-root").is_symlink())
        self.assertTrue(outside_target.exists())


if __name__ == "__main__":
    unittest.main()
