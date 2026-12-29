"""Keep one live reference manager available for the host's Rust CLI."""

import time
from pathlib import Path

import pytest


@pytest.fixture(autouse=True)
def private_socket(manager_nospawn):
    manager_nospawn.sockfile = "/out/ipc"


def pytest_runtest_call(item):
    if item.funcargs["manager"].c.status() != "OK":
        raise ValueError("reference manager not ready")
    Path("/out/ready").touch()
    deadline = time.monotonic() + 40
    while not Path("/out/done").exists():
        if time.monotonic() >= deadline:
            raise ValueError("host did not complete IPC checks")
        time.sleep(0.05)
