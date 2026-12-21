# SPDX-License-Identifier: MIT
import argparse
import json
import os
import re
import subprocess
import tempfile
from pathlib import Path

ENV_KEY_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*$")


def load_guest_env(path: Path) -> dict[str, str]:
    raw = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(raw, dict):
        raise ValueError(f"{path} must contain a JSON object")
    entries: dict[str, str] = {}
    for key, value in raw.items():
        if not isinstance(key, str) or not isinstance(value, str):
            raise ValueError(f"{path} entries must be string pairs")
        if not ENV_KEY_RE.match(key):
            raise ValueError(f"invalid environment variable name in {path}: {key!r}")
        entries[key] = value
    return entries


def load_host_env(bash: Path, env_bin: Path, host_env: Path) -> dict[str, str]:
    if not os.access(host_env, os.R_OK):
        return {}
    result = subprocess.run(
        [
            str(env_bin),
            "-i",
            str(bash),
            "-c",
            'set -e; unset PWD OLDPWD SHLVL; set -a; . "$1"; set +a; exec "$2" -u _ -u SHLVL -0',
            "_",
            str(host_env),
            str(env_bin),
        ],
        capture_output=True,
        check=True,
    )
    entries: dict[str, str] = {}
    for item in result.stdout.split(b"\0"):
        if not item:
            continue
        key_bytes, _, value_bytes = item.partition(b"=")
        key = key_bytes.decode("utf-8")
        if not ENV_KEY_RE.match(key):
            continue
        entries[key] = value_bytes.decode("utf-8", errors="surrogateescape")
    return entries


def format_systemd_env_line(key: str, value: str) -> bytes:
    escaped = value.replace("\\", "\\\\").replace('"', '\\"')
    return f'{key}="{escaped}"\n'.encode("utf-8", errors="surrogateescape")


def build_guest_env(
    bash: Path,
    env_bin: Path,
    guest_env_json: Path,
    host_env: Path,
    gnupg_home: Path,
    terminfo_dirs: str,
) -> dict[str, str]:
    merged = load_guest_env(guest_env_json)
    merged.update(load_host_env(bash, env_bin, host_env))
    if gnupg_home.is_dir():
        merged["GNUPGHOME"] = str(gnupg_home)
    merged["TERMINFO_DIRS"] = terminfo_dirs
    return merged


def write_systemd_env_file(output: Path, entries: dict[str, str]) -> None:
    output.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(dir=output.parent, prefix=f".{output.name}.")
    tmp_path = Path(tmp_name)
    try:
        with os.fdopen(fd, "wb") as handle:
            for key, value in sorted(entries.items()):
                handle.write(format_systemd_env_line(key, value))
        os.chmod(tmp_path, 0o600)
        os.replace(tmp_path, output)
    except BaseException:
        tmp_path.unlink(missing_ok=True)
        raise


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Write a systemd EnvironmentFile for guest services.")
    parser.add_argument("--bash", type=Path, required=True)
    parser.add_argument("--env-bin", type=Path, required=True)
    parser.add_argument("--guest-env-json", type=Path, required=True)
    parser.add_argument("--host-env", type=Path, required=True)
    parser.add_argument("--gnupg-home", type=Path, required=True)
    parser.add_argument("--terminfo-dirs", required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args(argv)

    entries = build_guest_env(
        bash=args.bash,
        env_bin=args.env_bin,
        guest_env_json=args.guest_env_json,
        host_env=args.host_env,
        gnupg_home=args.gnupg_home,
        terminfo_dirs=args.terminfo_dirs,
    )
    write_systemd_env_file(args.output, entries)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
