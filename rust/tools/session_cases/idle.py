"""Test idle notifications and inhibitors on a private headless seat."""

import shutil
import struct
import subprocess
from contextlib import ExitStack, closing

import __main__ as session

from .lock import _ipc_call, _Wl
from .pointer import _VirtualPointer


def headless_idle(directory, binary):
    _, env = session.private_env(directory)
    config, marks = directory / "idle.toml", directory / "marks"
    marks.touch()

    def action(mark):
        return f'{{ spawn = ["sh", "-c", "echo {mark} >> {marks}"] }}'

    config.write_text(
        f"idle_timer = [{{timeout=1, run=[{action('run')}], resume=[{action('resume')}]}}, "
        f"{{timeout=1, run=[{action('shared')}]}}]\n"
        + session.RELOAD_MAIN_CONFIG.split("\n", 1)[1]
    )
    clients = session.ROOT / "tmp" / "clients"
    with ExitStack() as stack:
        stack.callback(shutil.rmtree, clients, ignore_errors=True)
        subprocess.run([session.ROOT / "tools/wl-clients", "build"], check=True, timeout=60)
        name, path, proc = stack.enter_context(session.server(env, binary, config=config))
        env = dict(env, WAYLAND_DISPLAY=name)

        def run(client, commands):
            return subprocess.check_output([clients / client], input=commands, env=env, timeout=5)

        def wait_marks(want):
            session.wait_until(
                proc, None, 3, str(want), lambda: sorted(marks.read_text().split()) == want
            )

        assert run("session-lock", b"lock\nunlock\nquit\n").count(b"OK") == 2
        wait_marks(["run", "shared"])
        assert run("virtual-keyboard", b"tap 30\nquit\n").count(b"OK") == 2
        wait_marks(["resume", "run", "shared"])
        app = stack.enter_context(closing(_Wl(path)))
        pointer = stack.enter_context(closing(_VirtualPointer(path)))
        idle_client = clients / "idle-client"
        idle = stack.enter_context(
            subprocess.Popen(
                [idle_client], env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, bufsize=0
            )
        )
        stack.callback(session.stop_child, idle, [bytes(idle_client)])

        def expect(event):
            assert session.selectors_readable(idle.stdout, 3), event
            actual = idle.stdout.readline().strip()
            assert actual == event, (event, actual)

        def command(line):
            idle.stdin.write(line + b"\n")
            expect(b"OK")

        def call(command, target=(("core", None),)):
            status, value = _ipc_call(env, name, target, command)
            assert status == 0, (command, value)

        command(b"watch 150")
        expect(b"idled")
        pointer.move(120, 90, 800, 600)
        expect(b"resumed")

        command(b"inhibit")
        command(b"watch 100")
        assert app.globals["ext_idle_notifier_v1"][1] == 2
        notifier, seat = app.bind("ext_idle_notifier_v1", 2), app.bind("wl_seat", 1)
        bypass = app._alloc()
        app._send(notifier, 2, struct.pack("=III", bypass, 200, seat))
        while app._pump_one()[:2] != (bypass, 0):
            pass
        assert not session.selectors_readable(idle.stdout, 0), "roleless inhibitor ignored"
        command(b"uninhibit")
        expect(b"idled")
        call("set_idle_inhibitor")
        expect(b"resumed")
        command(b"watch 100")
        assert not session.selectors_readable(idle.stdout, 0.25), "manual inhibitor ignored"
        call("remove_idle_inhibitor")
        expect(b"idled")

        _, surface = app.map_toplevel(0xFF00FF00)
        manager = app.bind("zwp_idle_inhibit_manager_v1", 1)
        app._send(manager, 1, struct.pack("=II", app._alloc(), surface))
        app.sync()
        expect(b"resumed")
        for group, event in (("b", b"idled"), ("a", b"resumed")):
            call("toscreen", (("group", group),))
            expect(event)
        lock = app.lock()
        assert app.wait_lock_reply(lock) == "locked"
        expect(b"idled")
        app._send(lock, 2)
        app.sync()
        expect(b"resumed")
    print("Headless idle passed (notify/resume, inhibitors, lock filter and shared timeout)")


CASES = {("headless", "idle"): headless_idle}
