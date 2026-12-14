#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
import json
import os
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


ROOT = Path(__file__).parents[1]
LAUNCHER = ROOT / "host/launcher.sh"


class VmGcRootTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.vm_logs = resolve_vm_logs()

    def setUp(self):
        cache = ROOT / ".cache"
        cache.mkdir(exist_ok=True)
        self.scratch = tempfile.TemporaryDirectory(prefix="vm-gc-", dir=cache)
        self.addCleanup(self.scratch.cleanup)
        self.base = Path(self.scratch.name)
        self.env = {
            "PATH": os.environ["PATH"],
            "HOME": str(self.base),
            "LC_ALL": "C",
            "NIX_REMOTE": "local",
            "NIX_STORE_DIR": str(self.base / "store"),
            "NIX_STATE_DIR": str(self.base / "state"),
            "NIX_LOG_DIR": str(self.base / "log"),
            "NIX_CONF_DIR": str(self.base / "conf"),
            "NIX_CONFIG": "substituters =\nsandbox = false\nbuild-users-group =\n",
        }
        image = self.base / "guest-image"
        image.write_text("synthetic guest image\n")
        self.image = Path(self.nix("--add", image).stdout.strip())
        package = self.base / "launcher"
        (package / "bin").mkdir(parents=True)
        (package / "runtime").write_text(str(self.image))
        launcher = LAUNCHER.read_text().replace("@vmLogs@", str(self.vm_logs))
        setup = 'REGISTRY_FILE=""\n' + launcher.split('\nREGISTRY_FILE=""\n', 1)[1]
        setup = setup.split('\nENV_FILE="$DATA_DIR/env"\n', 1)[0] + "\n"
        (package / "bin/isolated-vm").write_text(
            "set -euo pipefail\n" + setup
            + 'if [ "$1" = handoff ]; then HANDOFF=1; exec true; fi\n'
            + 'if [ "$1" = fail-with-log ]; then echo "boot failure line" > "$VM_DIR/serial.log"; exit 42; fi\n'
            + 'if [ "$1" = wait-signal ]; then echo "boot interrupted" > "$VM_DIR/serial.log"; setpriv --pdeathsig=TERM sleep 30 </dev/null >/dev/null 2>&1 & _p=$!; echo ready > "$2"; wait "$_p"; exit 1; fi\n'
            + "exit 42\n"
        )
        built = subprocess.run(
            ["nix-build", "--no-out-link", "--expr", """
              { source, image, shell, copy }: derivation {
                name = "gc-test-launcher";
                system = builtins.currentSystem;
                builder = shell;
                args = [ "-c" ''"$copy" -r "$source" "$out"'' ];
                inherit copy;
                source = builtins.path { path = source; name = "launcher-source"; };
                image = builtins.storePath image;
              }
            """, "--argstr", "source", str(package),
             "--argstr", "image", str(self.image),
             "--argstr", "shell", shutil.which("bash"),
             "--argstr", "copy", shutil.which("cp")],
            env=self.env, check=True, capture_output=True, text=True, timeout=30,
        )
        self.package = Path(built.stdout.strip())
        self.link = self.base / "isolated-vm"
        self.link.symlink_to(self.package / "bin/isolated-vm")

    def nix(self, *args):
        return subprocess.run(
            ["nix-store", *map(str, args)], env=self.env,
            check=True, capture_output=True, text=True, timeout=30,
        )

    def launch(self, vm_id, mode="handoff", executable=None, extra_env=None):
        directory = self.base / "vms" / vm_id
        directory.mkdir(parents=True)
        run_env = {
            **self.env,
            "PROG": "isolated-vm",
            "VM_ID": vm_id,
            "PROJECT": str(self.base / "project"),
            "ROLE": "project",
            "VM_DIR": str(directory),
        }
        if extra_env:
            run_env.update(extra_env)
        result = subprocess.run(
            ["bash", str(executable or self.link), mode],
            env=run_env,
            capture_output=True, text=True, timeout=30,
        )
        return directory, result

    def collect(self):
        self.nix("--gc")

    def test_detached_vms_keep_the_closure_until_the_last_directory_is_removed(self):
        first, result = self.launch("first")
        self.assertEqual(result.returncode, 0, result.stderr)
        second, result = self.launch("second")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.collect()
        self.assertTrue(self.package.exists())
        self.assertTrue(self.image.exists())
        for directory in (first, second):
            self.assertEqual((directory / "gc-root").resolve(), self.package)
        shutil.rmtree(first)
        self.collect()
        self.assertTrue(self.package.exists())
        self.assertTrue(self.image.exists())
        shutil.rmtree(second)
        self.collect()
        self.assertFalse(self.package.exists())
        self.assertFalse(self.image.exists())

    def test_a_failed_launch_releases_its_root(self):
        directory, result = self.launch("failed", mode="fail")
        self.assertEqual(result.returncode, 42, result.stderr)
        self.assertFalse(directory.exists())
        self.collect()
        self.assertFalse(self.package.exists())
        self.assertFalse(self.image.exists())

    def test_registration_failure_aborts_before_handoff(self):
        executable = self.base / "unregistered/bin/isolated-vm"
        executable.parent.mkdir(parents=True)
        shutil.copyfile(self.link, executable)
        directory, result = self.launch("unregistered", executable=executable)
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(directory.exists())

    def test_supervisor_exit_releases_the_runtime_root(self):
        directory, result = self.launch("supervised")
        self.assertEqual(result.returncode, 0, result.stderr)
        (directory / "data").mkdir()
        (directory / "handed-off").touch()
        runner = self.base / "runner/bin"
        runner.mkdir(parents=True)
        executable = runner / "microvm-run"
        executable.write_text(f'#!{shutil.which("bash")}\nexit 0\n')
        executable.chmod(0o755)
        file_server = self.base / "file-server"
        file_server.write_text(
            'case "$1" in join) echo 1024 ;; keep) exec tail -f /dev/null ;; esac\n')
        broker = self.base / "broker"
        broker.write_text('mkdir -p "$1/hostdo"; touch "$1/hostdo/ready"\n')
        voidport_keeper = self.base / "voidport-keeper"
        voidport_keeper.write_text(
            f"{sys.executable} -c 'import socket, sys; "
            "socket.socket(socket.AF_UNIX).bind(sys.argv[1])' \"$2\"\n"
            "exec tail -f /dev/null\n")
        supervisor = (ROOT / "host/supervise.sh").read_text()
        for name, command in {
            "@fileServer@": f"bash {file_server}",
            "@voidportKeeper@": f"bash {voidport_keeper}",
            "@voidportSocket@": "voidport.sock",
            "@voidportTag@": "voidport-test",
            "@voidportQueues@": "1",
            "@voidportDaxWindow@": "0",
            "@setpriv@": "setpriv",
            "@hostdoBroker@": f"bash {broker}",
            "@hostService@": "true",
            "@shareBroker@": "true",
            "@vmLogs@": str(self.vm_logs),
        }.items():
            supervisor = supervisor.replace(name, command)
        script = self.base / "supervise.sh"
        script.write_text(supervisor)
        registry = directory.with_suffix(".json")
        registry.write_text("{}")
        result = subprocess.run(
            ["bash", str(script), str(directory), str(directory / "data"),
             str(runner.parent), str(registry), "supervised", str(self.base),
             "42", "49194", "namespace", "store-namespace", "project", "50218", "127.0.0.1"],
            env=self.env, capture_output=True, text=True, timeout=30,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(directory.exists())
        self.assertFalse(registry.exists())
        self.collect()
        self.assertFalse(self.package.exists())
        self.assertFalse(self.image.exists())

    def test_a_failed_launch_with_logs_retains_logs_and_releases_gc_root(self):
        directory, result = self.launch("failed-logged", mode="fail-with-log")
        self.assertEqual(result.returncode, 42, result.stderr)
        self.assertTrue(directory.exists())
        self.assertEqual((directory / "serial.log").read_text(), "boot failure line\n")
        record = json.loads((directory / "exited.json").read_text())
        self.assertEqual(record["vm_id"], "failed-logged")
        self.assertEqual(record["reason"], "boot-failed")
        self.assertEqual(record["exit_status"], 42)
        self.assertFalse((directory / "gc-root").exists() or (directory / "gc-root").is_symlink())
        self.collect()
        self.assertFalse(self.package.exists())
        self.assertFalse(self.image.exists())

    def test_failed_launch_with_failing_vm_logs_falls_back_and_releases_gc_root(self):
        failing_vm_logs = self.base / "failing-vm-logs"
        failing_vm_logs.write_text(f"#!{shutil.which('bash')}\necho retain-failed >&2\nexit 1\n")
        failing_vm_logs.chmod(0o755)
        launcher = LAUNCHER.read_text().replace("@vmLogs@", str(failing_vm_logs))
        setup = 'REGISTRY_FILE=""\n' + launcher.split('\nREGISTRY_FILE=""\n', 1)[1]
        setup = setup.split('\nENV_FILE="$DATA_DIR/env"\n', 1)[0] + "\n"
        fallback_pkg = self.base / "fallback-launcher"
        (fallback_pkg / "bin").mkdir(parents=True)
        (fallback_pkg / "runtime").write_text(str(self.image))
        (fallback_pkg / "bin/isolated-vm").write_text(
            "set -euo pipefail\n" + setup
            + 'echo "boot failure line" > "$VM_DIR/serial.log"\n'
            + "exit 42\n"
        )
        built = subprocess.run(
            ["nix-build", "--no-out-link", "--expr", """
              { source, image, shell, copy }: derivation {
                name = "gc-test-fallback-launcher";
                system = builtins.currentSystem;
                builder = shell;
                args = [ "-c" ''"$copy" -r "$source" "$out"'' ];
                inherit copy;
                source = builtins.path { path = source; name = "launcher-source"; };
                image = builtins.storePath image;
              }
            """, "--argstr", "source", str(fallback_pkg),
             "--argstr", "image", str(self.image),
             "--argstr", "shell", shutil.which("bash"),
             "--argstr", "copy", shutil.which("cp")],
            env=self.env, check=True, capture_output=True, text=True, timeout=30,
        )
        fallback_store = Path(built.stdout.strip())
        fallback_link = self.base / "isolated-vm-fallback"
        fallback_link.symlink_to(fallback_store / "bin/isolated-vm")

        directory, result = self.launch("fallback-vm", mode="fail-with-log", executable=fallback_link)
        self.assertEqual(result.returncode, 42)
        self.assertIn("retain-failed", result.stderr)
        self.assertTrue(directory.exists())
        self.assertEqual((directory / "serial.log").read_text(), "boot failure line\n")
        self.assertFalse((directory / "gc-root").exists() or (directory / "gc-root").is_symlink())
        self.collect()
        self.assertFalse(fallback_store.exists())
        self.assertFalse(self.package.exists())
        self.assertFalse(self.image.exists())

    def test_interrupted_launch_records_terminated_reason_and_releases_gc_root(self):
        directory = self.base / "vms" / "interrupted"
        directory.mkdir(parents=True)
        ready_fifo = self.base / "launcher-ready"
        os.mkfifo(ready_fifo)
        run_env = {
            **self.env,
            "PROG": "isolated-vm",
            "VM_ID": "interrupted",
            "PROJECT": str(self.base / "project"),
            "ROLE": "project",
            "VM_DIR": str(directory),
        }
        proc = subprocess.Popen(
            ["bash", str(self.link), "wait-signal", str(ready_fifo)],
            env=run_env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        with open(ready_fifo, "r", encoding="utf-8") as fifo:
            self.assertEqual(fifo.readline(), "ready\n")
        proc.send_signal(signal.SIGTERM)
        _, stderr = proc.communicate(timeout=30)
        self.assertEqual(proc.returncode, 143, stderr)
        self.assertTrue(directory.exists())
        record = json.loads((directory / "exited.json").read_text())
        self.assertEqual(record["vm_id"], "interrupted")
        self.assertEqual(record["reason"], "terminated")
        self.assertEqual(record["exit_status"], 143)
        self.assertFalse((directory / "gc-root").exists() or (directory / "gc-root").is_symlink())
        self.collect()
        self.assertFalse(self.package.exists())
        self.assertFalse(self.image.exists())

    def test_launcher_startup_prunes_expired_and_skips_colliding_retained_vm_id(self):
        xdg_data = self.base / "xdg-data"
        vms_dir = xdg_data / "isolated-vm" / "vms"
        expired = vms_dir / "expired01"
        expired.mkdir(parents=True)
        (expired / "serial.log").write_text("ancient\n")
        (expired / "exited.json").write_text(json.dumps({"exited_at_epoch": 1_000_000_000}))

        colliding = vms_dir / "deadbeef"
        colliding.mkdir(parents=True)
        (colliding / "serial.log").write_text("retained crash log\n")
        original_record = json.dumps({
            "exited_at_epoch": 4_000_000_000,
            "vm_id": "deadbeef",
            "reason": "qemu-exit",
        })
        (colliding / "exited.json").write_text(original_record)

        fake_bin = self.base / "fake-bin"
        fake_bin.mkdir()
        counter_file = self.base / "od-calls"
        fake_od = fake_bin / "od"
        fake_od.write_text(
            f"#!{shutil.which('bash')}\n"
            f'if [ ! -e "{counter_file}" ]; then\n'
            f'  : > "{counter_file}"\n'
            '  echo "deadbeef"\n'
            "else\n"
            '  echo "cafebabe"\n'
            "fi\n"
        )
        fake_od.chmod(0o755)

        launcher = LAUNCHER.read_text().replace("@vmLogs@", str(self.vm_logs))
        check_path_fn = "check_path() {\n" + launcher.split("check_path() {\n", 1)[1].split("\n}\n", 1)[0] + "\n}\n"
        startup = 'RUN_BASE=' + launcher.split('\nRUN_BASE=', 1)[1].split('\nREGISTRY_FILE=""\n', 1)[0] + "\n"
        script = self.base / "startup-slice.sh"
        script.write_text(
            "set -euo pipefail\n"
            'PROG="isolated-vm"\n'
            'AUX_NAME=""\n'
            + check_path_fn
            + startup
            + 'printf "%s\\n%s\\n" "$VM_ID" "$VM_DIR"\n'
        )
        run_env = {
            **self.env,
            "PATH": f"{fake_bin}:{self.env['PATH']}",
            "XDG_DATA_HOME": str(xdg_data),
        }
        result = subprocess.run(
            ["bash", str(script)],
            env=run_env,
            capture_output=True,
            text=True,
            timeout=30,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        allocated_id, allocated_dir = result.stdout.splitlines()
        self.assertEqual(allocated_id, "cafebabe")
        self.assertEqual(Path(allocated_dir), vms_dir / "cafebabe")
        self.assertTrue((vms_dir / "cafebabe" / "data").is_dir())
        self.assertFalse((vms_dir / "cafebabe" / "exited.json").exists())
        self.assertFalse(expired.exists())
        self.assertEqual((colliding / "serial.log").read_text(), "retained crash log\n")
        self.assertEqual((colliding / "exited.json").read_text(), original_record)

    def test_supervisor_exit_with_logs_retains_logs_and_releases_gc_root(self):
        directory, result = self.launch("supervised-logged")
        self.assertEqual(result.returncode, 0, result.stderr)
        (directory / "data").mkdir()
        (directory / "qemu-args").write_text("-m\n512M\n")
        (directory / "store-rw.img").write_text("disk")
        (directory / "handed-off").touch()
        runner = self.base / "runner-logged/bin"
        runner.mkdir(parents=True)
        executable = runner / "microvm-run"
        executable.write_text(f'#!{shutil.which("bash")}\necho "guest kernel log"\nexit 0\n')
        executable.chmod(0o755)
        file_server = self.base / "file-server-logged"
        file_server.write_text(
            'case "$1" in join) echo 1024 ;; keep) exec tail -f /dev/null ;; esac\n')
        broker = self.base / "broker-logged"
        broker.write_text('mkdir -p "$1/hostdo"; touch "$1/hostdo/ready"\n')
        voidport_keeper = self.base / "voidport-keeper-logged"
        voidport_keeper.write_text(
            f"{sys.executable} -c 'import socket, sys; "
            "socket.socket(socket.AF_UNIX).bind(sys.argv[1])' \"$2\"\n"
            "exec tail -f /dev/null\n")
        supervisor = (ROOT / "host/supervise.sh").read_text()
        for name, command in {
            "@fileServer@": f"bash {file_server}",
            "@voidportKeeper@": f"bash {voidport_keeper}",
            "@voidportSocket@": "voidport.sock",
            "@voidportTag@": "voidport-test",
            "@voidportQueues@": "1",
            "@voidportDaxWindow@": "0",
            "@setpriv@": "setpriv",
            "@hostdoBroker@": f"bash {broker}",
            "@hostService@": "true",
            "@shareBroker@": "true",
            "@vmLogs@": str(self.vm_logs),
        }.items():
            supervisor = supervisor.replace(name, command)
        script = self.base / "supervise-logged.sh"
        script.write_text(supervisor)
        registry = directory.with_suffix(".json")
        registry.write_text("{}")
        result = subprocess.run(
            ["bash", str(script), str(directory), str(directory / "data"),
             str(runner.parent), str(registry), "supervised-logged", str(self.base),
             "42", "49194", "namespace", "store-namespace", "project", "50218", "127.0.0.1"],
            env=self.env, capture_output=True, text=True, timeout=30,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(directory.exists())
        self.assertEqual((directory / "serial.log").read_text(), "guest kernel log\n")
        self.assertEqual((directory / "qemu-args").read_text(), "-m\n512M\n")
        record = json.loads((directory / "exited.json").read_text())
        self.assertEqual(record["vm_id"], "supervised-logged")
        self.assertEqual(record["reason"], "qemu-exit")
        self.assertEqual(record["exit_status"], 0)
        self.assertFalse((directory / "gc-root").exists() or (directory / "gc-root").is_symlink())
        self.assertFalse((directory / "store-rw.img").exists())
        self.assertFalse((directory / "data").exists())
        self.assertFalse(registry.exists())
        self.collect()
        self.assertFalse(self.package.exists())
        self.assertFalse(self.image.exists())


if __name__ == "__main__":
    unittest.main()
