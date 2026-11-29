#!/usr/bin/env python3
import importlib.util
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock


SCRIPT = Path(__file__).parents[1] / "host" / "agent-config.py"
SPEC = importlib.util.spec_from_file_location("isolated_agent_config", SCRIPT)
CONFIG = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(CONFIG)


class Console:
    def __init__(self):
        self.messages = []

    def say(self, message):
        self.messages.append(message)


class IsolatedAgentConfigTests(unittest.TestCase):
    def resolve_mounts(self, *lists, base=()):
        documents = {
            str(index): (CONFIG.USABLE, {"voidport": {"mounts": mounts}}, "")
            for index, mounts in enumerate(lists)
        }
        with (
            mock.patch.object(
                CONFIG, "read_document", side_effect=lambda path: documents[path]
            ),
            mock.patch.object(CONFIG, "git_config", return_value=""),
        ):
            return CONFIG.resolve(Console(), list(documents), base)[3]

    def test_base_mounts_come_first_and_lose_their_destination(self):
        login = ("/xdg/isolated-agent/gh", "/root/.config/gh", "ro")
        self.assertEqual(
            self.resolve_mounts([{"source": "/srv", "mode": "rw"}], base=[login]),
            [login, ("/srv", "", "rw")],
        )
        self.assertEqual(
            self.resolve_mounts(
                [{"source": "/mine", "path": "/root/.config/gh/", "mode": "rw"}],
                base=[login],
            ),
            [("/mine", "/root/.config/gh/", "rw")],
        )

    def run_tool(self, *arguments, cwd, xdg):
        return subprocess.run(
            [sys.executable, str(SCRIPT), "--label", "test", *arguments],
            cwd=cwd,
            env={"PATH": os.environ["PATH"], "XDG_CONFIG_HOME": xdg},
            capture_output=True,
            text=True,
            check=True,
        ).stdout.splitlines()

    def test_a_stored_login_is_mounted_once_its_marker_exists(self):
        with tempfile.TemporaryDirectory() as root:
            project, xdg = Path(root, "project"), Path(root, "xdg")
            project.mkdir()
            login = xdg / "isolated-agent" / "gh"

            self.assertEqual(
                self.run_tool("--login-dir", "gh", cwd=project, xdg=str(xdg)),
                [str(login)],
            )

            login.mkdir(parents=True)
            output = self.run_tool(cwd=project, xdg=str(xdg))
            self.assertFalse([line for line in output if line.startswith(("mount", "login"))])

            (login / "hosts.yml").write_text("github.com: {}\n")
            output = self.run_tool(cwd=project, xdg=str(xdg))
            self.assertIn(f"mount {login}|/root/.config/gh|ro", output)
            self.assertIn("login gh", output)

    def test_an_auxiliary_reads_only_its_own_config(self):
        with tempfile.TemporaryDirectory() as root:
            project, xdg = Path(root, "project"), Path(root, "xdg")
            project.mkdir()
            home = xdg / "isolated-agent"
            (home / "gh").mkdir(parents=True)
            (home / "gh" / "hosts.yml").write_text("github.com: {}\n")
            (home / "isolated-agent-config").write_text(
                '{"voidport": {"mounts": [{"source": "/agent", "mode": "rw"}]}}'
            )
            config = home / "auxiliary-config"
            self.assertEqual(
                self.run_tool("--auxiliary", "builder", cwd=project, xdg=str(xdg)),
                [f"config-path {config}"],
            )
            config.write_text(
                '{"voidport": {"mounts": [{"source": "/srv/cache", "mode": "rw"}]},'
                ' "auxiliaries": {"builder": {"port": 41844, "filePort": 41845},'
                ' "other": {"port": 40001}}}'
            )
            self.assertEqual(
                self.run_tool("--auxiliary", "builder", cwd=project, xdg=str(xdg)),
                [
                    "mount /srv/cache||rw",
                    "port 41844",
                    "file-port 41845",
                    f"config-path {config}",
                ],
            )

    def test_an_auxiliary_port_that_is_not_a_port_is_ignored(self):
        with tempfile.TemporaryDirectory() as root:
            project, xdg = Path(root, "project"), Path(root, "xdg")
            project.mkdir()
            home = xdg / "isolated-agent"
            home.mkdir(parents=True)
            config = home / "auxiliary-config"
            config.write_text(
                '{"auxiliaries": {"builder": {"port": 70000, "filePort": true}}}'
            )
            self.assertEqual(
                self.run_tool("--auxiliary", "builder", cwd=project, xdg=str(xdg)),
                [f"config-path {config}"],
            )

    def test_an_auxiliary_trusts_the_keys_it_remembers_without_their_comments(self):
        with tempfile.TemporaryDirectory() as root:
            project, xdg = Path(root, "project"), Path(root, "xdg")
            project.mkdir()
            home = xdg / "isolated-agent"
            home.mkdir(parents=True)
            config = home / "auxiliary-config"
            config.write_text(
                '{"auxiliaries": {"builder": {"authorizedKeys": ['
                '{"key": "ssh-ed25519 AAAAC3Nza isolated-vm project", "from": "vm"},'
                '{"key": "ssh-ed25519 AAAA\\ncommand=\\"x\\" ssh-rsa BBBB"},'
                '{"key": "not-a-key"}, "ssh-ed25519 AAAA"]},'
                ' "other": {"authorizedKeys": [{"key": "ssh-rsa CCCC"}]}}}'
            )
            self.assertEqual(
                self.run_tool("--auxiliary", "builder", cwd=project, xdg=str(xdg)),
                [
                    "authorized-key ssh-ed25519 AAAAC3Nza",
                    "authorized-key ssh-ed25519 AAAA",
                    f"config-path {config}",
                ],
            )

    def test_mounts_merge_all_layers(self):
        self.assertEqual(
            self.resolve_mounts(
                [{"source": "/checkout", "mode": "rw"}],
                [{"source": "/project", "path": "/data", "mode": "rw"}],
                [{"source": "/shared/config.json", "mode": "ro"}],
            ),
            [("/shared/config.json", "", "ro"), ("/project", "/data", "rw"),
             ("/checkout", "", "rw")],
        )

    def test_project_destination_overrides_global_destination(self):
        self.assertEqual(
            self.resolve_mounts(
                [{"source": "/project", "path": "/shared/", "mode": "ro"}],
                [{"source": "/shared", "mode": "rw"},
                 {"source": "/global", "mode": "ro"}],
            ),
            [("/global", "", "ro"), ("/project", "/shared/", "ro")],
        )

    def test_empty_or_invalid_project_mounts_retain_global_mounts(self):
        for mounts in ([], "invalid", [{"source": "/invalid", "mode": "bad"}]):
            with self.subTest(mounts=mounts):
                self.assertEqual(
                    self.resolve_mounts(mounts, [{"source": "/shared", "mode": "ro"}]),
                    [("/shared", "", "ro")],
                )

    def test_one_source_can_have_distinct_guest_destinations(self):
        self.assertEqual(
            self.resolve_mounts(
                [{"source": "/shared", "path": "/one", "mode": "ro"}],
                [{"source": "/shared", "path": "/two", "mode": "ro"}],
            ),
            [("/shared", "/two", "ro"), ("/shared", "/one", "ro")],
        )

    def test_parents_precede_children_within_each_layer(self):
        mounts = self.resolve_mounts(
            [{"source": "/p-file", "path": "/p/file", "mode": "rw"},
             {"source": "/p", "mode": "rw"}],
            [{"source": "/g-file", "path": "/g/file", "mode": "ro"},
             {"source": "/g", "mode": "rw"}],
        )
        self.assertEqual(
            [source for source, _, _ in mounts],
            ["/g", "/g-file", "/p", "/p-file"],
        )

    def test_xdg_config_follows_project_paths(self):
        with (
            mock.patch.dict(os.environ, {"XDG_CONFIG_HOME": "/xdg"}, clear=True),
            mock.patch.object(CONFIG, "git_dir", return_value="/repo/.git"),
            mock.patch.object(CONFIG.os, "getcwd", return_value="/repo"),
        ):
            self.assertEqual(
                CONFIG.config_paths(),
                [
                    "/repo/.git/isolated-agent-config",
                    "/repo/.isolated-agent-config",
                    "/xdg/isolated-agent/isolated-agent-config",
                ],
            )

    def test_home_config_is_the_xdg_fallback(self):
        with (
            mock.patch.dict(os.environ, {"HOME": "/home/person"}, clear=True),
            mock.patch.object(CONFIG, "git_dir", return_value=None),
            mock.patch.object(CONFIG.os, "getcwd", return_value="/project"),
        ):
            self.assertEqual(
                CONFIG.config_paths(),
                [
                    "/project/.isolated-agent-config",
                    "/home/person/.config/isolated-agent/isolated-agent-config",
                ],
            )

    def test_project_network_setting_overrides_user_setting(self):
        project = {
            "network": {
                "addHosts": [
                    {"hostname": "project.example", "address": "127.0.0.41"}
                ]
            }
        }
        user = {
            "git": {"name": "Wide", "email": "wide@example.invalid"},
            "voidport": {"mounts": [{"source": "/srv/data", "mode": "ro"}]},
            "network": {
                "portMappings": [
                    {
                        "hostPort": 8934,
                        "guestAddress": "127.0.0.40",
                        "guestPort": 443,
                    }
                ],
                "addHosts": [
                    {"hostname": "user.example", "address": "127.0.0.40"}
                ],
            },
        }
        documents = {
            "/project": (CONFIG.USABLE, project, ""),
            "/user": (CONFIG.USABLE, user, ""),
        }
        console = Console()
        with (
            mock.patch.object(
                CONFIG, "read_document", side_effect=lambda path: documents[path]
            ),
            mock.patch.object(CONFIG, "git_config", return_value=""),
        ):
            result = CONFIG.resolve(console, ["/project", "/user"])

        self.assertEqual(
            result,
            (
                "Wide",
                "wide@example.invalid",
                "/user",
                [("/srv/data", "", "ro")],
                ["8934:127.0.0.40:443"],
                ["project.example:127.0.0.41"],
            ),
        )
        self.assertEqual(console.messages, [])

    def test_empty_project_list_clears_user_list(self):
        documents = {
            "/project": (
                CONFIG.USABLE,
                {"network": {"portMappings": []}},
                "",
            ),
            "/user": (
                CONFIG.USABLE,
                {
                    "network": {
                        "portMappings": [
                            {
                                "hostPort": 8934,
                                "guestAddress": "127.0.0.40",
                                "guestPort": 443,
                            }
                        ]
                    }
                },
                "",
            ),
        }
        with (
            mock.patch.object(
                CONFIG, "read_document", side_effect=lambda path: documents[path]
            ),
            mock.patch.object(CONFIG, "git_config", return_value=""),
        ):
            result = CONFIG.resolve(Console(), ["/project", "/user"])

        self.assertEqual(result[4], [])


if __name__ == "__main__":
    unittest.main()
