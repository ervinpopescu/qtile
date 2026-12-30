"""Verify session launcher cleanup when the binary is replaced mid-run."""

import os
import runpy
import signal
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
    with pytest.raises(RuntimeError, match="xdg_wm_base version 1 < 2"):
        SESSION["check_globals"](
            sample.replace("'xdg_wm_base',   version:  2", "'xdg_wm_base',   version:  1")
        )
    with pytest.raises(RuntimeError):
        SESSION["check_globals"](sample.replace("keyboard", "pointer"))


GOOD_TRACE = "\n".join(
    [
        "[1.0]  -> xdg_wm_base#5.get_xdg_surface(new id xdg_surface#8, wl_surface#7)",
        "[1.1]  -> xdg_surface#8.get_toplevel(new id xdg_toplevel#9)",
        '[1.2]  -> xdg_toplevel#9.set_title("one")',
        "[1.3]  -> wl_surface#7.commit()",
        "[1.4] xdg_surface#8.configure(3)",
        "[1.5]  -> xdg_surface#8.ack_configure(3)",
        "[1.6]  -> wl_surface#7.attach(wl_buffer#11, 0, 0)",
        "[1.7]  -> wl_surface#7.commit()",
        "[1.8] xdg_toplevel#9.configure(800, 600, array[4])",
        "[1.9] wl_keyboard#4.enter(4, wl_surface#7, array[0])",
    ]
)


def test_parse_client_trace_and_lifecycle():
    good = GOOD_TRACE
    trace = SESSION["parse_client_trace"](good)
    assert trace == {
        "toplevels": 1,
        "title": "one",
        "initial_commit": True,
        "acked": 3,
        "committed": True,
        "placed": True,
        "enters": 1,
        "errors": [],
    }
    # Subsurface buffer commit or mismatched ack must not count as a mapped toplevel.
    sub = good.replace("wl_surface#7.attach", "wl_surface#12.attach")
    assert not SESSION["parse_client_trace"](sub)["committed"]
    bad_ack = good.replace("ack_configure(3)", "ack_configure(99)")
    assert SESSION["parse_client_trace"](bad_ack)["acked"] is None
    assert not SESSION["parse_client_trace"](bad_ack)["committed"]
    # Null attach does not count as a committed buffer.
    null_buf = good.replace("wl_buffer#11", "nil")
    assert not SESSION["parse_client_trace"](null_buf)["committed"]
    # Early buffer commit before ack is flagged and does not carry into a later commit.
    early = good.replace(
        "[1.5]  -> xdg_surface#8.ack_configure(3)\n"
        "[1.6]  -> wl_surface#7.attach(wl_buffer#11, 0, 0)",
        "[1.5]  -> wl_surface#7.attach(wl_buffer#11, 0, 0)\n"
        "[1.55]  -> wl_surface#7.commit()\n"
        "[1.6]  -> xdg_surface#8.ack_configure(3)",
    )
    early_trace = SESSION["parse_client_trace"](early)
    assert early_trace["errors"] and not early_trace["committed"]
    # Also accept older libwayland '@' separator.
    assert SESSION["parse_client_trace"](good.replace("#", "@"))["committed"]
    # Lifecycle parser ignores protocol lines and partial lines, and preserves duplicates.
    log = "[1.0][rs] <- xdg_surface@8.ack_configure, (3)\nqtile: map 1\nqtile: remove 1\n"
    assert SESSION["parse_lifecycle"](log) == [("map", 1), ("remove", 1)]
    assert SESSION["parse_lifecycle"](log + "qtile: map 2") == [("map", 1), ("remove", 1)]
    assert SESSION["parse_lifecycle"](log + "qtile: map 2\n") == [
        ("map", 1),
        ("remove", 1),
        ("map", 2),
    ]


def test_server_and_map_check_report_stderr_and_resolve_foot(monkeypatch):
    with tempfile.TemporaryDirectory(prefix="qses-") as work:
        root = Path(work)
        rt, rt2 = root / "rt", root / "rt2"
        rt.mkdir(mode=0o700)
        rt2.mkdir(mode=0o700)
        msg = "qtile: frame 1 0xff0f1217 0xff0f1217\\nsrv-tail"
        emit = f'print("{msg}", file=sys.stderr, flush=True)\nprint("qtile-1"'
        scripts = {
            "bad": f"#!{sys.executable}\nimport sys\nsys.stderr.write('srv-boom\\n')\n",
            "srv": STUB.replace('print("qtile-1"', emit),
            "foot": f"#!{sys.executable}\nimport time\ntime.sleep(2)\n",
        }
        for name, body in scripts.items():
            (root / name).write_text(body)
            (root / name).chmod(0o700)
        env = dict(os.environ, XDG_RUNTIME_DIR=str(rt))
        with tempfile.TemporaryFile("a+b") as srv_log:
            with pytest.raises(RuntimeError, match=r"(?s)invalid readiness message.*srv-boom"):
                with SESSION["server"](env, root / "bad", stderr=srv_log):
                    pass
        monkeypatch.setenv("PATH", "")
        with pytest.raises(RuntimeError, match="foot not found on PATH"):
            SESSION["map_check"](rt, root / "bad")
        (root / "rt3").mkdir(mode=0o700)
        with pytest.raises(RuntimeError, match="foot not found on PATH"):
            SESSION["pixels_check"](root / "rt3", root / "bad")
        # Shebang-wrapped foot on PATH must stop cleanly and timeout must include srv_log.
        monkeypatch.setenv("PATH", str(root))
        ticks = iter([0.0, 20.0])
        monkeypatch.setattr(SESSION["time"], "monotonic", lambda: next(ticks, 20.0))
        with pytest.raises(RuntimeError, match=r"(?s)timed out waiting for foot map.*srv-tail"):
            SESSION["map_check"](rt2, root / "srv")
        (root / "rt4").mkdir(mode=0o700)
        ticks = iter([0.0, 20.0])
        with pytest.raises(RuntimeError, match=r"(?s)timed out waiting for .*srv-tail"):
            SESSION["pixels_check"](root / "rt4", root / "srv")


def test_map_check_checks_foot_liveness_and_exit_status(monkeypatch):
    with tempfile.TemporaryDirectory(prefix="qses-") as work:
        root = Path(work)
        emit = 'print("qtile: map 1\\nqtile: remove 1", file=sys.stderr, flush=True)\n'
        srv, foot = root / "srv", root / "foot"
        srv.write_text(STUB.replace('print("qtile-1"', emit + 'print("qtile-1"'))
        srv.chmod(0o700)
        monkeypatch.setenv("PATH", str(root))
        monkeypatch.setitem(SESSION["map_check"].__globals__, "inspect", lambda *_: "")
        real_popen = SESSION["subprocess"].Popen
        wait = "while not os.path.exists(sys.argv[-1]): time.sleep(0.01)\n"
        head = f"#!{sys.executable}\nimport os, sys, time\n"
        head += f"print({GOOD_TRACE!r}, file=sys.stderr, flush=True)\n"
        usr1 = f"{wait}os.kill(os.getpid(), {int(signal.SIGUSR1)})"
        cases = [
            ("early1", "sys.exit(1)", True, r"foot exited 1 before shutdown"),
            ("early0", "sys.exit(0)", True, r"foot exited 0 before shutdown"),
            ("exit1", wait + "sys.exit(1)", False, r"unexpectedly: 1\b"),
            ("exit230", wait + "sys.exit(230)", False, r"unexpectedly: 230\b"),
            ("usr1", usr1, False, rf"unexpectedly: {-signal.SIGUSR1}\b"),
            ("ok", wait + "sys.exit(0)", False, None),
        ]

        def wait_popen(cmd, *args, **kwargs):
            proc = real_popen(cmd, *args, **kwargs)
            if cmd[0] == str(foot):
                proc.wait(timeout=4)
            return proc

        for name, tail, early, err in cases:
            (rt := root / name).mkdir(mode=0o700)
            foot.write_text(head + tail + "\n")
            foot.chmod(0o700)
            popen = wait_popen if early else real_popen
            monkeypatch.setattr(SESSION["subprocess"], "Popen", popen)
            if err is None:
                SESSION["map_check"](rt, srv)
            else:
                with pytest.raises(RuntimeError, match=err):
                    SESSION["map_check"](rt, srv)


def test_parse_frames_and_check_pixel_frames():
    bg, red, green = 0xFF0F1217, 0xFFFF0000, 0xFF00FF00
    log = (
        "qtile: frame 1 0xff0f1217 0xff0f1217\n"
        "[1.0][rs] <- wl_surface@7.commit\n"
        "qtile: map 1\n"
        "qtile: frame 2 0xff242424 0xff242424\n"
        "qtile: frame 3 0xffff0000 0xffff0000\n"
        "qtile: frame 5 0xff00ff00 0xff00ff00\n"
        "qtile: frame 6 0xff0f1217 0xff0f1217\n"
        "qtile: frame 7 0xff112233 0xff112233"
    )
    frames = SESSION["parse_frames"](log)
    assert frames == [
        (1, bg, bg),
        (2, 0xFF242424, 0xFF242424),
        (3, red, red),
        (5, green, green),
        (6, bg, bg),
    ]
    assert SESSION["check_pixel_frames"](frames, red, green) == (bg, bg)
    for bad, pattern in [
        ([], "no frame samples"),
        ([(1, bg, red)], "non-uniform"),
        ([(1, bg, bg), (1, red, red)], "non-increasing"),
        ([(1, bg, bg), (2, bg, bg)], "duplicate"),
        ([(1, bg, bg), (2, green, green), (3, red, red), (4, bg, bg)], "missing second color"),
        ([(1, bg, bg), (2, red, bg), (3, green, green), (4, bg, bg)], "missing first color"),
        ([(1, bg, bg), (2, red, red), (3, green, green)], "not restored"),
    ]:
        with pytest.raises(RuntimeError, match=pattern):
            SESSION["check_pixel_frames"](bad, red, green)
    with pytest.raises(RuntimeError, match="distinct colors"):
        SESSION["check_pixel_frames"](frames, red, red)
