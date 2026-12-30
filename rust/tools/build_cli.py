"""Build the CLI and use Cargo's artifact path, including custom target directories."""

import json
import subprocess
from pathlib import Path


def build_cli(*, portable=False, features=()):
    command = [
        "cargo",
        "build",
        "--locked",
        "-p",
        "qtile",
        "--bin",
        "qtile-rs",
        "--message-format=json-render-diagnostics",
    ]
    if portable:
        command.append("--no-default-features")
    if features:
        command.extend(["--features", ",".join(features)])
    output = subprocess.check_output(
        command,
        cwd=Path(__file__).resolve().parent.parent,
        timeout=540,
    )
    for line in output.splitlines():
        event = json.loads(line)
        if (
            event.get("reason") == "compiler-artifact"
            and event["target"]["name"] == "qtile-rs"
            and event.get("executable")
        ):
            return Path(event["executable"])
    raise ValueError("Cargo did not report a qtile-rs executable")


if __name__ == "__main__":
    print(build_cli())
