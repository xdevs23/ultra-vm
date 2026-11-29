#!/usr/bin/env python3
import os
import select
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

SUPERVISOR = Path(__file__).resolve().parent.parent / "host" / "supervise.sh"


class SuperviseTests(unittest.TestCase):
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

    def file_server(self, keep):
        return self.stand_in("file-server", f"""
case "$1" in
  join) echo 1024 ;;
  socket) echo /nonexistent ;;
  keep) {keep} ;;
esac""")

    def blocking_file_server(self):
        return self.file_server(keep=f"read -r _ < {self.never_written}")

    def socket_binder(self, body='shift 2\nexec "$@"'):
        return self.stand_in("socket-binder", body)

    def supervise(self, hostdo_broker, file_server, host_service="true", gpu_relay=None,
                  socket_binder=None, stderr=subprocess.DEVNULL):
        qemu = self.base / "qemu-system-x86"
        qemu.symlink_to(self.bash)
        runner = self.base / "runner" / "bin"
        runner.mkdir(parents=True)
        microvm = runner / "microvm-run"
        microvm.write_text(f"#!{self.bash}\nexec {qemu} -c 'read -r _ < {self.vm_may_end}'\n")
        microvm.chmod(0o755)
        share_broker = self.stand_in("share-broker", f"read -r _ < {self.never_written}")
        script = SUPERVISOR.read_text()
        for placeholder, command in (
            ("@fileServer@", str(file_server)),
            ("@setpriv@", "setpriv"),
            ("@hostdoBroker@", str(hostdo_broker)),
            ("@shareBroker@", str(share_broker)),
            ("@hostService@", str(host_service)),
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
             "namespace", "project", "49195", "127.0.0.1:0"],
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
echo "$2 $3 $4" > {self.starts}
[ -e {ended_once} ] && read -r _ < {self.never_written}
touch {ended_once}
exit 1""")
        supervisor = self.supervise(self.blocking_broker(), keeper)
        exited = os.pidfd_open(supervisor.pid)
        self.addCleanup(os.close, exited)
        kept = f"namespace {self.vm / 'namespace-rules'} 1024\n".encode()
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


if __name__ == "__main__":
    unittest.main()
