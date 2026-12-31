"""Headless clipboard, primary selection, data control, and DnD session check."""

import __main__ as session
import array
import json
import os
import re
import shutil
import socket
import struct
import subprocess
import tempfile
import time

BTN_LEFT = 272
WL_SHM_FORMAT_ARGB8888 = 0
WIN_SIZE = 300


class _DndClient:
    """Minimal Wayland client driving the drag-and-drop.c scenarios."""

    def __init__(self, sock_path):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(5)
        self.buf = bytearray()
        self.next_id = 2
        self.start = time.monotonic()
        self.serial = None
        self.button_serial = None
        self.drag_ended = False
        self.pending_offer = None
        self.drag_offer = None
        self.source = None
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
                    globals_map.setdefault(iface, []).append((name, ver))

            self._sync(on_global)
            for iface, need in (
                ("wl_compositor", 4),
                ("wl_shm", 1),
                ("wl_seat", 5),
                ("xdg_wm_base", 1),
                ("wl_data_device_manager", 3),
                ("zwlr_virtual_pointer_manager_v1", 2),
            ):
                entries = globals_map.get(iface, [])
                session.require(
                    len(entries) == 1 and entries[0][1] >= need,
                    f"expected single {iface} >= v{need}, got {entries}",
                )
            comp, shm, seat, wm, ddm, vpm = (self._alloc() for _ in range(6))
            self.comp, self.shm, self.seat, self.wm, self.ddm = comp, shm, seat, wm, ddm
            for iface, oid, ver in (
                ("wl_compositor", comp, 4),
                ("wl_shm", shm, 1),
                ("wl_seat", seat, 5),
                ("xdg_wm_base", wm, 1),
                ("wl_data_device_manager", ddm, 3),
                ("zwlr_virtual_pointer_manager_v1", vpm, 2),
            ):
                self._bind(reg, globals_map[iface][0][0], iface, ver, oid)
            self.ptr = self._alloc()
            self._send(seat, 0, struct.pack("=I", self.ptr))
            self.dd = self._alloc()
            self._send(ddm, 1, struct.pack("=II", self.dd, seat))
            self.vp = self._alloc()
            self._send(vpm, 0, struct.pack("=II", seat, self.vp))
            self.surface = self._alloc()
            self._send(comp, 0, struct.pack("=I", self.surface))
            self.xdg = self._alloc()
            self._send(wm, 2, struct.pack("=II", self.xdg, self.surface))
            self.top = self._alloc()
            self._send(self.xdg, 1, struct.pack("=I", self.top))
            self._send(self.top, 7, struct.pack("=ii", WIN_SIZE, WIN_SIZE))
            self._send(self.top, 8, struct.pack("=ii", WIN_SIZE, WIN_SIZE))
            self._send(self.surface, 6)
            self._sync()
            session.require(self.serial is not None, "missing xdg_surface.configure")
            self._send(self.xdg, 4, struct.pack("=I", self.serial))
            stride = WIN_SIZE * 4
            total = stride * WIN_SIZE
            fd = os.memfd_create("qtile-dnd-shm", os.MFD_CLOEXEC)
            try:
                os.ftruncate(fd, total)
                self.pool = self._alloc()
                self._send(shm, 0, struct.pack("=Ii", self.pool, total), fd=fd)
            finally:
                os.close(fd)
            self.wbuf = self._alloc()
            self._send(
                self.pool,
                0,
                struct.pack("=IiiiiI", self.wbuf, 0, WIN_SIZE, WIN_SIZE, stride, WL_SHM_FORMAT_ARGB8888),
            )
            self._send(self.surface, 1, struct.pack("=Iii", self.wbuf, 0, 0))
            self._send(self.surface, 9, struct.pack("=iiii", 0, 0, WIN_SIZE, WIN_SIZE))
            self._send(self.surface, 6)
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

    def _handle(self, oid, op, body):
        if oid == 1 and op == 0:
            raise RuntimeError(f"wl_display error: {body!r}")
        if oid == self.wm and op == 0:
            serial = struct.unpack_from("=I", body, 0)[0]
            self._send(self.wm, 3, struct.pack("=I", serial))
        elif oid == self.xdg and op == 0:
            self.serial = struct.unpack_from("=I", body, 0)[0]
        elif oid == self.ptr and op == 3:
            serial, _time, _btn, state = struct.unpack_from("=IIII", body, 0)
            if state == 1:
                self.button_serial = serial
        elif oid == self.dd and op == 0:
            self.pending_offer = struct.unpack_from("=I", body, 0)[0]
        elif oid == self.dd and op == 1:
            offer = struct.unpack_from("=I", body, 16)[0]
            if self.drag_offer and self.drag_offer != offer:
                self._send(self.drag_offer, 2)
            self.drag_offer = offer
            if self.pending_offer == offer:
                self.pending_offer = None
        elif oid == self.dd and op in (2, 4):
            if self.drag_offer:
                self._send(self.drag_offer, 2)
                self.drag_offer = None
        elif oid == self.source and op in (2, 4):
            self.drag_ended = True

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
                if on_event is not None:
                    on_event(oid, op, body)
                else:
                    self._handle(oid, op, body)
                if oid == cb and op == 0:
                    return
            chunk = self.sock.recv(4096)
            session.require(bool(chunk), "server closed connection")
            self.buf.extend(chunk)

    def _ms(self):
        return int((time.monotonic() - self.start) * 1000) & 0xFFFFFFFF

    def move_to(self, x, y, width=800, height=600):
        self._send(self.vp, 1, struct.pack("=IIIII", self._ms(), 2 * x + 1, 2 * y + 1, 2 * width, 2 * height))
        self._send(self.vp, 4)
        self._sync()

    def button(self, pressed):
        self._send(self.vp, 2, struct.pack("=III", self._ms(), BTN_LEFT, 1 if pressed else 0))
        self._send(self.vp, 4)
        self._sync()

    def run_drag(self, cx, cy, drop_x, drop_y, unmap_first=False):
        self.drag_ended = False
        self.button_serial = None
        self.move_to(cx, cy)
        self.button(True)
        self._sync()
        session.require(self.button_serial is not None, "no pointer press serial received")
        self.source = self._alloc()
        self._send(self.ddm, 0, struct.pack("=I", self.source))
        self._send(self.source, 0, session.wl_string("text/plain;charset=utf-8"))
        self._send(self.dd, 0, struct.pack("=IIII", self.source, self.surface, 0, self.button_serial))
        self._sync()
        if unmap_first:
            self._send(self.surface, 1, struct.pack("=Iii", 0, 0, 0))
            self._send(self.surface, 6)
            self._sync()
        self.move_to(drop_x, drop_y)
        self.button(False)
        deadline = time.monotonic() + 3
        while not self.drag_ended and time.monotonic() < deadline:
            self._sync()
            if not self.drag_ended:
                time.sleep(0.01)
        session.require(self.drag_ended, f"drag did not end (unmap_first={unmap_first})")
        self._send(self.source, 1)
        self.source = None
        self._sync()

    def close(self):
        self.sock.close()


def _check_clipboard(env, name, primary):
    wl_copy = shutil.which("wl-copy")
    wl_paste = shutil.which("wl-paste")
    if not wl_copy or not wl_paste:
        print("skipping wl-copy/wl-paste check (wl-clipboard not installed)")
        return
    flags = ["--primary"] if primary else []
    payload = "qtile-primary-selection" if primary else "qtile-clipboard-selection"
    run_env = dict(env, WAYLAND_DISPLAY=name)
    proc = subprocess.Popen(
        [wl_copy, *flags, "--foreground", "--type", "text/plain", payload],
        env=run_env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
    )
    try:
        deadline = time.monotonic() + 5
        got = ""
        while time.monotonic() < deadline:
            res = subprocess.run(
                [wl_paste, *flags, "--no-newline"],
                env=run_env,
                capture_output=True,
                text=True,
                timeout=3,
                check=False,
            )
            if res.returncode == 0 and res.stdout == payload:
                got = res.stdout
                break
            time.sleep(0.05)
        session.require(got == payload, f"wl-paste {flags} expected {payload!r}, got {got!r}")
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=3)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=3)
    subprocess.run([wl_copy, *flags, "--clear"], env=run_env, timeout=3, check=False)


def headless_selection(directory, binary):
    cache, env = session.private_env(directory)
    with tempfile.TemporaryFile("a+b") as srv_log:
        with session.server(dict(env, WAYLAND_DEBUG="server"), binary, stderr=srv_log) as (
            name,
            _,
            _,
        ):
            text = session.inspect(env, name)
            for pat in (
                r"interface:\s*'wl_data_device_manager',\s*version:\s*3",
                r"interface:\s*'zwp_primary_selection_device_manager_v1',\s*version:\s*1",
                r"interface:\s*'zwlr_data_control_manager_v1',\s*version:\s*2",
                r"interface:\s*'ext_data_control_manager_v1',\s*version:\s*1",
            ):
                session.require(re.search(pat, text) is not None, f"missing global /{pat}/:\n{text}")
            session.require(
                len(re.findall(r"interface:\s*'wl_data_device_manager'", text)) == 1,
                f"duplicate wl_data_device_manager global in:\n{text}",
            )
            _check_clipboard(env, name, primary=False)
            _check_clipboard(env, name, primary=True)

            # DnD scenarios matching test_drag_and_drop.py (drop inside, outside, after unmap).
            for label, drop_pos, unmap_first in (
                ("drop", (160, 160), False),
                ("outside", (310, 310), False),
                ("unmap", (10, 10), True),
            ):
                cli = _DndClient(directory / name)
                try:
                    wins = json.loads(session.cmd_obj(binary, env, name, "-o", "root", "-f", "windows"))
                    session.require(len(wins) == 1, f"{label}: expected 1 window, got {wins}")
                    cx = wins[0]["x"] + WIN_SIZE // 2
                    cy = wins[0]["y"] + WIN_SIZE // 2
                    cli.run_drag(cx, cy, drop_pos[0], drop_pos[1], unmap_first=unmap_first)
                finally:
                    cli.close()
    session.require(list(directory.iterdir()) == [cache], "unexpected runtime files")
    print("Headless selection passed (globals, clipboard, primary, DnD drop/outside/unmap ok)")


CASES = {
    ("headless", "selection"): headless_selection,
}
