"""Headless E2E check for dual-framing JSON IPC and qtile-rs events."""

import json
import os
from pathlib import Path
import socket
import struct
import subprocess
import sys
import tempfile
import time


def send_frame(sock, envelope):
    payload = json.dumps(envelope).encode("utf-8")
    sock.sendall(struct.pack("!L", len(payload)) + payload)


def recv_exact(sock, count):
    chunks = []
    remaining = count
    while remaining > 0:
        data = sock.recv(remaining)
        if not data:
            raise RuntimeError(f"unexpected EOF waiting for {remaining} bytes")
        chunks.append(data)
        remaining -= len(data)
    return b"".join(chunks)


def recv_frame(sock):
    length = struct.unpack("!L", recv_exact(sock, 4))[0]
    if length == 0 or length > (1 << 20):
        raise RuntimeError(f"invalid IPC frame length: {length}")
    return json.loads(recv_exact(sock, length).decode("utf-8"))


def framed_call(sock, envelope):
    send_frame(sock, envelope)
    reply = recv_frame(sock)
    if reply.get("message_type") != "reply":
        raise RuntimeError(f"expected reply envelope, got {reply!r}")
    return reply["content"]


def ipc_6080_check(directory, binary, session):
    cache, env = session.private_env(directory)
    ev_cmd = [binary, "events"]
    ev_expected = [os.fsencode(arg) for arg in ev_cmd]
    with (
        tempfile.TemporaryDirectory(prefix="q6080-") as ctrl,
        tempfile.TemporaryFile("a+b") as srv_log,
        tempfile.TemporaryFile("a+b") as cli_log,
        tempfile.TemporaryFile("a+b") as ev_out,
        tempfile.TemporaryFile("a+b") as ev_err,
    ):
        gate = Path(ctrl) / "go"
        ev_proc = None
        try:
            with session.server(dict(env, WAYLAND_DEBUG="server"), binary, stderr=srv_log) as (
                name,
                _,
                _,
            ):
                ipc_sock, ipc_lock = session.check_ipc_socket(cache, name)
                initial = session.parse_frames(session.read_log(srv_log))
                session.require(len(initial) == 1, f"expected one initial frame, got {initial}")
                bg_seq, bg0, bg1 = initial[0]

                # 1. Start qtile-rs events with no filter (all hooks) on the live socket.
                ev_proc = subprocess.Popen(
                    ev_cmd,
                    cwd=session.ROOT,
                    env=dict(env, WAYLAND_DISPLAY=name),
                    stdin=subprocess.DEVNULL,
                    stdout=ev_out,
                    stderr=ev_err,
                )
                session.wait_subscriber_ready(ev_proc, ev_err, 5)

                # 2. Legacy cmd-obj and framed length-prefixed command share the same socket.
                status = session.cmd_obj(binary, env, name, "-o", "root", "-f", "status").strip()
                session.require(status == "OK", f"unexpected legacy status: {status!r}")
                with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as framed:
                    framed.settimeout(2)
                    framed.connect(str(ipc_sock))
                    res = framed_call(
                        framed,
                        {"message_type": "command", "content": [[], "status", [], {}, True]},
                    )
                    session.require(res == {"status": 0, "data": "OK"}, f"bad framed reply: {res!r}")
                    repl = framed_call(
                        framed,
                        {"message_type": "repl_start", "content": None},
                    )
                    session.require(repl["status"] == 1, f"expected status 1 for repl_start: {repl!r}")

                    # 3. Framed events_subscribe -> legacy cmd-obj triggers notify -> unsubscribe.
                    sub = framed_call(
                        framed,
                        {"message_type": "events_subscribe", "content": {"events": ["layout_change"]}},
                    )
                    session.require(
                        sub == {"status": 0, "data": ["layout_change"]},
                        f"bad subscribe reply: {sub!r}",
                    )
                    session.cmd_obj(binary, env, name, "-o", "root", "-f", "next_layout", "-a", "b")
                    notify = recv_frame(framed)
                    session.require(
                        notify["message_type"] == "events_notify"
                        and notify["content"]["event_name"] == "layout_change"
                        and notify["content"]["kwargs"]["group"] == "b",
                        f"bad events_notify: {notify!r}",
                    )
                    unsub = framed_call(
                        framed,
                        {"message_type": "events_unsubscribe", "content": []},
                    )
                    session.require(
                        unsub == {"status": 0, "data": []},
                        f"bad unsubscribe reply: {unsub!r}",
                    )
                    session.cmd_obj(binary, env, name, "-o", "root", "-f", "next_layout", "-a", "b")
                    after = framed_call(
                        framed,
                        {"message_type": "command", "content": [[], "status", [], {}, True]},
                    )
                    session.require(after == {"status": 0, "data": "OK"}, f"unexpected frame: {after!r}")

                # 4. Real Wayland client drives qtile-rs events JSON-lines output.
                with session.color_foot(env, name, "one", gate, cli_log) as foot:
                    first = session.wait_frame(
                        srv_log, bg_seq, (session.COLOR_A, session.COLOR_A), 15, ((foot, cli_log),)
                    )
                    gate.touch()
                    session.wait_frame(
                        srv_log, first[0], (session.COLOR_B, session.COLOR_B), 8, ((foot, cli_log),)
                    )
                deadline = time.monotonic() + 5
                while time.monotonic() < deadline:
                    lines = session.parse_ndjson(session.read_log(ev_out))
                    names = [item.get("event_name") for item in lines]
                    if "client_killed" in names:
                        break
                    time.sleep(0.02)
                session.wait_frame(srv_log, first[0], (bg0, bg1), 5)
            ev_proc.wait(timeout=4)
        finally:
            if ev_proc is not None:
                session.stop_child(ev_proc, ev_expected)
        ev_text = session.read_log(ev_out)
        ev_stderr = session.read_log(ev_err)
    session.require(
        ev_proc.returncode == 0 and not ev_stderr,
        f"qtile-rs events failed: {ev_proc.returncode} {ev_stderr!r}",
    )
    items = session.parse_ndjson(ev_text)
    names = [item.get("event_name") for item in items]
    for required in ("layout_change", "client_managed", "client_focus", "client_killed"):
        session.require(required in names, f"missing {required} in {names!r}")
    session.require(not os.path.lexists(ipc_sock), "IPC socket leaked")
    session.require(not os.path.lexists(ipc_lock), "IPC lockfile leaked")
    print(f"Headless ipc-6080 passed (events={','.join(names)})")


def _run(directory, binary):
    ipc_6080_check(directory, binary, sys.modules["__main__"])


CASES = {("headless", "ipc-6080"): _run}
