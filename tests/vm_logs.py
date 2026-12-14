# SPDX-License-Identifier: MIT
import json
import os
import subprocess
from pathlib import Path


ROOT = Path(__file__).resolve().parent.parent


def resolve_vm_logs() -> Path:
    configured = os.environ.get("VM_LOGS")
    if configured:
        return Path(configured)
    result = subprocess.run(
        [
            "cargo",
            "build",
            "--manifest-path",
            str(ROOT / "crates" / "registry" / "Cargo.toml"),
            "--bin",
            "isolated-vm-logs",
            "--message-format=json",
        ],
        check=True,
        capture_output=True,
        text=True,
    )
    for line in result.stdout.splitlines():
        message = json.loads(line)
        if (
            message.get("reason") == "compiler-artifact"
            and message.get("target", {}).get("name") == "isolated-vm-logs"
            and message.get("executable")
        ):
            return Path(message["executable"])
    raise RuntimeError("cargo did not report isolated-vm-logs executable path")
