#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path


ROOT = Path(__file__).parents[1]
LAUNCHER = ROOT / "host/launcher.sh"


class VmGcRootTests(unittest.TestCase):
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
        launcher = LAUNCHER.read_text()
        setup = 'REGISTRY_FILE=""\n' + launcher.split('\nREGISTRY_FILE=""\n', 1)[1]
        setup = setup.split('\nENV_FILE="$DATA_DIR/env"\n', 1)[0] + "\n"
        (package / "bin/isolated-vm").write_text(
            "set -euo pipefail\n" + setup
            + 'if [ "$1" = handoff ]; then HANDOFF=1; exec true; fi\n'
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

    def launch(self, vm_id, mode="handoff", executable=None):
        directory = self.base / "vms" / vm_id
        directory.mkdir(parents=True)
        result = subprocess.run(
            ["bash", str(executable or self.link), mode],
            env={**self.env, "VM_DIR": str(directory)},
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


if __name__ == "__main__":
    unittest.main()
