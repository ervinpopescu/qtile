"""Headless shell end-to-end check: popups, SSD, activation, and system bell."""

import __main__ as session
import array
import json
import os
from pathlib import Path
import re
import shutil
import socket
import struct
import subprocess
import tempfile
import time

from . import pointer

BTN_LEFT = 272
XDG_MODE_CLIENT = 1
XDG_MODE_SERVER = 2
KDE_MODE_CLIENT = 1
KDE_MODE_SERVER = 2


class _WlClient:
    """Minimal Wayland wire-protocol client for R16 shell checks."""

    def __init__(self, sock_path, need):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(5)
        self.buf = bytearray()
        self.next_id = 2
        self.start = time.monotonic()
        self.globals = {}
        self.serials = {}
        self.popup_done = {}
        self.xdg_modes = {}
        self.kde_default = None
        self.kde_modes = {}
        self.tokens = {}
        self.pools = []
        self.sock.connect(str(sock_path))
        try:
            self.reg = self._alloc()
            self._send(1, 1, struct.pack("=I", self.reg))

            def on_global(oid, op, body):
                if oid == self.reg and op == 0:
                    name, size = struct.unpack_from("=II", body, 0)
                    iface = body[8 : 8 + size - 1].decode()
                    ver = struct.unpack_from("=I", body, 8 + ((size + 3) & ~3))[0]
                    self.globals[iface] = (name, ver)

            self._sync(on_global)
            for iface, ver in need:
                session.require(
                    iface in self.globals and self.globals[iface][1] >= ver,
                    f"missing {iface} >= v{ver}: {self.globals.get(iface)}",
                )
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

    def bind(self, iface, version):
        oid = self._alloc()
        name, _ = self.globals[iface]
        self._send(
            self.reg,
            0,
            struct.pack("=I", name) + session.wl_string(iface) + struct.pack("=II", version, oid),
        )
        return oid

    def _handle(self, oid, op, body):
        if oid in self.serials and op == 0:
            self.serials[oid].append(struct.unpack_from("=I", body, 0)[0])
        elif oid in self.popup_done and op == 1:
            self.popup_done[oid] += 1
        elif oid in self.xdg_modes and op == 0:
            self.xdg_modes[oid].append(struct.unpack_from("=I", body, 0)[0])
        elif oid == getattr(self, "kde_mgr", None) and op == 0:
            self.kde_default = struct.unpack_from("=I", body, 0)[0]
        elif oid in self.kde_modes and op == 0:
            self.kde_modes[oid].append(struct.unpack_from("=I", body, 0)[0])
        elif oid in self.tokens and op == 0:
            size = struct.unpack_from("=I", body, 0)[0]
            self.tokens[oid].append(body[4 : 4 + size - 1].decode())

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
                self._handle(oid, op, body)
                if on_event is not None:
                    on_event(oid, op, body)
                if oid == cb and op == 0:
                    return
            chunk = self.sock.recv(4096)
            session.require(bool(chunk), "server closed connection")
            self.buf.extend(chunk)

    def _ms(self):
        return int((time.monotonic() - self.start) * 1000) & 0xFFFFFFFF

    def bind_core(self):
        self.comp = self.bind("wl_compositor", 4)
        self.shm = self.bind("wl_shm", 1)
        self.seat = self.bind("wl_seat", 1)
        self.wm = self.bind("xdg_wm_base", 2)
        self.xdg_deco = self.bind("zxdg_decoration_manager_v1", 1)
        self.kde_mgr = self.bind("org_kde_kwin_server_decoration_manager", 1)
        self.act = self.bind("xdg_activation_v1", 1)
        self.bell = self.bind("xdg_system_bell_v1", 1)
        self._sync()

    def map_window(self, title, w=400, h=600):
        fd = os.memfd_create("qtile-shell-e2e", os.MFD_CLOEXEC)
        try:
            byte_len = w * h * 4
            os.ftruncate(fd, byte_len)
            pool = self._alloc()
            self._send(self.shm, 0, struct.pack("=Ii", pool, byte_len), fd=fd)
        finally:
            os.close(fd)
        buf = self._alloc()
        self._send(pool, 0, struct.pack("=IiiiiI", buf, 0, w, h, w * 4, 0))
        surf = self._alloc()
        self._send(self.comp, 0, struct.pack("=I", surf))
        xdg = self._alloc()
        self._send(self.wm, 2, struct.pack("=II", xdg, surf))
        self.serials[xdg] = []
        top = self._alloc()
        self._send(xdg, 1, struct.pack("=I", top))
        self._send(top, 2, session.wl_string(title))
        xd = self._alloc()
        self._send(self.xdg_deco, 1, struct.pack("=II", xd, top))
        self.xdg_modes[xd] = []
        kd = self._alloc()
        self._send(self.kde_mgr, 0, struct.pack("=II", kd, surf))
        self.kde_modes[kd] = []
        self._send(surf, 6)
        self._sync()
        self._send(xdg, 4, struct.pack("=I", self.serials[xdg][-1]))
        self._send(surf, 1, struct.pack("=Iii", buf, 0, 0))
        self._send(surf, 6)
        self._sync()
        self.pools.append((pool, buf))
        return surf, xdg, top, xd, kd

    def open_popup(self, parent_xdg, grab=True):
        pos = self._alloc()
        self._send(self.wm, 1, struct.pack("=I", pos))
        self._send(pos, 1, struct.pack("=ii", 160, 120))
        self._send(pos, 2, struct.pack("=iiii", 0, 0, 1, 1))
        self._send(pos, 5, struct.pack("=I", 1))
        surf = self._alloc()
        self._send(self.comp, 0, struct.pack("=I", surf))
        xdg = self._alloc()
        self._send(self.wm, 2, struct.pack("=II", xdg, surf))
        self.serials[xdg] = []
        pop = self._alloc()
        self._send(xdg, 2, struct.pack("=III", pop, parent_xdg, pos))
        self.popup_done[pop] = 0
        if grab:
            self._send(pop, 1, struct.pack("=II", self.seat, 0))
        self._send(surf, 6)
        self._sync()
        self._send(pos, 0)
        return pop, xdg, surf

    def move_click(self, vp, x, y, width=800, height=600, click=True):
        self._send(vp, 1, struct.pack("=IIIII", self._ms(), 2 * x + 1, 2 * y + 1, 2 * width, 2 * height))
        self._send(vp, 4)
        if click:
            for state in (1, 0):
                self._send(vp, 2, struct.pack("=III", self._ms(), BTN_LEFT, state))
                self._send(vp, 4)
        self._sync()

    def close(self):
        self.sock.close()


def _subscribe_bell(env, name):
    sock_path = Path(env["XDG_CACHE_HOME"]) / "qtile" / f"qtilesocket.{name}"
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(5)
    s.connect(str(sock_path))
    s.sendall(b'[[],"subscribe",["system_bell"],{},true]')
    s.shutdown(socket.SHUT_WR)
    f = s.makefile("r", encoding="utf-8")
    ack = json.loads(f.readline())
    session.require(ack == {"ok": True, "events": ["system_bell"]}, f"bad ack: {ack}")
    return s, f


def _run_c_clients(rust_dir, env, name):
    wl_clients = rust_dir / "tools" / "wl-clients"
    if not wl_clients.exists():
        return False
    clients_dir = rust_dir / "tmp" / "clients"
    try:
        subprocess.run([str(wl_clients), "build"], cwd=rust_dir, check=True)
        for tool in ("popup", "system-bell"):
            session.require((clients_dir / tool).is_file(), f"missing built client {tool}")
        proc = subprocess.Popen(
            [str(clients_dir / "system-bell")],
            env=dict(env, WAYLAND_DISPLAY=name),
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            text=True,
        )
        try:
            proc.stdin.write("ring\n")
            proc.stdin.flush()
            session.require(proc.stdout.readline().strip() == "OK", "system-bell ring failed")
            proc.stdin.write("show\n")
            proc.stdin.flush()
            session.require(proc.stdout.readline().strip() == "OK", "system-bell show failed")
            proc.stdin.write("ring\n")
            proc.stdin.flush()
            session.require(proc.stdout.readline().strip() == "OK", "system-bell ring2 failed")
            proc.stdin.write("quit\n")
            proc.stdin.flush()
            proc.wait(timeout=5)
        finally:
            if proc.poll() is None:
                proc.terminate()
                proc.wait(timeout=5)
    finally:
        if clients_dir.exists():
            shutil.rmtree(clients_dir)
    return True


def headless_shell(directory, binary):
    cache, env = session.private_env(directory)
    rust_dir = Path(__file__).resolve().parents[2]
    need = (
        ("wl_compositor", 4),
        ("wl_shm", 1),
        ("wl_seat", 1),
        ("xdg_wm_base", 2),
        ("zxdg_decoration_manager_v1", 1),
        ("org_kde_kwin_server_decoration_manager", 1),
        ("xdg_activation_v1", 1),
        ("xdg_system_bell_v1", 1),
    )
    with tempfile.TemporaryFile("a+b") as srv_log:
        with session.server(dict(env, WAYLAND_DEBUG="server"), binary, stderr=srv_log) as (
            name,
            _,
            _,
        ):
            text = session.inspect(env, name)
            for pat in (
                r"interface:\s*'zxdg_decoration_manager_v1',\s*version:\s*1",
                r"interface:\s*'org_kde_kwin_server_decoration_manager',\s*version:\s*1",
                r"interface:\s*'xdg_activation_v1',\s*version:\s*1",
                r"interface:\s*'xdg_system_bell_v1',\s*version:\s*1",
            ):
                session.require(re.search(pat, text) is not None, f"missing global /{pat}/:\n{text}")
            used_c = _run_c_clients(rust_dir, env, name)
            bell_sock, bell_file = _subscribe_bell(env, name)
            a = _WlClient(directory / name, (*need, ("zwlr_virtual_pointer_manager_v1", 1)))
            b = _WlClient(directory / name, need)
            try:
                a.bind_core()
                b.bind_core()
                vpm = a.bind("zwlr_virtual_pointer_manager_v1", 1)
                vp = a._alloc()
                a._send(vpm, 0, struct.pack("=II", a.seat, vp))
                a._sync()

                sa, xa, ta, xda, kda = a.map_window("a")
                sb, xb, tb, xdb, kdb = b.map_window("b")
                session.cmd_obj(binary, env, name, "-o", "root", "-f", "next_layout")
                wins = sorted(
                    json.loads(session.cmd_obj(binary, env, name, "-o", "root", "-f", "windows")),
                    key=lambda w: w["x"],
                )
                id_a = next(w["id"] for w in wins if w["name"] == "a")
                id_b = next(w["id"] for w in wins if w["name"] == "b")

                # SSD negotiation (XDG and KDE).
                a._send(xda, 1, struct.pack("=I", XDG_MODE_CLIENT))
                a._send(xda, 2)
                a._send(kda, 1, struct.pack("=I", KDE_MODE_CLIENT))
                a._sync()
                session.require(a.kde_default == KDE_MODE_SERVER, f"bad KDE default: {a.kde_default}")
                session.require(
                    len(a.xdg_modes[xda]) >= 3 and all(m == XDG_MODE_SERVER for m in a.xdg_modes[xda]),
                    f"expected XDG ServerSide: {a.xdg_modes[xda]}",
                )
                session.require(
                    len(a.kde_modes[kda]) >= 2 and all(m == KDE_MODE_SERVER for m in a.kde_modes[kda]),
                    f"expected KDE Server: {a.kde_modes[kda]}",
                )

                # System bell with and without surface.
                a._send(a.bell, 1, struct.pack("=I", 0))
                a._send(a.bell, 1, struct.pack("=I", sa))
                a._sync()
                ev1 = json.loads(bell_file.readline())
                ev2 = json.loads(bell_file.readline())
                session.require(
                    ev1["event"] == "system_bell" and "window_id" not in ev1,
                    f"bad no-surface bell: {ev1}",
                )
                session.require(
                    ev2["event"] == "system_bell" and ev2.get("window_id") == id_a,
                    f"bad surface bell: {ev2}",
                )

                # Activation without seat is denied; valid seat token focuses window a.
                pointer._wait_focus(binary, env, name, id_b)
                t1 = a._alloc()
                a.tokens[t1] = []
                a._send(a.act, 1, struct.pack("=I", t1))
                a._send(t1, 3)
                a._sync()
                a._send(a.act, 2, session.wl_string(a.tokens[t1][0]) + struct.pack("=I", sa))
                a._sync()
                pointer._wait_focus(binary, env, name, id_b)

                t2 = a._alloc()
                a.tokens[t2] = []
                a._send(a.act, 1, struct.pack("=I", t2))
                a._send(t2, 0, struct.pack("=II", 1, a.seat))
                a._send(t2, 3)
                a._sync()
                a._send(a.act, 2, session.wl_string(a.tokens[t2][0]) + struct.pack("=I", sa))
                a._sync()
                pointer._wait_focus(binary, env, name, id_a)

                # Grabbing popup holds focus over hover on window b; clicking b dismisses and focuses b.
                pop, _, _ = a.open_popup(xa, grab=True)
                a.move_click(vp, 600, 300, click=False)
                a._sync()
                session.require(a.popup_done[pop] == 0, "hover dismissed grabbing popup")
                pointer._wait_focus(binary, env, name, id_a)
                a.move_click(vp, 600, 300, click=True)
                a._sync()
                session.require(a.popup_done[pop] == 1, "outside click did not dismiss popup")
                pointer._wait_focus(binary, env, name, id_b)

                # Hiding parent window a (switching back to Max while b is focused) dismisses a's popup.
                pop_a, _, _ = a.open_popup(xa, grab=True)
                session.cmd_obj(binary, env, name, "-o", "root", "-f", "next_layout")
                a._sync()
                session.require(a.popup_done[pop_a] == 1, "hiding parent did not dismiss popup")
            finally:
                a.close()
                b.close()
                bell_file.close()
                bell_sock.close()
    session.require(list(directory.iterdir()) == [cache], "unexpected runtime files")
    mode = "c-clients+wire" if used_c else "wire"
    print(f"Headless shell passed ({mode}: popups, SSD, activation, system bell ok)")


CASES = {
    ("headless", "shell"): headless_shell,
}
