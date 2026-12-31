"""Layer-shell end-to-end checks for headless and nested backends."""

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

BTN_LEFT = 272
LAYER_BG, LAYER_BOTTOM, LAYER_TOP, LAYER_OVERLAY = 0, 1, 2, 3
ANCHOR_T, ANCHOR_B, ANCHOR_L, ANCHOR_R = 1, 2, 4, 8
KI_NONE, KI_EXCLUSIVE, KI_ON_DEMAND = 0, 1, 2


class _LayerClient:
    """Minimal Wayland wire client for zwlr_layer_shell_v1 v4 checks."""

    def __init__(self, sock_path, need):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(5)
        self.buf = bytearray()
        self.next_id = 2
        self.start = time.monotonic()
        self.globals = {}
        self.outputs = []
        self.ls_cfg = {}
        self.ls_closed = {}
        self.xdg_serials = {}
        self.kb_focus = None
        self.sock.connect(str(sock_path))
        try:
            self.reg = self._alloc()
            self._send(1, 1, struct.pack("=I", self.reg))

            def on_global(oid, op, body):
                if oid == self.reg and op == 0:
                    name, size = struct.unpack_from("=II", body, 0)
                    iface = body[8 : 8 + size - 1].decode()
                    ver = struct.unpack_from("=I", body, 8 + ((size + 3) & ~3))[0]
                    if iface == "wl_output":
                        self.outputs.append((name, ver))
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

    def bind(self, iface, version, name=None):
        oid = self._alloc()
        gname = self.globals[iface][0] if name is None else name
        self._send(
            self.reg,
            0,
            struct.pack("=I", gname) + session.wl_string(iface) + struct.pack("=II", version, oid),
        )
        return oid

    def _handle(self, oid, op, body):
        if oid in self.ls_cfg:
            if op == 0:
                self.ls_cfg[oid].append(struct.unpack_from("=III", body, 0))
            elif op == 1:
                self.ls_closed[oid] += 1
        elif oid in self.xdg_serials and op == 0:
            self.xdg_serials[oid].append(struct.unpack_from("=I", body, 0)[0])
        elif oid == getattr(self, "kb", None):
            if op == 1:
                self.kb_focus = struct.unpack_from("=II", body, 0)[1]
            elif op == 2:
                self.kb_focus = None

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
        self.ls = self.bind("zwlr_layer_shell_v1", 4)
        self.wl_outputs = [self.bind("wl_output", 4, name=n) for n, _ in self.outputs]
        self.kb = self._alloc()
        self._send(self.seat, 1, struct.pack("=I", self.kb))
        self._sync()

    def _shm_buf(self, w, h, argb=0xFF00FF00):
        fd = os.memfd_create("qtile-layer-e2e", os.MFD_CLOEXEC)
        try:
            byte_len = w * h * 4
            os.ftruncate(fd, byte_len)
            os.write(fd, struct.pack("=I", argb) * (w * h))
            pool = self._alloc()
            self._send(self.shm, 0, struct.pack("=Ii", pool, byte_len), fd=fd)
        finally:
            os.close(fd)
        buf = self._alloc()
        self._send(pool, 0, struct.pack("=IiiiiI", buf, 0, w, h, w * 4, 0))
        return pool, buf

    def map_layer(self, layer, anchor, size, zone, ki=KI_NONE, output_id=0):
        surf = self._alloc()
        self._send(self.comp, 0, struct.pack("=I", surf))
        ls = self._alloc()
        self._send(
            self.ls,
            0,
            struct.pack("=IIII", ls, surf, output_id, layer) + session.wl_string("bar"),
        )
        self.ls_cfg[ls] = []
        self.ls_closed[ls] = 0
        self._send(ls, 0, struct.pack("=II", size[0], size[1]))
        self._send(ls, 1, struct.pack("=I", anchor))
        self._send(ls, 2, struct.pack("=i", zone))
        self._send(ls, 4, struct.pack("=I", ki))
        self._send(surf, 6)
        self._sync()
        serial, cw, ch = self.ls_cfg[ls][-1]
        self._send(ls, 6, struct.pack("=I", serial))
        pool, buf = self._shm_buf(max(cw, 1), max(ch, 1))
        self._send(surf, 1, struct.pack("=Iii", buf, 0, 0))
        self._send(surf, 6)
        self._sync()
        return surf, ls, pool, buf

    def destroy_layer(self, surf, ls, pool, buf):
        self._send(ls, 7)
        self._send(surf, 0)
        self._send(buf, 0)
        self._send(pool, 1)
        self._sync()

    def map_window(self, title, w=400, h=400):
        surf = self._alloc()
        self._send(self.comp, 0, struct.pack("=I", surf))
        xdg = self._alloc()
        self._send(self.wm, 2, struct.pack("=II", xdg, surf))
        self.xdg_serials[xdg] = []
        top = self._alloc()
        self._send(xdg, 1, struct.pack("=I", top))
        self._send(top, 2, session.wl_string(title))
        self._send(surf, 6)
        self._sync()
        self._send(xdg, 4, struct.pack("=I", self.xdg_serials[xdg][-1]))
        pool, buf = self._shm_buf(w, h, 0xFF223344)
        self._send(surf, 1, struct.pack("=Iii", buf, 0, 0))
        self._send(surf, 6)
        self._sync()
        return surf, xdg, top, pool, buf

    def move_click(self, vp, x, y, width=800, height=600, click=True):
        self._send(vp, 1, struct.pack("=IIIII", self._ms(), 2 * x + 1, 2 * y + 1, 2 * width, 2 * height))
        self._send(vp, 4)
        if click:
            for st in (1, 0):
                self._send(vp, 2, struct.pack("=III", self._ms(), BTN_LEFT, st))
                self._send(vp, 4)
        self._sync()

    def close(self):
        self.sock.close()


def _run_c_clients(rust_dir, env, name):
    wl_clients = rust_dir / "tools" / "wl-clients"
    if not wl_clients.exists():
        return False
    clients_dir = rust_dir / "tmp" / "clients"
    try:
        subprocess.run([str(wl_clients), "build"], cwd=rust_dir, check=True)
        binary = clients_dir / "layer-shell"
        session.require(binary.is_file(), "missing built client layer-shell")
        proc = subprocess.Popen(
            [str(binary)],
            env=dict(env, WAYLAND_DISPLAY=name),
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            text=True,
        )
        try:
            for cmd in ("anchor TLR", "layer top", "keyboard exclusive", "show", "close", "quit"):
                proc.stdin.write(f"{cmd}\n")
                proc.stdin.flush()
                if cmd != "quit":
                    session.require(proc.stdout.readline().strip() == "OK", f"layer-shell {cmd} failed")
            proc.wait(timeout=5)
        finally:
            if proc.poll() is None:
                proc.terminate()
                proc.wait(timeout=5)
    finally:
        if clients_dir.exists():
            shutil.rmtree(clients_dir)
    return True


def _wait_win_rect(binary, env, name, expected, timeout=10):
    deadline = time.monotonic() + timeout
    while True:
        res = session.run_cmd_obj(binary, env, name, "-o", "window", "-f", "info")
        if res.returncode == 0:
            info = json.loads(res.stdout)
            got = (info["x"], info["y"], info["width"], info["height"])
            if got == expected:
                return info
        session.require(time.monotonic() < deadline, f"timed out waiting for window rect {expected}")
        time.sleep(0.03)


def headless_layer_shell(directory, binary):
    cache, env = session.private_env(directory)
    rust_dir = Path(__file__).resolve().parents[2]
    need = (
        ("wl_compositor", 4),
        ("wl_shm", 1),
        ("wl_seat", 1),
        ("xdg_wm_base", 2),
        ("zwlr_layer_shell_v1", 4),
    )
    foot_cmd = [session.find_foot(os.environ), "--config=/dev/null", "--title=ls-foot", "sleep", "60"]
    with tempfile.TemporaryFile("a+b") as srv_log, tempfile.TemporaryFile("a+b") as cli_log:
        with session.server(dict(env, WAYLAND_DEBUG="server"), binary, stderr=srv_log) as (name, _, _):
            text = session.inspect(env, name)
            session.require(
                re.search(r"interface:\s*'zwlr_layer_shell_v1',\s*version:\s*4", text) is not None,
                f"missing zwlr_layer_shell_v1 v4:\n{text}",
            )
            used_c = _run_c_clients(rust_dir, env, name)
            cli = _LayerClient(directory / name, (*need, ("zwlr_virtual_pointer_manager_v1", 1)))
            try:
                cli.bind_core()
                vpm = cli.bind("zwlr_virtual_pointer_manager_v1", 1)
                vp = cli._alloc()
                cli._send(vpm, 0, struct.pack("=II", cli.seat, vp))
                cli._sync()
                bar = cli.map_layer(LAYER_TOP, ANCHOR_T | ANCHOR_L | ANCHOR_R, (0, 30), 30, KI_NONE)
                with session.launch_foot(foot_cmd, env, name, cli_log, srv_log, stop=None):
                    _wait_win_rect(binary, env, name, (0, 30, 800, 570))
                    cli.destroy_layer(*bar)
                    _wait_win_rect(binary, env, name, (0, 0, 800, 600))
                # Exclusive holds focus over a new window; OnDemand focuses on click and yields.
                ex = cli.map_layer(LAYER_TOP, ANCHOR_T | ANCHOR_L, (100, 40), 0, KI_EXCLUSIVE)
                session.require(cli.kb_focus == ex[0], f"exclusive did not focus: {cli.kb_focus}")
                win = cli.map_window("w")
                session.require(cli.kb_focus == ex[0], "new window stole exclusive focus")
                cli.destroy_layer(*ex)
                session.require(cli.kb_focus == win[0], "focus did not restore after exclusive close")
                od = cli.map_layer(LAYER_TOP, ANCHOR_T | ANCHOR_L, (100, 40), 0, KI_ON_DEMAND)
                session.require(cli.kb_focus == win[0], "on_demand stole focus on map")
                cli.move_click(vp, 20, 20, click=True)
                session.require(cli.kb_focus == od[0], "on_demand did not focus on click")
                cli.move_click(vp, 400, 300, click=True)
                session.require(cli.kb_focus == win[0], "on_demand did not yield on outside click")
                cli.destroy_layer(*od)
            finally:
                cli.close()
    # Dual-output reserve isolation.
    dual_cfg = directory / "dual-ls.toml"
    dual_cfg.write_text(
        "[[screen]]\nwidth = 800\nheight = 600\n"
        "[[screen]]\nwidth = 1024\nheight = 768\n"
        '[[group]]\nname = "a"\n'
        '[[group]]\nname = "b"\n'
        '[[layout]]\ntype = "max"\n'
    )
    with session.server(env, binary, config=dual_cfg) as (name, _, _):
        cli = _LayerClient(directory / name, need)
        try:
            cli.bind_core()
            session.require(len(cli.wl_outputs) == 2, f"expected 2 outputs: {cli.wl_outputs}")
            bar0 = cli.map_layer(
                LAYER_TOP, ANCHOR_T | ANCHOR_L | ANCHOR_R, (0, 30), 30, KI_NONE, cli.wl_outputs[0]
            )
            cli.map_window("o0")
            _wait_win_rect(binary, env, name, (0, 30, 800, 570))
            session.cmd_obj(binary, env, name, "-o", "root", "-f", "next_screen")
            cli.map_window("o1")
            _wait_win_rect(binary, env, name, (800, 0, 1024, 768))
            cli.destroy_layer(*bar0)
        finally:
            cli.close()
    session.require(set(directory.iterdir()) == {cache, dual_cfg}, "unexpected runtime files")
    mode = "c-clients+wire" if used_c else "wire"
    print(f"Headless layer-shell passed ({mode}: foot shifted below 30px bar, dual-output ok)")


def nested_layer_shell(directory, binary):
    cache = directory / "c"
    cache.mkdir(mode=0o700)
    need = (
        ("wl_compositor", 4),
        ("wl_shm", 1),
        ("wl_seat", 1),
        ("xdg_wm_base", 2),
        ("zwlr_layer_shell_v1", 4),
    )
    foot_cmd = [session.find_foot(os.environ), "--config=/dev/null", "--title=ls-nested", "sleep", "60"]
    with (
        session.parent_session(directory) as (parent_kind, parent_env, parent_display, swaysock, _),
        tempfile.TemporaryFile("a+b") as srv_log,
        tempfile.TemporaryFile("a+b") as cli_log,
    ):
        srv_env = dict(parent_env, XDG_CACHE_HOME=str(cache), WAYLAND_DEBUG="server")
        with session.server(srv_env, binary, stderr=srv_log, backend="nested") as (name, _, _):
            child_env = session.nested_child_env(parent_env, cache, name)
            cli = _LayerClient(Path(child_env["XDG_RUNTIME_DIR"]) / name, need)
            try:
                cli.bind_core()
                bar = cli.map_layer(LAYER_TOP, ANCHOR_T | ANCHOR_L | ANCHOR_R, (0, 30), 30, KI_NONE)
                with session.launch_foot(foot_cmd, child_env, name, cli_log, srv_log, stop=None):
                    info = json.loads(session.cmd_obj(binary, child_env, name, "-o", "window", "-f", "info"))
                    session.require(info["y"] == 30, f"expected foot shifted to y=30, got {info}")
                    cli.destroy_layer(*bar)
            finally:
                cli.close()
        if swaysock is not None:
            session.check_parent_alive(Path(parent_env["XDG_RUNTIME_DIR"]) / parent_display, parent_env, swaysock)
    print(f"Nested layer-shell passed (parent={parent_kind}; GAP: no waybar installed)")


CASES = {
    ("headless", "layer-shell"): headless_layer_shell,
    ("nested", "layer-shell"): nested_layer_shell,
}
