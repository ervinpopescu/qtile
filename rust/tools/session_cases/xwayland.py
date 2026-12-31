"""Headless XWayland lifecycle, isolation, and crash-containment checks."""

import __main__ as session
import json
import os
from pathlib import Path
import re
import shutil
import signal
import subprocess
import tempfile
import time

XWL_READY_RE = re.compile(r"^qtile: xwayland ready :([0-9]+)\n", re.MULTILINE)


def _child_xwayland_pids(parent_pid):
    pids = []
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit():
            continue
        try:
            status = (entry / "status").read_text()
            if f"\nPPid:\t{parent_pid}\n" not in f"\n{status}":
                continue
            argv = (entry / "cmdline").read_bytes().rstrip(b"\0").split(b"\0")
            if argv and os.path.basename(argv[0]) == b"Xwayland":
                pids.append((int(entry.name), argv))
        except OSError:
            continue
    return pids


def _has_abstract_x11_socket(display_num):
    target = f"@/tmp/.X11-unix/X{display_num}"
    for line in Path("/proc/net/unix").read_text().splitlines():
        parts = line.split()
        if parts and parts[-1] == target:
            return True
    return False


def _wait_windows(binary, env, name, count, timeout=10):
    deadline = time.monotonic() + timeout
    while True:
        wins = json.loads(session.cmd_obj(binary, env, name, "-o", "root", "-f", "windows"))
        if len(wins) == count:
            return wins
        session.require(
            time.monotonic() < deadline,
            f"timed out waiting for {count} windows, got {wins}",
        )
        time.sleep(0.03)


def _wayland_globals(env, name, wayland_info_bin):
    probe_env = dict(env, WAYLAND_DISPLAY=name)
    probe_env.pop("WAYLAND_DEBUG", None)
    result = subprocess.run(
        [wayland_info_bin],
        env=probe_env,
        capture_output=True,
        text=True,
        timeout=5,
        check=True,
    )
    return result.stdout


def _foot_cmd(foot_bin, title, stop):
    return [
        foot_bin,
        "--config=/dev/null",
        f"--title={title}",
        "sh",
        "-c",
        'while [ ! -e "$1" ]; do sleep 0.05; done',
        "sh",
        str(stop),
    ]


def _check_disabled(directory, binary, foot_bin, wayland_info_bin):
    sub = directory / "disabled"
    sub.mkdir(mode=0o700)
    _, env = session.private_env(sub)
    cfg = sub / "no-xwl.toml"
    cfg.write_text(
        "[[screen]]\nwidth = 800\nheight = 600\n"
        '[[group]]\nname = "a"\n'
        '[[layout]]\ntype = "max"\n'
        "[wayland]\nxwayland = false\n"
    )
    stop = sub / "stop"
    foot_cmd = _foot_cmd(foot_bin, "wl-off", stop)
    with tempfile.TemporaryFile("a+b") as srv_log, tempfile.TemporaryFile("a+b") as cli_log:
        with session.server(env, binary, stderr=srv_log, config=cfg) as (name, _, proc):
            time.sleep(0.15)
            session.require(
                not _child_xwayland_pids(proc.pid),
                "Xwayland spawned with [wayland].xwayland = false",
            )
            globals_text = _wayland_globals(env, name, wayland_info_bin)
            session.require(
                "xwayland_shell_v1" not in globals_text,
                "xwayland_shell_v1 leaked to non-XWayland client",
            )
            with session.launch_foot(foot_cmd, env, name, cli_log, srv_log, stop):
                _wait_windows(binary, env, name, 1)


def _check_missing_binary(directory, binary, foot_bin):
    sub = directory / "missing"
    sub.mkdir(mode=0o700)
    _, env = session.private_env(sub)
    empty_bin = sub / "empty-bin"
    empty_bin.mkdir(mode=0o700)
    srv_env = dict(env, PATH=str(empty_bin))
    stop = sub / "stop"
    foot_cmd = _foot_cmd(foot_bin, "wl-missing", stop)
    with tempfile.TemporaryFile("a+b") as srv_log, tempfile.TemporaryFile("a+b") as cli_log:
        with session.server(srv_env, binary, stderr=srv_log) as (name, _, _):
            logs = session.read_log(srv_log)
            session.require(
                "continuing without X11 support" in logs,
                f"missing fallback log message: {logs!r}",
            )
            status = session.cmd_obj(binary, env, name, "-o", "root", "-f", "status").strip()
            session.require(status == "OK", f"unexpected status: {status!r}")
            with session.launch_foot(foot_cmd, env, name, cli_log, srv_log, stop):
                _wait_windows(binary, env, name, 1)


def headless_xwayland(directory, binary):
    foot_bin = session.find_foot(os.environ)
    wayland_info_bin = shutil.which("wayland-info")
    session.require(wayland_info_bin is not None, "wayland-info not found on PATH")
    wayland_info_bin = os.path.abspath(wayland_info_bin)

    _check_disabled(directory, binary, foot_bin, wayland_info_bin)
    _check_missing_binary(directory, binary, foot_bin)

    xterm_bin = shutil.which("xterm")
    if xterm_bin is None:
        print("Headless xwayland partial pass (disabled + missing binary ok; GAP: xterm missing)")
        return

    sub = directory / "live"
    sub.mkdir(mode=0o700)
    _, env = session.private_env(sub)
    stop = sub / "stop"
    foot_cmd = _foot_cmd(foot_bin, "wl-live", stop)
    with (
        tempfile.TemporaryFile("a+b") as srv_log,
        tempfile.TemporaryFile("a+b") as cli_log,
        tempfile.TemporaryFile("a+b") as xterm_log,
    ):
        with session.server(dict(env, WAYLAND_DEBUG="server"), binary, stderr=srv_log) as (
            name,
            _,
            proc,
        ):
            deadline = time.monotonic() + 10
            display_num = None
            while time.monotonic() < deadline:
                match = XWL_READY_RE.search(session.read_log(srv_log))
                if match:
                    display_num = int(match.group(1))
                    break
                time.sleep(0.02)
            session.require(
                display_num is not None,
                f"Xwayland did not become ready{session.server_tail(srv_log)}",
            )
            sock_path = Path(f"/tmp/.X11-unix/X{display_num}")
            session.require(sock_path.is_socket(), f"missing X11 socket {sock_path}")
            session.require(
                not _has_abstract_x11_socket(display_num),
                f"abstract socket @/tmp/.X11-unix/X{display_num} must not be open",
            )
            globals_text = _wayland_globals(env, name, wayland_info_bin)
            session.require(
                "xwayland_shell_v1" not in globals_text,
                "xwayland_shell_v1 leaked to non-XWayland client",
            )
            children = _child_xwayland_pids(proc.pid)
            target_arg = f":{display_num}".encode()
            xwl_pid = next((pid for pid, argv in children if target_arg in argv), None)
            session.require(xwl_pid is not None, f"Xwayland child for :{display_num} not found: {children}")

            x11_env = dict(env, DISPLAY=f":{display_num}")
            x11_env.pop("WAYLAND_DISPLAY", None)
            xterm_cmd = [xterm_bin, "-e", "sh", "-c", "sleep 60"]
            with session.launch_foot(foot_cmd, env, name, cli_log, srv_log, stop) as foot:
                _wait_windows(binary, env, name, 1)
                xterm = subprocess.Popen(
                    xterm_cmd,
                    cwd=session.ROOT,
                    env=x11_env,
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.DEVNULL,
                    stderr=xterm_log,
                )
                try:
                    wins = _wait_windows(binary, env, name, 2)
                    os.kill(xwl_pid, signal.SIGKILL)
                    survivors = _wait_windows(binary, env, name, 1)
                    session.require(foot.poll() is None, f"foot died after Xwayland SIGKILL: {foot.returncode}")
                    status = session.cmd_obj(binary, env, name, "-o", "root", "-f", "status").strip()
                    session.require(status == "OK", f"unexpected status after SIGKILL: {status!r}")
                finally:
                    if xterm.poll() is None:
                        xterm.terminate()
                        try:
                            xterm.wait(timeout=3)
                        except subprocess.TimeoutExpired:
                            xterm.kill()
                            xterm.wait()
            logs = session.read_log(srv_log)
            session.require("Xwayland exited" in logs, f"missing crash cleanup log{session.server_tail(srv_log)}")
    print(
        f"Headless xwayland passed (display=:{display_num}, fs-only socket, "
        f"shell hidden, before={len(wins)}, after_sigkill={len(survivors)}, foot survived)"
    )


CASES = {
    ("headless", "xwayland"): headless_xwayland,
}
