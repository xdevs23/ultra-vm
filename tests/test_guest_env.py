# SPDX-License-Identifier: MIT
import importlib.util
import json
import shutil
import stat
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "guest" / "write-guest-env.py"


def load_module():
    spec = importlib.util.spec_from_file_location("write_guest_env", SCRIPT)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


WRITE_GUEST_ENV = load_module()
BASH = Path(shutil.which("bash") or "/bin/bash")
ENV_BIN = Path(shutil.which("env") or "/usr/bin/env")
TERMINFO_DIRS = "/run/host-terminfo:/run/current-system/sw/share/terminfo"


class WriteGuestEnvTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.base = Path(self.tmp.name)

    def write_json(self, name: str, data: dict[str, str]) -> Path:
        path = self.base / name
        path.write_text(json.dumps(data), encoding="utf-8")
        return path

    def test_combines_guest_json_host_env_gnupg_home_and_terminfo_with_precedence(self):
        guest_json = self.write_json(
            "guest.json",
            {
                "NIX_LD": "/run/current-system/sw/share/nix-ld/lib/ld.so",
                "SSL_CERT_FILE": "/etc/ssl/certs/ca-certificates.crt",
                "WAYLAND_DISPLAY": "wayland-0",
                "TZ": "UTC",
                "GNUPGHOME": "/guest/default-gnupg",
                "TERMINFO_DIRS": "/guest/terminfo",
            },
        )
        host_env = self.base / "host-env"
        host_env.write_text(
            "GIT_AUTHOR_NAME='O'\\''Brien, \"Renée\"'\n"
            "GIT_AUTHOR_EMAIL='dev@example.test'\n"
            "ISOLATED_VM_NAMESPACE='vm-1-ns'\n"
            "TZ='Europe/Berlin'\n"
            "GNUPGHOME='/host/gnupg'\n"
            "TERMINFO_DIRS='/host/terminfo'\n"
            "EMPTY=''\n"
            "ESCAPED='a\\b\\c \"quoted\" $HOME `cmd`'\n"
            "MULTILINE='line1\nline2'\n",
            encoding="utf-8",
        )
        gnupg_home = self.base / "gnupg"
        gnupg_home.mkdir()
        output = self.base / "out" / "env"

        rc = WRITE_GUEST_ENV.main(
            [
                "--bash",
                str(BASH),
                "--env-bin",
                str(ENV_BIN),
                "--guest-env-json",
                str(guest_json),
                "--host-env",
                str(host_env),
                "--gnupg-home",
                str(gnupg_home),
                "--terminfo-dirs",
                TERMINFO_DIRS,
                "--output",
                str(output),
            ]
        )
        self.assertEqual(rc, 0)
        self.assertEqual(stat.S_IMODE(output.stat().st_mode), 0o600)
        self.assertEqual([p.name for p in output.parent.glob(".env.*")], [])

        text = output.read_text(encoding="utf-8")
        self.assertIn('NIX_LD="/run/current-system/sw/share/nix-ld/lib/ld.so"\n', text)
        self.assertIn('SSL_CERT_FILE="/etc/ssl/certs/ca-certificates.crt"\n', text)
        self.assertIn('WAYLAND_DISPLAY="wayland-0"\n', text)
        self.assertIn('TZ="Europe/Berlin"\n', text)
        self.assertIn(f'GNUPGHOME="{gnupg_home}"\n', text)
        self.assertIn(f'TERMINFO_DIRS="{TERMINFO_DIRS}"\n', text)
        self.assertIn('EMPTY=""\n', text)
        self.assertIn('GIT_AUTHOR_NAME="O\'Brien, \\"Renée\\""\n', text)
        self.assertIn('GIT_AUTHOR_EMAIL="dev@example.test"\n', text)
        self.assertIn('ISOLATED_VM_NAMESPACE="vm-1-ns"\n', text)
        self.assertIn('ESCAPED="a\\\\b\\\\c \\"quoted\\" $HOME `cmd`"\n', text)
        self.assertIn('MULTILINE="line1\nline2"\n', text)
        self.assertNotIn("SHLVL=", text)
        self.assertNotIn("PWD=", text)
        self.assertNotIn("_=", text)

    def test_omits_gnupg_home_when_directory_absent_and_handles_missing_host_env(self):
        guest_json = self.write_json(
            "guest.json",
            {
                "SSL_CERT_FILE": "/etc/ssl/certs/ca-certificates.crt",
                "ISOLATED_VM_MEMORY_REPORT": "/run/isolated-vm/memory-report.json",
            },
        )
        output = self.base / "env"
        rc = WRITE_GUEST_ENV.main(
            [
                "--bash",
                str(BASH),
                "--env-bin",
                str(ENV_BIN),
                "--guest-env-json",
                str(guest_json),
                "--host-env",
                str(self.base / "missing-host-env"),
                "--gnupg-home",
                str(self.base / "missing-gnupg"),
                "--terminfo-dirs",
                TERMINFO_DIRS,
                "--output",
                str(output),
            ]
        )
        self.assertEqual(rc, 0)
        text = output.read_text(encoding="utf-8")
        self.assertEqual(
            text,
            'ISOLATED_VM_MEMORY_REPORT="/run/isolated-vm/memory-report.json"\n'
            'SSL_CERT_FILE="/etc/ssl/certs/ca-certificates.crt"\n'
            f'TERMINFO_DIRS="{TERMINFO_DIRS}"\n',
        )

    def test_malformed_host_env_raises_and_writes_no_output(self):
        guest_json = self.write_json("guest.json", {"SSL_CERT_FILE": "/etc/ssl/certs/ca-certificates.crt"})
        bad_host_env = self.base / "bad-host-env"
        bad_host_env.write_text("BROKEN='unterminated\n", encoding="utf-8")
        output = self.base / "env"

        with self.assertRaises(subprocess.CalledProcessError):
            WRITE_GUEST_ENV.main(
                [
                    "--bash",
                    str(BASH),
                    "--env-bin",
                    str(ENV_BIN),
                    "--guest-env-json",
                    str(guest_json),
                    "--host-env",
                    str(bad_host_env),
                    "--gnupg-home",
                    str(self.base / "missing-gnupg"),
                    "--terminfo-dirs",
                    TERMINFO_DIRS,
                    "--output",
                    str(output),
                ]
            )
        self.assertFalse(output.exists())


if __name__ == "__main__":
    unittest.main()
