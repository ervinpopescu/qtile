"""Headless virtual keyboard and virtual pointer end-to-end session check."""

import __main__ as session
import array
import json
import os
from pathlib import Path
import re
import socket
import struct
import tempfile
import time

from . import pointer

BTN_LEFT = 272
SHIFT_MOD = 1
KEY_MAP = {
    "a": 30,
    "d": 32,
    "e": 18,
    "f": 33,
    "g": 34,
    "h": 35,
    "i": 23,
    "l": 38,
    "r": 19,
    "t": 20,
    "\n": 28,
}


class _VirtualInputClient:
    """Minimal v1 virtual-keyboard + v2 virtual-pointer Wayland client."""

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
                    iface = body[8 : 8 + size - 1].decode()
                    ver = struct.unpack_from("=I", body, 8 + ((size + 3) & ~3))[0]
                    globals_map[iface] = (name, ver)

            self._sync(on_event)
            for iface, need in (
                ("wl_seat", 1),
                ("wl_output", 1),
                ("zwp_virtual_keyboard_manager_v1", 1),
                ("zwlr_virtual_pointer_manager_v1", 2),
            ):
                session.require(
                    iface in globals_map and globals_map[iface][1] >= need,
                    f"missing {iface} >= v{need}: {globals_map.get(iface)}",
                )
            seat, out, vkm, vpm = (self._alloc() for _ in range(4))
            for iface, oid, ver in (
                ("wl_seat", seat, 1),
                ("wl_output", out, 1),
                ("zwp_virtual_keyboard_manager_v1", vkm, 1),
                ("zwlr_virtual_pointer_manager_v1", vpm, 2),
            ):
                self._bind(reg, globals_map[iface][0], iface, ver, oid)
            self.vk = self._alloc()
            self._send(vkm, 0, struct.pack("=II", seat, self.vk))
            fd = os.memfd_create("qtile-vk-e2e", os.MFD_CLOEXEC)
            try:
                data = session.VK_KEYMAP
                os.write(fd, data)
                self._send(self.vk, 0, struct.pack("=II", 1, len(data)), fd=fd)
            finally:
                os.close(fd)
            self.vp = self._alloc()
            self._send(vpm, 2, struct.pack("=III", seat, out, self.vp))
            self._sync()
        except BaseException:
            self.sock.close()
            raise

    def _alloc(self):
        oid = self.next_id
        self.next_id += 1
        return oid

    def _send(self, oid, opcode, payload=b"", fd=None):
        msg = struct.pack("=II", oid, ((len(payload) + 8) << 16) | opcode) + payload
        if fd is None:
            self.sock.sendall(msg)
        else:
            anc = [(socket.SOL_SOCKET, socket.SCM_RIGHTS, array.array("i", [fd]))]
            session.require(self.sock.sendmsg([msg], anc) == len(msg), "short sendmsg")

    def _bind(self, reg, name, iface, version, oid):
        self._send(
            reg,
            0,
            struct.pack("=I", name) + session.wl_string(iface) + struct.pack("=II", version, oid),
        )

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
                    raise RuntimeError(f"wl_display error: {body!r}")
                if on_event is not None:
                    on_event(oid, op, body)
                if oid == cb and op == 0:
                    return
            chunk = self.sock.recv(4096)
            session.require(bool(chunk), "server closed connection")
            self.buf.extend(chunk)

    def _ms(self):
        return int((time.monotonic() - self.start) * 1000) & 0xFFFFFFFF

    def move_and_click(self, x, y, width, height):
        self._send(self.vp, 1, struct.pack("=IIIII", self._ms(), 2 * x + 1, 2 * y + 1, 2 * width, 2 * height))
        self._send(self.vp, 4)
        for state in (1, 0):
            self._send(self.vp, 2, struct.pack("=III", self._ms(), BTN_LEFT, state))
            self._send(self.vp, 4)
        self._sync()

    def scroll_and_nudge(self):
        self._send(self.vp, 0, struct.pack("=Iii", self._ms(), 256, 0))
        self._send(self.vp, 5, struct.pack("=I", 0))
        self._send(self.vp, 7, struct.pack("=IIIi", self._ms(), 0, 15 * 256, 1))
        self._send(self.vp, 4)
        self._sync()

    def type_text(self, text):
        for ch in text:
            shift = ch.isupper()
            code = KEY_MAP[ch.lower()]
            if shift:
                self._send(self.vk, 2, struct.pack("=IIII", SHIFT_MOD, 0, 0, 0))
            for state in (1, 0):
                self._send(self.vk, 1, struct.pack("=III", self._ms(), code, state))
            if shift:
                self._send(self.vk, 2, struct.pack("=IIII", 0, 0, 0, 0))
        self._sync()

    def close(self):
        self.sock.close()


def _wait_file(path, timeout=5):
    deadline = time.monotonic() + timeout
    while not path.exists():
        session.require(time.monotonic() < deadline, f"timed out waiting for {path.name}")
        time.sleep(0.03)


def _wait_line(path, expected, timeout=5):
    deadline = time.monotonic() + timeout
    while True:
        if path.exists():
            text = path.read_text().strip()
            if text == expected:
                return
            session.require(not text, f"unexpected typed output in {path.name}: {text!r}")
        session.require(time.monotonic() < deadline, f"timed out waiting for {expected!r}")
        time.sleep(0.03)


def headless_virtual_input(directory, binary):
    cache, env = session.private_env(directory)
    foot_bin = session.find_foot(os.environ)
    with (
        tempfile.TemporaryDirectory(dir=cache) as out_dir,
        tempfile.TemporaryFile("a+b") as srv_log,
        tempfile.TemporaryFile("a+b") as cli_a,
        tempfile.TemporaryFile("a+b") as cli_b,
    ):
        left_out = Path(out_dir) / "left.txt"
        right_out = Path(out_dir) / "right.txt"
        left_ready = Path(out_dir) / "left.ready"
        right_ready = Path(out_dir) / "right.ready"
        reader = ': > "$2"; IFS= read -r line; printf "%s\\n" "$line" > "$1"; sleep 5'
        cmd_a = [foot_bin, "--config=/dev/null", "--title=a", "sh", "-c", reader, "_", str(left_out), str(left_ready)]
        cmd_b = [foot_bin, "--config=/dev/null", "--title=b", "sh", "-c", reader, "_", str(right_out), str(right_ready)]
        with session.server(dict(env, WAYLAND_DEBUG="server"), binary, stderr=srv_log) as (
            name,
            _,
            _,
        ):
            text = session.inspect(env, name)
            for pat in (
                r"interface:\s*'zwp_virtual_keyboard_manager_v1',\s*version:\s*1",
                r"interface:\s*'zwlr_virtual_pointer_manager_v1',\s*version:\s*2",
            ):
                session.require(re.search(pat, text) is not None, f"missing global /{pat}/:\n{text}")
            with (
                session.launch_foot(cmd_a, env, name, cli_a, srv_log, stop=None),
                session.launch_foot(cmd_b, env, name, cli_b, srv_log, stop=None),
            ):
                pointer._wait_columns(binary, env, name, 2)
                session.cmd_obj(binary, env, name, "-o", "root", "-f", "next_layout")
                groups = json.loads(session.cmd_obj(binary, env, name, "-o", "root", "-f", "get_groups"))
                session.require(groups["a"]["layout"] == "columns", f"expected columns: {groups}")
                wins = sorted(
                    json.loads(session.cmd_obj(binary, env, name, "-o", "root", "-f", "windows")),
                    key=lambda w: w["x"],
                )
                by_title = {"a": left_out, "b": right_out}
                session.require(
                    {w["name"] for w in wins} == set(by_title),
                    f"unexpected window titles: {wins}",
                )
                left_id, right_id = wins[0]["id"], wins[1]["id"]
                left_target, right_target = by_title[wins[0]["name"]], by_title[wins[1]["name"]]
                _wait_file(left_ready)
                _wait_file(right_ready)
                cli = _VirtualInputClient(directory / name)
                try:
                    cli.move_and_click(200, 300, 800, 600)
                    pointer._wait_focus(binary, env, name, left_id)
                    cli.type_text("left\n")
                    _wait_line(left_target, "left")
                    cli.move_and_click(600, 300, 800, 600)
                    pointer._wait_focus(binary, env, name, right_id)
                    cli.type_text("Hi\n")
                    _wait_line(right_target, "Hi")
                    cli.scroll_and_nudge()
                finally:
                    cli.close()
    session.require(list(directory.iterdir()) == [cache], "unexpected runtime files")
    print("Headless virtual-input passed (v1 vkbd + v2 vptr focus/type/shift/scroll ok)")


CASES = {
    ("headless", "virtual-input"): headless_virtual_input,
}
