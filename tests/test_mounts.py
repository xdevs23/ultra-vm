#!/usr/bin/env python3
import os
import re
import subprocess
import tempfile
import unittest
from pathlib import Path


ROOT = Path(__file__).parents[1]


class VmMountTests(unittest.TestCase):
    def setUp(self):
        cache = ROOT / ".cache"
        cache.mkdir(exist_ok=True)
        self.scratch = tempfile.TemporaryDirectory(dir=cache)
        self.addCleanup(self.scratch.cleanup)
        self.directory = Path(self.scratch.name)

    def test_launcher_accepts_files_and_directories_and_rejects_missing_sources(self):
        text = (ROOT / "host/launcher.sh").read_text()
        function = re.split(r"\n\s*\}\n", text.split("add_extra_mount() {", 1)[1], maxsplit=1)[0]
        script = (
            'add_share() { printf "%s|%s|%s" "$1" "$2" "$3"; }\n'
            + "add_extra_mount() {" + function + "\n}\n"
            + 'add_extra_mount "$1" /guest ro test\n'
        )
        file = self.directory / "file"
        file.write_text("shared contents")
        for source in (file, self.directory, self.directory / "missing"):
            with self.subTest(source=source):
                result = subprocess.run(
                    ["bash", "-c", script, "test", str(source)],
                    capture_output=True, text=True,
                )
                if source.exists():
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual(result.stdout, f"{source}|/guest|ro")
                else:
                    self.assertNotEqual(result.returncode, 0)

    def write_mount_loop(self):
        text = (ROOT / "guest/module.nix").read_text()
        text = text.split("voidportMountScript = ", 1)[1]
        loop = text.split("    _n=0\n", 1)[1].split(
            "    done < ${runtimeDir}/voidport-mounts", 1
        )[0] + '    done < "$TEST_TABLE"\n'
        replacements = {
            "${pkgs.util-linux}/bin/mountpoint": "mountpoint",
            "${pkgs.util-linux}/bin/mount": "mount",
            "${pkgs.util-linux}/bin/umount": "umount",
            "${voidport}/bin/voidport": "voidport",
            "${fileShareStaging}": str(self.directory / "staging"),
            "''${": "${",
        }
        for old, new in replacements.items():
            loop = loop.replace(old, new)
        (self.directory / "mount-loop.sh").write_text(
            'mount_shares() {\nlocal url="$1"\n_n=0\n' + loop + "}\n"
        )

    def run_file_share_launch(self, shared_file, staging_mounted_before):
        self.write_mount_loop()
        guest = self.directory / "guest" / "settings"
        staging = self.directory / "staging" / "launch-0"
        (self.directory / "table").write_text(f"/shared/{shared_file} {guest} direct file rw\n")
        script = f"""
set -u
voidport() {{
  mount -t tmpfs voidport "${{!#}}"
  echo served > "${{!#}}/settings"
}}
TEST_TABLE={self.directory / "table"}
if {"true" if staging_mounted_before else "false"}; then
  mkdir -p {staging}
  mount -t tmpfs aborted-launch {staging}
fi
source {self.directory / "mount-loop.sh"}
(set -e; mount_shares voidport+virtio://test/@vm)
echo "status=$?"
echo "staging mounts=$(awk -v at={staging} '$5 == at' /proc/self/mountinfo | wc -l)"
echo "guest=$(cat {guest})"
"""
        result = subprocess.run(
            ["unshare", "-Urm", "bash", "-c", script],
            capture_output=True, text=True, timeout=30,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        return result

    def test_a_launch_mounts_a_file_share_over_a_staging_mount_left_by_an_aborted_launch(self):
        result = self.run_file_share_launch("settings", staging_mounted_before=True)
        self.assertEqual(
            result.stdout.splitlines(), ["status=0", "staging mounts=1", "guest=served"],
            result.stderr,
        )

    def test_a_file_share_whose_bind_fails_leaves_no_staging_mount(self):
        result = self.run_file_share_launch("missing", staging_mounted_before=False)
        self.assertEqual(
            result.stdout.splitlines(), ["status=1", "staging mounts=0", "guest="],
            result.stderr,
        )
        self.assertIn("could not bind /shared/missing", result.stderr)

    @unittest.skipUnless(os.environ.get("VOIDPORT_TEST_BIN"), "set VOIDPORT_TEST_BIN for FUSE integration")
    def test_real_mount_order_and_permissions(self):
        self.write_mount_loop()
        launcher = (ROOT / "host/launcher.sh").read_text()
        add_rule = "add_rule() {" + launcher.split("add_rule() {", 1)[1].split("\n", 1)[0] + "\n"
        rules = launcher.split('declare -A _graft_modes=()', 1)[1].split(
            '\nfor _er in "${EXTENSION_RULES[@]}"; do\n', 1
        )[0]
        (self.directory / "rules.sh").write_text(
            add_rule
            + 'share_rules() {\nlocal -a SHARES=("$@")\ndeclare -A _graft_modes=()\n'
            + rules
            + "\n}\n"
        )
        file_server = (ROOT / "host/file-server.sh").read_text()
        compose = "compose_namespace() {" + file_server.split("compose_namespace() {", 1)[1].split(
            "\n}\n", 1
        )[0] + "\n}\n"
        (self.directory / "compose.sh").write_text(compose)
        result = subprocess.run(
            ["timeout", "--kill-after=5", "45", "unshare", "-Urm", "bash",
             str(ROOT / "tests/mounts.sh"), str(self.directory)],
            capture_output=True, text=True, timeout=55,
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("PASS: mount ordering and independent permissions", result.stdout)


if __name__ == "__main__":
    unittest.main()
