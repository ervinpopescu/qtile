"""Headless E2E check driving the unchanged C workspace-manager client."""

import __main__ as session
import os
import subprocess
import time

CLIENT_BIN = session.ROOT / "tmp" / "clients" / "workspace-manager"


def _ensure_client():
    if CLIENT_BIN.is_file():
        return CLIENT_BIN
    subprocess.run(
        [str(session.ROOT / "tools" / "wl-clients"), "build"],
        cwd=session.ROOT,
        check=True,
    )
    session.require(CLIENT_BIN.is_file(), f"missing built client: {CLIENT_BIN}")
    return CLIENT_BIN


def _ws_line(name, label=None, active=False, hidden=False, urgent=False):
    def yn(value):
        return "YES" if value else "no"

    shown = name if label is None else label
    return f'Workspace [{name}] "{shown}" (active={yn(active)}, hidden={yn(hidden)}, urgent={yn(urgent)})'


class WorkspaceClient:
    """Line-oriented driver for test/wayland_clients/src/workspace-manager.c."""

    def __init__(self, binary, env, display_name):
        client_env = dict(env, WAYLAND_DISPLAY=display_name)
        client_env.pop("WAYLAND_DEBUG", None)
        self.proc = subprocess.Popen(
            [str(binary)],
            env=client_env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            bufsize=0,
        )
        self._out_buf = b""
        session.require(
            session.selectors_readable(self.proc.stderr, 5),
            "workspace-manager startup timed out",
        )
        ready = self.proc.stderr.readline().decode("utf-8", errors="replace").strip()
        session.require(ready == "ready", f"unexpected workspace-manager stderr: {ready!r}")

    def _read_line(self, command):
        while b"\n" not in self._out_buf:
            session.require(
                session.selectors_readable(self.proc.stdout, 5),
                f"workspace-manager timed out on {command!r}",
            )
            chunk = os.read(self.proc.stdout.fileno(), 4096)
            session.require(bool(chunk), f"workspace-manager closed stdout on {command!r}")
            self._out_buf += chunk
        raw, self._out_buf = self._out_buf.split(b"\n", 1)
        return raw.rstrip(b"\r").decode("utf-8")

    def send(self, command):
        self.proc.stdin.write(f"{command}\n".encode("utf-8"))
        self.proc.stdin.flush()
        lines = []
        while True:
            text = self._read_line(command)
            if text == "OK":
                return lines
            session.require(not text.startswith("ERROR:"), f"{command!r}: {text}")
            lines.append(text)

    def wait_list(self, expected, label, timeout=2.0):
        want = set(expected)
        deadline = time.monotonic() + timeout
        last = []
        while time.monotonic() < deadline:
            last = self.send("list")
            if set(last) == want:
                return
            time.sleep(0.02)
        raise RuntimeError(f"{label}: expected {sorted(want)}, got {sorted(last)}")

    def close(self):
        if self.proc.poll() is not None:
            return
        try:
            if self.proc.stdin and not self.proc.stdin.closed:
                self.proc.stdin.write(b"quit\n")
                self.proc.stdin.flush()
                self.proc.stdin.close()
        except BrokenPipeError:
            pass
        try:
            self.proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait()
            raise
        session.require(self.proc.returncode == 0, f"workspace-manager exited {self.proc.returncode}")
        for stream in (self.proc.stdout, self.proc.stderr):
            if stream:
                stream.close()


def _check_mode(directory, binary, client_bin, label, outputs, groups):
    sub = directory / label
    sub.mkdir(mode=0o700)
    cache, env = session.private_env(sub)
    cfg = sub / f"{label}.toml"
    screens = "".join(f"[[screen]]\nwidth = {w}\nheight = {h}\n" for w, h in outputs)
    grps = "".join(f'[[group]]\nname = "{g}"\n' for g in groups)
    cfg.write_text(f'{screens}{grps}[[layout]]\ntype = "max"\n')
    try:
        with session.server(env, binary, config=cfg) as (name, _, _):
            client = WorkspaceClient(client_bin, env, name)
            try:
                gcaps = client.send("workspace_group_capabilities 0")
                session.require(gcaps == ["create_workspace"], f"{label}: group_caps={gcaps}")
                wcaps = client.send("workspace_capabilities a")
                session.require(set(wcaps) == {"activate", "remove"}, f"{label}: ws_caps={wcaps}")
                gouts = client.send("workspace_group_outputs 0")
                session.require(
                    gouts == [f"outputs: {len(outputs)}"],
                    f"{label}: group_outputs={gouts}",
                )
                initial = [_ws_line(g, active=(i < len(outputs))) for i, g in enumerate(groups)]
                client.wait_list(initial, f"{label}: initial")

                # IPC group switch updates active state and keeps the second screen active.
                session.cmd_obj(binary, env, name, "-o", "group", "c", "-f", "toscreen")
                after_ipc = [
                    _ws_line(g, active=(g == "c" or (len(outputs) == 2 and g == "b")))
                    for g in groups
                ]
                client.wait_list(after_ipc, f"{label}: ipc switch")

                # Client activate, create_workspace, and remove round-trip cleanly.
                client.send("activate a")
                client.wait_list(initial, f"{label}: activate a")
                client.send("create_workspace e")
                client.wait_list([*initial, _ws_line("e")], f"{label}: create e")
                client.send("remove e")
                client.wait_list(initial, f"{label}: remove e")
            finally:
                client.close()
    finally:
        cfg.unlink(missing_ok=True)
    session.require(list(sub.iterdir()) == [cache], f"{label}: unexpected runtime files")


def workspace_check(directory, binary):
    client_bin = _ensure_client()
    _check_mode(directory, binary, client_bin, "single", [(800, 600)], ["a", "b", "c"])
    _check_mode(
        directory,
        binary,
        client_bin,
        "dual",
        [(800, 600), (1024, 768)],
        ["a", "b", "c", "d"],
    )
    print("Headless workspace passed (unchanged C workspace-manager, single=1 out, dual=2 outs)")


CASES = {("headless", "workspace"): workspace_check}
