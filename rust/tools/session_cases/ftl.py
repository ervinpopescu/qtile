"""Headless E2E checks for ``zwlr_foreign_toplevel_manager_v1`` v3."""

import json, os, subprocess, sys, time


def _sess():
    return sys.modules["__main__"]


def _client_binary(root):
    prebuilt = root / "tmp" / "clients" / "ftl-manager"
    if not (prebuilt.is_file() and os.access(prebuilt, os.X_OK)):
        subprocess.run([str(root / "tools" / "wl-clients"), "build"], cwd=root, check=True)
    _sess().require(
        prebuilt.is_file() and os.access(prebuilt, os.X_OK),
        f"wl-clients did not build {prebuilt}",
    )
    return prebuilt


class _FtlClient:
    def __init__(self, path, env, name):
        cli_env = dict(env, WAYLAND_DISPLAY=name)
        cli_env.pop("WAYLAND_DEBUG", None)
        self.proc = subprocess.Popen(
            [str(path)], env=cli_env, text=True,
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        )
        ready = self.proc.stderr.readline().strip()
        _sess().require(ready == "ready", f"ftl-manager failed to start: {ready!r}")

    def send(self, command):
        self.proc.stdin.write(f"{command}\n")
        self.proc.stdin.flush()
        lines = []
        while True:
            line = self.proc.stdout.readline()
            _sess().require(bool(line), "ftl-manager closed stdout unexpectedly")
            text = line.rstrip("\n")
            if text == "OK":
                return True, lines
            if text.startswith("ERROR:"):
                return False, [*lines, text]
            lines.append(text)

    def ok(self, command):
        ok, lines = self.send(command)
        _sess().require(ok, f"ftl-manager {command!r} failed: {lines}")
        return lines

    def close(self):
        try:
            if self.proc.poll() is None and self.proc.stdin is not None:
                self.proc.stdin.write("quit\n")
                self.proc.stdin.flush()
                self.proc.wait(timeout=4)
        finally:
            _sess().stop_child(self.proc, [os.fsencode(self.proc.args[0])])
            for stream in (self.proc.stdin, self.proc.stdout, self.proc.stderr):
                if stream is not None:
                    stream.close()


def _wait(timeout, fn, msg):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        val = fn()
        if val is not None:
            return val
        time.sleep(0.02)
    raise RuntimeError(msg)


def _wait_windows(binary, env, name, titles, timeout=10):
    sess, want = _sess(), set(titles)

    def poll():
        wins = json.loads(sess.cmd_obj(binary, env, name, "-o", "root", "-f", "windows"))
        return wins if {w["name"] for w in wins} == want else None

    return _wait(timeout, poll, f"timed out waiting for windows {titles}")


def _launch_foot(foot_bin, env, name, title):
    cli_env = dict(env, WAYLAND_DISPLAY=name)
    cli_env.pop("WAYLAND_DEBUG", None)
    return subprocess.Popen(
        [foot_bin, "--config=/dev/null", f"--title={title}", "sleep", "60"],
        env=cli_env, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )


def _stop_proc(proc):
    if proc.poll() is None:
        proc.terminate()
        proc.wait(timeout=4)


def ftl_check(directory, binary):
    sess = _sess()
    cache, env = sess.private_env(directory)
    foot_bin = sess.find_foot(env)
    ftl_bin = _client_binary(sess.ROOT)
    # Single-output: late bind, state toggles, activate, and close.
    with sess.server(env, binary) as (name, _, _):
        f1 = _launch_foot(foot_bin, env, name, "one")
        f2 = None
        try:
            _wait_windows(binary, env, name, ["one"])
            f2 = _launch_foot(foot_bin, env, name, "two")
            _wait_windows(binary, env, name, ["one", "two"])
            client = _FtlClient(ftl_bin, env, name)
            try:
                def poll_initial():
                    out = client.ok("list")
                    has_both = any("title:one " in x for x in out) and any(
                        "title:two " in x for x in out
                    )
                    return out if has_both else None

                lines = _wait(5, poll_initial, "timed out waiting for initial ftl list")
                sess.require(
                    any("title:one app_id:foot activated:N" in x for x in lines)
                    and any("title:two app_id:foot activated:Y" in x for x in lines),
                    f"unexpected initial list: {lines}",
                )
                for cmd, field in (("maximize", "maximized"), ("minimize", "minimized"), ("fullscreen", "fullscreen")):
                    for want in ("Y", "N"):
                        client.ok(f"{cmd} two")
                        sess.require(
                            any("title:two " in x and f"{field}:{want}" in x for x in client.ok("list")),
                            f"{cmd} expected {field}:{want}",
                        )
                client.ok("activate one")
                lines = client.ok("list")
                sess.require(
                    any("title:one " in x and "activated:Y" in x for x in lines)
                    and any("title:two " in x and "activated:N" in x for x in lines),
                    f"activate failed: {lines}",
                )
                client.ok("close one")
                _wait_windows(binary, env, name, ["two"])
                f1.wait(timeout=5)
                client.ok("close two")
                _wait_windows(binary, env, name, [])
                f2.wait(timeout=5)
            finally:
                client.close()
        finally:
            if f2 is not None:
                _stop_proc(f2)
            _stop_proc(f1)

    # Dual-output: output_enter and output_leave across groups/screens.
    dual_cfg = directory / "dual-ftl.toml"
    dual_cfg.write_text(
        "[[screen]]\nwidth = 800\nheight = 600\n"
        "[[screen]]\nwidth = 1024\nheight = 768\n"
        '[[group]]\nname = "a"\n[[group]]\nname = "b"\n[[layout]]\ntype = "max"\n'
    )
    with sess.server(env, binary, config=dual_cfg) as (name, _, _):
        f1 = _launch_foot(foot_bin, env, name, "win1")
        try:
            wid = str(_wait_windows(binary, env, name, ["win1"])[0]["id"])
            client = _FtlClient(ftl_bin, env, name)
            try:
                lines = _wait(
                    5,
                    lambda: (r[1] if (r := client.send("output_enter win1"))[0] else None),
                    "timed out waiting for initial output_enter",
                )
                sess.require(f"output_enter: {name}" in lines, f"missing initial enter: {lines}")
                ok, err = client.send("output_leave win1")
                sess.require(not ok and "output_leave" in err[-1], f"unexpected leave: {err}")
                client.ok("output_reset win1")
                sess.cmd_obj(binary, env, name, "-o", "window", wid, "-f", "togroup", "-a", "b")

                def poll_moved():
                    lv = client.send("output_leave win1")
                    en = client.send("output_enter win1")
                    ok_move = (
                        lv[0]
                        and en[0]
                        and f"output_leave: {name}" in lv[1]
                        and f"output_enter: {name}-2" in en[1]
                    )
                    return True if ok_move else None

                _wait(5, poll_moved, "dual-output move missed leave/enter")
                client.ok("close win1")
                _wait_windows(binary, env, name, [])
                f1.wait(timeout=5)
            finally:
                client.close()
        finally:
            _stop_proc(f1)

    sess.require(list(directory.iterdir()) == [cache, dual_cfg], "unexpected runtime files")
    print("Foreign toplevel management passed (single + dual outputs)")


CASES = {("headless", "ftl"): ftl_check}
