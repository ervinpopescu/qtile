"""Headless and nested XCursor + wp_cursor_shape_manager_v1 session checks."""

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

SHAPES = (
    ("crosshair", 8),
    ("text", 9),
    ("wait", 6),
    ("help", 3),
    ("grab", 16),
)
WINDOW_ARGB = 0xFF606060
WINDOW_SAMPLE = (200, 150)  # (w / 4, h / 4) on default 800x600 output.
OUTSIDE_POINT = (500, 500)


class _CursorWireClient:
    """Minimal Wayland client speaking wp_cursor_shape_manager_v1 and virtual pointer."""

    def __init__(self, sock_path, shape_id):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(5)
        self.buf = bytearray()
        self.next_id = 2
        self.start = time.monotonic()
        self.shape_id = shape_id
        self.wm = None
        self.ptr_id = None
        self.shape_dev = None
        self.xdg_surf = None
        self.pending_cfg = None
        self.entered = False
        self.errors = []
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
                ("xdg_wm_base", 1),
                ("wl_seat", 1),
                ("wp_cursor_shape_manager_v1", 2),
                ("zwlr_virtual_pointer_manager_v1", 2),
            ):
                session.require(
                    iface in globals_map and globals_map[iface][1] >= need,
                    f"missing {iface} >= v{need}: {globals_map.get(iface)}",
                )
            self.comp, self.shm, self.wm, self.seat, self.csm, self.vpm = (
                self._alloc() for _ in range(6)
            )
            for iface, oid, ver in (
                ("wl_compositor", self.comp, 4),
                ("wl_shm", self.shm, 1),
                ("xdg_wm_base", self.wm, 1),
                ("wl_seat", self.seat, 1),
                ("wp_cursor_shape_manager_v1", self.csm, 1),
                ("zwlr_virtual_pointer_manager_v1", self.vpm, 2),
            ):
                self._bind(reg, globals_map[iface][0], iface, ver, oid)
            self.ptr_id = self._alloc()
            self._send(self.seat, 0, struct.pack("=I", self.ptr_id))
            self.shape_dev = self._alloc()
            self._send(self.csm, 1, struct.pack("=II", self.shape_dev, self.ptr_id))
            self.vp = self._alloc()
            self._send(self.vpm, 0, struct.pack("=II", self.seat, self.vp))
            self.surf = self._alloc()
            self._send(self.comp, 0, struct.pack("=I", self.surf))
            self.xdg_surf = self._alloc()
            self._send(self.wm, 2, struct.pack("=II", self.xdg_surf, self.surf))
            self.top = self._alloc()
            self._send(self.xdg_surf, 1, struct.pack("=I", self.top))
            self._send(self.top, 7, struct.pack("=ii", 300, 300))
            self._send(self.top, 8, struct.pack("=ii", 300, 300))
            self._send(self.surf, 6)
            self._sync()
            self.wl_buf = self._make_shm_buffer(300, 300, WINDOW_ARGB)
            self._send(self.surf, 1, struct.pack("=Iii", self.wl_buf, 0, 0))
            self._send(self.surf, 9, struct.pack("=iiii", 0, 0, 300, 300))
            self._send(self.surf, 6)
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

    def _make_shm_buffer(self, w, h, argb):
        stride = w * 4
        size = stride * h
        fd = os.memfd_create("qtile-cursor-e2e", os.MFD_CLOEXEC)
        try:
            row = struct.pack("=I", argb) * w
            for _ in range(h):
                os.write(fd, row)
            pool = self._alloc()
            self._send(self.shm, 0, struct.pack("=Ii", pool, size), fd=fd)
        finally:
            os.close(fd)
        wl_buf = self._alloc()
        self._send(pool, 0, struct.pack("=IiiiiI", wl_buf, 0, w, h, stride, 0))
        return wl_buf

    def _handle_event(self, oid, op, body):
        if oid == 1 and op == 0:
            self.errors.append(body)
            raise RuntimeError(f"wl_display error: {body!r}")
        if oid == self.wm and op == 0:
            self._send(self.wm, 3, body[:4])
        elif oid == self.xdg_surf and op == 0:
            self.pending_cfg = struct.unpack_from("=I", body, 0)[0]
            self._send(self.xdg_surf, 4, struct.pack("=I", self.pending_cfg))
            self._send(self.surf, 6)
        elif oid == self.ptr_id and op == 0:
            serial = struct.unpack_from("=I", body, 0)[0]
            self.entered = True
            self._send(self.shape_dev, 1, struct.pack("=II", serial, self.shape_id))

    def _sync(self, extra=None):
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
                if extra is not None:
                    extra(oid, op, body)
                self._handle_event(oid, op, body)
                if oid == cb and op == 0:
                    return
            chunk = self.sock.recv(4096)
            session.require(bool(chunk), "server closed connection")
            self.buf.extend(chunk)

    def move(self, x, y, width=800, height=600):
        t = int((time.monotonic() - self.start) * 1000) & 0xFFFFFFFF
        self._send(self.vp, 1, struct.pack("=IIIII", t, x, y, width, height))
        self._send(self.vp, 4)
        self._sync()

    def close(self):
        self.sock.close()


def _parse_frames(srv_log):
    srv_log.seek(0)
    text = srv_log.read().decode("utf-8", errors="replace")
    return [
        (int(m.group(1)), int(m.group(2), 16), int(m.group(3), 16))
        for m in re.finditer(r"qtile: frame (\d+) (0x[0-9a-fA-F]+) (0x[0-9a-fA-F]+)", text)
    ]


def _wait_pixel(srv_log, pred, desc, min_seq=0, timeout=5):
    deadline = time.monotonic() + timeout
    while True:
        frames = _parse_frames(srv_log)
        if frames and frames[-1][0] > min_seq and pred(frames[-1][1]):
            return frames[-1]
        session.require(time.monotonic() < deadline, f"timed out waiting for {desc}; frames={frames[-5:]}")
        time.sleep(0.03)


def _wait_shape(binary, env, name, expected, timeout=5):
    deadline = time.monotonic() + timeout
    last = None
    while True:
        last = session.cmd_obj(binary, env, name, "-o", "core", "-f", "get_cursor_shape_v1").strip()
        if last == expected:
            return
        session.require(time.monotonic() < deadline, f"expected shape {expected!r}, got {last!r}")
        time.sleep(0.03)


def _run_c_cursor_shape(directory, binary, env, name, c_bin, srv_log):
    proc = subprocess.Popen(
        [str(c_bin)],
        env=dict(env, WAYLAND_DISPLAY=name),
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        assert proc.stdin is not None and proc.stdout is not None
        vp = pointer._VirtualPointer(directory / name)
        try:
            for shape_name, _ in SHAPES:
                proc.stdin.write(f"{shape_name}\n")
                proc.stdin.flush()
                reply = proc.stdout.readline().strip()
                session.require(reply == "OK", f"cursor-shape client failed: {reply!r}")
                vp.move(OUTSIDE_POINT[0], OUTSIDE_POINT[1], 800, 600)
                _wait_shape(binary, env, name, "default")
                win_seq = 0
                if shape_name == "crosshair":
                    win_seq = _wait_pixel(
                        srv_log, lambda p: p == WINDOW_ARGB, "window pixel before cursor move"
                    )[0]
                vp.move(WINDOW_SAMPLE[0], WINDOW_SAMPLE[1], 800, 600)
                _wait_shape(binary, env, name, shape_name)
                if shape_name == "crosshair":
                    _check_cursor_pixels(binary, env, name, srv_log, win_seq)
        finally:
            vp.close()
        proc.stdin.write("quit\n")
        proc.stdin.flush()
        proc.wait(timeout=5)
    finally:
        if proc.poll() is None:
            proc.terminate()
            proc.wait(timeout=5)


def _check_cursor_pixels(binary, env, name, srv_log, win_seq):
    cur = _wait_pixel(srv_log, lambda p: p != WINDOW_ARGB, "cursor pixel over window", min_seq=win_seq)
    session.cmd_obj(binary, env, name, "-o", "core", "-f", "hide_cursor")
    hid = _wait_pixel(
        srv_log, lambda p: p == WINDOW_ARGB, "window pixel after hide_cursor", min_seq=cur[0]
    )
    session.cmd_obj(binary, env, name, "-o", "core", "-f", "unhide_cursor")
    _wait_pixel(
        srv_log, lambda p: p != WINDOW_ARGB, "cursor pixel after unhide_cursor", min_seq=hid[0]
    )


def headless_cursor(directory, binary):
    cache, env = session.private_env(directory)
    empty_icons = cache / "empty-icons"
    empty_icons.mkdir(mode=0o700)
    # Force fallback arrow for deterministic pixel assertions across CI and local icon themes.
    env = dict(env, XCURSOR_PATH=str(empty_icons))
    wl_clients = session.ROOT / "tools" / "wl-clients"
    clients_dir = session.ROOT / "tmp" / "clients"
    built_clients = False
    try:
        c_bin = clients_dir / "cursor-shape"
        if wl_clients.exists():
            subprocess.run([str(wl_clients), "build"], cwd=session.ROOT, check=True)
            built_clients = True
        with tempfile.TemporaryFile("a+b") as srv_log:
            with session.server(dict(env, WAYLAND_DEBUG="server"), binary, stderr=srv_log) as (
                name,
                _,
                _,
            ):
                text = session.inspect(env, name)
                session.require(
                    re.search(r"interface:\s*'wp_cursor_shape_manager_v1',\s*version:\s*2", text)
                    is not None,
                    f"missing wp_cursor_shape_manager_v1 v2:\n{text}",
                )
                cmds = json.loads(session.cmd_obj(binary, env, name, "-o", "core", "-f", "commands"))
                for cmd in ("get_cursor_shape_v1", "hide_cursor", "unhide_cursor"):
                    session.require(cmd in cmds, f"missing core.{cmd} in {cmds}")
                _wait_shape(binary, env, name, "default")
                bad_sel = session.run_cmd_obj(binary, env, name, "-o", "core", "bad", "-f", "commands")
                session.require(bad_sel.returncode != 0, "invalid core selector unexpectedly succeeded")
                bad_chain = session.run_cmd_obj(
                    binary, env, name, "-o", "core", "-o", "group", "-f", "commands"
                )
                session.require(bad_chain.returncode != 0, "chained core selector unexpectedly succeeded")

                if c_bin.exists():
                    _run_c_cursor_shape(directory, binary, env, name, c_bin, srv_log)
                else:
                    for shape_name, shape_id in SHAPES:
                        cli = _CursorWireClient(directory / name, shape_id)
                        try:
                            cli.move(*OUTSIDE_POINT)
                            _wait_shape(binary, env, name, "default")
                            win_seq = 0
                            if shape_name == "crosshair":
                                win_seq = _wait_pixel(
                                    srv_log,
                                    lambda p: p == WINDOW_ARGB,
                                    "window pixel before cursor move",
                                )[0]
                            cli.move(*WINDOW_SAMPLE)
                            session.require(cli.entered, f"pointer never entered for {shape_name}")
                            _wait_shape(binary, env, name, shape_name)
                            if shape_name == "crosshair":
                                _check_cursor_pixels(binary, env, name, srv_log, win_seq)
                        finally:
                            cli.close()
    finally:
        if built_clients and clients_dir.exists():
            shutil.rmtree(clients_dir, ignore_errors=True)
    session.require(list(directory.iterdir()) == [cache], "unexpected runtime files")
    mode = "c-client" if (wl_clients.exists()) else "wire-client"
    print(f"Headless cursor passed (wp_cursor_shape_manager_v1 v2, {mode}, pixels + hide/unhide ok)")


def nested_cursor(directory, binary):
    cache = directory / "c"
    cache.mkdir(mode=0o700)
    foot_cmd = [session.find_foot(os.environ), "--config=/dev/null", "--title=cursor-test", "sleep", "60"]
    with (
        session.parent_session(directory) as (
            parent_kind,
            parent_env,
            parent_display,
            swaysock,
            _isolated,
        ),
        tempfile.TemporaryFile("a+b") as srv_log,
        tempfile.TemporaryFile("a+b") as cli_log,
    ):
        session.require(swaysock is not None, "nested cursor requires Sway IPC")
        parent_sock = Path(parent_env["XDG_RUNTIME_DIR"]) / parent_display
        vptr = pointer._VirtualPointer(parent_sock)
        try:
            srv_env = dict(parent_env, XDG_CACHE_HOME=str(cache), WAYLAND_DEBUG="server")
            with session.server(srv_env, binary, stderr=srv_log, backend="nested") as (
                name,
                _,
                proc,
            ):
                child_env = session.nested_child_env(parent_env, cache, name)
                with session.launch_foot(foot_cmd, child_env, name, cli_log, srv_log, stop=None):
                    pointer._wait_columns(binary, child_env, name, 1)
                    rect = pointer._find_pid_rect(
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
                    vptr.move(rect["x"] + rect["width"] // 2 - ox, rect["y"] + rect["height"] // 2 - oy, ow, oh)
                    shape = session.cmd_obj(
                        binary, child_env, name, "-o", "core", "-f", "get_cursor_shape_v1"
                    ).strip()
                    session.require(isinstance(shape, str) and bool(shape), f"unexpected shape: {shape!r}")
                    session.cmd_obj(binary, child_env, name, "-o", "core", "-f", "hide_cursor")
                    session.cmd_obj(binary, child_env, name, "-o", "core", "-f", "unhide_cursor")
        finally:
            vptr.close()
        session.check_parent_alive(parent_sock, parent_env, swaysock)
    print(f"Nested cursor passed (parent={parent_kind}, shape={shape!r}, hide/unhide ok)")


CASES = {
    ("headless", "cursor"): headless_cursor,
    ("nested", "cursor"): nested_cursor,
}
