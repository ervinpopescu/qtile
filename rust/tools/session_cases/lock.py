"""Headless ext-session-lock-v1, spoofed unlock, IPC gate, and blanking pixel check."""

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

LOCK_ERR_INVALID_UNLOCK = 1
LOCK_SURFACE_ERR_INVALID_SERIAL = 3
GREEN = 0xFF00FF00
CYAN = 0xFF00FFFF
# 0.1 * 255 = 25.5 -> Pixman renders 0x19 or 0x1a for dark blue/red blanking rects.
LOCKED_COLORS = {(0xFF000019, 0xFF000019), (0xFF00001A, 0xFF00001A)}
CRASHED_COLORS = {(0xFF190000, 0xFF190000), (0xFF1A0000, 0xFF1A0000)}


class _Wl:
    """Minimal raw Wayland wire client for session-lock, SHM window, and vkbd checks."""

    def __init__(self, sock_path):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(5)
        self.buf = bytearray()
        self.next_id = 2
        self.globals = {}
        self.events = []
        self.sock.connect(str(sock_path))
        try:
            self.reg = self._alloc()
            self._send(1, 1, struct.pack("=I", self.reg))
            self.sync()
        except BaseException:
            self.sock.close()
            raise

    def _alloc(self):
        oid = self.next_id
        self.next_id += 1
        return oid

    def _send(self, oid, op, payload=b"", fd=None):
        msg = struct.pack("=II", oid, ((len(payload) + 8) << 16) | op) + payload
        if fd is None:
            self.sock.sendall(msg)
        else:
            anc = [(socket.SOL_SOCKET, socket.SCM_RIGHTS, array.array("i", [fd]))]
            session.require(self.sock.sendmsg([msg], anc) == len(msg), "short sendmsg")

    def bind(self, iface, ver=None):
        session.require(iface in self.globals, f"missing global {iface}")
        name, avail = self.globals[iface]
        use = avail if ver is None else min(ver, avail)
        oid = self._alloc()
        self._send(
            self.reg,
            0,
            struct.pack("=I", name) + session.wl_string(iface) + struct.pack("=II", use, oid),
        )
        return oid

    def _pump_one(self, on_event=None):
        while len(self.buf) < 8:
            chunk = self.sock.recv(4096)
            session.require(bool(chunk), "server closed connection")
            self.buf.extend(chunk)
        oid, hdr = struct.unpack_from("=II", self.buf, 0)
        size, op = hdr >> 16, hdr & 0xFFFF
        while len(self.buf) < size:
            chunk = self.sock.recv(4096)
            session.require(bool(chunk), "server closed connection")
            self.buf.extend(chunk)
        body = bytes(self.buf[8:size])
        del self.buf[:size]
        if oid == 1 and op == 0:
            err_oid, code, slen = struct.unpack_from("=III", body, 0)
            msg = body[12 : 12 + slen - 1].decode(errors="replace")
            return ("error", err_oid, code, msg)
        if oid == self.reg and op == 0:
            name, slen = struct.unpack_from("=II", body, 0)
            iface = body[8 : 8 + slen - 1].decode()
            ver = struct.unpack_from("=I", body, 8 + ((slen + 3) & ~3))[0]
            self.globals[iface] = (name, ver)
        ev = (oid, op, body)
        self.events.append(ev)
        if on_event is not None:
            on_event(*ev)
        return ev

    def sync(self, on_event=None, allow_error=False):
        cb = self._alloc()
        self._send(1, 0, struct.pack("=I", cb))
        while True:
            ev = self._pump_one(on_event)
            if ev[0] == "error":
                if allow_error:
                    return ev
                raise RuntimeError(f"wl_display error: {ev}")
            if ev[0] == cb and ev[1] == 0:
                return None

    def make_shm_buf(self, shm, w, h, argb):
        size = w * h * 4
        fd = os.memfd_create("qtile-lock-e2e", os.MFD_CLOEXEC)
        try:
            os.ftruncate(fd, size)
            os.write(fd, struct.pack("=I", argb) * (w * h))
            pool = self._alloc()
            self._send(shm, 0, struct.pack("=Ii", pool, size), fd=fd)
        finally:
            os.close(fd)
        buf = self._alloc()
        self._send(pool, 0, struct.pack("=IiiiiI", buf, 0, w, h, w * 4, 0))
        return buf

    def map_toplevel(self, color):
        comp = self.bind("wl_compositor", 4)
        shm = self.bind("wl_shm", 1)
        wm = self.bind("xdg_wm_base", 2)
        seat = self.bind("wl_seat", 5)
        kb = self._alloc()
        self._send(seat, 1, struct.pack("=I", kb))
        surf = self._alloc()
        self._send(comp, 0, struct.pack("=I", surf))
        xdg = self._alloc()
        self._send(wm, 2, struct.pack("=II", xdg, surf))
        top = self._alloc()
        self._send(xdg, 1, struct.pack("=I", top))
        self._send(surf, 6)
        serials = []

        def on_ev(oid, op, body):
            if oid == xdg and op == 0:
                serials.append(struct.unpack_from("=I", body, 0)[0])

        self.sync(on_ev)
        session.require(bool(serials), "missing xdg_surface.configure")
        buf = self.make_shm_buf(shm, 800, 600, color)
        self._send(xdg, 4, struct.pack("=I", serials[-1]))
        self._send(surf, 1, struct.pack("=Iii", buf, 0, 0))
        self._send(surf, 9, struct.pack("=iiii", 0, 0, 800, 600))
        self._send(surf, 6)
        self.sync()
        return kb, surf

    def lock(self):
        mgr = self.bind("ext_session_lock_manager_v1", 1)
        lock = self._alloc()
        self._send(mgr, 1, struct.pack("=I", lock))
        return lock

    def wait_lock_reply(self, lock, timeout=5, before_sync=False):
        cb = self._alloc()
        self._send(1, 0, struct.pack("=I", cb))
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            ev = self._pump_one()
            if ev[0] == "error":
                raise RuntimeError(f"unexpected protocol error: {ev}")
            if ev[0] == lock and ev[1] in (0, 1):
                return "locked" if ev[1] == 0 else "finished"
            if before_sync and ev[0] == cb and ev[1] == 0:
                raise RuntimeError("neither locked nor finished received before wl_display.sync done")
        raise RuntimeError("timed out waiting for locked/finished event")

    def close(self):
        self.sock.close()


def _ipc_call(env, name, selectors, fn, args=()):
    sock_path = os.path.join(env["XDG_CACHE_HOME"], "qtile", f"qtilesocket.{name}")
    req = [selectors, fn, list(args), {}, True]
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
        s.settimeout(5)
        s.connect(sock_path)
        s.sendall(json.dumps(req).encode())
        s.shutdown(socket.SHUT_WR)
        data = bytearray()
        while chunk := s.recv(4096):
            data.extend(chunk)
    return json.loads(data.decode())


def _subscribe(env, name, *events):
    sock_path = os.path.join(env["XDG_CACHE_HOME"], "qtile", f"qtilesocket.{name}")
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(5)
    s.connect(sock_path)
    req = [[], "subscribe", list(events), {}, True]
    s.sendall(json.dumps(req).encode())
    s.shutdown(socket.SHUT_WR)
    buf = b""
    while b"\n" not in buf:
        buf += s.recv(4096)
    ack, rest = buf.split(b"\n", 1)
    session.require(json.loads(ack).get("ok") is True, f"subscribe failed: {ack!r}")
    return s, rest


def _read_event(sock, buf, expected, timeout=5):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        while b"\n" in buf:
            line, buf = buf.split(b"\n", 1)
            msg = json.loads(line)
            if msg.get("event") == expected:
                return buf
        chunk = sock.recv(4096)
        session.require(bool(chunk), f"EOF waiting for event {expected}")
        buf += chunk
    raise RuntimeError(f"timed out waiting for event {expected}")


def _wait_frame_in(srv_log, after_seq, allowed, timeout=5):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        frames = session.parse_frames(session.read_log(srv_log))
        if frames and frames[-1][0] > after_seq and frames[-1][1:] in allowed:
            return frames[-1]
        time.sleep(0.02)
    frames = session.parse_frames(session.read_log(srv_log))
    raise RuntimeError(
        f"timed out waiting for {sorted((hex(a), hex(b)) for a, b in allowed)} after {after_seq}: "
        f"{[(s, hex(a), hex(b)) for s, a, b in frames]}"
    )


def _check_ipc_gate(env, name):
    session.require(_ipc_call(env, name, [["core", None]], "session_lock_status") == [0, True], "lock status")
    session.require(_ipc_call(env, name, [["core", None]], "flush")[0] == 0, "core.flush")
    session.require(_ipc_call(env, name, [["core", None]], "change_vt", [2]) == [0, False], "core.change_vt")
    session.require(_ipc_call(env, name, [], "commands")[0] == 0, "root.commands")
    session.require(_ipc_call(env, name, [["core", None]], "commands")[0] == 0, "core.commands")
    for sel, fn in (([], "status"), ([], "windows"), ([], "get_groups"), ([], "next_layout")):
        status, msg = _ipc_call(env, name, sel, fn)
        session.require(status == 1 and "locked" in str(msg), f"expected lock reject for {fn}: {[status, msg]}")


def _maybe_run_c_client(env, name):
    wl_clients = session.ROOT / "tools" / "wl-clients"
    if not wl_clients.exists():
        return
    clients_dir = session.ROOT / "tmp" / "clients"
    try:
        subprocess.run([str(wl_clients), "build"], cwd=session.ROOT, check=True, timeout=60)
        bin_path = clients_dir / "session-lock"
        if bin_path.exists():
            proc = subprocess.run(
                [str(bin_path)],
                env=dict(env, WAYLAND_DISPLAY=name),
                input="lock\nunlock\nquit\n",
                text=True,
                capture_output=True,
                timeout=10,
                check=False,
            )
            session.require(proc.returncode == 0, f"session-lock C client failed: {proc.stdout} {proc.stderr}")
    finally:
        if clients_dir.exists():
            shutil.rmtree(clients_dir, ignore_errors=True)


def headless_lock(directory, binary):
    cache, env = session.private_env(directory)
    with tempfile.TemporaryFile("a+b") as srv_log:
        with session.server(dict(env, WAYLAND_DEBUG="server"), binary, stderr=srv_log) as (name, sock_path, _):
            info = session.inspect(env, name)
            session.require(
                re.search(r"interface:\s*'ext_session_lock_manager_v1',\s*version:\s*1", info) is not None,
                f"missing ext_session_lock_manager_v1 v1:\n{info}",
            )
            _maybe_run_c_client(env, name)
            sub_sock, sub_buf = _subscribe(env, name, "locked", "unlocked")
            normal = _Wl(sock_path)
            locker = _Wl(sock_path)
            spoof = _Wl(sock_path)
            spoof2 = _Wl(sock_path)
            vk_cli = _Wl(sock_path)
            crasher = _Wl(sock_path)
            after_crash = _Wl(sock_path)
            try:
                normal_kb, _ = normal.map_toplevel(GREEN)
                f_green = _wait_frame_in(srv_log, 0, {(GREEN, GREEN)})
                session.require(
                    _ipc_call(env, name, [["core", None]], "session_lock_status") == [0, False],
                    "expected unlocked status",
                )

                lock_a = locker.lock()
                session.require(locker.wait_lock_reply(lock_a, before_sync=True) == "locked", "lock A rejected")
                f_locked = _wait_frame_in(srv_log, f_green[0], LOCKED_COLORS)
                sub_buf = _read_event(sub_sock, sub_buf, "locked")
                _check_ipc_gate(env, name)

                # Spoofed unlock_and_destroy from a rejected lock must post InvalidUnlock and keep lock.
                lock_b = spoof.lock()
                session.require(spoof.wait_lock_reply(lock_b) == "finished", "lock B should finish")
                spoof._send(lock_b, 2)
                err_b = spoof.sync(allow_error=True)
                session.require(
                    err_b is not None and err_b[2] == LOCK_ERR_INVALID_UNLOCK,
                    f"expected InvalidUnlock from spoofed client, got {err_b}",
                )
                session.require(
                    _ipc_call(env, name, [["core", None]], "session_lock_status") == [0, True],
                    "spoofed client unlocked session",
                )

                # Spoofed get_lock_surface must stay inert and out of locked_outputs.
                lock_c = spoof2.lock()
                session.require(spoof2.wait_lock_reply(lock_c) == "finished", "lock C should finish")
                s2_comp = spoof2.bind("wl_compositor", 4)
                s2_out = spoof2.bind("wl_output", 4)
                s2_surf = spoof2._alloc()
                spoof2._send(s2_comp, 0, struct.pack("=I", s2_surf))
                inert_ls = spoof2._alloc()
                spoof2._send(lock_c, 1, struct.pack("=III", inert_ls, s2_surf, s2_out))
                spoof2._send(inert_ls, 1, struct.pack("=I", 1234))
                err_c = spoof2.sync(allow_error=True)
                session.require(
                    err_c is not None and err_c[2] == LOCK_SURFACE_ERR_INVALID_SERIAL,
                    f"expected InvalidSerial on inert lock surface, got {err_c}",
                )

                # Real locker can still bind a lock surface on the output and receive virtual keys.
                comp = locker.bind("wl_compositor", 4)
                shm = locker.bind("wl_shm", 1)
                out = locker.bind("wl_output", 4)
                seat = locker.bind("wl_seat", 5)
                lock_kb = locker._alloc()
                locker._send(seat, 1, struct.pack("=I", lock_kb))
                wl_surf = locker._alloc()
                locker._send(comp, 0, struct.pack("=I", wl_surf))
                ls = locker._alloc()
                locker._send(lock_a, 1, struct.pack("=III", ls, wl_surf, out))
                cfgs = []

                def on_lock_ev(oid, op, body):
                    if oid == ls and op == 0:
                        cfgs.append(struct.unpack_from("=III", body, 0))

                locker.sync(on_lock_ev)
                session.require(bool(cfgs), "lock surface missing configure")
                serial, w, h = cfgs[-1]
                buf = locker.make_shm_buf(shm, w, h, CYAN)
                locker._send(ls, 1, struct.pack("=I", serial))
                locker._send(wl_surf, 1, struct.pack("=Iii", buf, 0, 0))
                locker._send(wl_surf, 9, struct.pack("=iiii", 0, 0, w, h))
                locker._send(wl_surf, 6)
                locker.sync()
                f_cyan = _wait_frame_in(srv_log, f_locked[0], {(CYAN, CYAN)})

                vkm = vk_cli.bind("zwp_virtual_keyboard_manager_v1", 1)
                vk_seat = vk_cli.bind("wl_seat", 1)
                vk = vk_cli._alloc()
                vk_cli._send(vkm, 0, struct.pack("=II", vk_seat, vk))
                fd = os.memfd_create("qtile-lock-vk", os.MFD_CLOEXEC)
                try:
                    os.write(fd, session.VK_KEYMAP)
                    vk_cli._send(vk, 0, struct.pack("=II", 1, len(session.VK_KEYMAP)), fd=fd)
                finally:
                    os.close(fd)
                vk_cli._send(vk, 1, struct.pack("=III", 1, 30, 1))
                vk_cli._send(vk, 1, struct.pack("=III", 2, 30, 0))
                vk_cli.sync()
                locker.sync()
                normal.sync()
                lock_keys = [
                    struct.unpack_from("=IIII", b, 0)[2:4]
                    for o, op, b in locker.events
                    if o == lock_kb and op == 3
                ]
                normal_keys = [
                    ev for ev in normal.events if ev[0] == normal_kb and ev[1] == 3
                ]
                session.require((30, 1) in lock_keys and (30, 0) in lock_keys, f"lock missed vkbd keys: {lock_keys}")
                session.require(not normal_keys, f"normal window received keys while locked: {normal_keys}")

                # Clean unlock restores the green window and emits unlocked.
                locker._send(lock_a, 2)
                locker.sync()
                sub_buf = _read_event(sub_sock, sub_buf, "unlocked")
                f_restored = _wait_frame_in(srv_log, f_cyan[0], {(GREEN, GREEN)})
                session.require(_ipc_call(env, name, [], "status") == [0, "OK"], "status after unlock")

                # Crash without unlocking enters Crashed (dark red) and rejects new locks.
                lock_d = crasher.lock()
                session.require(crasher.wait_lock_reply(lock_d) == "locked", "lock D rejected")
                f_relock = _wait_frame_in(srv_log, f_restored[0], LOCKED_COLORS)
                crasher.close()
                f_crashed = _wait_frame_in(srv_log, f_relock[0], CRASHED_COLORS)
                _check_ipc_gate(env, name)
                lock_e = after_crash.lock()
                session.require(after_crash.wait_lock_reply(lock_e) == "finished", "lock E accepted after crash")
            finally:
                for cli in (normal, locker, spoof, spoof2, vk_cli, crasher, after_crash):
                    cli.close()
                sub_sock.close()
    session.require(list(directory.iterdir()) == [cache], "unexpected runtime files")
    print(
        f"Headless lock passed (locked={f_locked[1]:#010x}, crashed={f_crashed[1]:#010x}, "
        "spoofed unlock/surface rejected, vkbd routed only to lock surface, IPC gated)"
    )


CASES = {
    ("headless", "lock"): headless_lock,
}
