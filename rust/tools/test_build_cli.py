"""Verify portable CLI builds do not require Wayland native libraries."""

import json
import runpy
import subprocess
from pathlib import Path

import build_cli

TOOLS = Path(__file__).resolve().parent


def test_build_cli_toggles_default_features(monkeypatch):
    seen = []

    def fake_output(cmd, **kwargs):
        seen.append(cmd)
        payload = {
            "reason": "compiler-artifact",
            "target": {"name": "qtile-rs"},
            "executable": "/tmp/qtile-rs",
        }
        return (json.dumps(payload) + "\n").encode()

    monkeypatch.setattr(subprocess, "check_output", fake_output)
    assert build_cli.build_cli() == Path("/tmp/qtile-rs")
    assert build_cli.build_cli(portable=True) == Path("/tmp/qtile-rs")
    assert "--no-default-features" not in seen[0]
    assert "--no-default-features" in seen[1]


def test_reference_ipc_uses_portable_cli_build(tmp_path, monkeypatch):
    calls = []

    def fake_build(*, portable=False):
        calls.append(portable)
        raise RuntimeError("stop after build")

    monkeypatch.setattr(build_cli, "build_cli", fake_build)
    reference = runpy.run_path(str(TOOLS / "reference"))
    try:
        reference["run_container"](["docker", "run"], "ipc", tmp_path)
    except RuntimeError as error:
        assert str(error) == "stop after build"
    assert calls == [True]


def test_portable_cli_builds_without_wayland_pkg_config(tmp_path, monkeypatch):
    empty = tmp_path / "empty-pkgconfig"
    empty.mkdir()
    monkeypatch.setenv("PKG_CONFIG_PATH", "")
    monkeypatch.setenv("PKG_CONFIG_LIBDIR", str(empty))
    graph = subprocess.check_output(
        [
            "cargo",
            "tree",
            "--locked",
            "-p",
            "qtile",
            "--no-default-features",
            "--prefix",
            "none",
            "--format",
            "{p}",
        ],
        cwd=TOOLS.parent,
        text=True,
        timeout=60,
    )
    for line in graph.splitlines():
        assert not line.startswith(("smithay ", "qtile-wayland ", "pixman", "xkbcommon")), line
    binary = build_cli.build_cli(portable=True)
    result = subprocess.run(
        [binary, "check", "--config", "fixtures/slice.toml"],
        cwd=TOOLS.parent,
        capture_output=True,
        text=True,
        timeout=15,
        check=False,
    )
    assert result.returncode == 0, result.stderr
