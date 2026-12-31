"""Headless XKB config, shortcut inhibit, and core keymap/inputs IPC session check."""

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

KEY_A = 30
KEY_B = 48
MOD_CONTROL = 4


def _core_ipc(cache, display_name, name, args=None):
    sock_path = Path(cache) / "qtile" / f"qtilesocket.{display_name}"
    payload = json.dumps([[["core", None]], name, args or [], {}, True]).encode()
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
        sock.settimeout(5)
        sock.connect(str(sock_path))
        sock.sendall(payload)
        sock.shutdown(socket.SHUT_WR)
        chunks = []
        while data := sock.recv(8192):
            chunks.append(data)
    return json.loads(b"".join(chunks))


class _KeyboardClient:
    """Minimal client combining xdg_toplevel, virtual keyboard, and shortcut inhibitor."""

    def __init__(self, sock_path):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(5)
        self.buf = bytearray()
        self.next_id = 2
        self.start = time.monotonic()
        self.keymap_count = 0
        self.keymap_ok = False
        self.repeat_info = None
        self.mods_depressed = 0
        self.keypress = (0, 0)
        self.inhibit_active = None
        self.wm = None
        self.kb = None
        self.xdg = None
        self.surface = None
        self.inhibitor = None
        self.sock.connect(str(sock_path))
        try:
            reg = self._alloc()
            self._send(1, 1, struct.pack("=I", reg))
            globals_map = {}

            def on_global(oid, op, body):
                if oid == reg and op == 0:
                    name, size = struct.unpack_from("=II", body, 0)
                    iface = body[8 : 8 + size - 1].decode()
                    ver = struct.unpack_from("=I", body, 8 + ((size + 3) & ~3))[0]
                    globals_map[iface] = (name, ver)

            self._sync(on_global)
            for iface, need in (
                ("wl_compositor", 4),
                ("wl_shm", 1),
                ("wl_seat", 5),
                ("xdg_wm_base", 2),
                ("zwp_virtual_keyboard_manager_v1", 1),
                ("zwp_keyboard_shortcuts_inhibit_manager_v1", 1),
            ):
                session.require(
                    iface in globals_map and globals_map[iface][1] >= need,
                    f"missing {iface} >= v{need}: {globals_map.get(iface)}",
                )
            self.comp, self.shm, self.seat, self.wm, vkm, self.imgr = (
                self._alloc() for _ in range(6)
            )
            for iface, oid, ver in (
                ("wl_compositor", self.comp, 4),
                ("wl_shm", self.shm, 1),
                ("wl_seat", self.seat, 5),
                ("xdg_wm_base", self.wm, 2),
                ("zwp_virtual_keyboard_manager_v1", vkm, 1),
                ("zwp_keyboard_shortcuts_inhibit_manager_v1", self.imgr, 1),
            ):
                self._bind(reg, globals_map[iface][0], iface, ver, oid)
            self.kb = self._alloc()
            self._send(self.seat, 1, struct.pack("=I", self.kb))
            self.vk = self._alloc()
            self._send(vkm, 0, struct.pack("=II", self.seat, self.vk))
            fd = os.memfd_create("qtile-kb-e2e", os.MFD_CLOEXEC)
            try:
                data = session.VK_KEYMAP
                os.write(fd, data)
                self._send(self.vk, 0, struct.pack("=II", 1, len(data)), fd=fd)
            finally:
                os.close(fd)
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

    def _handle_event(self, oid, op, body, fds):
        if oid == self.wm and op == 0:
            self._send(self.wm, 3, body[:4])
        elif oid == self.xdg and op == 0:
            self._send(self.xdg, 4, body[:4])
            self._send(self.surface, 6)
        elif oid == self.kb:
            if op == 0:
                self.keymap_count += 1
                if fds:
                    fd = fds.pop(0)
                    try:
                        self.keymap_ok = os.pread(fd, 10, 0) == b"xkb_keymap"
                    finally:
                        os.close(fd)
            elif op == 3:
                _serial, _time, key, state = struct.unpack_from("=IIII", body, 0)
                if state == 1:
                    self.keypress = (key, self.mods_depressed)
            elif op == 4:
                _serial, depressed = struct.unpack_from("=II", body, 0)
                self.mods_depressed = depressed
            elif op == 5:
                self.repeat_info = struct.unpack_from("=ii", body, 0)
        elif self.inhibitor is not None and oid == self.inhibitor:
            self.inhibit_active = op == 0

    def _sync(self, on_event=None):
        cb = self._alloc()
        self._send(1, 0, struct.pack("=I", cb))
        pending_fds = []
        try:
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
                    else:
                        self._handle_event(oid, op, body, pending_fds)
                    if oid == cb and op == 0:
                        return
                data, anc, _, _ = self.sock.recvmsg(4096, socket.CMSG_SPACE(16 * 4))
                session.require(bool(data), "server closed connection")
                for level, kind, cdata in anc:
                    if level == socket.SOL_SOCKET and kind == socket.SCM_RIGHTS:
                        arr = array.array("i")
                        arr.frombytes(cdata[: len(cdata) - (len(cdata) % arr.itemsize)])
                        pending_fds.extend(arr)
                self.buf.extend(data)
        finally:
            for fd in pending_fds:
                os.close(fd)

    def _ms(self):
        return int((time.monotonic() - self.start) * 1000) & 0xFFFFFFFF

    def show_window(self):
        self.surface = self._alloc()
        self._send(self.comp, 0, struct.pack("=I", self.surface))
        self.xdg = self._alloc()
        self._send(self.wm, 2, struct.pack("=II", self.xdg, self.surface))
        top = self._alloc()
        self._send(self.xdg, 1, struct.pack("=I", top))
        self._send(self.surface, 6)
        self._sync()
        size = 300 * 300 * 4
        fd = os.memfd_create("qtile-kb-buf", os.MFD_CLOEXEC)
        try:
            os.ftruncate(fd, size)
            pool = self._alloc()
            self._send(self.shm, 0, struct.pack("=Ii", pool, size), fd=fd)
        finally:
            os.close(fd)
        buf = self._alloc()
        self._send(pool, 0, struct.pack("=IiiiiI", buf, 0, 300, 300, 1200, 0))
        self._send(self.surface, 1, struct.pack("=Iii", buf, 0, 0))
        self._send(self.surface, 9, struct.pack("=iiii", 0, 0, 300, 300))
        self._send(self.surface, 6)
        self._sync()

    def inhibit(self):
        self.inhibitor = self._alloc()
        self._send(self.imgr, 1, struct.pack("=III", self.inhibitor, self.surface, self.seat))
        self._sync()

    def uninhibit(self):
        self._send(self.inhibitor, 0)
        self.inhibitor = None
        self.inhibit_active = None
        self._sync()

    def tap(self, key, mods=0):
        self._send(self.vk, 2, struct.pack("=IIII", mods, 0, 0, 0))
        self._send(self.vk, 1, struct.pack("=III", self._ms(), key, 1))
        self._send(self.vk, 1, struct.pack("=III", self._ms(), key, 0))
        self._send(self.vk, 2, struct.pack("=IIII", 0, 0, 0, 0))
        self._sync()

    def sync(self):
        self._sync()

    def close(self):
        self.sock.close()


def _group_name(binary, env, name):
    return json.loads(session.cmd_obj(binary, env, name, "-o", "group", "-f", "info"))["name"]


def headless_keyboard(directory, binary):
    cache, env = session.private_env(directory)
    cfg = cache / "keyboard.toml"
    cfg.write_text(
        "[[screen]]\nwidth = 800\nheight = 600\n"
        '[[group]]\nname = "a"\n'
        '[[group]]\nname = "b"\n'
        '[[layout]]\ntype = "max"\n'
        '[input."type:keyboard"]\n'
        'kb_layout = "us,de"\n'
        "kb_repeat_rate = 30\n"
        "kb_repeat_delay = 250\n"
        '[[key]]\nbind = "control+a"\nrun = [{ cmd = "group[a].toscreen" }]\n'
        '[[key]]\nbind = "control+b"\nrun = [{ cmd = "group[b].toscreen" }]\n'
    )
    with (
        tempfile.TemporaryFile("a+b") as srv_log,
        session.server(env, binary, stderr=srv_log, config=cfg) as (name, _, _),
    ):
        info = session.inspect(env, name)
        pat = r"interface:\s*'zwp_keyboard_shortcuts_inhibit_manager_v1',\s*version:\s*1"
        session.require(re.search(pat, info) is not None, f"missing global /{pat}/:\n{info}")
        cli = _KeyboardClient(directory / name)
        try:
            session.require(cli.keymap_ok, "expected valid xkb_keymap fd")
            session.require(cli.repeat_info == (30, 250), f"bad repeat_info: {cli.repeat_info}")
            session.require(_group_name(binary, env, name) == "a", "expected initial group a")
            cli.tap(KEY_B, MOD_CONTROL)
            session.require(_group_name(binary, env, name) == "b", "Ctrl+b did not switch to b")
            cli.show_window()
            cli.tap(KEY_A)
            session.require(cli.keypress == (KEY_A, 0), f"expected unbound a, got {cli.keypress}")
            cli.keypress = (0, 0)
            cli.tap(KEY_A, MOD_CONTROL)
            session.require(cli.keypress == (0, 0), f"grabbed Ctrl+a leaked: {cli.keypress}")
            session.require(_group_name(binary, env, name) == "a", "Ctrl+a did not switch to a")
            cli.inhibit()
            session.require(cli.inhibit_active is True, "inhibitor did not activate")
            session.cmd_obj(binary, env, name, "-o", "group", "b", "-f", "toscreen")
            cli.tap(KEY_A, MOD_CONTROL)
            session.require(
                cli.keypress == (KEY_A, MOD_CONTROL),
                f"inhibited Ctrl+a not forwarded: {cli.keypress}",
            )
            session.require(_group_name(binary, env, name) == "b", "inhibited Ctrl+a switched group")
            cli.keypress = (0, 0)
            cli.uninhibit()
            cli.tap(KEY_A, MOD_CONTROL)
            session.require(cli.keypress == (0, 0), f"post-uninhibit Ctrl+a leaked: {cli.keypress}")
            session.require(_group_name(binary, env, name) == "a", "post-uninhibit Ctrl+a failed")

            res = _core_ipc(cache, name, "get_inputs")
            session.require(res[0] == 0 and isinstance(res[1], dict), f"bad get_inputs: {res}")
            before_km = cli.keymap_count
            res = _core_ipc(cache, name, "set_keymap", ["us,ro", "", ""])
            session.require(res == [0, None], f"set_keymap failed: {res}")
            cli.sync()
            session.require(cli.keymap_count > before_km, "set_keymap sent no keymap event")
            before_km = cli.keymap_count
            res = _core_ipc(cache, name, "set_keymap", ["nonexistent-qtile-layout", "", ""])
            session.require(res[0] == 1, f"invalid set_keymap should fail: {res}")
            cli.sync()
            session.require(cli.keymap_count == before_km, "invalid set_keymap replaced keymap")
        finally:
            cli.close()
    session.require(list(directory.iterdir()) == [cache], "unexpected runtime files")
    print("Headless keyboard passed (XKB rules, repeat_info, shortcut inhibit, core IPC ok)")


CASES = {
    ("headless", "keyboard"): headless_keyboard,
}
