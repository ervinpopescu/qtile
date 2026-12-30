"""Pointer and conditional touch session checks for headless and nested backends."""

import __main__ as session
import json
import os
from pathlib import Path
import re
import socket
import struct
import subprocess
import tempfile
import time

BTN_LEFT = 272


class _VirtualPointer:
    """Minimal zwlr_virtual_pointer_v1 client for headless parent Sway."""

    def __init__(self, sock_path):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(5)
        self.buf = bytearray()
        self.next_id = 2
        self.start = time.monotonic()
        self.sock.connect(str(sock_path))
        try:
            reg = self._alloc()
            self._send(1, 1, struct.pack("=I", reg))
            globals_map = {}

            def on_event(oid, op, body):
                if oid == reg and op == 0:
                    name, size = struct.unpack_from("=II", body, 0)
                    globals_map.setdefault(body[8 : 8 + size - 1].decode(), name)

            self._sync(on_event)
            for iface in ("wl_seat", "zwlr_virtual_pointer_manager_v1"):
                session.require(iface in globals_map, f"parent display lacks {iface}")
            seat, vpm = self._alloc(), self._alloc()
            self._bind(reg, globals_map["wl_seat"], "wl_seat", 1, seat)
            self._bind(
                reg,
                globals_map["zwlr_virtual_pointer_manager_v1"],
                "zwlr_virtual_pointer_manager_v1",
                1,
                vpm,
            )
            self.vp = self._alloc()
            self._send(vpm, 0, struct.pack("=II", seat, self.vp))
            self._sync()
        except BaseException:
            self.sock.close()
            raise

    def _alloc(self):
        oid = self.next_id
        self.next_id += 1
        return oid

    def _send(self, oid, opcode, payload=b""):
        msg = struct.pack("=II", oid, ((len(payload) + 8) << 16) | opcode) + payload
        self.sock.sendall(msg)

    def _bind(self, reg, name, iface, version, oid):
        self._send(reg, 0, struct.pack("=I", name) + session.wl_string(iface) + struct.pack("=II", version, oid))

    def _sync(self, on_event=None):
        cb = self._alloc()
        self._send(1, 0, struct.pack("=I", cb))
        while True:
            while len(self.buf) >= 8:
                oid, header = struct.unpack_from("=II", self.buf, 0)
                size, op = header >> 16, header & 0xFFFF
                if len(self.buf) < size:
                    break
                body = bytes(self.buf[8:size])
                del self.buf[:size]
                if oid == 1 and op == 0:
                    raise RuntimeError(f"parent wl_display error: {body!r}")
                if on_event is not None:
                    on_event(oid, op, body)
                if oid == cb and op == 0:
                    return
            chunk = self.sock.recv(4096)
            session.require(bool(chunk), "parent display closed connection")
            self.buf.extend(chunk)

    def _ms(self):
        return int((time.monotonic() - self.start) * 1000)

    def move(self, x, y, width, height):
        self._send(self.vp, 1, struct.pack("=IIIII", self._ms(), x, y, width, height))
        self._send(self.vp, 4)
        self._sync()

    def click(self, button=BTN_LEFT):
        for state in (1, 0):
            self._send(self.vp, 2, struct.pack("=III", self._ms(), button, state))
            self._send(self.vp, 4)
            self._sync()

    def close(self):
        self.sock.close()


def _find_pid_rect(node, pid):
    if node.get("pid") == pid and "rect" in node:
        return node["rect"]
    for key in ("nodes", "floating_nodes"):
        for child in node.get(key, ()):
            found = _find_pid_rect(child, pid)
            if found is not None:
                return found
    return None


def _wait_focus(binary, env, name, expected_id, timeout=5):
    deadline = time.monotonic() + timeout
    while True:
        res = session.run_cmd_obj(binary, env, name, "-o", "window", "-f", "info")
        if res.returncode == 0:
            info = json.loads(res.stdout)
            if info.get("id") == expected_id:
                return info
        session.require(time.monotonic() < deadline, f"timed out waiting for focus {expected_id}")
        time.sleep(0.03)


def _wait_columns(binary, env, name, count, timeout=10):
    deadline = time.monotonic() + timeout
    while True:
        wins = json.loads(session.cmd_obj(binary, env, name, "-o", "root", "-f", "windows"))
        if len(wins) == count:
            return wins
        session.require(time.monotonic() < deadline, f"timed out waiting for {count} windows")
        time.sleep(0.03)


def headless_pointer(directory, binary):
    cache, env = session.private_env(directory)
    with session.server(env, binary) as (name, _, _):
        text = session.inspect(env, name)
        match = re.search(r"^\s*capabilities:\s*(.+)$", text, re.MULTILINE)
        session.require(match is not None, f"missing wl_seat capabilities:\n{text}")
        caps = set(match.group(1).split())
        session.require(
            caps == {"pointer", "keyboard"},
            f"expected pointer + keyboard without touch, got {sorted(caps)}",
        )
    subprocess.run(
        ["cargo", "test", "--locked", "-p", "qtile-wayland", "input::tests"],
        cwd=session.ROOT,
        check=True,
    )
    session.require(list(directory.iterdir()) == [cache], "unexpected runtime files")
    print("Headless pointer passed (wl_seat caps=pointer+keyboard, no touch; input::tests ok)")


def nested_pointer(directory, binary):
    cache = directory / "c"
    cache.mkdir(mode=0o700)
    cmd_a = [session.find_foot(os.environ), "--config=/dev/null", "--title=a", "sleep", "60"]
    cmd_b = [session.find_foot(os.environ), "--config=/dev/null", "--title=b", "sleep", "60"]
    with (
        session.parent_session(directory) as (
            parent_kind,
            parent_env,
            parent_display,
            swaysock,
            _isolated,
        ),
        tempfile.TemporaryFile("a+b") as srv_log,
        tempfile.TemporaryFile("a+b") as cli_a,
        tempfile.TemporaryFile("a+b") as cli_b,
    ):
        session.require(swaysock is not None, "nested pointer requires Sway IPC")
        parent_sock = Path(parent_env["XDG_RUNTIME_DIR"]) / parent_display
        vptr = _VirtualPointer(parent_sock)
        try:
            srv_env = dict(parent_env, XDG_CACHE_HOME=str(cache), WAYLAND_DEBUG="server")
            with session.server(srv_env, binary, stderr=srv_log, backend="nested") as (
                name,
                _,
                proc,
            ):
                child_env = session.nested_child_env(parent_env, cache, name)
                with (
                    session.launch_foot(cmd_a, child_env, name, cli_a, srv_log, stop=None),
                    session.launch_foot(cmd_b, child_env, name, cli_b, srv_log, stop=None),
                ):
                    _wait_columns(binary, child_env, name, 2)
                    session.cmd_obj(binary, child_env, name, "-o", "root", "-f", "next_layout")
                    groups = json.loads(
                        session.cmd_obj(binary, child_env, name, "-o", "root", "-f", "get_groups")
                    )
                    session.require(groups["a"]["layout"] == "columns", f"expected columns: {groups}")
                    wins = sorted(
                        json.loads(
                            session.cmd_obj(binary, child_env, name, "-o", "root", "-f", "windows")
                        ),
                        key=lambda w: w["x"],
                    )
                    left_id, right_id = wins[0]["id"], wins[1]["id"]
                    rect = _find_pid_rect(
                        session.swaymsg(swaysock, parent_env, "-t", "get_tree"), proc.pid
                    )
                    session.require(rect is not None, "nested window rect missing from Sway tree")
                    outputs = session.swaymsg(swaysock, parent_env, "-t", "get_outputs")
                    out_rect = next(
                        (
                            o["rect"]
                            for o in outputs
                            if o.get("active")
                            and o["rect"]["x"] <= rect["x"] < o["rect"]["x"] + o["rect"]["width"]
                            and o["rect"]["y"] <= rect["y"] < o["rect"]["y"] + o["rect"]["height"]
                        ),
                        None,
                    )
                    session.require(out_rect is not None, f"missing parent output for {rect}")
                    ox, oy, ow, oh = (
                        out_rect["x"],
                        out_rect["y"],
                        out_rect["width"],
                        out_rect["height"],
                    )
                    lx = rect["x"] + rect["width"] // 4
                    rx = rect["x"] + (3 * rect["width"]) // 4
                    cy = rect["y"] + rect["height"] // 2
                    for x, target in ((lx, left_id), (rx, right_id)):
                        vptr.move(x - ox, cy - oy, ow, oh)
                        vptr.click()
                        _wait_focus(binary, child_env, name, target)
                    # Hover back left without clicking to exercise follow_mouse_focus = true.
                    vptr.move(lx - ox, cy - oy, ow, oh)
                    _wait_focus(binary, child_env, name, left_id)
        finally:
            vptr.close()
        session.check_parent_alive(parent_sock, parent_env, swaysock)
    print(
        f"Nested pointer passed (parent={parent_kind}, ids={[left_id, right_id]}, "
        "click+hover focus ok; GAP: non-interactive visual check)"
    )


CASES = {
    ("headless", "pointer"): headless_pointer,
    ("nested", "pointer"): nested_pointer,
}
