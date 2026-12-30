"""Headless end-to-end check for zwlr_output_power_manager_v1 (v1)."""

import json
import socket
import struct
import subprocess
import sys
import tempfile
import time

MODE_OFF = 0
MODE_ON = 1


def _read_exact(sock, count):
    data = bytearray()
    while len(data) < count:
        chunk = sock.recv(count - len(data))
        if not chunk:
            raise RuntimeError("unexpected EOF from compositor")
        data.extend(chunk)
    return bytes(data)


def _decode_str(body, offset=0):
    (size,) = struct.unpack_from("=I", body, offset)
    return body[offset + 4 : offset + 4 + size - 1].decode()


class _OpmClient:
    def __init__(self, sock_path, wl_string):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(5)
        self.wl_string = wl_string
        self.next_id = 2
        self.globals = {}
        self.outputs = {}
        self.power_objs = {}
        self.modes = {}
        self.failed = set()
        self.sock.connect(str(sock_path))
        try:
            self.reg = self._alloc()
            self._send(1, 1, struct.pack("=I", self.reg))
            self.sync()
            mgr_name, mgr_ver = self.globals["zwlr_output_power_manager_v1"]
            if mgr_ver != 1:
                raise RuntimeError(f"expected OPM v1, got v{mgr_ver}")
            self.mgr = self._alloc()
            self._bind(mgr_name, "zwlr_output_power_manager_v1", 1, self.mgr)
            for out_name, out_ver in sorted(self.globals.get("wl_output", [])):
                oid = self._alloc()
                self._bind(out_name, "wl_output", min(out_ver, 4), oid)
                self.outputs[oid] = None
            self.sync()
            self.names = {name: oid for oid, name in self.outputs.items()}
        except BaseException:
            self.sock.close()
            raise

    def _alloc(self):
        oid, self.next_id = self.next_id, self.next_id + 1
        return oid

    def _send(self, oid, opcode, payload=b""):
        msg = struct.pack("=II", oid, ((len(payload) + 8) << 16) | opcode) + payload
        self.sock.sendall(msg)

    def _bind(self, name, iface, version, oid):
        body = struct.pack("=I", name) + self.wl_string(iface) + struct.pack("=II", version, oid)
        self._send(self.reg, 0, body)

    def sync(self):
        cb = self._alloc()
        self._send(1, 0, struct.pack("=I", cb))
        while True:
            oid, size_op = struct.unpack("=II", _read_exact(self.sock, 8))
            opcode, size = size_op & 0xFFFF, size_op >> 16
            body = _read_exact(self.sock, size - 8) if size > 8 else b""
            if oid == cb and opcode == 0:
                return
            if oid == self.reg and opcode == 0:
                (gname,) = struct.unpack_from("=I", body, 0)
                iface = _decode_str(body, 4)
                off = 8 + ((struct.unpack_from("=I", body, 4)[0] + 3) & ~3)
                (ver,) = struct.unpack_from("=I", body, off)
                if iface == "wl_output":
                    self.globals.setdefault("wl_output", []).append((gname, ver))
                else:
                    self.globals[iface] = (gname, ver)
            elif oid in self.outputs and opcode == 4:
                self.outputs[oid] = _decode_str(body, 0)
            elif oid in self.power_objs and opcode == 0:
                self.modes[self.power_objs[oid]] = struct.unpack_from("=I", body, 0)[0]
            elif oid in self.power_objs and opcode == 1:
                self.failed.add(self.power_objs[oid])
            elif oid == 1 and opcode == 0:
                (code,) = struct.unpack_from("=I", body, 4)
                raise RuntimeError(f"wayland error {code}: {_decode_str(body, 8)}")

    def bind_power(self, out_name):
        pid = self._alloc()
        self._send(self.mgr, 0, struct.pack("=II", pid, self.names[out_name]))
        self.power_objs[pid] = out_name
        return pid

    def set_mode(self, pid, mode):
        self._send(pid, 0, struct.pack("=I", mode))


def _check_opm_global(env, name, s):
    probe_env = dict(env, WAYLAND_DISPLAY=name)
    probe_env.pop("WAYLAND_DEBUG", None)
    out = subprocess.run(
        ["wayland-info"], env=probe_env, capture_output=True, text=True, timeout=5, check=True
    ).stdout
    seen = {}
    for iface, ver in s.INTERFACE_RE.findall(out):
        seen.setdefault(iface, []).append(int(ver))
    s.require(
        seen.get("zwlr_output_power_manager_v1") == [1],
        f"opm global: {seen.get('zwlr_output_power_manager_v1')}",
    )


def _wait_window(s, binary, env, name, timeout=5.0):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        wins = json.loads(s.cmd_obj(binary, env, name, "-o", "root", "-f", "windows"))
        if wins:
            return wins[0]
        time.sleep(0.05)
    raise RuntimeError("timed out waiting for foot window to map")


def output_power_check(directory, binary):
    s = sys.modules["__main__"]
    cache, env = s.private_env(directory)
    with s.server(env, binary) as (name, sock_path, _):
        _check_opm_global(env, name, s)
        a = _OpmClient(sock_path, s.wl_string)
        b = _OpmClient(sock_path, s.wl_string)
        try:
            try:
                pa = a.bind_power(name)
                a.sync()
                s.require(a.modes.get(name) == MODE_ON and name not in a.failed, f"init: {a.modes}")
                b.bind_power(name)
                b.sync()
                s.require(name in b.failed, "duplicate controller did not receive failed")
                a.set_mode(pa, MODE_OFF)
                a.sync()
                s.require(a.modes.get(name) == MODE_OFF, f"expected OFF: {a.modes}")
                a.set_mode(pa, MODE_ON)
                a.sync()
                s.require(a.modes.get(name) == MODE_ON, f"expected ON: {a.modes}")
            finally:
                a.sock.close()
            deadline = time.monotonic() + 2.0
            while True:
                b.failed.clear()
                b.modes.clear()
                pb2 = b.bind_power(name)
                b.sync()
                if name not in b.failed and b.modes.get(name) == MODE_ON:
                    break
                if time.monotonic() >= deadline:
                    s.require(False, f"rebind failed: modes={b.modes}, failed={b.failed}")
                time.sleep(0.02)
            b.set_mode(pb2, MODE_OFF)
            b.sync()
            s.require(b.modes.get(name) == MODE_OFF, "rebound OFF failed")
        finally:
            b.sock.close()

    cfg = directory / "dual.toml"
    cfg.write_text(
        "[[screen]]\nwidth = 800\nheight = 600\n"
        "[[screen]]\nwidth = 1024\nheight = 768\n"
        '[[group]]\nname = "a"\n[[group]]\nname = "b"\n[[layout]]\ntype = "max"\n'
    )
    with tempfile.TemporaryFile("a+b") as srv_log, tempfile.TemporaryFile("a+b") as cli_log:
        with s.server(env, binary, stderr=srv_log, config=cfg) as (name, sock_path, _):
            _check_opm_global(env, name, s)
            stop = cache / "stop"
            wait_sh = 'while [ ! -e "$1" ]; do sleep 0.05; done'
            cmd = [
                s.find_foot(env),
                "--config=/dev/null",
                "--title=opm-persist",
                "sh",
                "-c",
                wait_sh,
                "sh",
                str(stop),
            ]
            c = _OpmClient(sock_path, s.wl_string)
            try:
                with s.launch_foot(cmd, env, name, cli_log, srv_log, stop):
                    before = _wait_window(s, binary, env, name)
                    groups_before = json.loads(
                        s.cmd_obj(binary, env, name, "-o", "root", "-f", "get_groups")
                    )
                    name2 = f"{name}-2"
                    s.require(sorted(c.names) == sorted([name, name2]), f"outputs: {c.names}")
                    p1 = c.bind_power(name)
                    p2 = c.bind_power(name2)
                    c.sync()
                    s.require(c.modes == {name: MODE_ON, name2: MODE_ON}, f"dual init: {c.modes}")
                    c.set_mode(p1, MODE_OFF)
                    c.set_mode(p2, MODE_OFF)
                    c.sync()
                    s.require(c.modes == {name: MODE_OFF, name2: MODE_OFF}, f"dual off: {c.modes}")
                    c.set_mode(p1, MODE_ON)
                    c.sync()
                    s.require(c.modes == {name: MODE_ON, name2: MODE_OFF}, f"single on: {c.modes}")
                    c.set_mode(p2, MODE_ON)
                    c.sync()
                    s.require(c.modes == {name: MODE_ON, name2: MODE_ON}, f"dual on: {c.modes}")
                    after = _wait_window(s, binary, env, name)
                    keys = ("id", "name", "x", "y", "width", "height")
                    s.require(
                        [after[k] for k in keys] == [before[k] for k in keys],
                        f"window changed: {before} -> {after}",
                    )
                    groups_after = json.loads(
                        s.cmd_obj(binary, env, name, "-o", "root", "-f", "get_groups")
                    )
                    s.require(groups_after == groups_before, "groups changed")
                    screens = json.loads(
                        s.cmd_obj(binary, env, name, "-o", "root", "-f", "get_screens")
                    )
                    s.require(len(screens) == 2, "screens changed")
            finally:
                c.sock.close()
    s.require(set(directory.iterdir()) == {cache, cfg}, "unexpected runtime files")
    print("Headless output-power passed (v1, off/on, duplicate, reconnect, dual, window)")


CASES = {("headless", "output-power"): output_power_check}
