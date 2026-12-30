"""Verify session launcher cleanup when the binary is replaced mid-run."""

import os
import runpy
import sys
import tempfile
from pathlib import Path

import pytest

SESSION = runpy.run_path(str(Path(__file__).resolve().parent / "session"))

STUB = f"""#!{sys.executable}
import os, signal, socket, sys, time
from pathlib import Path

runtime = Path(os.environ["XDG_RUNTIME_DIR"])
sock_path = runtime / "qtile-1"
lock_path = runtime / "qtile-1.lock"
lock_path.touch(mode=0o600)
prev = os.umask(0o177)
srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
srv.bind(str(sock_path))
os.umask(prev)
srv.listen(4)
stop = False


def on_term(_sig, _frame):
    global stop
    stop = True


signal.signal(signal.SIGTERM, on_term)
print("qtile-1", flush=True)
while not stop:
    time.sleep(0.02)
srv.close()
sock_path.unlink(missing_ok=True)
lock_path.unlink(missing_ok=True)
"""


def test_replacing_binary_still_terminates_and_cleans_socket():
    # Keep runtime path short so Unix socket path fits sun_path.
    with tempfile.TemporaryDirectory(prefix="qses-") as work:
        root = Path(work)
        runtime = root / "rt"
        runtime.mkdir(mode=0o700)
        binary = root / "qtile-rs"
        binary.write_text(STUB)
        binary.chmod(0o700)
        env = dict(os.environ, XDG_RUNTIME_DIR=str(runtime))
        proc = None
        sock = None
        with SESSION["server"](env, binary) as (name, path, process):
            assert name == "qtile-1"
            proc = process
            sock = path
            replacement = root / "qtile-rs.new"
            replacement.write_text(STUB)
            replacement.chmod(0o700)
            os.replace(replacement, binary)
        assert proc.poll() == 0
        assert not sock.exists()
        assert not sock.with_suffix(".lock").exists()


def test_mismatched_child_cmdline_is_rejected_without_killing(monkeypatch):
    with tempfile.TemporaryDirectory(prefix="qses-") as work:
        root = Path(work)
        runtime = root / "rt"
        runtime.mkdir(mode=0o700)
        binary = root / "qtile-rs"
        binary.write_text(STUB)
        binary.chmod(0o700)
        env = dict(os.environ, XDG_RUNTIME_DIR=str(runtime))
        real_read = Path.read_bytes
        leaked = None
        try:
            with pytest.raises(RuntimeError, match="unexpected child"):
                with SESSION["server"](env, binary) as (_name, _path, process):
                    leaked = process
                    target = Path(f"/proc/{process.pid}/cmdline")
                    monkeypatch.setattr(
                        Path,
                        "read_bytes",
                        lambda self: b"other\0process\0" if self == target else real_read(self),
                    )
            assert leaked is not None and leaked.poll() is None
        finally:
            if leaked is not None and leaked.poll() is None:
                leaked.terminate()
                leaked.wait(timeout=4)


def test_check_globals_enforces_required_versions_and_keyboard():
    sample = "\n".join(
        [
            f"interface: '{name}',   version:  {ver}, name:  {idx}"
            for idx, (name, ver) in enumerate(SESSION["REQUIRED_GLOBALS"].items(), 1)
        ]
        + ["\tcapabilities: keyboard"]
    )
    assert SESSION["check_globals"](sample) == SESSION["REQUIRED_GLOBALS"]
    with pytest.raises(RuntimeError, match="wl_seat version 4 < 5"):
        SESSION["check_globals"](sample.replace("version:  5", "version: 4"))
    with pytest.raises(RuntimeError, match="expected one wl_shm"):
        SESSION["check_globals"](sample.replace("'wl_shm'", "'wl_other'"))
    with pytest.raises(RuntimeError, match="expected one wl_shm"):
        SESSION["check_globals"](sample + "\ninterface: 'wl_shm', version: 2, name: 9")
    with pytest.raises(RuntimeError):
        SESSION["check_globals"](sample.replace("keyboard", "pointer"))
