"""Headless end-to-end check for zwlr_gamma_control_manager_v1 (v1)."""

import os
import socket
import struct
import subprocess
import sys
import time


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


class _GammaClient:
    def __init__(self, sock_path, wl_string):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(5)
        self.wl_string = wl_string
        self.next_id = 2
        self.globals = {}
        self.outputs = []
        self.controls = set()
        self.sizes = {}
        self.failed = set()
        self.sock.connect(str(sock_path))
        try:
            self.reg = self._alloc()
            self._send(1, 1, struct.pack("=I", self.reg))
            self.sync()
            mgr_name, mgr_ver = self.globals["zwlr_gamma_control_manager_v1"]
            if mgr_ver != 1:
                raise RuntimeError(f"expected gamma-control v1, got v{mgr_ver}")
            self.mgr = self._alloc()
            self._bind(mgr_name, "zwlr_gamma_control_manager_v1", 1, self.mgr)
            for out_name, out_ver in sorted(self.globals.get("wl_output", [])):
                oid = self._alloc()
                self._bind(out_name, "wl_output", min(out_ver, 4), oid)
                self.outputs.append(oid)
            self.sync()
        except BaseException:
            self.sock.close()
            raise

    def _alloc(self):
        oid, self.next_id = self.next_id, self.next_id + 1
        return oid

    def _send(self, oid, opcode, payload=b""):
        msg = struct.pack("=II", oid, ((len(payload) + 8) << 16) | opcode) + payload
        self.sock.sendall(msg)

    def _send_fd(self, oid, opcode, fd):
        msg = struct.pack("=II", oid, (8 << 16) | opcode)
        self.sock.sendmsg([msg], [(socket.SOL_SOCKET, socket.SCM_RIGHTS, struct.pack("=i", fd))])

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
            elif oid in self.controls:
                if opcode == 0 and len(body) == 4:
                    self.sizes[oid] = struct.unpack_from("=I", body, 0)[0]
                elif opcode == 1:
                    self.failed.add(oid)
            elif oid == 1 and opcode == 0:
                (code,) = struct.unpack_from("=I", body, 4)
                raise RuntimeError(f"wayland error {code}: {_decode_str(body, 8)}")

    def get_control(self, output_idx=0):
        gid = self._alloc()
        self.controls.add(gid)
        self._send(self.mgr, 0, struct.pack("=II", gid, self.outputs[output_idx]))
        return gid

    def set_gamma(self, gid, fd):
        self._send_fd(gid, 0, fd)

    def destroy(self, gid):
        self._send(gid, 1)


def _check_gamma_global(env, name, s):
    probe_env = dict(env, WAYLAND_DISPLAY=name)
    probe_env.pop("WAYLAND_DEBUG", None)
    out = subprocess.run(
        ["wayland-info"], env=probe_env, capture_output=True, text=True, timeout=5, check=True
    ).stdout
    seen = {}
    for iface, ver in s.INTERFACE_RE.findall(out):
        seen.setdefault(iface, []).append(int(ver))
    s.require(
        seen.get("zwlr_gamma_control_manager_v1") == [1],
        f"gamma global: {seen.get('zwlr_gamma_control_manager_v1')}",
    )


def gamma_check(directory, binary):
    s = sys.modules["__main__"]
    cache, env = s.private_env(directory)
    with s.server(env, binary) as (name, sock_path, proc):
        _check_gamma_global(env, name, s)
        base_fds = s.proc_fd_count(proc.pid)
        c = _GammaClient(sock_path, s.wl_string)
        r_pipe, w_pipe = os.pipe()
        bad_memfd = os.memfd_create("qtile-gamma-bad", os.MFD_CLOEXEC)
        try:
            os.write(bad_memfd, b"\x00\x01\x02")
            g1 = c.get_control(0)
            c.sync()
            s.require(g1 in c.failed and g1 not in c.sizes, f"expected failed: {c.sizes}")

            # Malformed fds (silent pipe, truncated memfd) must never block or leak fds.
            t0 = time.monotonic()
            for _ in range(4):
                c.set_gamma(g1, r_pipe)
                c.set_gamma(g1, bad_memfd)
            c.sync()
            s.require(time.monotonic() - t0 < 1.0, "compositor blocked on silent pipe fd")
            c.destroy(g1)

            g2 = c.get_control(0)
            c.sync()
            s.require(g2 in c.failed and g2 not in c.sizes, "second control did not fail")
            c.destroy(g2)
            c.sync()
        finally:
            os.close(r_pipe)
            os.close(w_pipe)
            os.close(bad_memfd)
            c.sock.close()
        s.wait_until(
            proc,
            None,
            2,
            f"fd count return to {base_fds}",
            lambda: s.proc_fd_count(proc.pid) <= base_fds,
        )
        status = s.cmd_obj(binary, env, name, "-o", "root", "-f", "status").strip()
        s.require(status == "OK", f"unexpected status after gamma check: {status!r}")
    s.require(set(directory.iterdir()) == {cache}, "unexpected runtime files")
    print("Headless gamma passed (v1, headless failed, silent-pipe/truncated fd non-blocking)")


CASES = {("headless", "gamma"): gamma_check}
