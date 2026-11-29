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

    @unittest.skipUnless(os.environ.get("VOIDPORT_TEST_BIN"), "set VOIDPORT_TEST_BIN for FUSE integration")
    def test_real_mount_order_and_permissions(self):
        text = (ROOT / "guest/module.nix").read_text()
        text = text.split("voidportMountScript = ", 1)[1]
        loop = text.split("    _n=0\n", 1)[1].split(
            "    done < ${runtimeDir}/voidport-mounts", 1
        )[0] + '    done < "$TEST_TABLE"\n'
        replacements = {
            "${pkgs.util-linux}/bin/mountpoint": "mountpoint",
            "${pkgs.systemd}/bin/systemd-run": "start_mount",
            "${pkgs.util-linux}/bin/umount": "umount",
            "${voidport}/bin/voidport": "voidport",
            "${bindFileShareScript}": "bind_file",
            "${fileShareStaging}": str(self.directory / "staging"),
            "''${": "${",
        }
        for old, new in replacements.items():
            loop = loop.replace(old, new)
        (self.directory / "mount-loop.sh").write_text(
            'mount_shares() {\nlocal url="$1"\n_n=0\n' + loop + "}\n"
        )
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
