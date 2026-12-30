"""Verify session launcher cleanup when the binary is replaced mid-run."""

import json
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
        "configures": [(800, 600)],
        "committed_sizes": [],
        "framed_sizes": [],
        "output_modes": [],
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


def test_parse_resize_trace_presents_and_tree_pids():
    log = "\n".join(
        [
            "[1.0] wl_output#3.mode(3, 800, 600, 60000)",
            "[1.1] wl_output#3.done()",
            "[1.2]  -> xdg_wm_base#5.get_xdg_surface(new id xdg_surface#8, wl_surface#7)",
            "[1.3]  -> xdg_surface#8.get_toplevel(new id xdg_toplevel#9)",
            "[1.35]  -> wl_surface#7.commit()",
            "[1.4] xdg_toplevel#9.configure(0, 0, array[0])",
            "[1.5] xdg_surface#8.configure(1)",
            "[1.6]  -> xdg_surface#8.ack_configure(1)",
            "[1.7]  -> wl_surface#7.attach(wl_buffer#11, 0, 0)",
            "[1.8]  -> wl_surface#7.frame(new id wl_callback#12)",
            "[1.9]  -> wl_surface#7.commit()",
            "[2.0] wl_callback#12.done(16)",
            # Reused callback ID for wl_display.sync must not count as a frame callback.
            "[2.1]  -> wl_display#1.sync(new id wl_callback#12)",
            "[2.2] wl_callback#12.done(2)",
            "[2.3] wl_output#3.mode(3, 1024, 768, 60000)",
            "[2.4] xdg_toplevel#9.configure(1024, 768, array[4])",
            "[2.5] xdg_surface#8.configure(2)",
            # Unacked configure is not committed yet; non-current mode is ignored.
            "[2.6]  -> wl_surface#7.attach(wl_buffer#13, 0, 0)",
            "[2.7]  -> wl_surface#7.commit()",
            "[2.8] wl_output#3.done()",
            "[2.9] wl_output#3.mode(0, 640, 480, 60000)",
            "[3.0] wl_output#3.done()",
            "[3.1] wl_output#3.mode(3, 1280, 720, 60000)",
            "[3.2]  -> xdg_surface#8.ack_configure(2)",
            # Bufferless commit after ack keeps the last buffer-committed size.
            "[3.21]  -> wl_surface#7.frame(new id wl_callback#16)",
            "[3.22]  -> wl_surface#7.commit()",
            "[3.23] wl_callback#16.done(24)",
            "[3.3]  -> wl_surface#7.attach(wl_buffer#14, 0, 0)",
            "[3.4]  -> wl_surface#7.frame(new id wl_callback#15)",
            "[3.5]  -> wl_surface#7.commit()",
            "[3.6] wl_callback#15.done(32)",
        ]
    )
    trace = SESSION["parse_client_trace"](log)
    assert trace["configures"] == [(0, 0), (1024, 768)]
    assert trace["committed_sizes"] == [(0, 0), (0, 0), (1024, 768)]
    assert trace["framed_sizes"] == [(0, 0), (0, 0), (1024, 768)]
    assert trace["output_modes"] == [(800, 600), (1024, 768)]
    assert trace["errors"] == []
    err_log = log + '\n[3.7] wl_display#1.error(xdg_surface#8, 1, "bad")'
    assert len(SESSION["parse_client_trace"](err_log)["errors"]) == 1

    srv = (
        "qtile: present 1 800x600\nqtile: map 1\nqtile: present 2 1024x768\nqtile: present 3 1x1"
    )
    assert SESSION["parse_presents"](srv) == [(1, 800, 600), (2, 1024, 768)]

    tree = {
        "nodes": [{"pid": 10, "nodes": [], "floating_nodes": [{"pid": 20}]}],
        "floating_nodes": [{"pid": None}],
    }
    assert SESSION["tree_pids"](tree) == {10, 20}


def test_wait_nested_reports_server_stderr(monkeypatch):
    class FakeProc:
        def __init__(self, rc=None):
            self.returncode = rc

        def poll(self):
            return self.returncode

    with tempfile.TemporaryFile("a+b") as srv_log, tempfile.TemporaryFile("a+b") as cli_log:
        srv_log.write(b"nested-boom\n")
        srv_log.flush()
        cli_log.write(b"foot-line\n")
        cli_log.flush()
        with pytest.raises(RuntimeError, match=r"(?s)foot exited 1.*foot-line.*nested-boom"):
            SESSION["wait_nested"](
                srv_log, cli_log, FakeProc(1), FakeProc(), 5, "map", lambda *_: (800, 600)
            )
        with pytest.raises(RuntimeError, match=r"(?s)timed out.*foot-line.*nested-boom"):
            SESSION["wait_nested"](
                srv_log, cli_log, FakeProc(), FakeProc(), 0, "map", lambda *_: None
            )
        for rc, ok in [
            (0, True),
            (230, True),
            (-signal.SIGTERM, True),
            (1, False),
            (-signal.SIGUSR1, False),
        ]:
            monkeypatch.setattr(
                SESSION["subprocess"], "Popen", lambda *_, rc=rc, **__: FakeProc(rc)
            )
            ctx = SESSION["launch_foot"](["foot"], {}, "qtile-1", cli_log, srv_log, stop=None)
            if ok:
                with ctx:
                    pass
            else:
                with pytest.raises(RuntimeError, match=rf"unexpectedly: {rc}\b"), ctx:
                    pass


def test_check_ipc_windows():
    good = {
        "id": 1,
        "name": "one",
        "group": "a",
        "x": 0,
        "y": 0,
        "width": 800,
        "height": 600,
        "visible": True,
    }
    assert SESSION["check_ipc_windows"](json.dumps([good]), "one") == good
    for raw, pattern in [
        ("{", "invalid windows JSON"),
        ("[]", "expected one window"),
        (json.dumps([good, good]), "expected one window"),
        (json.dumps(["one"]), "expected window object"),
        (json.dumps([{**good, "name": "two"}]), "unexpected window name"),
        (json.dumps([{**good, "width": True}]), "bad width"),
        (json.dumps([{**good, "id": 0}]), "non-positive window"),
        (json.dumps([{**good, "height": 0}]), "non-positive window"),
        (json.dumps([{**good, "group": ""}]), "bad group"),
        (json.dumps([{**good, "visible": False}]), "expected visible window"),
    ]:
        with pytest.raises(RuntimeError, match=pattern):
            SESSION["check_ipc_windows"](raw, "one")


def test_qticc_helpers_and_nested_child_env(monkeypatch):
    assert SESSION["qticc_supports_json"]("  -j, --json  Output JSON\n")
    assert not SESSION["qticc_supports_json"]("  -f, --function <FUNCTION>\n  -i, --info\n")
    assert not SESSION["qticc_supports_json"]("  --json-lines\n")
    assert SESSION["check_json_status"]('"OK"\n') == "OK"
    for raw, pattern in [
        ("OK\n", "invalid status JSON"),
        ("", "invalid status JSON"),
        ('"NO"\n', "unexpected status JSON"),
        ('["OK"]\n', "unexpected status JSON"),
    ]:
        with pytest.raises(RuntimeError, match=pattern):
            SESSION["check_json_status"](raw)

    for key in ("DISPLAY", "WAYLAND_SOCKET", "SWAYSOCK", "I3SOCK", "WAYLAND_DEBUG"):
        monkeypatch.setenv(key, "parent-value")
    env = SESSION["nested_child_env"]({"XDG_RUNTIME_DIR": "/rt"}, Path("/cache"), "qtile-2")
    assert env["XDG_RUNTIME_DIR"] == "/rt"
    assert env["XDG_CACHE_HOME"] == "/cache"
    assert env["WAYLAND_DISPLAY"] == "qtile-2"
    for key in ("DISPLAY", "WAYLAND_SOCKET", "SWAYSOCK", "I3SOCK", "WAYLAND_DEBUG"):
        assert key not in env


def test_check_route_frames_and_state():
    bg, red, green = 0xFF0F1217, 0xFFFF0000, 0xFF00FF00
    frames = [
        (1, bg, bg),
        (2, red, red),
        (3, green, green),
        (4, red, green),
        (5, red, bg),
        (6, red, red),
        (7, green, bg),
        (8, green, green),
        (9, bg, bg),
    ]
    assert SESSION["check_route_frames"](frames, red, green) == (bg, bg)
    for bad, pattern in [
        ([f for f in frames if f[0] != 4], "missing columns split frame"),
        ([f for f in frames if f[0] != 6], "missing togroup frame"),
        ([f for f in frames if f[0] != 8], "missing toscreen frame"),
        (frames[:-1], "not restored"),
    ]:
        with pytest.raises(RuntimeError, match=pattern):
            SESSION["check_route_frames"](bad, red, green)
    with pytest.raises(RuntimeError, match="distinct colors"):
        SESSION["check_route_frames"](frames, red, red)

    win_spec = SESSION["win_spec"]
    expected = [
        win_spec(1, "one", "a", 0, 800, 600, True),
        win_spec(2, "two", "b", 400, 396, 596, False),
    ]
    groups = {
        "a": {"name": "a", "layout": "columns", "windows": ["one"], "screen": 0},
        "b": {"name": "b", "layout": "max", "windows": ["two"], "screen": None},
    }
    layouts = {"a": "columns", "b": "max"}
    check = SESSION["check_route_state"]
    check(
        json.dumps(groups),
        json.dumps(expected),
        json.dumps(expected[0]),
        active="a",
        layouts=layouts,
        expected_windows=expected,
        focus_id=1,
    )
    for g_raw, w_raw, f_raw, pattern in [
        ("{", json.dumps(expected), json.dumps(expected[0]), "invalid groups JSON"),
        (
            json.dumps({**groups, "a": {**groups["a"], "layout": "max"}}),
            json.dumps(expected),
            json.dumps(expected[0]),
            "group a layout mismatch",
        ),
        (
            json.dumps({**groups, "b": {**groups["b"], "windows": []}}),
            json.dumps(expected),
            json.dumps(expected[0]),
            "group b members mismatch",
        ),
        (
            json.dumps({**groups, "a": {**groups["a"], "screen": False}}),
            json.dumps(expected),
            json.dumps(expected[0]),
            "group a screen mismatch",
        ),
        (
            json.dumps(groups),
            json.dumps([{**expected[0], "visible": 1}, expected[1]]),
            json.dumps(expected[0]),
            "windows mismatch",
        ),
        (
            json.dumps(groups),
            json.dumps(expected),
            json.dumps(expected[1]),
            "focus mismatch",
        ),
    ]:
        with pytest.raises(RuntimeError, match=pattern):
            check(
                g_raw,
                w_raw,
                f_raw,
                active="a",
                layouts=layouts,
                expected_windows=expected,
                focus_id=1,
            )


def test_cmd_obj_forwards_timeout(monkeypatch):
    seen = []

    def fake_run(cmd, **kwargs):
        seen.append((cmd, kwargs["env"]["WAYLAND_DISPLAY"], kwargs["timeout"]))
        return SESSION["subprocess"].CompletedProcess(cmd, 0, stdout="OK\n", stderr="")

    monkeypatch.setattr(SESSION["subprocess"], "run", fake_run)
    assert SESSION["cmd_obj"]("qtile", {}, "qtile-1", "-f", "status") == "OK\n"
    assert SESSION["cmd_obj"]("qtile", {}, "qtile-1", "-f", "status", timeout=1.5) == "OK\n"
    res = SESSION["run_cmd_obj"]("qtile", {}, "qtile-1", "-f", "restart", timeout=2.25)
    assert res.returncode == 0
    assert seen == [
        (["qtile", "cmd-obj", "-f", "status"], "qtile-1", 5),
        (["qtile", "cmd-obj", "-f", "status"], "qtile-1", 1.5),
        (["qtile", "cmd-obj", "-f", "restart"], "qtile-1", 2.25),
    ]


def test_parse_ndjson_and_check_events():
    parse = SESSION["parse_ndjson"]
    assert parse("") == []
    assert parse('{"seq":1') == []
    assert parse('{"seq":1}\n{"seq":2}\n{"seq":3') == [{"seq": 1}, {"seq": 2}]
    with pytest.raises(RuntimeError, match="invalid event JSON"):
        parse("{bad\n")

    check_ack = SESSION["check_subscribe_ack"]
    want_events = ["client_managed", "client_focus"]
    assert check_ack('{"ok":true,"events":["client_managed","client_focus"]}', want_events) == {
        "ok": True,
        "events": want_events,
    }
    for bad in [
        "{",
        '{"ok":1,"events":["client_managed","client_focus"]}',
        '{"ok":false,"events":["client_managed","client_focus"]}',
        '{"ok":true,"events":["client_focus"]}',
        '{"ok":true,"events":["client_managed","client_focus"],"extra":1}',
    ]:
        with pytest.raises(RuntimeError):
            check_ack(bad, want_events)

    check_stream = SESSION["check_event_stream"]
    expected = [
        {"event": "client_managed", "window_id": 1, "group": "a"},
        {"event": "client_focus", "window_id": 1},
        {"event": "client_killed", "window_id": 1},
        {"event": "client_focus"},
    ]
    good = [
        {"seq": 1, **expected[0]},
        {"seq": 2, **expected[1]},
        {"seq": 10, **expected[2]},
        {"seq": 11, **expected[3]},
    ]
    check_stream(good, expected)
    for bad, pattern in [
        (["x"], "expected event object"),
        ([{**good[0], "seq": True}, *good[1:]], "bad event seq"),
        ([{**good[0], "seq": 0}, *good[1:]], "bad event seq"),
        ([good[0], {**good[1], "seq": 1}, *good[2:]], "non-increasing event seq"),
        (good[:-1], "event count mismatch"),
        ([good[0], {**good[2], "seq": 2}, {**good[1], "seq": 3}, good[3]], "event mismatch"),
        ([good[0], {**good[1], "window_id": 2}, *good[2:]], "event mismatch"),
        ([good[0], {**good[1], "window_id": True}, *good[2:]], "event mismatch"),
        ([*good[:-1], {**good[3], "window_id": None}], "event mismatch"),
    ]:
        with pytest.raises(RuntimeError, match=pattern):
            check_stream(bad, expected)


def test_keys_ipc_state_encoding_and_focused_node():
    win_spec = SESSION["win_spec"]
    check = SESSION["check_keys_state"]
    groups = {
        "a": {"name": "a", "layout": "columns", "windows": ["term-1", "term-2"], "screen": 0},
        "b": {"name": "b", "layout": "max", "windows": [], "screen": None},
    }
    cols = [
        win_spec(1, "term-1", "a", 0, 396, 596, True),
        win_spec(2, "term-2", "a", 400, 396, 596, True),
    ]
    expected = [(1, "term-1", "a", True), (2, "term-2", "a", True)]
    assert check(
        json.dumps(groups),
        json.dumps(cols),
        json.dumps(cols[1]),
        active="a",
        layout_a="columns",
        expected=expected,
        focus_id=2,
        split=True,
    ) == [1, 2]
    for bad_wins, pattern in [
        ([cols[0]], "window count mismatch"),
        ([{**cols[0], "width": True}, cols[1]], "bad width"),
        ([{**cols[0], "width": 0}, cols[1]], "non-positive window"),
        ([cols[0], {**cols[1], "x": 0}], "side-by-side columns"),
        ([cols[0], {**cols[1], "id": 3}], "windows mismatch"),
    ]:
        with pytest.raises(RuntimeError, match=pattern):
            check(
                json.dumps(groups),
                json.dumps(bad_wins),
                json.dumps(bad_wins[-1]),
                active="a",
                layout_a="columns",
                expected=expected,
                focus_id=2,
                split=True,
            )

    cli = "\n".join(
        [
            "[1.0] wl_keyboard#4.key(5, 10, 29, 1)",
            "[1.1] wl_keyboard@4.key(6, 11, 25, 1)",
            "[1.2] wl_keyboard#4.key(7, 12, 25, 0)",
            "[1.3]  -> wl_keyboard#4.key(8, 13, 99, 1)",
            "[1.4] wl_keyboard#4.modifiers(9, 4, 0, 0, 0)",
        ]
    )
    assert SESSION["parse_key_events"](cli) == [(29, 1), (25, 1), (25, 0)]

    codes = SESSION["encode_text"](SESSION["TYPED_CMD"])
    assert len(codes) == len(SESSION["TYPED_CMD"])
    assert codes[0] == 25 and codes[-1] == 40
    with pytest.raises(KeyError):
        SESSION["encode_text"]("Z")

    sent = []
    SESSION["send_combo"](lambda c, p: sent.append((c, p)), (29, 56), 28)
    assert sent == [(29, True), (56, True), (28, True), (28, False), (56, False), (29, False)]

    assert SESSION["wl_string"]("wl_seat") == b"\x08\x00\x00\x00wl_seat\x00"
    assert len(SESSION["wl_string"]("a")) == 8

    tree = {
        "nodes": [
            {"id": 1, "pid": 10, "focused": False, "nodes": []},
            {"id": 2, "pid": 20, "focused": True, "nodes": []},
        ]
    }
    assert SESSION["tree_focused_node"](tree, 10) is None
    assert SESSION["tree_focused_node"](tree, 20) == 2


def test_keys_env_enter_released_wrapper_and_stop_term_pid(monkeypatch, tmp_path):
    import shutil
    import signal
    import subprocess
    import time

    env = SESSION["keys_env"](
        {"QTILE_TEST_INPUT": "stdin", "WAYLAND_DEBUG": "1", "SWAYSOCK": "s", "I3SOCK": "i"},
        tmp_path / "bin",
        tmp_path / "cache",
    )
    for key in ("QTILE_TEST_INPUT", "WAYLAND_DEBUG", "SWAYSOCK", "I3SOCK"):
        assert key not in env

    released = SESSION["enter_released"]
    assert not released([])
    assert not released([(28, 1)])
    assert released([(28, 1), (28, 0)])
    assert not released([(96, 1)])
    assert released([(96, 1), (96, 0)])
    assert not released([(28, 1), (96, 1), (28, 0)])
    assert released([(28, 1), (96, 1), (28, 0), (96, 0)])

    ctrl = tmp_path / "ctrl"
    ctrl.mkdir()
    wrapper = SESSION["make_foot_wrapper"](ctrl, "/bin/true", "/bin/true") / "foot"
    copy = tmp_path / "foot-copy"
    shutil.copy2(wrapper, copy)
    shutil.rmtree(ctrl)
    assert subprocess.run([str(copy)], timeout=2, check=False).returncode == 1

    stop = SESSION["stop_term_pid"]
    proc_dir = tmp_path / "proc" / "42"
    proc_dir.mkdir(parents=True)
    cmdline = proc_dir / "cmdline"
    base = tmp_path / "run" / "term-1"
    foot_cmd = b"/usr/bin/foot\0" + os.fsencode(str(base)) + b"\0"
    monkeypatch.setitem(stop.__globals__, "Path", lambda p: tmp_path / p.lstrip("/"))
    monkeypatch.setattr(time, "sleep", lambda _: None)

    for initial, after, want_sigs, want_raise in [
        (foot_cmd, foot_cmd, [signal.SIGTERM, signal.SIGKILL], True),
        (foot_cmd, b"/bin/other\0", [signal.SIGTERM], False),
        (b"", b"", [], True),
    ]:
        cmdline.write_bytes(initial)
        sigs = []
        ticks = iter([0.0, 5.0])
        monkeypatch.setattr(time, "monotonic", lambda it=ticks: next(it))

        def fake_kill(pid, sig, *, next_cmd=after, out=sigs):
            assert pid == 42
            out.append(sig)
            if sig == signal.SIGTERM:
                cmdline.write_bytes(next_cmd)

        monkeypatch.setattr(os, "kill", fake_kill)
        if want_raise:
            with pytest.raises(RuntimeError, match="not terminated and reaped"):
                stop(42, "/usr/bin/foot", base, require_reaped=True)
        else:
            stop(42, "/usr/bin/foot", base, require_reaped=True)
        assert sigs == want_sigs


def test_build_cli_passes_optional_features(monkeypatch):
    import subprocess

    import build_cli

    seen = []

    def fake_output(cmd, **kwargs):
        seen.append(cmd)
        return (
            json.dumps(
                {
                    "reason": "compiler-artifact",
                    "target": {"name": "qtile-rs"},
                    "executable": "/tmp/qtile-rs",
                }
            )
            + "\n"
        ).encode()

    monkeypatch.setattr(subprocess, "check_output", fake_output)
    build_cli.build_cli(features=("test-input",))
    assert seen[0][-2:] == ["--features", "test-input"]


def test_check_reload_error_and_write_atomic(monkeypatch, tmp_path):
    import subprocess

    target = tmp_path / "keys.toml"
    detail = f"{target}: line 6: unknown variable `$missing`"
    srv = (
        "qtile: invalid config, using safe defaults: cfg.toml: TOML parse error at line 6\n"
        f"qtile: reload error: {detail}\n"
    )
    cmd = ["qtile-rs", "cmd-obj", "-o", "root", "-f", "reload_config"]
    check = SESSION["check_reload_error"]
    ok = subprocess.CompletedProcess(cmd, 1, "", f"{detail}\n")
    assert check(ok, target, srv) == detail
    for res, log, pattern in [
        (subprocess.CompletedProcess(cmd, 0, "", f"{detail}\n"), srv, "exit 1"),
        (subprocess.CompletedProcess(cmd, 1, "null\n", f"{detail}\n"), srv, "unexpected.*stdout"),
        (
            subprocess.CompletedProcess(cmd, 1, "", f"{target}: line 2: bad\n"),
            srv,
            "broken reload diagnostic",
        ),
        (ok, "qtile: reload error: other\n", "server log missing reload error"),
    ]:
        with pytest.raises(RuntimeError, match=pattern):
            check(res, target, log)

    SESSION["write_atomic"](target, "first\n")
    SESSION["write_atomic"](target, "second\n")
    assert target.read_text() == "second\n"
    assert list(tmp_path.iterdir()) == [target]

    assert SESSION["server_tail"](None) == ""
    log_path = tmp_path / "srv.log"
    with log_path.open("a+b") as handle:
        assert SESSION["server_tail"](handle) == ""
        handle.write(b"qtile: boom\n")
        handle.flush()
        assert SESSION["server_tail"](handle) == "\nserver stderr:\nqtile: boom"
        wrap = SESSION["run_reload_with_tail"]

        def fail(msg):
            raise RuntimeError(msg)

        monkeypatch.setitem(wrap.__globals__, "run_reload_flow", fail)
        with pytest.raises(RuntimeError, match=r"oops\nserver stderr:\nqtile: boom$"):
            wrap(handle, "oops")
        with pytest.raises(RuntimeError) as dup:
            wrap(handle, "already\nqtile: boom")
        assert str(dup.value) == "already\nqtile: boom"
