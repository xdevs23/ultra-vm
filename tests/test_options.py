#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
import json
import os
import pty
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path


ROOT = Path(__file__).parents[1]
LAUNCHER = ROOT / "host/launcher.sh"


def extract_launcher_section(start_marker: str, end_marker: str) -> str:
    text = LAUNCHER.read_text()
    after_start = text.split(start_marker, 1)[1]
    return start_marker + after_start.split(end_marker, 1)[0]


class LauncherOptionTests(unittest.TestCase):
    def setUp(self):
        cache = ROOT / ".cache"
        cache.mkdir(exist_ok=True)
        self.scratch = tempfile.TemporaryDirectory(prefix="vm-options-", dir=cache)
        self.addCleanup(self.scratch.cleanup)
        self.base = Path(self.scratch.name)

    def run_project_init(self, mount_project: str, cwd: Path, home: Path) -> subprocess.CompletedProcess[str]:
        check_path = extract_launcher_section("check_path() {", "\nPROJECT=")
        project_block = extract_launcher_section('PROJECT=""', "\nif [ ! -e /dev/kvm ];")
        script = (
            "set -euo pipefail\n"
            f'ROLE="project"\nPROG="test-vm"\nMOUNT_PROJECT="{mount_project}"\n'
            + check_path
            + "\n"
            + project_block
            + '\nprintf "PROJECT=%s\\nLAUNCH_CWD=%s\\n" "$PROJECT" "$LAUNCH_CWD"\n'
        )
        return subprocess.run(
            ["bash", "-c", script],
            cwd=cwd,
            env={**os.environ, "HOME": str(home)},
            capture_output=True,
            text=True,
            timeout=15,
        )

    def test_mount_project_disabled_allows_home_root_and_spaces_and_leaves_project_empty(self):
        home = self.base / "home"
        spaced = self.base / "dir with spaces"
        home.mkdir()
        spaced.mkdir()
        for cwd in (home, Path("/"), spaced):
            with self.subTest(cwd=cwd):
                result = self.run_project_init("0", cwd=cwd, home=home)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(
                    result.stdout.splitlines(),
                    ["PROJECT=", f"LAUNCH_CWD={cwd.resolve()}"],
                )

    def test_launch_cwd_rejects_control_characters(self):
        home = self.base / "home"
        home.mkdir()
        for label, bad_name in (
            ("tab", "bad\tdir"),
            ("newline", "bad\ndir"),
            ("trailing-newline", "bad-trailing\n"),
            ("carriage-return", "bad\rdir"),
        ):
            with self.subTest(label=label):
                bad_dir = self.base / bad_name
                bad_dir.mkdir()
                result = self.run_project_init("0", cwd=bad_dir, home=home)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("working directory contains control characters", result.stderr)

    def test_mount_project_enabled_refuses_home_and_root(self):
        home = self.base / "home"
        home.mkdir()
        for cwd in (home, Path("/")):
            with self.subTest(cwd=cwd):
                result = self.run_project_init("1", cwd=cwd, home=home)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("refusing to isolate", result.stderr)

    def test_launch_extension_receives_launch_cwd_and_guest_cwd_for_both_mount_modes(self):
        helpers = extract_launcher_section("check_path() {", "\nPROJECT=")
        env_helpers = extract_launcher_section("assignment() {", '\n: > "$DATA_DIR/session-args"')
        share_setup = extract_launcher_section("VM_STORE_PATHS=(", "\nmapfile -t _claimed_cids")
        share_setup = share_setup.replace("@reservedPaths@", "/nix/store /nix/.ro-store")
        rules_and_mounts = (
            extract_launcher_section("rule_line() {", '\ncp "@regInfo@/registration"')
            .replace('rule_line immutable @hostStore@ @storeDir@ "@storePaths@" > "$VM_DIR/store-rules"', "")
            + "\n"
            + extract_launcher_section("declare -A _graft_modes=()", "\nHOSTFWDS=()")
        )

        for mount_project in ("0", "1"):
            with self.subTest(mount_project=mount_project):
                case_dir = self.base / f"ext-mount-{mount_project}"
                launch_cwd = case_dir / "caller-cwd"
                ext_share = case_dir / "ext-share"
                vm_dir = case_dir / "vm"
                data_dir = vm_dir / "data"
                launch_cwd.mkdir(parents=True)
                ext_share.mkdir()
                data_dir.mkdir(parents=True)

                ext_args = case_dir / "ext-args"
                ext_guest_cwd = case_dir / "ext-guest-cwd"
                extension = case_dir / "extension.sh"
                extension.write_text(
                    "#!/usr/bin/env bash\n"
                    "set -euo pipefail\n"
                    f'printf "%s\\n" "$@" > {ext_args}\n'
                    f'printf "%s\\n" "${{ISOLATED_VM_GUEST_CWD-unset}}" > {ext_guest_cwd}\n'
                    f'printf "share\\t%s\\t%s\\tro\\t%s\\n" "{ext_share}" "/mnt/ext" "{ext_share}"\n'
                    'printf "env\\tEXT_VAR\\tfrom-ext\\n"\n'
                )
                extension.chmod(0o755)

                project = str(launch_cwd) if mount_project == "1" else ""
                script = (
                    "set -euo pipefail\n"
                    f'ROLE="project"\nPROG="test-vm"\nMOUNT_PROJECT="{mount_project}"\n'
                    f'LAUNCH_EXTENSION="{extension}"\n'
                    f'PROJECT="{project}"\nLAUNCH_CWD="{launch_cwd}"\n'
                    f'VM_DIR="{vm_dir}"\nDATA_DIR="{data_dir}"\nRUN_BASE="{case_dir}"\n'
                    f'ENV_FILE="{data_dir}/env"\n: > "$ENV_FILE"\n'
                    'TI_ROOT=""\nCONFIG_MOUNTS=()\nCONFIG_PATHS=()\nAUX_FOLDERS=()\n'
                    + helpers
                    + "\n"
                    + env_helpers
                    + "\n"
                    + share_setup
                    + "\n"
                    + rules_and_mounts
                )
                result = subprocess.run(
                    ["bash", "-c", script],
                    capture_output=True,
                    text=True,
                    timeout=15,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(
                    ext_args.read_text().splitlines(),
                    [str(launch_cwd), str(vm_dir), str(data_dir)],
                )
                expected_guest_cwd = str(launch_cwd) if mount_project == "1" else "/root"
                self.assertEqual(ext_guest_cwd.read_text().strip(), expected_guest_cwd)
                env_text = (data_dir / "env").read_text()
                self.assertIn("EXT_VAR='from-ext'", env_text)
                rules_text = (vm_dir / "namespace-rules").read_text()
                self.assertIn(str(ext_share), rules_text)
                mounts_text = (data_dir / "voidport-mounts").read_text()
                self.assertIn(f"{ext_share} /mnt/ext cached directory ro", mounts_text)
                if mount_project == "1":
                    self.assertIn(f"ISOLATED_VM_PROJECT_DIR='{launch_cwd}'", env_text)
                    self.assertIn(str(launch_cwd), rules_text)
                    self.assertIn(f"{launch_cwd} {launch_cwd} cached directory rw", mounts_text)
                else:
                    self.assertNotIn("ISOLATED_VM_PROJECT_DIR", env_text)
                    self.assertNotIn(str(launch_cwd), rules_text)
                    self.assertNotIn(str(launch_cwd), mounts_text)

    def test_writable_store_disabled_rejects_store_rw_gb_without_creating_image(self):
        vm_dir = self.base / "vm"
        vm_dir.mkdir()
        store_block = extract_launcher_section(
            'if [ -n "${ISOLATED_VM_STORE_RW_GB-}" ]; then',
            "\nif [ ! -e /dev/vhost-vsock ];",
        )
        script = (
            "set -euo pipefail\n"
            'PROG="test-vm"\nWRITABLE_STORE="0"\n'
            f'VM_DIR="{vm_dir}"\n'
            + store_block
        )
        result = subprocess.run(
            ["bash", "-c", script],
            env={**os.environ, "ISOLATED_VM_STORE_RW_GB": "16"},
            capture_output=True,
            text=True,
            timeout=15,
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("ISOLATED_VM_STORE_RW_GB cannot be used when writableStore is disabled", result.stderr)
        self.assertFalse((vm_dir / "store-rw.img").exists())

    def test_boot_message_omits_blank_target_when_project_and_aux_name_are_empty(self):
        boot_block = extract_launcher_section('_boot_target="${AUX_NAME:-$PROJECT}"', "\nsetsid @supervise@")
        for aux_name, project, expected in (
            ("", "", "test-vm: booting (id deadbeef) ..."),
            ("", "/srv/project", "test-vm: booting /srv/project (id deadbeef) ..."),
            ("builder", "", "test-vm: booting builder (id deadbeef) ..."),
        ):
            with self.subTest(aux_name=aux_name, project=project):
                script = (
                    "set -euo pipefail\n"
                    f'PROG="test-vm"\nVM_ID="deadbeef"\nAUX_NAME="{aux_name}"\nPROJECT="{project}"\n'
                    + boot_block
                )
                result = subprocess.run(
                    ["bash", "-c", script],
                    capture_output=True,
                    text=True,
                    timeout=15,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stderr.strip(), expected)

    def test_registry_json_omits_project_when_empty_and_supervise_receives_prog_label(self):
        supervise_block = extract_launcher_section("setsid @supervise@", "\nVM_PID=$!")
        supervise_block = supervise_block.replace("@supervise@", "supervise_stub")
        registry_block = extract_launcher_section(
            'REGISTRY_FILE="$RUN_BASE/vms/$VM_ID.json"',
            "\nfor _ in $(seq 1 100);",
        ).replace("@fileServer@", "/bin/file-server")

        for project, expected_label in (("", "uvr-vm"), ("/srv/app", "/srv/app")):
            with self.subTest(project=project):
                run_base = self.base / f"reg-{expected_label.replace('/', '_')}"
                vm_dir = run_base / "vms/deadbeef"
                vm_dir.mkdir(parents=True)
                sup_args = self.base / f"sup-args-{expected_label.replace('/', '_')}"
                script = (
                    "set -euo pipefail\n"
                    'PROG="uvr-vm"\nVM_ID="deadbeef"\nAUX_NAME=""\nROLE="project"\n'
                    f'PROJECT="{project}"\nRUN_BASE="{run_base}"\nVM_DIR="{vm_dir}"\n'
                    f'DATA_DIR="{vm_dir}/data"\nRUNNER="/bin/runner"\nVSOCK_CID=42\n'
                    'HOSTDO_PORT=49194\nNAMESPACE="ns-1"\nSTORE_NAMESPACE="ns-store"\n'
                    'SHARE_PORT=50218\nSHARE_LISTEN="127.0.0.1:0"\nDISPLAY_PORT=51242\n'
                    'DISPLAY_POLICY="ask"\nEXPORT_RECORD=()\nVM_PID=12345\n'
                    'SSH_HOST="vsock-42"\nVOIDPORT_CTL="/tmp/vp.sock"\n'
                    f'setsid() {{ shift; printf "%s\\n" "$@" > "{sup_args}"; }}\n'
                    + supervise_block
                    + "\nwait\n"
                    + registry_block
                )
                result = subprocess.run(
                    ["bash", "-c", script],
                    capture_output=True,
                    text=True,
                    timeout=15,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                recorded_args = sup_args.read_text().splitlines()
                self.assertEqual(recorded_args[5], expected_label)
                registry = json.loads((run_base / "vms/deadbeef.json").read_text())
                if project:
                    self.assertEqual(registry["project"], project)
                else:
                    self.assertNotIn("project", registry)

    def test_mount_readiness_wait_checks_active_state_and_result_when_mount_project_disabled(self):
        wait_block = extract_launcher_section('if [ -n "$SSH_UP" ]; then', '\n  if [ "$DETACH" = 1 ]; then')
        wait_block = wait_block.replace("@fileServer@", "true") + "\nfi\n"
        cases = (
            ("active", ["active\nsuccess\n"], 0, None, 1),
            ("failed", ["failed\nexit-code\n"], 1, "the guest never finished mounting its filesystems.", 2),
            ("dependency", ["inactive\ndependency\n"], 1, "the guest never finished mounting its filesystems.", 2),
            ("activating-then-active", ["activating\nsuccess\n", "active\nsuccess\n"], 0, None, 2),
        )
        for mode, responses, expected_rc, expected_err, expected_ssh_calls in cases:
            with self.subTest(mode=mode):
                calls = self.base / f"ssh-calls-{mode}"
                calls.write_text("")
                idx_file = self.base / f"ssh-idx-{mode}"
                idx_file.write_text("0")
                resp_dir = self.base / f"ssh-resp-{mode}"
                resp_dir.mkdir()
                for i, body in enumerate(responses):
                    (resp_dir / str(i)).write_text(body)
                ssh_stub = (
                    f'ssh() {{\n'
                    f'  echo "$*" >> "{calls}"\n'
                    f'  if [[ "$*" == *"journalctl"* ]]; then return 0; fi\n'
                    f'  local n\n'
                    f'  n="$(cat "{idx_file}")"\n'
                    f'  echo "$((n + 1))" > "{idx_file}"\n'
                    f'  if [ -f "{resp_dir}/$n" ]; then cat "{resp_dir}/$n"; fi\n'
                    f'}}\n'
                    f'sleep() {{ :; }}\n'
                )
                script = (
                    "set -euo pipefail\n"
                    'PROG="test-vm"\nSSH_UP=1\nMOUNT_PROJECT="0"\nPROJECT=""\n'
                    'SSH_BASE=()\nSSH_HOST="vsock-42"\nVM_PID="$$"\n'
                    + ssh_stub
                    + wait_block
                )
                result = subprocess.run(
                    ["bash", "-c", script],
                    capture_output=True,
                    text=True,
                    timeout=15,
                )
                self.assertEqual(result.returncode, expected_rc, result.stderr)
                self.assertEqual(len(calls.read_text().splitlines()), expected_ssh_calls)
                self.assertIn("systemctl show -p ActiveState -p Result --value isolated-vm-voidport.service", calls.read_text())
                if expected_err is not None:
                    self.assertIn(expected_err, result.stderr)

    def test_detach_env_var_emits_guest_flag_only_when_explicitly_enabled(self):
        env_helpers = extract_launcher_section("assignment() {", '\n: > "$DATA_DIR/session-args"')
        detach_block = extract_launcher_section("DETACH=0", "\n_cv_id=")
        for raw_value, expected_rc, expected_detach, expect_guest_flag in (
            (None, 0, "0", False),
            ("", 0, "0", False),
            ("0", 0, "0", False),
            ("false", 0, "0", False),
            ("1", 0, "1", True),
            ("true", 0, "1", True),
            ("yes", 1, None, False),
        ):
            with self.subTest(raw_value=raw_value):
                env_file = self.base / f"detach-env-{raw_value}"
                env_file.write_text("")
                script = (
                    "set -euo pipefail\n"
                    'ROLE="project"\nPROG="test-vm"\n'
                    f'ENV_FILE="{env_file}"\n'
                    + env_helpers
                    + "\n"
                    + detach_block
                    + '\nprintf "DETACH=%s\\n" "$DETACH"\n'
                )
                run_env = {k: v for k, v in os.environ.items() if k != "ISOLATED_VM_DETACH"}
                if raw_value is not None:
                    run_env["ISOLATED_VM_DETACH"] = raw_value
                result = subprocess.run(
                    ["bash", "-c", script],
                    env=run_env,
                    capture_output=True,
                    text=True,
                    timeout=15,
                )
                self.assertEqual(result.returncode, expected_rc, result.stderr)
                if expected_rc == 0:
                    self.assertEqual(result.stdout.strip(), f"DETACH={expected_detach}")
                    env_text = env_file.read_text()
                    if expect_guest_flag:
                        self.assertIn("ISOLATED_VM_DETACHED='1'", env_text)
                    else:
                        self.assertNotIn("ISOLATED_VM_DETACHED", env_text)

    def test_explicit_detach_handoff_starts_session_detached_and_skips_attach(self):
        handoff_block = extract_launcher_section('  if [ "$DETACH" = 1 ]; then', "\nfi\n\nif ! kill -0")
        handoff_block = handoff_block.replace("@attach@", "attach_stub")

        for ssh_rc, expected_rc, expect_handed_off in (
            (0, 0, True),
            (1, 1, False),
        ):
            with self.subTest(ssh_rc=ssh_rc):
                vm_dir = self.base / f"vm-detached-{ssh_rc}"
                vm_dir.mkdir()
                ssh_calls = self.base / f"detached-ssh-{ssh_rc}"
                attach_calls = self.base / f"detached-attach-{ssh_rc}"
                cleanup_marker = self.base / f"detached-cleanup-{ssh_rc}"
                ssh_calls.write_text("")
                attach_calls.write_text("")
                script = (
                    "set -euo pipefail\n"
                    'PROG="test-vm"\nVM_ID="deadbeef"\nHANDOFF=""\nDETACH=1\n'
                    f'VM_DIR="{vm_dir}"\nSSH_BASE=()\nSSH_HOST="vsock-42"\n'
                    f'cleanup() {{ [ -n "$HANDOFF" ] && return 0; : > "{cleanup_marker}"; }}\n'
                    "trap cleanup EXIT\n"
                    f'ssh() {{ printf "%s\\n" "$*" >> "{ssh_calls}"; return {ssh_rc}; }}\n'
                    f'attach_stub() {{ printf "%s\\n" "$*" >> "{attach_calls}"; }}\n'
                    + handoff_block
                )
                result = subprocess.run(
                    ["bash", "-c", script],
                    stdin=subprocess.DEVNULL,
                    capture_output=True,
                    text=True,
                    timeout=15,
                )
                self.assertEqual(result.returncode, expected_rc, result.stderr)
                self.assertIn(
                    "systemctl start --no-block isolated-vm-session.service",
                    ssh_calls.read_text(),
                )
                self.assertEqual(attach_calls.read_text(), "")
                self.assertEqual((vm_dir / "handed-off").exists(), expect_handed_off)
                self.assertEqual(cleanup_marker.exists(), not expect_handed_off)
                if expect_handed_off:
                    self.assertIn(
                        "running detached (attach with 'isolated-vm-attach deadbeef', stop with 'isolated-vm-manager stop deadbeef')",
                        result.stderr,
                    )
                else:
                    self.assertIn("ERROR: failed to start the guest session.", result.stderr)

    def test_unset_detach_execs_attach_even_without_tty(self):
        handoff_block = extract_launcher_section('  if [ "$DETACH" = 1 ]; then', "\nfi\n\nif ! kill -0")
        for use_pty in (False, True):
            with self.subTest(use_pty=use_pty):
                vm_dir = self.base / f"vm-attach-pty-{use_pty}"
                vm_dir.mkdir()
                ssh_calls = self.base / f"attach-ssh-{use_pty}"
                attach_calls = self.base / f"attach-calls-{use_pty}"
                ssh_calls.write_text("")
                attach_calls.write_text("")
                attach_bin = self.base / f"attach-stub-{use_pty}"
                attach_bin.write_text(
                    "#!/usr/bin/env bash\n"
                    f'printf "%s\\n" "$@" >> "{attach_calls}"\n'
                )
                attach_bin.chmod(0o755)
                script = (
                    "set -euo pipefail\n"
                    'PROG="test-vm"\nVM_ID="deadbeef"\nHANDOFF=""\nDETACH=0\n'
                    f'VM_DIR="{vm_dir}"\nSSH_BASE=()\nSSH_HOST="vsock-42"\n'
                    f'ssh() {{ printf "%s\\n" "$*" >> "{ssh_calls}"; }}\n'
                    + handoff_block.replace("@attach@", str(attach_bin))
                )
                if use_pty:
                    master_fd, slave_fd = pty.openpty()
                    try:
                        result = subprocess.run(
                            ["bash", "-c", script],
                            stdin=slave_fd,
                            capture_output=True,
                            text=True,
                            timeout=15,
                        )
                    finally:
                        os.close(master_fd)
                        os.close(slave_fd)
                else:
                    result = subprocess.run(
                        ["bash", "-c", script],
                        stdin=subprocess.DEVNULL,
                        capture_output=True,
                        text=True,
                        timeout=15,
                    )

                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(ssh_calls.read_text(), "")
                self.assertEqual(attach_calls.read_text().splitlines(), ["deadbeef"])
                self.assertTrue((vm_dir / "handed-off").exists())


class NixOptionEvaluationTests(unittest.TestCase):
    def setUp(self):
        cache = ROOT / ".cache"
        cache.mkdir(exist_ok=True)
        self.scratch = tempfile.TemporaryDirectory(prefix="vm-nix-options-", dir=cache)
        self.addCleanup(self.scratch.cleanup)
        self.base = Path(self.scratch.name)

    def test_guest_and_launcher_options_evaluate_for_disabled_and_default_modes(self):
        expr = f"""
let
  f = builtins.getFlake "path:{ROOT}";
  lib = f.inputs.nixpkgs.lib;
  ts = f.lib.x86_64-linux.toolset {{ configName = "test-vm"; }};
  roStack = ts.stack {{
    name = "ro-vm";
    mountProject = false;
    writableStore = false;
  }};
  modRoStack = ts.stack {{
    name = "mod-ro-vm";
    guestModules = [
      {{
        isolatedVm = {{
          writableStore = false;
          project.mount = false;
        }};
      }}
    ];
  }};
  rwStack = ts.stack {{
    name = "rw-vm";
  }};
  evalGuest = extraModules: f.inputs.nixpkgs-guest.lib.nixosSystem {{
    system = "x86_64-linux";
    specialArgs = f.nixosModules.foundrixSpecialArgs // {{ inherit (f.inputs) ftlproxy; }};
    modules = [
      f.inputs.microvm.nixosModules.microvm
      f.nixosModules.guest
      {ROOT}/guest/gpu.nix
      {{
        isolatedVm = {{
          voidport = f.packages.x86_64-linux.voidport;
          voidportTag = "voidport-0";
          qemu = f.packages.x86_64-linux.qemu;
        }};
      }}
    ] ++ extraModules;
  }};
  ro = (evalGuest [ {{ isolatedVm = {{ writableStore = false; project.mount = false; }}; }} ]).config;
  rw = (evalGuest [ ]).config;
  noDisplay = (evalGuest [ {{ isolatedVm.display.enable = false; }} ]).config;
  badStoreOnDisk = (evalGuest [ {{ microvm.storeOnDisk = lib.mkForce true; }} ]).config;
  badOverlayMismatch = (evalGuest [
    {{
      isolatedVm.writableStore = false;
      microvm.writableStoreOverlay = "/nix/.rw-store";
    }}
  ]).config;
  sessionDrvs = builtins.filter (lib.hasSuffix "-isolated-vm-session.drv") (
    builtins.attrNames (builtins.getContext ro.systemd.services.isolated-vm-session.serviceConfig.ExecStart)
  );
  setupDrvs = builtins.filter (lib.hasSuffix "-isolated-vm-setup.drv") (
    builtins.attrNames (builtins.getContext rw.systemd.services.isolated-vm-setup.serviceConfig.ExecStart)
  );
in {{
  ro = {{
    volumes = ro.microvm.volumes;
    writableStoreOverlay = ro.microvm.writableStoreOverlay;
    storeOnDisk = ro.microvm.storeOnDisk;
    reservedPaths = ro.isolatedVm.reservedPaths;
    mountProject = ro.isolatedVm.project.mount;
    writableStore = ro.isolatedVm.writableStore;
    nixEnable = ro.nix.enable;
    toplevelDrv = builtins.unsafeDiscardStringContext ro.system.build.toplevel.drvPath;
    sessionDrv = if sessionDrvs == [] then "" else builtins.head sessionDrvs;
    storeFs = {{
      inherit (ro.fileSystems."/nix/store") device fsType options neededForBoot;
      overlayLowerdir = ro.fileSystems."/nix/store".overlay.lowerdir;
    }};
    hasRwStoreFs = ro.fileSystems ? "/nix/.rw-store";
    hasDockerFs = ro.fileSystems ? "/var/lib/docker";
    hasSystemdFs = ro.fileSystems ? "/var/lib/systemd";
    keepStoreOnShutdown = ro.systemd.units."nix-store.mount.d/10-keep-on-shutdown.conf".text;
    hasTrimService = ro.systemd.services ? isolated-vm-trim;
    hasTrimTimer = ro.systemd.timers ? isolated-vm-trim;
    hasNixDb = ro.systemd.services ? isolated-vm-nix-db;
    setupRequires = ro.systemd.services.isolated-vm-setup.unitConfig.RequiresMountsFor;
    guestServiceHasNix = ro.systemd.services.isolated-vm-guest-service.environment ? ISOLATED_VM_NIX;
    guestServiceHasStoreVol = ro.systemd.services.isolated-vm-guest-service.environment ? ISOLATED_VM_STORE_VOLUME;
    guestServiceHasTrim = ro.systemd.services.isolated-vm-guest-service.environment ? ISOLATED_VM_TRIM;
    nixBuildDir = ro.nix.settings.build-dir or null;
    tmpfilesHasRw = builtins.any (r: lib.hasInfix "/nix/.rw-store" r) ro.systemd.tmpfiles.rules;
    launcherText = roStack.launcher.text;
    stackReservedPaths = roStack.guestSystem.reservedPaths;
    stackMountProject = roStack.guestSystem.mountProject;
    stackWritableStore = roStack.guestSystem.writableStore;
  }};
  modRo = {{
    launcherText = modRoStack.launcher.text;
    reservedPaths = modRoStack.guestSystem.reservedPaths;
    mountProject = modRoStack.guestSystem.mountProject;
    writableStore = modRoStack.guestSystem.writableStore;
  }};
  rw = {{
    volumeCount = builtins.length rw.microvm.volumes;
    writableStoreOverlay = rw.microvm.writableStoreOverlay;
    reservedPaths = rw.isolatedVm.reservedPaths;
    mountProject = rw.isolatedVm.project.mount;
    writableStore = rw.isolatedVm.writableStore;
    nixEnable = rw.nix.enable;
    storeLowerdir = rw.fileSystems."/nix/store".overlay.lowerdir;
    rwStoreOptions = rw.fileSystems."/nix/.rw-store".options;
    hasDockerFs = rw.fileSystems ? "/var/lib/docker";
    hasSystemdFs = rw.fileSystems ? "/var/lib/systemd";
    hasTrimService = rw.systemd.services ? isolated-vm-trim;
    hasNixDb = rw.systemd.services ? isolated-vm-nix-db;
    setupRequires = rw.systemd.services.isolated-vm-setup.unitConfig.RequiresMountsFor;
    setupBefore = rw.systemd.services.isolated-vm-setup.before;
    setupDrv = if setupDrvs == [] then "" else builtins.head setupDrvs;
    envFile = rw.isolatedVm.envFile;
    displayWants = rw.systemd.services.isolated-vm-display-guest.wants;
    displayAfter = rw.systemd.services.isolated-vm-display-guest.after;
    tmpfilesHasRootRuntimeDir = builtins.any (r: lib.hasInfix "/run/user/0" r) rw.systemd.tmpfiles.rules;
    guestServiceHasNix = rw.systemd.services.isolated-vm-guest-service.environment ? ISOLATED_VM_NIX;
    guestServiceStoreVol = rw.systemd.services.isolated-vm-guest-service.environment.ISOLATED_VM_STORE_VOLUME;
    nixBuildDir = rw.nix.settings.build-dir;
    launcherText = rwStack.launcher.text;
  }};
  noDisplay = {{
    hasDisplayService = noDisplay.systemd.services ? isolated-vm-display-guest;
    tmpfilesHasLinger = builtins.any (r: lib.hasInfix "/var/lib/systemd/linger/root" r) noDisplay.systemd.tmpfiles.rules;
    tmpfilesHasRootRuntimeDir = builtins.any (r: lib.hasInfix "/run/user/0" r) noDisplay.systemd.tmpfiles.rules;
  }};
  badMountProject = (builtins.tryEval (ts.stack {{ name = "bad"; mountProject = "no"; }}).guestSystem.mountProject).success;
  badWritableStore = (builtins.tryEval (ts.stack {{ name = "bad"; writableStore = 0; }}).guestSystem.writableStore).success;
  badStoreOnDiskOk = (builtins.tryEval badStoreOnDisk.system.build.toplevel.drvPath).success;
  badOverlayMismatchOk = (builtins.tryEval badOverlayMismatch.system.build.toplevel.drvPath).success;
}}
"""
        result = subprocess.run(
            ["nix", "eval", "--json", "--impure", "--expr", expr],
            capture_output=True,
            text=True,
            timeout=180,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        data = json.loads(result.stdout)

        ro = data["ro"]
        self.assertEqual(ro["volumes"], [])
        self.assertIsNone(ro["writableStoreOverlay"])
        self.assertFalse(ro["storeOnDisk"])
        self.assertEqual(ro["reservedPaths"], ["/nix/store", "/nix/.ro-store"])
        self.assertEqual(ro["stackReservedPaths"], ["/nix/store", "/nix/.ro-store"])
        self.assertFalse(ro["mountProject"])
        self.assertFalse(ro["writableStore"])
        self.assertFalse(ro["nixEnable"])
        self.assertTrue(ro["toplevelDrv"].endswith(".drv"))
        self.assertTrue(ro["sessionDrv"].endswith("-isolated-vm-session.drv"))
        self.assertFalse(ro["stackMountProject"])
        self.assertFalse(ro["stackWritableStore"])
        self.assertEqual(ro["storeFs"]["device"], "/nix/.ro-store")
        self.assertEqual(ro["storeFs"]["fsType"], "none")
        self.assertTrue(ro["storeFs"]["neededForBoot"])
        self.assertIn("ro", ro["storeFs"]["options"])
        self.assertIn("bind", ro["storeFs"]["options"])
        self.assertIsNone(ro["storeFs"]["overlayLowerdir"])
        self.assertFalse(ro["hasRwStoreFs"])
        self.assertFalse(ro["hasDockerFs"])
        self.assertFalse(ro["hasSystemdFs"])
        self.assertIn("DefaultDependencies=false", ro["keepStoreOnShutdown"])
        self.assertFalse(ro["hasTrimService"])
        self.assertFalse(ro["hasTrimTimer"])
        self.assertFalse(ro["hasNixDb"])
        self.assertEqual(ro["setupRequires"], ["/run/isolated-vm-host"])
        self.assertFalse(ro["guestServiceHasNix"])
        self.assertFalse(ro["guestServiceHasStoreVol"])
        self.assertFalse(ro["guestServiceHasTrim"])
        self.assertIsNone(ro["nixBuildDir"])
        self.assertFalse(ro["tmpfilesHasRw"])
        self.assertIn('MOUNT_PROJECT="0"', ro["launcherText"])
        self.assertIn('WRITABLE_STORE="0"', ro["launcherText"])
        self.assertNotIn("/nix/.rw-store", re.search(r"VM_STORE_PATHS=\([^)]*\)", ro["launcherText"]).group(0))

        mod_ro = data["modRo"]
        self.assertFalse(mod_ro["mountProject"])
        self.assertFalse(mod_ro["writableStore"])
        self.assertEqual(mod_ro["reservedPaths"], ["/nix/store", "/nix/.ro-store"])
        self.assertIn('MOUNT_PROJECT="0"', mod_ro["launcherText"])
        self.assertIn('WRITABLE_STORE="0"', mod_ro["launcherText"])

        rw = data["rw"]
        self.assertEqual(rw["volumeCount"], 1)
        self.assertEqual(rw["writableStoreOverlay"], "/nix/.rw-store")
        self.assertEqual(rw["reservedPaths"], ["/nix/store", "/nix/.ro-store", "/nix/.rw-store"])
        self.assertTrue(rw["mountProject"])
        self.assertTrue(rw["writableStore"])
        self.assertTrue(rw["nixEnable"])
        self.assertEqual(rw["storeLowerdir"], ["/nix/.ro-store"])
        self.assertIn("noatime", rw["rwStoreOptions"])
        self.assertTrue(rw["hasDockerFs"])
        self.assertTrue(rw["hasSystemdFs"])
        self.assertTrue(rw["hasTrimService"])
        self.assertTrue(rw["hasNixDb"])
        self.assertEqual(rw["setupRequires"], ["/run/isolated-vm-host", "/nix/.rw-store"])
        self.assertTrue(rw["setupDrv"].endswith("-isolated-vm-setup.drv"))
        self.assertEqual(rw["envFile"], "/run/isolated-vm/env")
        self.assertIn("user-runtime-dir@0.service", rw["setupBefore"])
        self.assertNotIn("sshd-vsock.socket", rw["setupBefore"])
        self.assertIn("user-runtime-dir@0.service", rw["displayWants"])
        self.assertIn("isolated-vm-setup.service", rw["displayAfter"])
        self.assertIn("user-runtime-dir@0.service", rw["displayAfter"])
        self.assertFalse(rw["tmpfilesHasRootRuntimeDir"])
        self.assertTrue(rw["guestServiceHasNix"])
        self.assertEqual(rw["guestServiceStoreVol"], "/nix/.rw-store")
        self.assertEqual(rw["nixBuildDir"], "/nix/.rw-store/build")
        self.assertIn('MOUNT_PROJECT="1"', rw["launcherText"])
        self.assertIn('WRITABLE_STORE="1"', rw["launcherText"])

        no_display = data["noDisplay"]
        self.assertFalse(no_display["hasDisplayService"])
        self.assertFalse(no_display["tmpfilesHasLinger"])
        self.assertFalse(no_display["tmpfilesHasRootRuntimeDir"])

        self.assertFalse(data["badMountProject"])
        self.assertFalse(data["badWritableStore"])
        self.assertFalse(data["badStoreOnDiskOk"])
        self.assertFalse(data["badOverlayMismatchOk"])

        self._verify_evaluated_session_script_detached_crash_behavior(ro["sessionDrv"])
        self._verify_evaluated_setup_script_git_identity(rw["setupDrv"])
        self._verify_evaluated_setup_script_gpg_boot_ordering(rw["setupDrv"])
        self._verify_evaluated_setup_script_guest_env(rw["setupDrv"])

    def _read_drv_script_text(self, drv_path: str) -> str:
        show = subprocess.run(
            ["nix", "derivation", "show", drv_path],
            capture_output=True,
            text=True,
            timeout=30,
        )
        self.assertEqual(show.returncode, 0, show.stderr)
        drv_json = json.loads(show.stdout)
        drv_entry = next(iter(drv_json["derivations"].values()))
        return drv_entry["structuredAttrs"]["text"]

    def _verify_evaluated_setup_script_git_identity(self, setup_drv: str):
        script_text = self._read_drv_script_text(setup_drv)
        start_marker = 'if [ -n "${GIT_AUTHOR_NAME:-}" ]; then'
        end_marker = "\nif [ -s /run/isolated-vm-host/gpg-key.asc ]"
        self.assertIn(start_marker, script_text)
        self.assertIn(end_marker, script_text)
        identity_block = start_marker + script_text.split(start_marker, 1)[1].split(end_marker, 1)[0]

        for author_name, author_email, expected_calls in (
            (
                "Ada Lovelace",
                "ada@example.test",
                [
                    ["config", "--global", "--", "user.name", "Ada Lovelace"],
                    ["config", "--global", "--", "user.email", "ada@example.test"],
                ],
            ),
            ("", "", []),
        ):
            with self.subTest(author_name=author_name, author_email=author_email):
                case_dir = self.base / f"git-id-{bool(author_name)}"
                case_dir.mkdir()
                call_log = case_dir / "calls.jsonl"
                call_log.write_text("")
                fake_git = case_dir / "fake-git"
                fake_git.write_text(
                    f"#!{sys.executable}\n"
                    "import json, sys\n"
                    f'with open({str(call_log)!r}, "a", encoding="utf-8") as fh:\n'
                    "    fh.write(json.dumps(sys.argv[1:]) + '\\n')\n"
                )
                fake_git.chmod(0o755)

                rewritten = "set -eu\n" + re.sub(
                    r"/nix/store/[^\s\"']+/bin/git(?=\s|$)", str(fake_git), identity_block
                )
                self.assertNotIn("/nix/store/", rewritten)
                run_script = case_dir / "git-id.sh"
                run_script.write_text(rewritten)
                run_script.chmod(0o755)

                env = {"PATH": os.environ["PATH"]}
                if author_name:
                    env["GIT_AUTHOR_NAME"] = author_name
                if author_email:
                    env["GIT_AUTHOR_EMAIL"] = author_email
                res = subprocess.run(
                    ["bash", str(run_script)],
                    capture_output=True,
                    text=True,
                    env=env,
                    timeout=15,
                )
                self.assertEqual(res.returncode, 0, res.stderr)
                recorded = [json.loads(line) for line in call_log.read_text().splitlines() if line]
                self.assertEqual(recorded, expected_calls)

    def _verify_evaluated_setup_script_guest_env(self, setup_drv: str):
        setup_show = subprocess.run(
            ["nix", "derivation", "show", setup_drv],
            capture_output=True,
            text=True,
            timeout=30,
        )
        self.assertEqual(setup_show.returncode, 0, setup_show.stderr)
        setup_entry = next(iter(json.loads(setup_show.stdout)["derivations"].values()))
        input_drvs = list(setup_entry["inputs"]["drvs"].keys())
        json_drvs = [d for d in input_drvs if d.endswith("-isolated-vm-guest-env.json.drv")]
        self.assertEqual(len(json_drvs), 1, input_drvs)
        guest_env_drv = json_drvs[0] if json_drvs[0].startswith("/") else f"/nix/store/{json_drvs[0]}"

        show = subprocess.run(
            ["nix", "derivation", "show", guest_env_drv],
            capture_output=True,
            text=True,
            timeout=30,
        )
        self.assertEqual(show.returncode, 0, show.stderr)
        drv_entry = next(iter(json.loads(show.stdout)["derivations"].values()))
        payload = drv_entry["structuredAttrs"]["value"]

        case_dir = self.base / "guest-env-exec"
        case_dir.mkdir()
        guest_json = case_dir / "guest.json"
        guest_json.write_text(json.dumps(payload), encoding="utf-8")
        host_env = case_dir / "host-env"
        host_env.write_text("ISOLATED_VM_NAMESPACE='ns-demo'\nPYTHONPATH='/evil/path'\n", encoding="utf-8")
        gnupg_home = case_dir / "gnupg"
        gnupg_home.mkdir()
        out_env = case_dir / "env"

        script_text = setup_entry["structuredAttrs"]["text"]
        after_port_maps = "done < /run/isolated-vm-host/port-maps\nfi\n"
        self.assertIn(after_port_maps, script_text)
        write_block = script_text.split(after_port_maps, 1)[1].strip()
        self.assertIn(" -I ", write_block)
        rewritten = "set -eu\n" + write_block + "\n"
        rewritten = re.sub(r"/nix/store/[^\s\"']+/bin/env(?=\s|$)", shutil.which("env") or "/usr/bin/env", rewritten)
        rewritten = re.sub(r"/nix/store/[^\s\"']+/bin/python3(?=\s|$)", sys.executable, rewritten)
        rewritten = re.sub(r"/nix/store/[^\s\"']+-write-guest-env\.py(?=\s|$)", str(ROOT / "guest" / "write-guest-env.py"), rewritten)
        rewritten = re.sub(r"/nix/store/[^\s\"']+/bin/bash(?=\s|$)", shutil.which("bash") or "/bin/bash", rewritten)
        rewritten = re.sub(r"/nix/store/[^\s\"']+-isolated-vm-guest-env\.json(?=\s|$)", str(guest_json), rewritten)
        rewritten = rewritten.replace("/run/isolated-vm-host/env", str(host_env))
        rewritten = rewritten.replace("/run/isolated-vm-gnupg", str(gnupg_home))
        rewritten = rewritten.replace("/run/isolated-vm/env", str(out_env))
        self.assertNotIn("/nix/store/", rewritten)

        run_script = case_dir / "write-env.sh"
        run_script.write_text(rewritten)
        run_script.chmod(0o755)
        res = subprocess.run(
            ["bash", str(run_script)],
            capture_output=True,
            text=True,
            env={"PATH": os.environ["PATH"], "PYTHONPATH": "/nonexistent/poison"},
            timeout=15,
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        rendered = out_env.read_text(encoding="utf-8")
        self.assertIn('ISOLATED_VM_NAMESPACE="ns-demo"\n', rendered)
        self.assertIn(f'GNUPGHOME="{gnupg_home}"\n', rendered)
        self.assertIn('NIX_LD="', rendered)
        self.assertIn('SSL_CERT_FILE="', rendered)
        self.assertIn('ISOLATED_VM_MEMORY_REPORT="', rendered)
        self.assertIn('TERMINFO_DIRS="/run/host-terminfo:/run/current-system/sw/share/terminfo"\n', rendered)

    def _verify_evaluated_setup_script_gpg_boot_ordering(self, setup_drv: str):
        script_text = self._read_drv_script_text(setup_drv)
        start_marker = "if [ -s /run/isolated-vm-host/gpg-key.asc ]"
        end_marker = "\nif [ -r /run/isolated-vm-host/port-maps ]; then"
        self.assertIn(start_marker, script_text)
        self.assertIn(end_marker, script_text)
        gpg_block = start_marker + script_text.split(start_marker, 1)[1].split(end_marker, 1)[0]

        signing_key = "DEADBEEF12345678"
        for import_succeeds in (True, False):
            with self.subTest(import_succeeds=import_succeeds):
                case_dir = self.base / f"gpg-case-{import_succeeds}"
                case_dir.mkdir()
                runtime_dir = case_dir / "runtime"
                runtime_dir.mkdir()
                (runtime_dir / "gpg-key.asc").write_text("-----BEGIN PGP PRIVATE KEY BLOCK-----\n")
                gnupg_home = case_dir / "gnupg"
                call_log = case_dir / "calls.log"
                call_log.write_text("")

                fake_gpg = case_dir / "fake-gpg"
                if import_succeeds:
                    fake_gpg.write_text(
                        "#!/usr/bin/env bash\n"
                        f'printf "gpg %s\\n" "$*" >> "{call_log}"\n'
                        'case "$*" in\n'
                        "  *--import-ownertrust*)\n"
                        "    cat >/dev/null\n"
                        '    printf "gpg: ownertrust notice\\n" >&2\n'
                        "    ;;\n"
                        "esac\n"
                        "exit 0\n"
                    )
                else:
                    fake_gpg.write_text(
                        "#!/usr/bin/env bash\n"
                        f'printf "gpg %s\\n" "$*" >> "{call_log}"\n'
                        'printf "gpg: simulated import failure\\n" >&2\n'
                        "exit 2\n"
                    )
                fake_gpg.chmod(0o755)

                fake_gpgconf = case_dir / "fake-gpgconf"
                fake_gpgconf.write_text(
                    "#!/usr/bin/env bash\n"
                    'if [ -d "${GNUPGHOME:-}" ]; then\n'
                    '  state="present"\n'
                    "else\n"
                    '  state="missing"\n'
                    "fi\n"
                    f'printf "gpgconf %s gnupghome=%s\\n" "$*" "$state" >> "{call_log}"\n'
                )
                fake_gpgconf.chmod(0o755)

                fake_git = case_dir / "fake-git"
                fake_git.write_text(
                    "#!/usr/bin/env bash\n"
                    f'printf "git %s\\n" "$*" >> "{call_log}"\n'
                )
                fake_git.chmod(0o755)

                rewritten = "set -eu\n" + gpg_block
                rewritten = rewritten.replace("/run/isolated-vm-host", str(runtime_dir))
                rewritten = rewritten.replace("/run/isolated-vm-gnupg", str(gnupg_home))
                rewritten = re.sub(r"/nix/store/[^\s\"']+/bin/gpgconf(?=\s|$)", str(fake_gpgconf), rewritten)
                rewritten = re.sub(r"/nix/store/[^\s\"']+/bin/gpg(?=\s|$)", str(fake_gpg), rewritten)
                rewritten = re.sub(r"/nix/store/[^\s\"']+/bin/git(?=\s|$)", str(fake_git), rewritten)
                self.assertNotIn("/nix/store/", rewritten)

                run_script = case_dir / "gpg-setup.sh"
                run_script.write_text(rewritten)
                run_script.chmod(0o755)
                res = subprocess.run(
                    ["bash", str(run_script)],
                    capture_output=True,
                    text=True,
                    env={
                        "PATH": os.environ["PATH"],
                        "ISOLATED_VM_GPG_SIGNINGKEY": signing_key,
                    },
                    timeout=15,
                )
                self.assertEqual(res.returncode, 0, res.stderr)
                calls = call_log.read_text().splitlines()

                if import_succeeds:
                    self.assertIn("gpg: ownertrust notice", res.stderr)
                    self.assertTrue(gnupg_home.is_dir())
                    self.assertEqual(stat.S_IMODE(gnupg_home.stat().st_mode), 0o700)

                    import_idx = calls.index(f"gpg --batch --quiet --import {runtime_dir}/gpg-key.asc")
                    ownertrust_idx = calls.index("gpg --batch --import-ownertrust")
                    kill_idx = calls.index("gpgconf --kill all gnupghome=present")
                    git_indices = [i for i, line in enumerate(calls) if line.startswith("git config ")]
                    self.assertEqual(len(git_indices), 4, calls)
                    self.assertLess(import_idx, ownertrust_idx)
                    self.assertLess(ownertrust_idx, kill_idx)
                    self.assertLess(kill_idx, git_indices[0])
                    self.assertEqual(
                        [calls[i] for i in git_indices],
                        [
                            "git config --global commit.gpgsign true",
                            "git config --global tag.gpgsign true",
                            f"git config --global user.signingkey {signing_key}",
                            f"git config --global gpg.program {fake_gpg}",
                        ],
                    )
                else:
                    self.assertIn("gpg: simulated import failure", res.stderr)
                    self.assertIn("GPG signing key import failed", res.stderr)
                    self.assertFalse(gnupg_home.exists())
                    self.assertEqual(
                        calls,
                        [
                            f"gpg --batch --quiet --import {runtime_dir}/gpg-key.asc",
                            "gpgconf --kill all gnupghome=present",
                        ],
                    )

    def _verify_evaluated_session_script_detached_crash_behavior(self, session_drv: str):
        script_text = self._read_drv_script_text(session_drv)

        systemctl_log = self.base / "systemctl.log"
        bash_log = self.base / "bash.log"
        fake_systemctl = self.base / "fake-systemctl"
        fake_systemctl.write_text(f'#!/usr/bin/env bash\nprintf "%s\\n" "$*" >> "{systemctl_log}"\n')
        fake_systemctl.chmod(0o755)
        fake_bash = self.base / "fake-bash"
        fake_bash.write_text(f'#!/usr/bin/env bash\nprintf "%s\\n" "$*" >> "{bash_log}"\n')
        fake_bash.chmod(0o755)
        fake_cmd = self.base / "fake-session-cmd"
        fake_cmd.write_text("#!/usr/bin/env bash\nexit 1\n")
        fake_cmd.chmod(0o755)

        for detached, expect_poweroff in ((True, True), (False, False)):
            with self.subTest(detached=detached):
                systemctl_log.write_text("")
                bash_log.write_text("")
                runtime_dir = self.base / f"runtime-{detached}"
                runtime_dir.mkdir()
                (runtime_dir / "env").write_text("ISOLATED_VM_DETACHED='1'\n" if detached else "")

                rewritten = script_text
                rewritten = re.sub(r"^#![^\n]+\n", "#!/usr/bin/env bash\n", rewritten, count=1)
                rewritten = rewritten.replace("/run/isolated-vm-host", str(runtime_dir))
                rewritten = re.sub(r"/nix/store/[^\s\"']+/bin/systemctl", str(fake_systemctl), rewritten)
                rewritten = re.sub(r"/nix/store/[^\s\"']+/bin/bash", str(fake_bash), rewritten)
                rewritten = re.sub(r"/nix/store/[^\s\"']+-isolated-vm-shell", str(fake_cmd), rewritten)
                rewritten = rewritten.replace("export HOME=/root", f"export HOME={self.base}")
                rewritten = rewritten.replace(":-/root", f":-{self.base}").replace("cd /root", f"cd {self.base}")

                run_script = self.base / f"session-{detached}.sh"
                run_script.write_text(rewritten)
                run_script.chmod(0o755)
                res = subprocess.run(
                    ["bash", str(run_script)],
                    capture_output=True,
                    text=True,
                    timeout=15,
                )
                self.assertEqual(res.returncode, 0, res.stderr)
                if expect_poweroff:
                    self.assertEqual(systemctl_log.read_text().splitlines(), ["poweroff"])
                    self.assertEqual(bash_log.read_text(), "")
                else:
                    self.assertEqual(bash_log.read_text().splitlines(), ["-l"])
                    self.assertEqual(systemctl_log.read_text(), "")


if __name__ == "__main__":
    unittest.main()
