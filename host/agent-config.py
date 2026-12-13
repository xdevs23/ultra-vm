#!/usr/bin/env python3

import argparse
import json
import os
import re
import subprocess
import sys
import tempfile
from dataclasses import dataclass
from enum import Enum

AUXILIARY_CONFIG = "auxiliary-config"
LEGACY_IN_GIT_DIR = "isolated-identity"
LEGACY_IN_LAUNCH_DIR = ".isolated-identity"
GITIGNORE = ".gitignore"



class Outcome(Enum):
    ABSENT = "absent"
    UNREADABLE = "unreadable"
    MALFORMED = "malformed"
    INCOMPLETE = "incomplete"
    USABLE = "usable"


class MountMode(Enum):
    READ_WRITE = "rw"
    READ_ONLY = "ro"


class MalformedSetting(ValueError):
    pass


SIGNING_KEY = re.compile(r"(0x)?[0-9A-Fa-f]{8,40}")
DISPLAY_POLICIES = ("off", "ask", "on")


@dataclass(frozen=True)
class ConfigName:
    name: str

    @property
    def file(self):
        return f"{self.name}-config"

    @property
    def hidden_file(self):
        return f".{self.name}-config"


@dataclass(frozen=True)
class Mount:
    source: str
    path: str
    mode: MountMode

    def output_line(self):
        return f"mount {self.source}|{self.path}|{self.mode.value}"


@dataclass(frozen=True)
class PortMapping:
    host_port: int
    guest_address: str
    guest_port: int

    def output_line(self):
        return f"port-mapping {self.host_port}:{self.guest_address}:{self.guest_port}"


@dataclass(frozen=True)
class AddedHost:
    hostname: str
    address: str

    def output_line(self):
        return f"add-host {self.hostname}:{self.address}"


@dataclass(frozen=True)
class ResolvedConfig:
    git_name: str
    git_email: str
    identity_source: str
    mounts: list[Mount]
    port_mappings: list[PortMapping]
    add_hosts: list[AddedHost]
    signing_key: str | None
    display_policy: str | None = None


@dataclass(frozen=True)
class StoredLogin:
    marker: str
    guest_path: str


STORED_LOGINS = {
    "gh": StoredLogin(marker="hosts.yml", guest_path="/root/.config/gh"),
}


class Console:

    def __init__(self, label):
        self.label = label

    def say(self, message):
        print(f"[{self.label}] {message}", file=sys.stderr)


def read_document(path):
    try:
        with open(path, "r", encoding="utf-8") as handle:
            raw = handle.read()
    except FileNotFoundError:
        return (Outcome.ABSENT, {}, "")
    except OSError as error:
        return (Outcome.UNREADABLE, {}, str(error))

    try:
        parsed = json.loads(raw)
    except ValueError as error:
        return (Outcome.MALFORMED, {}, f"not valid JSON: {error}")
    if not isinstance(parsed, dict):
        return (Outcome.MALFORMED, {}, "the top level is not a JSON object")
    return (Outcome.USABLE, parsed, "")


def read_identity(document):
    if "git" not in document:
        return (Outcome.ABSENT, "", "", "")
    section = document["git"]
    if not isinstance(section, dict):
        return (Outcome.MALFORMED, "", "", 'the "git" key is not a JSON object')
    if "name" not in section and "email" not in section:
        return (Outcome.ABSENT, "", "", "")

    name = section.get("name", "")
    email = section.get("email", "")
    if not isinstance(name, str) or not isinstance(email, str):
        return (Outcome.MALFORMED, "", "", '"git.name" and "git.email" must be strings')

    name = name.strip()
    email = email.strip()
    if not name or not email:
        return (Outcome.INCOMPLETE, "", "", 'no usable "git.name" and "git.email"')
    return (Outcome.USABLE, name, email, "")


def read_signing_key(document):
    section = document.get("git", {})
    if not isinstance(section, dict) or "signingKey" not in section:
        return None
    key = section["signingKey"]
    if not isinstance(key, str) or not SIGNING_KEY.fullmatch(key.strip()):
        raise MalformedSetting('"git.signingKey" must be a key id or fingerprint in hex')
    return key.strip()


def read_display_policy(document, console, where):
    if "display" not in document:
        return None
    section = document["display"]
    if not isinstance(section, dict):
        console.say(f'ignoring the "display" key in {where}: it is not a JSON object.')
        return None
    if "policy" not in section:
        return None
    policy = section["policy"]
    if not isinstance(policy, str) or policy.strip() not in DISPLAY_POLICIES:
        allowed = ", ".join(f'"{value}"' for value in DISPLAY_POLICIES)
        console.say(f'ignoring "display.policy" in {where}: it must be one of {allowed}.')
        return None
    return policy.strip()


def read_mounts(document, console, where):
    section = document.get("voidport", {})
    if not isinstance(section, dict):
        console.say(f'ignoring the "voidport" key in {where}: it is not a JSON object.')
        return (False, [])
    if "mounts" not in section:
        return (False, [])

    entries = section["mounts"]
    if not isinstance(entries, list):
        console.say(f'ignoring "voidport.mounts" in {where}: it is not a JSON array.')
        return (False, [])

    mounts = []
    for index, entry in enumerate(entries):
        detail = mount_problem(entry)
        if detail:
            console.say(f'ignoring "voidport.mounts" entry {index} in {where}: {detail}.')
            continue
        mounts.append(
            Mount(entry["source"].strip(), entry.get("path", "").strip(), MountMode(entry["mode"]))
        )
    return (True, mounts)


def mount_problem(entry):
    if not isinstance(entry, dict):
        return "it is not a JSON object"
    source = entry.get("source", "")
    path = entry.get("path", "")
    mode = entry.get("mode", "")
    if not isinstance(source, str) or not source.strip():
        return '"source" must be a non-empty string'
    if not isinstance(path, str):
        return '"path" must be a string'
    if mode not in {mount_mode.value for mount_mode in MountMode}:
        return '"mode" must be ' + " or ".join(f'"{mount_mode.value}"' for mount_mode in MountMode)
    for field, value in (("source", source), ("path", path)):
        if "|" in value or "\n" in value:
            return f'"{field}" must not contain a newline or a vertical bar'
    return ""


def read_network(document, console, where):
    section = document.get("network", {})
    if not isinstance(section, dict):
        console.say(f'ignoring the "network" key in {where}: it is not a JSON object.')
        return (False, [], False, [])

    mappings_present = "portMappings" in section
    mappings = []
    if mappings_present:
        entries = section["portMappings"]
        if not isinstance(entries, list):
            console.say(f'ignoring "network.portMappings" in {where}: it is not a JSON array.')
            mappings_present = False
        else:
            for index, entry in enumerate(entries):
                detail = port_mapping_problem(entry)
                if detail:
                    console.say(
                        f'ignoring "network.portMappings" entry {index} in {where}: {detail}.'
                    )
                    continue
                mappings.append(
                    PortMapping(entry["hostPort"], entry["guestAddress"].strip(), entry["guestPort"])
                )

    hosts_present = "addHosts" in section
    hosts = []
    if hosts_present:
        entries = section["addHosts"]
        if not isinstance(entries, list):
            console.say(f'ignoring "network.addHosts" in {where}: it is not a JSON array.')
            hosts_present = False
        else:
            for index, entry in enumerate(entries):
                detail = add_host_problem(entry)
                if detail:
                    console.say(
                        f'ignoring "network.addHosts" entry {index} in {where}: {detail}.'
                    )
                    continue
                hosts.append(AddedHost(entry["hostname"].strip(), entry["address"].strip()))

    return (mappings_present, mappings, hosts_present, hosts)


def port_mapping_problem(entry):
    if not isinstance(entry, dict):
        return "it is not a JSON object"
    host_port = entry.get("hostPort")
    guest_address = entry.get("guestAddress", "")
    guest_port = entry.get("guestPort")
    if isinstance(host_port, bool) or not isinstance(host_port, int):
        return '"hostPort" must be an integer'
    if isinstance(guest_port, bool) or not isinstance(guest_port, int):
        return '"guestPort" must be an integer'
    if not 1 <= host_port <= 65535 or not 1 <= guest_port <= 65535:
        return '"hostPort" and "guestPort" must be between 1 and 65535'
    if not isinstance(guest_address, str) or not guest_address.strip():
        return '"guestAddress" must be a non-empty string'
    if any(character not in "0123456789." for character in guest_address.strip()):
        return '"guestAddress" must be a bare IPv4 address'
    return ""


def add_host_problem(entry):
    if not isinstance(entry, dict):
        return "it is not a JSON object"
    hostname = entry.get("hostname", "")
    address = entry.get("address", "")
    if not isinstance(hostname, str) or not hostname.strip():
        return '"hostname" must be a non-empty string'
    if not isinstance(address, str) or not address.strip():
        return '"address" must be a non-empty string'
    allowed = set("abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789.-_:")
    if any(character not in allowed for character in hostname.strip() + address.strip()):
        return '"hostname" and "address" contain unsupported characters'
    if ":" in hostname:
        return '"hostname" must not contain a colon'
    return ""


def load_legacy(path):
    try:
        with open(path, "r", encoding="utf-8") as handle:
            raw = handle.read()
    except OSError as error:
        return ("", "", str(error))

    name = ""
    email = ""
    for line in raw.splitlines():
        stripped = line.strip()
        if not stripped or stripped.startswith("#") or "=" not in stripped:
            continue
        key, _, value = stripped.partition("=")
        key = key.strip()
        value = value.strip()
        if key == "name" and not name:
            name = value
        elif key == "email" and not email:
            email = value
    if not name or not email:
        return ("", "", "it carries no usable name= and email=")
    return (name, email, "")


def replace_atomically(path, text, mode):
    directory = os.path.dirname(path) or "."
    handle, temporary = tempfile.mkstemp(dir=directory, prefix=".agent-config-")
    try:
        with os.fdopen(handle, "w", encoding="utf-8") as stream:
            stream.write(text)
        os.chmod(temporary, mode)
        os.replace(temporary, path)
    except OSError:
        try:
            os.unlink(temporary)
        except OSError:
            pass
        raise


def config_text(name, email):
    return json.dumps({"git": {"name": name, "email": email}}, indent=2) + "\n"


def rename_in_gitignore(directory, old_entry, new_entry, console):
    path = os.path.join(directory, GITIGNORE)
    try:
        with open(path, "r", encoding="utf-8") as handle:
            lines = handle.read().splitlines(keepends=True)
    except OSError:
        return

    changed = False
    for index, line in enumerate(lines):
        entry = line.strip()
        prefix = ""
        if entry.startswith("!"):
            prefix, entry = "!", entry[1:]
        if entry.startswith("/"):
            prefix, entry = prefix + "/", entry[1:]
        if entry != old_entry:
            continue
        ending = line[len(line.rstrip("\r\n")) :]
        lines[index] = prefix + new_entry + ending
        changed = True
    if not changed:
        return

    try:
        mode = os.stat(path).st_mode & 0o7777
        replace_atomically(path, "".join(lines), mode)
    except OSError as error:
        console.say(f"cannot update {path}: {error}. Update the entry by hand.")
        return
    console.say(f"{path} now ignores {new_entry} instead of {old_entry}.")


def migrate(legacy_path, config_path, console, on_migrated=lambda: None):
    if not os.path.exists(legacy_path):
        return
    if os.path.exists(config_path):
        console.say(
            f"{legacy_path} and {config_path} both exist; {config_path} is the one "
            "in effect and the older file was left alone."
        )
        return

    name, email, detail = load_legacy(legacy_path)
    if not name or not email:
        console.say(f"cannot migrate {legacy_path}: {detail}. It was left alone.")
        return

    try:
        mode = os.stat(legacy_path).st_mode & 0o7777
        replace_atomically(config_path, config_text(name, email), mode)
    except OSError as error:
        console.say(f"cannot write {config_path}: {error}. {legacy_path} was left alone.")
        return

    outcome, document, detail = read_document(config_path)
    if outcome == Outcome.USABLE:
        outcome, _, _, detail = read_identity(document)
    if outcome != Outcome.USABLE:
        console.say(
            f"{config_path} did not read back as a usable config "
            f"({detail or outcome.value}), so {legacy_path} was left alone."
        )
        try:
            os.unlink(config_path)
        except OSError:
            pass
        return

    try:
        os.unlink(legacy_path)
    except OSError as error:
        console.say(
            f"wrote {config_path}, but cannot remove {legacy_path}: {error}. "
            "Remove it by hand."
        )
        return

    console.say(f"migrated {legacy_path} to {config_path} and removed the old file.")
    on_migrated()


def move_config(old_path, new_path, console):
    if not os.path.lexists(old_path):
        return False
    if os.path.lexists(new_path):
        console.say(
            f"{old_path} and {new_path} both exist; {new_path} is the one "
            "in effect and the older one was left alone."
        )
        return False
    try:
        os.rename(old_path, new_path)
    except OSError as error:
        console.say(f"cannot move {old_path} to {new_path}: {error}. Move it by hand.")
        return False
    console.say(f"moved {old_path} to {new_path}.")
    return True


def migrate_agent_home(config, legacy_names, console):
    root = config_root()
    if not root:
        return
    home = os.path.join(root, config.name)
    for legacy in legacy_names:
        move_config(os.path.join(root, legacy.name), home, console)
        move_config(os.path.join(home, legacy.file), os.path.join(home, config.file), console)


def migrate_project(config, legacy_names, console):
    launch_dir = os.getcwd()
    repository = git_dir()
    for legacy in legacy_names:
        if repository is not None:
            move_config(
                os.path.join(repository, legacy.file),
                os.path.join(repository, config.file),
                console,
            )
        if move_config(
            os.path.join(launch_dir, legacy.hidden_file),
            os.path.join(launch_dir, config.hidden_file),
            console,
        ):
            rename_in_gitignore(launch_dir, legacy.hidden_file, config.hidden_file, console)


def git_dir():
    try:
        finished = subprocess.run(
            ["git", "rev-parse", "--git-dir"],
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            check=False,
        )
    except OSError:
        return None
    if finished.returncode != 0:
        return None
    path = finished.stdout.decode("utf-8", "replace").strip()
    return os.path.abspath(path) if path else None


def git_config(key):
    try:
        finished = subprocess.run(
            ["git", "config", key],
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            check=False,
        )
    except OSError:
        return ""
    if finished.returncode != 0:
        return ""
    return finished.stdout.decode("utf-8", "replace").strip()


def config_paths(config):
    paths = []
    repository = git_dir()
    if repository is not None:
        paths.append(os.path.join(repository, config.file))
    paths.append(os.path.join(os.getcwd(), config.hidden_file))
    home = agent_home(config)
    if home:
        paths.append(os.path.join(home, config.file))
    return paths


def config_root():
    xdg_home = os.environ.get("XDG_CONFIG_HOME", "")
    if not xdg_home:
        home = os.environ.get("HOME", "")
        if home:
            xdg_home = os.path.join(home, ".config")
    return os.path.abspath(xdg_home) if xdg_home else ""


def agent_home(config):
    root = config_root()
    return os.path.join(root, config.name) if root else ""


def login_dir(config, name):
    home = agent_home(config)
    return os.path.join(home, name) if home else ""


def stored_logins(config):
    logins = {}
    for name, login in STORED_LOGINS.items():
        directory = login_dir(config, name)
        if directory and os.path.isfile(os.path.join(directory, login.marker)):
            logins[name] = Mount(directory, login.guest_path, MountMode.READ_ONLY)
    return logins


def migrate_identity(config, console):
    launch_dir = os.getcwd()
    repository = git_dir()
    if repository is not None:
        migrate(
            os.path.join(repository, LEGACY_IN_GIT_DIR),
            os.path.join(repository, config.file),
            console,
        )
    migrate(
        os.path.join(launch_dir, LEGACY_IN_LAUNCH_DIR),
        os.path.join(launch_dir, config.hidden_file),
        console,
        on_migrated=lambda: rename_in_gitignore(
            launch_dir, LEGACY_IN_LAUNCH_DIR, config.hidden_file, console
        ),
    )


def resolve(console, paths, base_mounts=()):
    unusable = ""
    identity = ()
    mount_groups = []
    mount_destinations = set()

    def add_mount_layer(entries):
        group = []
        for mount in entries:
            destination = os.path.normpath(mount.path or os.path.realpath(mount.source))
            if destination not in mount_destinations:
                mount_destinations.add(destination)
                group.append((destination, mount))
        mount_groups.append(sorted(group, key=lambda item: item[0].count("/")))

    port_mappings = []
    found_port_mappings = False
    add_hosts = []
    found_add_hosts = False
    signing_key = None
    display_policy = None
    for path in paths:
        outcome, document, detail = read_document(path)
        if outcome == Outcome.ABSENT:
            continue
        if outcome != Outcome.USABLE:
            console.say(f"ignoring {path}: {detail or outcome.value}.")
            if not unusable:
                unusable = f"{path} is present but {detail or outcome.value}"
            continue

        _, entries = read_mounts(document, console, path)
        add_mount_layer(entries)

        if not found_port_mappings or not found_add_hosts:
            mappings_present, mappings, hosts_present, hosts = read_network(
                document, console, path
            )
            if not found_port_mappings and mappings_present:
                found_port_mappings = True
                port_mappings = mappings
            if not found_add_hosts and hosts_present:
                found_add_hosts = True
                add_hosts = hosts

        if signing_key is None:
            try:
                signing_key = read_signing_key(document)
            except MalformedSetting as error:
                console.say(f"ignoring the signing key in {path}: {error}.")

        if display_policy is None:
            display_policy = read_display_policy(document, console, path)

        if identity:
            continue
        outcome, name, email, detail = read_identity(document)
        if outcome == Outcome.USABLE:
            identity = (name, email, path)
        elif outcome != Outcome.ABSENT:
            console.say(f"ignoring the identity in {path}: {detail or outcome.value}.")
            if not unusable:
                unusable = f"{path} is present but {detail or outcome.value}"

    add_mount_layer(base_mounts)
    mounts = [mount for group in reversed(mount_groups) for _, mount in group]
    if not identity:
        source = f"git config ({unusable})" if unusable else "git config"
        identity = (git_config("user.name"), git_config("user.email"), source)
    return ResolvedConfig(
        *identity, mounts, port_mappings, add_hosts, signing_key, display_policy
    )


SSH_KEY_TYPE = re.compile(r"[a-z0-9@.-]+")
SSH_KEY_DATA = re.compile(r"[A-Za-z0-9+/]+={0,3}")


def auxiliary_entry(document, name, console, where):
    entry = document.get("auxiliaries", {})
    entry = entry.get(name, {}) if isinstance(entry, dict) else {}
    if not isinstance(entry, dict):
        console.say(f'ignoring "auxiliaries.{name}" in {where}: it is not a JSON object.')
        return {}
    return entry


def read_auxiliary_keys(entry, name, console, where):
    listed = entry.get("authorizedKeys", [])
    if not isinstance(listed, list):
        console.say(f'ignoring "auxiliaries.{name}.authorizedKeys" in {where}: it is not a list.')
        return []
    keys = []
    for index, remembered in enumerate(listed):
        key = remembered.get("key") if isinstance(remembered, dict) else None
        fields = key.split() if isinstance(key, str) else []
        if (
            len(fields) < 2
            or not SSH_KEY_TYPE.fullmatch(fields[0])
            or not SSH_KEY_DATA.fullmatch(fields[1])
        ):
            console.say(
                f'ignoring "auxiliaries.{name}.authorizedKeys" entry {index} in {where}:'
                " it has no ssh public key."
            )
            continue
        keys.append(f"{fields[0]} {fields[1]}")
    return keys


def read_auxiliary_ports(entry, name, console, where):
    ports = []
    for key, tag in (("port", "port"), ("filePort", "file-port")):
        if key not in entry:
            continue
        value = entry[key]
        if isinstance(value, bool) or not isinstance(value, int) or not 1 <= value <= 65535:
            console.say(f'ignoring "auxiliaries.{name}.{key}" in {where}: it is not a port number.')
            continue
        ports.append((tag, value))
    return ports


def print_auxiliary(config, console, name):
    home = agent_home(config)
    if not home:
        console.say("neither XDG_CONFIG_HOME nor HOME is set.")
        return 1
    path = os.path.join(home, AUXILIARY_CONFIG)
    outcome, document, detail = read_document(path)
    if outcome == Outcome.USABLE:
        for mount in read_mounts(document, console, path)[1]:
            print(mount.output_line())
        entry = auxiliary_entry(document, name, console, path)
        for tag, port in read_auxiliary_ports(entry, name, console, path):
            print(f"{tag} {port}")
        for key in read_auxiliary_keys(entry, name, console, path):
            print(f"authorized-key {key}")
    elif outcome != Outcome.ABSENT:
        console.say(f"ignoring {path}: {detail or outcome.value}.")
    print(f"config-path {path}")
    return 0


def main(argv):
    parser = argparse.ArgumentParser(description="Read the layered config a sandboxed VM session runs under.")
    parser.add_argument(
        "--label",
        required=True,
        help="name of the calling wrapper, used to prefix messages",
    )
    parser.add_argument(
        "--name",
        required=True,
        type=ConfigName,
        help="name of the config: its directory under the XDG config home and its file names",
    )
    parser.add_argument(
        "--legacy-name",
        action="append",
        default=[],
        type=ConfigName,
        help="earlier name of the config, moved to the current name; may be repeated",
    )
    parser.add_argument(
        "--login-dir",
        choices=sorted(STORED_LOGINS),
        help="print the directory a tool's stored login belongs in, and nothing else",
    )
    parser.add_argument(
        "--auxiliary",
        metavar="NAME",
        help="read only the auxiliary config, for the auxiliary VM of this name",
    )
    arguments = parser.parse_args(argv)
    console = Console(arguments.label)
    config = arguments.name

    try:
        migrate_agent_home(config, arguments.legacy_name, console)
    except Exception as error:
        console.say(f"could not move the agent config to its current name: {error}")
        return 1

    if arguments.auxiliary:
        return print_auxiliary(config, console, arguments.auxiliary)

    if arguments.login_dir:
        directory = login_dir(config, arguments.login_dir)
        if not directory:
            console.say("neither XDG_CONFIG_HOME nor HOME is set.")
            return 1
        print(directory)
        return 0

    try:
        migrate_project(config, arguments.legacy_name, console)
        migrate_identity(config, console)
        paths = config_paths(config)
        logins = stored_logins(config)
        resolved = resolve(console, paths, logins.values())
    except Exception as error:
        console.say(f"could not read the agent config: {error}")
        return 1

    print(f"identity-name {resolved.git_name}")
    print(f"identity-email {resolved.git_email}")
    print(f"identity-source {resolved.identity_source}")
    if resolved.signing_key is not None:
        print(f"signing-key {resolved.signing_key}")
    if resolved.display_policy is not None:
        print(f"display-policy {resolved.display_policy}")
    for entry in [*resolved.mounts, *resolved.port_mappings, *resolved.add_hosts]:
        print(entry.output_line())
    for tool, mount in logins.items():
        if mount in resolved.mounts:
            print(f"login {tool}")
    for path in paths:
        print(f"config-path {path}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
