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
SPEC = importlib.util.spec_from_file_location("agent_config", SCRIPT)
NAME = "test-vm"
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
            return CONFIG.resolve(Console(), list(documents), base).mounts

    def test_base_mounts_come_first_and_lose_their_destination(self):
        login = (f"/xdg/{NAME}/gh", "/root/.config/gh", "ro")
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
            [sys.executable, str(SCRIPT), "--label", "test", "--name", NAME, *arguments],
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
            login = xdg / NAME / "gh"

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
            home = xdg / NAME
            (home / "gh").mkdir(parents=True)
            (home / "gh" / "hosts.yml").write_text("github.com: {}\n")
            (home / f"{NAME}-config").write_text(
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
            home = xdg / NAME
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
            home = xdg / NAME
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
                CONFIG.config_paths(CONFIG.ConfigName(NAME)),
                [
                    f"/repo/.git/{NAME}-config",
                    f"/repo/.{NAME}-config",
                    f"/xdg/{NAME}/{NAME}-config",
                ],
            )

    def test_home_config_is_the_xdg_fallback(self):
        with (
            mock.patch.dict(os.environ, {"HOME": "/home/person"}, clear=True),
            mock.patch.object(CONFIG, "git_dir", return_value=None),
            mock.patch.object(CONFIG.os, "getcwd", return_value="/project"),
        ):
            self.assertEqual(
                CONFIG.config_paths(CONFIG.ConfigName(NAME)),
                [
                    f"/project/.{NAME}-config",
                    f"/home/person/.config/{NAME}/{NAME}-config",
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
            CONFIG.ResolvedConfig(
                git_name="Wide",
                git_email="wide@example.invalid",
                identity_source="/user",
                mounts=[("/srv/data", "", "ro")],
                port_mappings=["8934:127.0.0.40:443"],
                add_hosts=["project.example:127.0.0.41"],
                signing_key="",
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

        self.assertEqual(result.port_mappings, [])


    def resolve_documents(self, documents, console):
        with (
            mock.patch.object(
                CONFIG, "read_document", side_effect=lambda path: documents[path]
            ),
            mock.patch.object(CONFIG, "git_config", return_value="Host"),
        ):
            return CONFIG.resolve(console, list(documents))

    def test_the_signing_key_of_the_nearest_layer_wins_apart_from_the_identity(self):
        documents = {
            "/project": (CONFIG.USABLE, {"git": {"signingKey": "0xAAAA1111BBBB2222"}}, ""),
            "/user": (
                CONFIG.USABLE,
                {"git": {"name": "Wide", "email": "wide@example.invalid",
                         "signingKey": "CCCC3333DDDD4444"}},
                "",
            ),
        }
        console = Console()
        result = self.resolve_documents(documents, console)
        self.assertEqual(result.signing_key, "0xAAAA1111BBBB2222")
        self.assertEqual(result.identity_source, "/user")
        self.assertEqual(console.messages, [])

    def test_a_signing_key_that_is_not_hex_is_ignored_for_the_next_layer(self):
        documents = {
            "/project": (CONFIG.USABLE, {"git": {"signingKey": "--armor"}}, ""),
            "/user": (CONFIG.USABLE, {"git": {"signingKey": "CCCC3333DDDD4444"}}, ""),
        }
        console = Console()
        result = self.resolve_documents(documents, console)
        self.assertEqual(result.signing_key, "CCCC3333DDDD4444")
        self.assertEqual(len(console.messages), 1)

    def test_no_signing_key_without_one_in_a_config(self):
        documents = {"/user": (CONFIG.USABLE, {"git": {"name": "A", "email": "a@b"}}, "")}
        self.assertEqual(self.resolve_documents(documents, Console()).signing_key, "")

    def test_the_tool_prints_the_signing_key_of_the_launch_directory(self):
        with tempfile.TemporaryDirectory() as root:
            project, xdg = Path(root, "project"), Path(root, "xdg")
            project.mkdir()
            (project / f".{NAME}-config").write_text('{"git": {"signingKey": "ABCDEF0123456789"}}')
            self.assertIn(
                "signing-key ABCDEF0123456789", self.run_tool(cwd=project, xdg=str(xdg))
            )

    def test_a_legacy_name_moves_the_agent_home_and_the_project_files(self):
        with tempfile.TemporaryDirectory() as root:
            project, xdg = Path(root, "project"), Path(root, "xdg")
            legacy_home = xdg / "old-vm"
            (legacy_home / "gh").mkdir(parents=True)
            (legacy_home / "gh" / "hosts.yml").write_text("github.com: {}\n")
            (legacy_home / "old-vm-config").write_text('{"git": {"signingKey": "1111222233334444"}}')
            (legacy_home / "auxiliary-config").write_text("{}")
            project.mkdir()
            (project / ".old-vm-config").write_text('{"git": {"name": "P", "email": "p@q"}}')
            (project / ".gitignore").write_text("/.old-vm-config\nbuild/\n")

            output = self.run_tool("--legacy-name", "old-vm", cwd=project, xdg=str(xdg))

            home = xdg / NAME
            self.assertFalse(legacy_home.exists())
            self.assertEqual(sorted(path.name for path in home.iterdir()),
                             ["auxiliary-config", "gh", f"{NAME}-config"])
            self.assertFalse((project / ".old-vm-config").exists())
            self.assertEqual((project / ".gitignore").read_text(), f"/.{NAME}-config\nbuild/\n")
            self.assertIn("identity-name P", output)
            self.assertIn("signing-key 1111222233334444", output)
            self.assertIn("login gh", output)

    def test_a_legacy_name_leaves_both_alone_when_the_current_name_exists(self):
        with tempfile.TemporaryDirectory() as root:
            project, xdg = Path(root, "project"), Path(root, "xdg")
            project.mkdir()
            (xdg / "old-vm").mkdir(parents=True)
            (xdg / NAME).mkdir()
            self.run_tool("--legacy-name", "old-vm", cwd=project, xdg=str(xdg))
            self.assertTrue((xdg / "old-vm").is_dir())
            self.assertTrue((xdg / NAME).is_dir())


if __name__ == "__main__":
    unittest.main()
