"""Relative pointer and pointer constraints session checks."""

import __main__ as session
import os
from pathlib import Path
import socket
import struct
import subprocess
import tempfile
import time

from session_cases.pointer import _VirtualPointer, _find_pid_rect


class _LockClient:
    """Minimal Wayland client binding relative pointer and persistent lock."""

    def __init__(self, sock_path):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(5)
        self.buf = bytearray()
        self.next_id = 2
        self.globals = {}
        self.events = []
        self.serial = None
        self.shm_fd = None
        self.wm = self.xdg = self.rel = self.lock = None
        self.sock.connect(str(sock_path))
        try:
            self.reg = self._alloc()
            self._send(1, 1, struct.pack("=I", self.reg))
            self._sync()
            self._sync()
            need = (
                "wl_compositor",
                "wl_shm",
                "wl_seat",
                "xdg_wm_base",
                "zwp_relative_pointer_manager_v1",
                "zwp_pointer_constraints_v1",
            )
            for iface in need:
                session.require(iface in self.globals, f"missing global {iface}")
            self.comp = self._bind("wl_compositor", 4)
            self.shm = self._bind("wl_shm", 1)
            self.seat = self._bind("wl_seat", 5)
            self.wm = self._bind("xdg_wm_base", 2)
            self.rel_mgr = self._bind("zwp_relative_pointer_manager_v1", 1)
            self.pc_mgr = self._bind("zwp_pointer_constraints_v1", 1)
            self.ptr = self._alloc()
            self._send(self.seat, 0, struct.pack("=I", self.ptr))
            self.rel = self._alloc()
            self._send(self.rel_mgr, 1, struct.pack("=II", self.rel, self.ptr))
            self.surf = self._alloc()
            self._send(self.comp, 0, struct.pack("=I", self.surf))
            self.xdg = self._alloc()
            self._send(self.wm, 2, struct.pack("=II", self.xdg, self.surf))
            self.top = self._alloc()
            self._send(self.xdg, 1, struct.pack("=I", self.top))
            self._send(self.surf, 6)
            self._sync()
            session.require(self.serial is not None, "missing xdg_surface.configure")
            w, h = 400, 300
            size = w * h * 4
            self.shm_fd = os.memfd_create("qtile-pc-test", os.MFD_CLOEXEC)
            os.ftruncate(self.shm_fd, size)
            pool = self._alloc()
            self._send_fd(pool, self.shm, 0, struct.pack("=Ii", pool, size), self.shm_fd)
            buf = self._alloc()
            self._send(pool, 0, struct.pack("=IiiiiI", buf, 0, w, h, w * 4, 0))
            self._send(self.xdg, 4, struct.pack("=I", self.serial))
            self._send(self.surf, 1, struct.pack("=Iii", buf, 0, 0))
            self._send(self.surf, 6)
            self.lock = self._alloc()
            # lock_pointer(id, surface, pointer, region=0, lifetime=persistent(2))
            self._send(self.pc_mgr, 1, struct.pack("=IIIII", self.lock, self.surf, self.ptr, 0, 2))
            self._sync()
        except BaseException:
            self.close()
            raise

    def _alloc(self):
        oid = self.next_id
        self.next_id += 1
        return oid

    def _send(self, oid, opcode, payload=b""):
        self.sock.sendall(struct.pack("=II", oid, ((len(payload) + 8) << 16) | opcode) + payload)

    def _send_fd(self, _oid, target, opcode, payload, fd):
        msg = struct.pack("=II", target, ((len(payload) + 8) << 16) | opcode) + payload
        self.sock.sendmsg([msg], [(socket.SOL_SOCKET, socket.SCM_RIGHTS, struct.pack("=i", fd))])

    def _bind(self, iface, version):
        name = self.globals[iface]
        oid = self._alloc()
        payload = struct.pack("=I", name) + session.wl_string(iface) + struct.pack("=II", version, oid)
        self._send(self.reg, 0, payload)
        return oid

    def _dispatch(self, oid, op, body):
        if oid == 1 and op == 0:
            raise RuntimeError(f"wl_display error: {body!r}")
        if oid == self.reg and op == 0:
            name, slen = struct.unpack_from("=II", body, 0)
            self.globals.setdefault(body[8 : 8 + slen - 1].decode(), name)
        elif oid == self.wm and op == 0:
            self._send(self.wm, 3, body)
        elif oid == self.xdg and op == 0:
            (self.serial,) = struct.unpack_from("=I", body, 0)
        elif hasattr(self, "rel") and oid == self.rel and op == 0:
            self.events.append("rel")
        elif hasattr(self, "lock") and oid == self.lock:
            self.events.append("locked" if op == 0 else "unlocked")

    def _sync(self):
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
                self._dispatch(oid, op, body)
                if oid == cb and op == 0:
                    return
            chunk = self.sock.recv(4096)
            session.require(bool(chunk), "server closed connection")
            self.buf.extend(chunk)

    def wait_event(self, expected, timeout=5):
        deadline = time.monotonic() + timeout
        while expected not in self.events:
            session.require(time.monotonic() < deadline, f"missing {expected} in {self.events}")
            self._sync()
            time.sleep(0.02)

    def close(self):
        if self.shm_fd is not None:
            os.close(self.shm_fd)
            self.shm_fd = None
        self.sock.close()


def headless_constraints(directory, binary):
    cache, env = session.private_env(directory)
    with session.server(env, binary) as (name, _, _):
        text = session.inspect(env, name)
        seen = {}
        for iface, version in session.INTERFACE_RE.findall(text):
            seen.setdefault(iface, []).append(int(version))
        session.require(
            seen.get("zwp_relative_pointer_manager_v1") == [1],
            f"zwp_relative_pointer_manager_v1: {seen.get('zwp_relative_pointer_manager_v1')}",
        )
        session.require(
            seen.get("zwp_pointer_constraints_v1") == [1],
            f"zwp_pointer_constraints_v1: {seen.get('zwp_pointer_constraints_v1')}",
        )
    subprocess.run(
        ["cargo", "test", "--locked", "-p", "qtile-wayland", "proto::pointer_constraints::tests"],
        cwd=session.ROOT,
        check=True,
    )
    session.require(list(directory.iterdir()) == [cache], "unexpected runtime files")
    print("Headless constraints passed (relative=1, constraints=1; unit tests ok)")


def nested_constraints(directory, binary):
    cache = directory / "c"
    cache.mkdir(mode=0o700)
    with (
        session.parent_session(directory) as (
            parent_kind,
            parent_env,
            parent_display,
            swaysock,
            isolated,
        ),
        tempfile.TemporaryFile("a+b") as srv_log,
    ):
        session.require(swaysock is not None, "nested constraints requires Sway IPC")
        parent_sock = Path(parent_env["XDG_RUNTIME_DIR"]) / parent_display
        vptr = _VirtualPointer(parent_sock)
        vk = None
        other = None
        try:
            # Create a virtual keyboard before qtile-rs starts so winit sees keyboard focus loss.
            vk = session.VirtualKeyboard(parent_sock) if isolated else None
            srv_env = dict(parent_env, XDG_CACHE_HOME=str(cache), WAYLAND_DEBUG="server")
            with session.server(srv_env, binary, stderr=srv_log, backend="nested") as (
                name,
                child_sock,
                proc,
            ):
                cli = _LockClient(child_sock)
                try:
                    rect = _find_pid_rect(
                        session.swaymsg(swaysock, parent_env, "-t", "get_tree"), proc.pid
                    )
                    session.require(rect is not None, "nested window rect missing")
                    outputs = session.swaymsg(swaysock, parent_env, "-t", "get_outputs")
                    out = next(o["rect"] for o in outputs if o.get("active"))
                    cx = rect["x"] + rect["width"] // 4 - out["x"]
                    cy = rect["y"] + rect["height"] // 4 - out["y"]
                    vptr.move(cx, cy, out["width"], out["height"])
                    cli.wait_event("locked")
                    vptr.move(cx + 20, cy + 10, out["width"], out["height"])
                    cli.wait_event("rel")
                    foot_cmd = [session.find_foot(os.environ), "--config=/dev/null", "sleep", "30"]
                    other = subprocess.Popen(
                        foot_cmd,
                        env=parent_env,
                        stdin=subprocess.DEVNULL,
                        stdout=subprocess.DEVNULL,
                        stderr=subprocess.DEVNULL,
                    )
                    cli.wait_event("unlocked")
                finally:
                    cli.close()
                    if other is not None:
                        session.stop_child(other, [os.fsencode(arg) for arg in foot_cmd])
        finally:
            if vk is not None:
                vk.close()
            vptr.close()
        session.check_parent_alive(parent_sock, parent_env, swaysock)
    print(f"Nested constraints passed (parent={parent_kind}, locked+rel+focus-loss unlock ok)")


CASES = {
    ("headless", "constraints"): headless_constraints,
    ("nested", "constraints"): nested_constraints,
}
