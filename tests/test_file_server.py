#!/usr/bin/env python3
import fcntl
import json
import os
import re
import secrets
import select
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path


SCRIPT = Path(__file__).parents[1] / "host" / "file-server.sh"
NAMESPACE = re.compile(r"^[0-9a-f]{8}-[0-9a-f]{32}$")


def vsock_available():
    try:
        probe = socket.socket(socket.AF_VSOCK, socket.SOCK_STREAM)
    except (AttributeError, OSError):
        return False
    try:
        probe.bind((socket.VMADDR_CID_ANY, socket.VMADDR_PORT_ANY))
    except OSError:
        return False
    finally:
        probe.close()
    return True


def vsock_loopback_available():
    if not vsock_available():
        return False
    listener = socket.socket(socket.AF_VSOCK, socket.SOCK_STREAM)
    client = socket.socket(socket.AF_VSOCK, socket.SOCK_STREAM)
    client.settimeout(2)
    try:
        listener.bind((socket.VMADDR_CID_ANY, socket.VMADDR_PORT_ANY))
        listener.listen(1)
        client.connect((socket.VMADDR_CID_LOCAL, listener.getsockname()[1]))
    except OSError:
        return False
    finally:
        client.close()
        listener.close()
    return True


@unittest.skipUnless(os.environ.get("VOIDPORT_TEST_BIN"), "set VOIDPORT_TEST_BIN")
@unittest.skipUnless(vsock_available(), "needs vsock")
class FileServerTests(unittest.TestCase):
    def setUp(self):
        self.base = Path(tempfile.mkdtemp(prefix="cvfs-", dir="/tmp"))
        self.addCleanup(shutil.rmtree, self.base, True)
        self.addCleanup(self.stop_leftover_servers)
        self.binaries = Path(os.environ["VOIDPORT_TEST_BIN"])
        self.ctl_binary = self.binaries / "voidport-ctl"
        self.env = {
            **os.environ,
            "XDG_DATA_HOME": str(self.base / "data"),
            "NIX_REMOTE": "local",
            "NIX_STORE_DIR": str(self.base / "store"),
            "NIX_STATE_DIR": str(self.base / "state"),
            "NIX_LOG_DIR": str(self.base / "log"),
            "NIX_CONF_DIR": str(self.base / "conf"),
            "NIX_CONFIG": "substituters =\nsandbox = false\n",
        }
        self.run_base = self.base / "data" / "isolated-vm"
        self.tool = self.install_tool("1.0.7")
        self.server_dir = self.server_dir_of("1.0.7")
        self.shared = self.base / "shared"
        self.shared.mkdir()
        self.holders = []

    def stop_leftover_servers(self):
        for holder in self.holders:
            holder.kill()
            holder.wait()
        for pid_file in (self.run_base / "voidport").glob("*/voidportd.pid"):
            try:
                os.kill(int(pid_file.read_text()), signal.SIGKILL)
            except ProcessLookupError:
                pass


    def install_tool(self, version):
        package = self.base / f"isolated-vm-file-server-{version}"
        program = package / "bin" / "isolated-vm-file-server"
        program.parent.mkdir(parents=True)
        text = SCRIPT.read_text()
        text = text.replace("@voidportd@", str(self.binaries / "voidportd"))
        text = text.replace("@voidportCtl@", str(self.ctl_binary))
        text = text.replace("@voidportVersion@", version)
        program.write_text(f"#!{shutil.which('bash')}\n{text}")
        program.chmod(0o755)
        stored = subprocess.run(
            ["nix-store", "--add", str(package)],
            capture_output=True, text=True, env=self.env, check=True,
        ).stdout.strip()
        return Path(stored) / "bin" / "isolated-vm-file-server"

    def server_dir_of(self, version):
        return self.run_base / "voidport" / version

    def tool_run(self, *args, tool=None, **kwargs):
        return subprocess.run(
            ["bash", str(tool or self.tool), *args],
            capture_output=True, text=True, env=self.env, timeout=60, **kwargs,
        )

    def ctl(self, *args, server_dir=None):
        socket_path = (server_dir or self.server_dir) / "control.sock"
        result = subprocess.run(
            [str(self.ctl_binary), "--socket", str(socket_path), "--json", *args],
            capture_output=True, text=True, timeout=30,
        )
        return json.loads(result.stdout)

    def server_pid(self, server_dir=None):
        return int(((server_dir or self.server_dir) / "voidportd.pid").read_text())

    def server_running(self, server_dir=None):
        pid_file = (server_dir or self.server_dir) / "voidportd.pid"
        if not pid_file.exists():
            return False
        state = subprocess.run(
            ["ps", "-o", "stat=", "-p", pid_file.read_text().strip()],
            capture_output=True, text=True,
        ).stdout.strip()
        return bool(state) and not state.startswith("Z")

    def namespaces(self, server_dir=None):
        listed = self.ctl("namespace", "list", server_dir=server_dir)
        return sorted(entry["name"] for entry in listed["result"]["namespaces"])

    def shared_paths(self, vm):
        shown = self.ctl("namespace", "show", vm["namespace"])
        return sorted(rule["path"] for rule in shown["result"]["namespace"]["rules"])

    def rules_of(self, namespace):
        return self.ctl("namespace", "show", namespace)["result"]["namespace"]["rules"]

    def resolve(self, namespace, path):
        return self.ctl("resolve", namespace, path)["result"]["resolution"]

    def host_store_vm(self):
        host_store = self.base / "host-store"
        for name in ("0000-listed-by-path", "1111-listed-by-name", "2222-unlisted"):
            (host_store / name).mkdir(parents=True, exist_ok=True)
        names = self.base / "store-paths"
        names.write_text(f"{host_store / '0000-listed-by-path'}\n1111-listed-by-name\n")
        vm = self.new_vm()
        store_rules = vm["dir"] / "store-rules"
        store_rules.write_text(f"immutable\t/nix/.ro-store\t{host_store}\t{names}\n")
        vm["store_namespace"] = self.tool_run("name", vm["id"]).stdout.strip()
        vm["extra"] = [vm["store_namespace"], str(store_rules)]
        return vm, host_store

    def assert_only_the_shares_of_the_launch(self, vm):
        self.assertEqual(
            self.rules_of(vm["namespace"]),
            [{"path": str(self.shared), "mode": "rw", "target": str(self.shared)}],
        )

    def assert_host_store(self, vm, host_store):
        self.assertEqual(
            self.rules_of(vm["store_namespace"]),
            [
                {"path": "/nix/.ro-store", "mode": "immutable", "target": str(host_store),
                 "names_file": str(self.base / "store-paths")},
            ],
        )
        for name in ("0000-listed-by-path", "1111-listed-by-name"):
            with self.subTest(name=name):
                self.assertEqual(
                    self.resolve(vm["store_namespace"], f"/nix/.ro-store/{name}"),
                    {"kind": "host", "mode": "immutable", "host_path": str(host_store / name)},
                )
        for name in ("2222-unlisted", "3333-never-on-the-host"):
            with self.subTest(name=name):
                self.assertEqual(
                    self.resolve(vm["store_namespace"], f"/nix/.ro-store/{name}"), {"kind": "absent"}
                )

    def vsock_ports(self):
        return [
            listener["endpoint"].rpartition(":")[2]
            for listener in self.ctl("info")["result"]["listeners"]
            if listener["transport"] == "vsock"
        ]

    def vhost_user_endpoints(self):
        return [
            listener["endpoint"]
            for listener in self.ctl("info")["result"]["listeners"]
            if listener["transport"] == "vhost-user"
        ]

    def vhost_user_socket(self):
        result = self.tool_run("vhost-user-socket")
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout.strip()

    def end_server(self):
        exited = os.pidfd_open(self.server_pid())
        try:
            os.kill(self.server_pid(), signal.SIGKILL)
            select.select([exited], [], [])
        finally:
            os.close(exited)

    def end_vm(self, vm):
        vm["holder"].kill()
        vm["holder"].wait()

    def keep(self, vm, port):
        keeper = subprocess.Popen(
            ["bash", str(self.tool), "keep", vm["namespace"], str(vm["rules"]), port, *vm["extra"]],
            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, env=self.env,
        )
        self.holders.append(keeper)
        self.addCleanup(keeper.stdout.close)
        return keeper

    def new_vm(self, alive=True):
        vm_id = secrets.token_hex(4)
        directory = self.run_base / "vms" / vm_id
        directory.mkdir(parents=True)
        if alive:
            holder = subprocess.Popen(
                [sys.executable, "-c", "import time; time.sleep(600)", str(directory)],
                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            )
            self.holders.append(holder)
        else:
            holder = subprocess.Popen(["true"])
            holder.wait()
        (directory / "supervisor.pid").write_text(f"{holder.pid}\n")
        rules = directory / "namespace-rules"
        rules.write_text(f"rw\t{self.shared}\t{self.shared}\n")
        namespace = self.tool_run("name", vm_id).stdout.strip()
        return {
            "id": vm_id, "dir": directory, "rules": rules, "namespace": namespace,
            "holder": holder, "extra": [],
        }

    def join(self, vm, tool=None):
        return self.tool_run(
            "join", str(vm["dir"]), vm["namespace"], str(vm["rules"]), *vm["extra"], tool=tool
        )

    def leave(self, vm, tool=None):
        return self.tool_run("leave", vm["namespace"], *vm["extra"][::2], tool=tool)

    def tool_root(self, server_dir=None):
        link = (server_dir or self.server_dir) / "tool"
        roots = Path(self.env["NIX_STATE_DIR"]) / "gcroots" / "auto"
        if not link.is_symlink() or not roots.is_dir():
            return None
        if link not in [Path(os.readlink(root)) for root in roots.iterdir()]:
            return None
        return Path(os.readlink(link))

    def wait_for_tool_root(self, expected, server_dir=None):
        deadline = time.monotonic() + 30
        while self.tool_root(server_dir) != expected:
            self.assertLess(time.monotonic(), deadline, "the tool root never became as expected")
            time.sleep(0.05)

    def stall_root_registration(self):
        started, release = self.base / "root-started", self.base / "root-release"
        os.mkfifo(started)
        os.mkfifo(release)
        fake = self.base / "stalled-store" / "nix-store"
        fake.parent.mkdir()
        fake.write_text(
            f"#!{shutil.which('bash')}\n"
            f"echo started > {started}\n"
            f"read -r _ < {release}\n"
            f"{shutil.which('nix-store')} \"$@\"\n"
            "status=$?\n"
            f"echo finished > {started}\n"
            "exit $status\n"
        )
        fake.chmod(0o755)
        self.env["PATH"] = f"{fake.parent}{os.pathsep}{self.env['PATH']}"
        return started, release


    def test_names_are_unguessable_and_distinct(self):
        names = {self.tool_run("name", "0123abcd").stdout.strip() for _ in range(5)}
        self.assertEqual(len(names), 5)
        for name in names:
            self.assertRegex(name, NAMESPACE)
            self.assertTrue(name.startswith("0123abcd-"))
        self.assertNotEqual(self.tool_run("name", "not-an-id").returncode, 0)

    def test_the_first_vm_starts_the_server_and_gets_its_namespace(self):
        self.assertFalse(self.server_running())
        vm = self.new_vm()
        result = self.join(vm)
        self.assertEqual(result.returncode, 0, result.stderr)
        port = int(result.stdout.strip())
        self.assertTrue(self.server_running())
        self.assertEqual(self.namespaces(), [vm["namespace"]])
        self.assertEqual(self.vsock_ports(), [str(port)])
        vhost_user = self.vhost_user_socket()
        self.assertEqual(self.vhost_user_endpoints(), [vhost_user])
        self.assertTrue(Path(vhost_user).is_socket())
        self.assertEqual(
            sorted(entry["transport"] for entry in self.ctl("info")["result"]["listeners"]),
            ["vhost-user", "vsock"],
        )
        shown = subprocess.run(
            [str(self.ctl_binary), "--socket", str(self.server_dir / "control.sock"),
             "namespace", "show", vm["namespace"]],
            capture_output=True, text=True,
        ).stdout
        self.assertIn(str(self.shared), shown)
        self.assertIn("uid -> 0", shown)
        self.wait_for_tool_root(self.tool.parents[1])

    def test_the_server_is_killed_before_any_vm_when_the_host_runs_out_of_memory(self):
        result = self.join(self.new_vm())
        self.assertEqual(result.returncode, 0, result.stderr)
        oom_score_adj = Path(f"/proc/{self.server_pid()}/oom_score_adj").read_text()
        self.assertEqual(int(oom_score_adj), 900)

    def test_a_later_vm_reuses_the_server_and_its_port(self):
        first, second = self.new_vm(), self.new_vm()
        port = self.join(first).stdout.strip()
        pid = self.server_pid()
        self.assertEqual(self.join(second).stdout.strip(), port)
        self.assertEqual(self.server_pid(), pid)
        self.assertEqual(self.vhost_user_endpoints(), [self.vhost_user_socket()])
        self.assertEqual(self.namespaces(), sorted([first["namespace"], second["namespace"]]))

    def test_the_last_vm_to_leave_stops_the_server(self):
        first, second = self.new_vm(), self.new_vm()
        self.join(first)
        self.join(second)
        pid = self.server_pid()
        self.assertEqual(self.leave(first).returncode, 0)
        self.assertTrue(self.server_running())
        self.assertEqual(self.namespaces(), [second["namespace"]])
        self.assertEqual(self.leave(second).returncode, 0)
        self.assertFalse(self.server_running())
        self.assertFalse(os.path.exists(f"/proc/{pid}"))
        self.assertFalse((self.server_dir / "voidportd.pid").exists())
        self.assertFalse((self.server_dir / "state.toml").exists())
        self.wait_for_tool_root(None)

    def test_another_version_starts_a_server_of_its_own(self):
        newer_tool = self.install_tool("2.0.0")
        newer_dir = self.server_dir_of("2.0.0")
        older_vm, newer_vm = self.new_vm(), self.new_vm()
        older_port = self.join(older_vm).stdout.strip()
        result = self.join(newer_vm, tool=newer_tool)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotEqual(result.stdout.strip(), older_port)
        self.assertNotEqual(self.server_pid(newer_dir), self.server_pid())
        self.assertEqual(self.namespaces(newer_dir), [newer_vm["namespace"]])
        self.assertTrue(self.server_running())
        self.assertEqual(self.namespaces(), [older_vm["namespace"]])
        self.wait_for_tool_root(newer_tool.parents[1], newer_dir)
        self.assertEqual(self.leave(newer_vm, tool=newer_tool).returncode, 0)
        self.assertFalse(self.server_running(newer_dir))
        self.assertTrue(self.server_running())

    def test_a_sweep_stops_the_server_of_another_version_whose_every_vm_died(self):
        newer_tool = self.install_tool("2.0.0")
        vm = self.new_vm()
        self.join(vm)
        self.end_vm(vm)
        self.assertEqual(self.tool_run("sweep", tool=newer_tool).returncode, 0)
        self.assertFalse(self.server_running())
        self.wait_for_tool_root(None)

    def test_ctl_reaches_the_server_of_its_own_version(self):
        newer_tool = self.install_tool("2.0.0")
        older_vm, newer_vm = self.new_vm(), self.new_vm()
        self.join(older_vm)
        self.join(newer_vm, tool=newer_tool)
        for tool, vm in ((self.tool, older_vm), (newer_tool, newer_vm)):
            with self.subTest(tool=tool):
                result = self.tool_run("ctl", "--json", "namespace", "list", tool=tool)
                self.assertEqual(result.returncode, 0, result.stderr)
                listed = json.loads(result.stdout)["result"]["namespaces"]
                self.assertEqual([entry["name"] for entry in listed], [vm["namespace"]])

    def test_a_store_that_does_not_answer_holds_up_no_launch(self):
        started, release = self.stall_root_registration()
        first, second = self.new_vm(), self.new_vm()
        with open(started, "r+b", buffering=0) as started, \
                open(release, "r+b", buffering=0) as release:
            joined = self.join(first)
            self.assertEqual(joined.returncode, 0, joined.stderr)
            self.assertEqual(started.readline(), b"started\n")
            self.assertIsNone(self.tool_root())
            free = subprocess.run(["flock", "-n", str(self.server_dir / "lock"), "true"])
            self.assertEqual(free.returncode, 0, "the lock is held while the store is asked")
            self.assertEqual(self.join(second).stdout, joined.stdout)
            self.assertEqual(self.leave(second).returncode, 0)
            release.write(b"\n")
            self.assertEqual(started.readline(), b"finished\n")
            self.assertEqual(self.tool_root(), self.tool.parents[1])

    def test_a_tool_root_registered_after_the_server_stopped_is_dropped(self):
        started, release = self.stall_root_registration()
        vm = self.new_vm()
        with open(started, "r+b", buffering=0) as started, \
                open(release, "r+b", buffering=0) as release:
            self.assertEqual(self.join(vm).returncode, 0)
            self.assertEqual(started.readline(), b"started\n")
            self.assertEqual(self.leave(vm).returncode, 0)
            self.assertFalse(self.server_running())
            release.write(b"\n")
            self.assertEqual(started.readline(), b"finished\n")
        deadline = time.monotonic() + 30
        while (self.server_dir / "tool").is_symlink():
            self.assertLess(time.monotonic(), deadline, "the root of a stopped server stayed")
            time.sleep(0.05)

    def test_a_server_started_after_the_last_vm_is_gone_starts_from_nothing(self):
        gone = self.new_vm()
        self.join(gone)
        self.ctl("namespace", "create", "somebody-elses")
        self.end_server()
        self.end_vm(gone)
        self.assertIn(gone["namespace"], (self.server_dir / "state.toml").read_text())
        fresh = self.new_vm()
        self.assertEqual(self.join(fresh).returncode, 0)
        self.assertEqual(self.namespaces(), [fresh["namespace"]])

    def test_a_keeper_ends_when_the_server_ends(self):
        vm = self.new_vm()
        port = self.join(vm).stdout.strip()
        keeper = self.keep(vm, port)
        self.assertEqual(keeper.stdout.readline().strip(), port)
        self.assertIsNone(keeper.poll())
        self.end_server()
        self.assertNotEqual(keeper.wait(), 0)

    def test_a_server_that_ended_comes_back_with_the_shares_of_a_running_vm(self):
        vm = self.new_vm()
        port = self.join(vm).stdout.strip()
        added = self.base / "added-while-running"
        added.mkdir()
        self.ctl("rule", "add", "--mode", "ro", vm["namespace"], str(added),
                 "--target", str(added))
        self.end_server()
        keeper = self.keep(vm, port)
        self.assertEqual(keeper.stdout.readline().strip(), port)
        self.assertEqual(self.shared_paths(vm), sorted([str(added), str(self.shared)]))
        self.assertEqual(self.vsock_ports(), [port])
        self.assertEqual(self.vhost_user_endpoints(), [self.vhost_user_socket()])

    def test_a_keeper_serves_a_removed_vhost_user_listener_again(self):
        vm = self.new_vm()
        port = self.join(vm).stdout.strip()
        removed = self.ctl("listener", "remove", self.vhost_user_socket())
        self.assertEqual(removed["status"], "ok", removed)
        self.assertEqual(self.vhost_user_endpoints(), [])
        keeper = self.keep(vm, port)
        self.assertEqual(keeper.stdout.readline().strip(), port)
        self.assertEqual(self.vhost_user_endpoints(), [self.vhost_user_socket()])

    def test_a_join_after_the_server_ended_keeps_the_shares_of_a_running_vm(self):
        running = self.new_vm()
        port = self.join(running).stdout.strip()
        self.end_server()
        newcomer = self.new_vm()
        joined = self.join(newcomer)
        self.assertEqual(joined.returncode, 0, joined.stderr)
        self.assertEqual(joined.stdout.strip(), port)
        self.assertEqual(
            self.namespaces(), sorted([running["namespace"], newcomer["namespace"]])
        )

    def test_a_vm_whose_namespace_the_server_lost_gets_the_shares_of_its_launch_back(self):
        vm = self.new_vm()
        port = self.join(vm).stdout.strip()
        self.end_server()
        (self.server_dir / "state.toml").unlink()
        keeper = self.keep(vm, port)
        self.assertEqual(keeper.stdout.readline().strip(), port)
        self.assertEqual(self.shared_paths(vm), [str(self.shared)])
        self.assertEqual(self.vsock_ports(), [port])
        self.assertEqual(self.vhost_user_endpoints(), [self.vhost_user_socket()])

    def test_the_last_vm_to_leave_after_the_server_ended_leaves_nothing_behind(self):
        vm = self.new_vm()
        self.join(vm)
        self.end_server()
        self.assertEqual(self.leave(vm).returncode, 0)
        self.assertFalse(self.server_running())
        self.assertFalse((self.server_dir / "state.toml").exists())

    def test_a_sweep_after_the_server_and_its_vms_ended_removes_what_it_left(self):
        vm = self.new_vm()
        self.join(vm)
        self.end_server()
        self.end_vm(vm)
        self.assertEqual(self.tool_run("sweep").returncode, 0)
        self.assertFalse(self.server_running())
        self.assertFalse((self.server_dir / "state.toml").exists())

    def test_a_join_drops_the_namespaces_of_dead_vms_only(self):
        dead, alive = self.new_vm(alive=False), self.new_vm()
        self.join(alive)
        self.ctl("namespace", "create", dead["namespace"])
        self.assertEqual(
            self.namespaces(), sorted([dead["namespace"], alive["namespace"]])
        )
        newcomer = self.new_vm()
        self.assertEqual(self.join(newcomer).returncode, 0)
        self.assertEqual(
            self.namespaces(), sorted([alive["namespace"], newcomer["namespace"]])
        )

    def test_a_sweep_stops_a_server_whose_every_vm_died(self):
        vm = self.new_vm()
        self.join(vm)
        self.end_vm(vm)
        self.assertTrue(self.server_running())
        self.assertEqual(self.tool_run("sweep").returncode, 0)
        self.assertFalse(self.server_running())

    def test_a_tool_that_does_not_see_the_server_process_drops_no_namespace(self):
        vm = self.new_vm()
        self.join(vm)
        self.end_vm(vm)
        pid_file = self.server_dir / "voidportd.pid"
        server_pid = pid_file.read_text()
        self.addCleanup(pid_file.write_text, server_pid)
        gone = subprocess.Popen(["true"])
        gone.wait()
        pid_file.write_text(f"{gone.pid}\n")
        self.assertEqual(self.tool_run("sweep-server").returncode, 0)
        self.assertEqual(self.namespaces(), [vm["namespace"]])

    def test_a_reused_pid_does_not_keep_a_namespace_alive(self):
        vm = self.new_vm()
        self.join(vm)
        stranger = subprocess.Popen(
            ["sleep", "600"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL
        )
        self.holders.append(stranger)
        (vm["dir"] / "supervisor.pid").write_text(f"{stranger.pid}\n")
        self.tool_run("sweep")
        self.assertFalse(self.server_running())

    def test_a_namespace_that_is_not_an_isolated_vm_one_is_left_alone(self):
        vm = self.new_vm()
        self.join(vm)
        self.ctl("namespace", "create", "somebody-elses")
        self.tool_run("sweep")
        self.assertEqual(self.namespaces(), sorted(["somebody-elses", vm["namespace"]]))
        self.leave(vm)
        self.assertTrue(self.server_running())

    def test_a_failed_join_leaves_nothing_behind(self):
        vm = self.new_vm()
        vm["rules"].write_text(
            f"rw\t{self.shared}\t{self.shared}\nrw\t{self.shared}\t{self.shared}\n"
        )
        result = self.join(vm)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(result.stdout, "")
        self.assertFalse(self.server_running())

    def test_a_failed_join_keeps_the_server_other_vms_use(self):
        good, bad = self.new_vm(), self.new_vm()
        self.join(good)
        bad["rules"].write_text(
            f"rw\t{self.shared}\t{self.shared}\nrw\t{self.shared}\t{self.shared}\n"
        )
        self.assertNotEqual(self.join(bad).returncode, 0)
        self.assertTrue(self.server_running())
        self.assertEqual(self.namespaces(), [good["namespace"]])

    def test_the_server_holds_neither_the_lock_nor_a_descriptor_it_was_given(self):
        vm = self.new_vm()
        claim = self.base / "claim"
        claim.write_text("")
        with open(claim, "w") as handle:
            fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
            result = subprocess.run(
                ["bash", str(self.tool), "join", str(vm["dir"]), vm["namespace"],
                 str(vm["rules"])],
                capture_output=True, text=True, env=self.env, timeout=60,
                pass_fds=[handle.fileno()],
            )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(self.server_running())
        for held_file in (self.server_dir / "lock", claim):
            with self.subTest(held_file=held_file.name):
                probe = subprocess.run(
                    ["flock", "-n", str(held_file), "true"], capture_output=True
                )
                self.assertEqual(probe.returncode, 0, f"{held_file.name} is still held")
        held = {
            os.readlink(f"/proc/{self.server_pid()}/fd/{fd}")
            for fd in os.listdir(f"/proc/{self.server_pid()}/fd")
        }
        self.assertNotIn(str(claim), held)
        self.assertNotIn(str(self.server_dir / "lock"), held)

    def test_launches_at_once_share_one_server(self):
        vms = [self.new_vm() for _ in range(4)]
        results = [None] * len(vms)

        def run(index):
            results[index] = self.join(vms[index])

        threads = [threading.Thread(target=run, args=(i,)) for i in range(len(vms))]
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join()
        for result in results:
            self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len({result.stdout.strip() for result in results}), 1)
        self.assertEqual(self.namespaces(), sorted(vm["namespace"] for vm in vms))

    @unittest.skipUnless(vsock_loopback_available(), "needs the vsock loopback transport")
    def test_a_guest_reaches_only_the_namespace_it_names(self):
        trees = {}
        vms = {}
        for label in ("a", "b"):
            tree = self.base / f"tree-{label}"
            tree.mkdir()
            (tree / "label").write_text(f"{label}\n")
            vm = self.new_vm()
            vm["rules"].write_text(f"rw\t{tree}\t{tree}\n")
            trees[label], vms[label] = tree, vm
        port = int(self.join(vms["a"]).stdout)
        self.assertEqual(int(self.join(vms["b"]).stdout), port)

        binaries = Path(os.environ["VOIDPORT_TEST_BIN"])
        script = self.base / "guest.sh"
        script.write_text(f"""set -u
base={self.base}
vp={binaries}/voidport
pids=()
trap 'for p in "${{pids[@]}}"; do kill "$p" 2>/dev/null; done; wait' EXIT
url() {{ echo "voidport+vsock://1:{port}/@$1"; }}
mount_ns() {{
  mkdir -p "$base/mnt-$1"
  "$vp" mount --read-only "$(url "$2")" "$base/mnt-$1" \
    > "$base/client-$1.log" 2>&1 &
  pids+=("$!")
  for _ in $(seq 1 100); do mountpoint -q "$base/mnt-$1" && return 0; sleep .05; done
  return 1
}}
mount_ns a {vms["a"]["namespace"]} || {{ echo "FAIL: own namespace did not mount"; exit 1; }}
mount_ns b {vms["b"]["namespace"]} || {{ echo "FAIL: own namespace did not mount"; exit 1; }}
[ "$(cat "$base/mnt-a{trees["a"]}/label")" = a ] || {{ echo "FAIL: a does not see its tree"; exit 1; }}
[ "$(cat "$base/mnt-b{trees["b"]}/label")" = b ] || {{ echo "FAIL: b does not see its tree"; exit 1; }}
[ ! -e "$base/mnt-a{trees["b"]}" ] || {{ echo "FAIL: a sees b's tree"; exit 1; }}
[ ! -e "$base/mnt-b{trees["a"]}" ] || {{ echo "FAIL: b sees a's tree"; exit 1; }}
mount_ns guess "{vms["a"]["id"]}" && {{ echo "FAIL: the VM id alone mounted a namespace"; exit 1; }}
mount_ns other "{vms["a"]["id"]}-{"0" * 32}" && {{ echo "FAIL: a guessed token mounted a namespace"; exit 1; }}
echo PASS
""")
        result = subprocess.run(
            ["timeout", "--kill-after=5", "60", "unshare", "-Urm", "bash", str(script)],
            capture_output=True, text=True, timeout=70,
        )
        self.assertIn("PASS", result.stdout, result.stdout + result.stderr)

    def test_a_vm_joins_with_its_shares_and_its_host_store_in_separate_namespaces(self):
        vm, host_store = self.host_store_vm()
        joined = self.join(vm)
        self.assertEqual(joined.returncode, 0, joined.stderr)
        self.assertEqual(self.namespaces(), sorted([vm["namespace"], vm["store_namespace"]]))
        self.assert_only_the_shares_of_the_launch(vm)
        self.assert_host_store(vm, host_store)

    def test_a_rule_added_to_the_share_namespace_leaves_the_host_store_namespace_untouched(self):
        vm, host_store = self.host_store_vm()
        self.assertEqual(self.join(vm).returncode, 0)
        store_before = self.ctl("namespace", "show", vm["store_namespace"])
        added = self.tool_run(
            "ctl", "rule", "add", vm["namespace"], "/mnt/runtime-test",
            "--mode", "ro", "--target", str(self.shared),
        )
        self.assertEqual(added.returncode, 0, added.stderr)
        self.assertIn("/mnt/runtime-test", [rule["path"] for rule in self.rules_of(vm["namespace"])])
        self.assertEqual(self.ctl("namespace", "show", vm["store_namespace"]), store_before)
        self.assert_host_store(vm, host_store)

    def test_a_server_that_ended_keeps_both_namespaces_of_a_running_vm(self):
        vm, host_store = self.host_store_vm()
        port = self.join(vm).stdout.strip()
        self.end_server()
        keeper = self.keep(vm, port)
        self.assertEqual(keeper.stdout.readline().strip(), port)
        self.assertEqual(self.namespaces(), sorted([vm["namespace"], vm["store_namespace"]]))
        self.assert_only_the_shares_of_the_launch(vm)
        self.assert_host_store(vm, host_store)

    def test_a_vm_whose_namespaces_the_server_lost_gets_both_back(self):
        vm, host_store = self.host_store_vm()
        port = self.join(vm).stdout.strip()
        self.end_server()
        (self.server_dir / "state.toml").unlink()
        keeper = self.keep(vm, port)
        self.assertEqual(keeper.stdout.readline().strip(), port)
        self.assertEqual(self.namespaces(), sorted([vm["namespace"], vm["store_namespace"]]))
        self.assert_only_the_shares_of_the_launch(vm)
        self.assert_host_store(vm, host_store)

    def test_a_vm_that_leaves_takes_both_its_namespaces_along(self):
        vm, _ = self.host_store_vm()
        other = self.new_vm()
        self.join(vm)
        self.join(other)
        self.assertEqual(self.leave(vm).returncode, 0)
        self.assertEqual(self.namespaces(), [other["namespace"]])
        self.assertEqual(self.leave(other).returncode, 0)
        self.assertFalse(self.server_running())

    def test_a_join_whose_host_store_rules_fail_leaves_neither_namespace_behind(self):
        good = self.new_vm()
        self.join(good)
        bad, _ = self.host_store_vm()
        store_rules = Path(bad["extra"][1])
        store_rules.write_text(store_rules.read_text() * 2)
        self.assertNotEqual(self.join(bad).returncode, 0)
        self.assertTrue(self.server_running())
        self.assertEqual(self.namespaces(), [good["namespace"]])

    def test_a_namespace_without_its_rules_file_is_refused(self):
        vm, _ = self.host_store_vm()
        for command in (
            ("join", str(vm["dir"]), vm["namespace"], str(vm["rules"]), vm["store_namespace"]),
            ("keep", vm["namespace"], str(vm["rules"]), "1024", vm["store_namespace"]),
        ):
            with self.subTest(command=command[0]):
                self.assertNotEqual(self.tool_run(*command).returncode, 0)
        self.assertFalse(self.server_running())

    def test_leaving_without_a_server_is_harmless(self):
        self.assertEqual(self.leave(self.new_vm()).returncode, 0)
        self.assertEqual(self.tool_run("sweep").returncode, 0)


if __name__ == "__main__":
    unittest.main()
